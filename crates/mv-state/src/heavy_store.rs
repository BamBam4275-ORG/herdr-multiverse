//! Heavy-job slots: a FIFO admission queue in `<fleet state>/heavy/`.
//!
//! A slot is held only while a live process holds an exclusive `flock` on
//! the pool's slot file, and that descriptor is meant to be *inherited* by
//! the wrapped child ([`SlotGuard::inheritable_fd`]), so the kernel frees the
//! slot when the last process of the job exits. There is no store-side lease,
//! TTL, pid probe, or sweep: a killed holder's slot is released by the kernel,
//! and a descendant that outlives its wrapper keeps the slot held until it
//! exits (shown as [`PoolSnapshot::orphaned`]). An optional
//! `[heavy] remote_max_runtime` is a wrapper-side bound: the CLI signals the
//! process group it started, then releases the slot when that group exits.
//!
//! Layout (the directory is created `0700`, every file `0600`):
//!
//! ```text
//! heavy/heavy.lock                  short mutex: ticket creation, reaping, admission
//! heavy/<pool>.slot.lock            slot 0; exclusive flock held for the job's lifetime
//! heavy/<pool>.holder.json          slot 0's last admission (request_id, admitted_at, attribution)
//! heavy/<pool>.slot-<k>.lock        slots 1..N-1
//! heavy/<pool>.holder-<k>.json      slots 1..N-1 last admission
//! heavy/grants/<project>.json       per-pool extra slots and expiry
//! heavy/tickets/<pool>/<seq:012>-<request_id>.json   one per live waiter or holder
//! ```
//!
//! A holder record also carries the admitted ticket's `project`, `task_id`,
//! `role` and `label`, the wrapper's `pid`, the wrapped command's `pgid`, and
//! the wrapper's `cwd`. The ticket is gone once its wrapper exits, so these
//! fields are what attributes an orphaned slot ([`PoolSnapshot::orphans`]).
//! They are optional: a record written before they existed still reads, with
//! no attribution. They are for display only; nothing probes or signals them
//! here.
//!
//! Slot 0 keeps today's file names so capacity 1 is the same layout. Each
//! waiter holds an exclusive `flock` on its own ticket through a
//! close-on-exec descriptor, so the ticket belongs to the waiter alone. A
//! ticket is created as a locked staging file and renamed into place, so it
//! is never visible unlocked. Under `heavy.lock`, a nonblocking exclusive
//! `flock` that *succeeds* on a ticket proves its owner is dead, and the
//! ticket is reaped. Admission is FIFO by `seq` within a pool, with no
//! priorities: the first `free` waiters may take any free slot (`free` is
//! caller-supplied `capacity` minus currently held slots). Capped requests
//! preserve FIFO among eligible waiters; a project at its held cap keeps
//! its queue position while other projects may use their allowance.
//!
//! [`snapshot`] takes no lock and creates nothing. It probes each ticket and
//! slot with a nonblocking *shared* `flock` on a read-only descriptor and
//! unlocks at once (`F_GETLK` cannot see `flock` locks on Linux). Every
//! existing holder record is parsed whether or not its slot is locked. A
//! probe can make a concurrent waiter's nonblocking attempt fail for one
//! poll interval; that only delays it and never reorders the queue.
//! `heavy.lock` is never held while taking `dispatch.lock` or a project
//! lock, nor the reverse.
//!
//! The state directory must be on a local filesystem: `flock` over a network
//! filesystem does not give these guarantees.
//!
//! On Windows the queue is the same, with the lock of `mv_core::lock` on each
//! ticket. A slot is different, because no lock there can be inherited: its file
//! is a slot of `mv_core::proc::suite`, and the wrapped command ends with its
//! wrapper. A slot whose suite was cut off counts as held, so it shows as
//! orphaned and leaves less capacity until that ends. No `pgid` is recorded.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
#[cfg(test)]
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mv_config::load::HEAVY_SLOT_CAPACITY_MAX;
use mv_config::roles::Role;
use mv_core::lock::{is_file_locked, try_lock_file, try_lock_file_strict};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::heavy_dir::QueueDir;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

use platform::{process_group, slot_is_held, take_slot};

/// Current on-disk schema of tickets and holder records. Additive optional
/// fields keep this version; incompatible changes must bump it. Readers
/// ignore unknown fields but still refuse unsupported versions.
pub const SCHEMA_VERSION: u32 = 1;

const SEQ_WIDTH: usize = 12;
const POOL_MAX_LEN: usize = 32;

/// Filesystem, lock, schema, and validation failures.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Lock(#[from] mv_core::lock::LockError),
    #[error("invalid heavy-slot JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported heavy-slot schema version {0}")]
    UnsupportedSchema(u32),
    /// A ticket or holder record that exists but is not a valid record:
    /// empty, truncated, corrupt, a future `schema_version`, or contents
    /// that disagree with its name. `path` is the full record path.
    #[error("corrupt heavy-slot record {}: {reason}; inspect {}; restore a valid record before retrying (do not remove active tickets or holders)", path.display(), path.display())]
    CorruptRecord { path: PathBuf, reason: String },
    #[error("invalid heavy-slot state: {0}")]
    Invalid(String),
    #[error("project {project} pool {pool} is busy: held {held}/{held_cap}, waiting {waiting}/{waiting_cap} (per-project cap); adjust it with `multiverse heavy grant {project} --slots N --pool {pool} --for 1h` (N=1..=8, replaces any active grant)")]
    ProjectBusy {
        project: String,
        pool: String,
        held: u32,
        waiting: u32,
        held_cap: u32,
        waiting_cap: u32,
    },
}

/// What a caller says about the job it is queueing. The store adds the
/// `request_id`, `pool`, `pid`, and `queued_at`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TicketMeta {
    pub project: Option<String>,
    pub task_id: Option<String>,
    /// A role config key; legacy keys are accepted.
    pub role: Option<String>,
    /// Short display label. Callers must redact it; never pass a full argv.
    pub label: String,
    /// RFC 3339 deadline for display.
    pub deadline: Option<String>,
}

/// One ticket file. `request_id`, `project`, `task_id`, `role`, `queued_at`,
/// and `deadline` mirror `lifecycle::HeavySlotQueueEntry`. Admission time is
/// kept in the holder record, never here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketRecord {
    pub schema_version: u32,
    pub request_id: String,
    pub pool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub label: String,
    /// For display only; liveness is the ticket's `flock`, never this pid.
    pub pid: u32,
    pub queued_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
}

/// `<pool>.holder.json`: a slot's last admission. Current only while
/// `request_id`'s ticket is live and the slot is held; while the slot stays
/// held after that ticket is gone, it attributes the orphan. Every field
/// after `admitted_at` is optional, so a record written before they existed
/// (only `request_id` and `admitted_at`) still reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HolderRecord {
    pub schema_version: u32,
    pub request_id: String,
    pub admitted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The ticket's short, already redacted label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The admitting wrapper's pid. For display only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The wrapped command's process group: the wrapper's own group at
    /// admission, replaced through [`SlotGuard::record_pgid`] when the
    /// wrapper starts the command in a new group. For display and read-only
    /// probing only; the store never signals it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pgid: Option<u32>,
    /// The admitting wrapper's working directory, when it is UTF-8 text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// `<state>/heavy`.
pub fn heavy_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("heavy")
}

/// The short mutex for ticket creation, reaping, and admission.
pub fn lock_path(state_dir: &Path) -> PathBuf {
    heavy_dir(state_dir).join("heavy.lock")
}

/// Slot 0's lock file (`<pool>.slot.lock`). Capacity 1 uses only this name.
pub fn slot_path(state_dir: &Path, pool: &str) -> PathBuf {
    slot_path_at(state_dir, pool, 0)
}

/// Slot 0's last admission record (`<pool>.holder.json`).
pub fn holder_path(state_dir: &Path, pool: &str) -> PathBuf {
    holder_path_at(state_dir, pool, 0)
}

fn slot_name(pool: &str, index: u32) -> String {
    if index == 0 {
        format!("{pool}.slot.lock")
    } else {
        format!("{pool}.slot-{index}.lock")
    }
}

fn holder_name(pool: &str, index: u32) -> String {
    if index == 0 {
        format!("{pool}.holder.json")
    } else {
        format!("{pool}.holder-{index}.json")
    }
}

/// Slot `index`'s lock file: [`slot_path`] for `0`, `<pool>.slot-<k>.lock`
/// otherwise. For display, such as naming an orphaned slot for `lsof`.
pub fn slot_path_at(state_dir: &Path, pool: &str, index: u32) -> PathBuf {
    heavy_dir(state_dir).join(slot_name(pool, index))
}

fn holder_path_at(state_dir: &Path, pool: &str, index: u32) -> PathBuf {
    heavy_dir(state_dir).join(holder_name(pool, index))
}

/// `<pool>.slot.lock` is slot 0; `<pool>.slot-<k>.lock` is slot `k` (`k >= 1`).
/// `local.slot-1.lock` is pool `local`, never a pool named `local.slot-1`.
fn parse_slot_lock_name(name: &str) -> Option<(&str, u32)> {
    parse_indexed_name(name, ".slot.lock", ".slot-", ".lock")
}

/// `<pool>.holder.json` is slot 0; `<pool>.holder-<k>.json` is slot `k`.
fn parse_holder_name(name: &str) -> Option<(&str, u32)> {
    parse_indexed_name(name, ".holder.json", ".holder-", ".json")
}

fn parse_indexed_name<'a>(
    name: &'a str,
    zero_suffix: &str,
    indexed_infix: &str,
    indexed_suffix: &str,
) -> Option<(&'a str, u32)> {
    if let Some(pool) = name.strip_suffix(zero_suffix) {
        return is_valid_pool(pool).then_some((pool, 0));
    }
    let rest = name.strip_suffix(indexed_suffix)?;
    let (pool, number) = rest.rsplit_once(indexed_infix)?;
    if number.is_empty()
        || number.as_bytes()[0] == b'0'
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let index: u32 = number.parse().ok()?;
    is_valid_pool(pool).then_some((pool, index))
}

/// The pool's ticket directory.
pub fn tickets_dir(state_dir: &Path, pool: &str) -> PathBuf {
    heavy_dir(state_dir).join("tickets").join(pool)
}

/// Whether `pool` is a safe pool label: 1-32 of `[a-z0-9-]`, starting with a
/// letter or digit. On Windows a device name such as `nul` is not safe.
pub fn is_valid_pool(pool: &str) -> bool {
    !pool.is_empty()
        && pool.len() <= POOL_MAX_LEN
        && !pool.starts_with('-')
        && pool
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && (cfg!(unix) || crate::names::is_plain_on_windows(pool))
}

// Capture every directory used by one operation. No path below heavy is
// re-walked, including when a lane renames a child directory during the call.
struct Queue {
    root: QueueDir,
    tickets: Option<QueueDir>,
    pools: BTreeMap<String, Arc<QueueDir>>,
    grants: Option<QueueDir>,
}

impl Queue {
    fn open(state: &Path, create: bool) -> Result<Option<Self>, StoreError> {
        let Some(root) = QueueDir::open(state, create)? else {
            return Ok(None);
        };
        // Even lock-free readers refuse a hostile mutex entry, but never
        // flock it or create it.
        root.open_file("heavy.lock", false)?;
        Ok(Some(Self {
            root,
            tickets: None,
            pools: BTreeMap::new(),
            grants: None,
        }))
    }

    fn create(state: &Path) -> Result<Self, StoreError> {
        Self::open(state, true)?.ok_or_else(|| invalid("heavy directory disappeared"))
    }

    fn lock(&self, state: &Path) -> Result<mv_core::lock::LockGuard, StoreError> {
        // acquire_with deliberately skips acquire's path-based parent setup.
        // Open before calling it so a reentrant acquire still validates the
        // entry supplied by an untrusted lane.
        let file = self.root.lock_file()?;
        Ok(mv_core::lock::acquire_with(
            &lock_path(state),
            "heavy",
            mv_core::lock::LOCK_ACQUIRE_TIMEOUT,
            || Ok(file),
        )?)
    }

    fn pool(&mut self, pool: &str, create: bool) -> Result<Option<Arc<QueueDir>>, StoreError> {
        if self.tickets.is_none() {
            self.tickets = self.root.child("tickets", create)?;
        }
        if !self.pools.contains_key(pool) {
            if let Some(tickets) = &self.tickets {
                if let Some(dir) = tickets.child(pool, create)? {
                    self.pools.insert(pool.to_string(), Arc::new(dir));
                }
            }
        }
        if create {
            if let Some(dir) = self.pools.get(pool) {
                dir.make_private()?;
            }
        }
        Ok(self.pools.get(pool).cloned())
    }

    fn list_pools(&mut self) -> Result<(), StoreError> {
        if self.tickets.is_none() {
            self.tickets = self.root.child("tickets", false)?;
        }
        if let Some(tickets) = &self.tickets {
            for name in tickets.names()? {
                let name = name.to_string_lossy();
                if name.starts_with('.') {
                    continue;
                }
                if !is_valid_pool(&name) {
                    return Err(invalid(&format!("invalid pool directory tickets/{name}")));
                }
                if let Some(dir) = tickets.child(&name, false)? {
                    self.pools.insert(name.into_owned(), Arc::new(dir));
                }
            }
        }
        Ok(())
    }

    fn grants(&mut self, create: bool) -> Result<Option<&QueueDir>, StoreError> {
        // A grant directory may have been created by a preceding lock
        // holder after Queue::open observed it missing. Open it now, under
        // the mutex, and retain that descriptor for the rest of this call.
        if self.grants.is_none() {
            self.grants = self.root.child("grants", create)?;
        }
        if create {
            if let Some(dir) = &self.grants {
                dir.make_private()?;
            }
        }
        Ok(self.grants.as_ref())
    }
}

/// A queued request. Holds the ticket's `flock` until dropped; dropping it
/// unlinks the ticket file. The descriptor is close-on-exec, so a wrapped
/// child never inherits the ticket.
#[derive(Debug)]
pub struct Ticket {
    state_dir: PathBuf,
    #[cfg(test)]
    path: PathBuf,
    dir: Arc<QueueDir>,
    name: String,
    seq: u64,
    record: TicketRecord,
    // Only ever closed, never explicitly unlocked: the lock goes with it.
    _file: File,
    unlink_on_drop: bool,
    project_held_cap: Option<u32>,
}

/// Queue a request at the back of `pool`. Reaps dead tickets first, then
/// takes `seq` = 1 + the highest live `seq` in the pool.
pub fn enqueue(state_dir: &Path, pool: &str, meta: TicketMeta) -> Result<Ticket, StoreError> {
    enqueue_with_caps(state_dir, pool, meta, None)
}

/// Queue with per-project caps, checked atomically with ticket creation.
/// A request is busy only when both its held and waiting limits are reached.
/// Unattributed requests bypass project caps. Grants add to both limits in
/// this pool; pool capacity and FIFO admission still apply.
pub fn enqueue_capped(
    state_dir: &Path,
    pool: &str,
    meta: TicketMeta,
    held_cap: u32,
    waiting_cap: u32,
) -> Result<Ticket, StoreError> {
    enqueue_with_caps(state_dir, pool, meta, Some((held_cap, waiting_cap)))
}

fn enqueue_with_caps(
    state_dir: &Path,
    pool: &str,
    meta: TicketMeta,
    caps: Option<(u32, u32)>,
) -> Result<Ticket, StoreError> {
    if !is_valid_pool(pool) {
        return Err(invalid(&format!("invalid pool name {pool:?}")));
    }
    let mut queue = Queue::create(state_dir)?;
    let _lock = queue.lock(state_dir)?;
    let dir = queue
        .pool(pool, true)?
        .ok_or_else(|| invalid("ticket directory disappeared"))?;
    let live = reap_pool(&dir)?;
    if let (Some(project), Some((held_cap, waiting_cap))) = (&meta.project, caps) {
        let counts = live_project_counts(state_dir, &queue.root, &dir, pool, &live)?;
        let counts = counts.get(project).copied().unwrap_or_default();
        let extra =
            read_grant_locked(queue.grants(false)?, project)?.map_or(0, |grant| grant.slots(pool));
        let held_cap = held_cap.saturating_add(extra);
        let waiting_cap = waiting_cap.saturating_add(extra);
        if counts.held >= held_cap && counts.waiting >= waiting_cap {
            return Err(StoreError::ProjectBusy {
                project: project.clone(),
                pool: pool.to_string(),
                held: counts.held,
                waiting: counts.waiting,
                held_cap,
                waiting_cap,
            });
        }
    }
    let seq = live.last().map_or(1, |ticket| ticket.seq + 1);
    let request_id = loop {
        let candidate = new_request_id(state_dir);
        if !live.iter().any(|ticket| ticket.request_id == candidate) {
            break candidate;
        }
    };
    let record = TicketRecord {
        schema_version: SCHEMA_VERSION,
        request_id,
        pool: pool.to_string(),
        project: meta.project,
        task_id: meta.task_id,
        role: meta.role,
        label: meta.label,
        pid: std::process::id(),
        queued_at: mv_core::time::now_stamp(),
        deadline: meta.deadline,
    };
    validate_ticket(&record)?;
    let mut bytes = serde_json::to_vec_pretty(&record)?;
    bytes.push(b'\n');

    // Lock the staging inode before it gets its real name: the flock follows
    // the inode through the rename, so no reaper ever sees it unlocked.
    let name = ticket_name(seq, &record.request_id);
    let (staged, mut file) = dir.stage()?;
    let result = (|| -> Result<(), StoreError> {
        if !try_lock_file_strict(&file)? {
            return Err(io::Error::from(io::ErrorKind::WouldBlock).into());
        }
        file.write_all(&bytes)?;
        file.sync_all()?;
        dir.publish_ticket(&staged, &name)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = dir.remove(&staged);
        return Err(error);
    }

    Ok(Ticket {
        state_dir: state_dir.to_path_buf(),
        #[cfg(test)]
        path: tickets_dir(state_dir, pool).join(&name),
        dir,
        name,
        seq,
        record,
        _file: file,
        unlink_on_drop: true,
        project_held_cap: caps.map(|(held, _)| held),
    })
}

/// Unprivileged free space on the volume that contains `path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeSpace {
    /// Path passed to the probe (the command's working directory).
    pub path: PathBuf,
    /// `f_bavail * f_frsize` from `statvfs`, or what Windows says is left for
    /// this user.
    pub available: u64,
}

/// Local-pool free-space floor checked at the moment a waiter would be admitted.
pub struct LocalDiskGate<'a, P> {
    pub floor: u64,
    pub path: &'a Path,
    pub probe: P,
}

/// A build host's 5-minute load average, or why it could not be read.
pub type LoadReading = Result<f64, String>;

/// Why an admission attempt did not take a slot.
#[derive(Debug, Clone, PartialEq)]
pub enum WaitReason {
    /// FIFO, capacity, or a project held-cap; retry later.
    Queue,
    /// Local free space is below `[heavy] local_min_free`.
    Disk {
        available: u64,
        floor: u64,
        path: PathBuf,
    },
    /// It is this ticket's turn, but [`Ticket::try_admit_under_load`] was
    /// given no load reading. Take one, without the queue lock, and retry.
    LoadUnread,
    /// The build host is over `[heavy] remote_max_load`, or its load could
    /// not be read.
    Load { reading: LoadReading, limit: u32 },
}

/// One poll of [`Ticket::try_admit_with`] or [`Ticket::try_admit_under_load`].
#[derive(Debug)]
pub enum AdmitAttempt {
    Admitted(SlotGuard),
    Waiting(WaitReason),
}

/// `statvfs` free space available to unprivileged users on `path`'s volume.
pub fn free_space(path: &Path) -> io::Result<FreeSpace> {
    let available = mv_core::host::free_space(path)?;
    Ok(FreeSpace {
        path: path.to_path_buf(),
        available,
    })
}

/// TCP connect timeout used when `[heavy] remote_probe` is true.
pub const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Host and port resolved from `ssh -G` (config dump; never a session).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBuildHost {
    pub hostname: String,
    pub port: u16,
}

/// Reachability failure before a remote run is enqueued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeError {
    pub alias: String,
    pub host: String,
    pub port: u16,
    pub error: String,
}

impl ProbeError {
    /// `build_host <alias> unreachable (<host>:<port>: <error>)`.
    pub fn message(&self) -> String {
        format!(
            "build_host {} unreachable ({}:{}: {})",
            self.alias, self.host, self.port, self.error
        )
    }
}

/// Age of a remote holder against `[heavy] remote_max_runtime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteHolderAge {
    pub age: Duration,
    pub bound: Duration,
    pub over_bound: bool,
}

/// Elapsed time of an admitted remote run using the caller's clock.
pub fn remote_runtime_elapsed(started: Instant, now: Instant) -> Duration {
    now.saturating_duration_since(started)
}

/// Whether `now` is at or past `started + bound`. Tests inject both instants.
pub fn remote_runtime_exceeded(started: Instant, now: Instant, bound: Duration) -> bool {
    remote_runtime_elapsed(started, now) >= bound
}

/// Compare a holder's age (from the caller's clock) with the configured bound.
pub fn remote_holder_age(age: Duration, bound: Duration) -> RemoteHolderAge {
    RemoteHolderAge {
        age,
        bound,
        over_bound: age >= bound,
    }
}

/// Exit-1 message naming the bound and the elapsed time.
pub fn remote_runtime_exceeded_message(bound: Duration, elapsed: Duration) -> String {
    format!(
        "remote run exceeded remote_max_runtime {}s after {}s",
        bound.as_secs(),
        elapsed.as_secs()
    )
}

/// Text for `heavy status` when the remote bound is set.
pub fn remote_holder_age_text(age: RemoteHolderAge) -> String {
    let age_s = age.age.as_secs();
    let bound_s = age.bound.as_secs();
    if age.over_bound {
        format!("{age_s}s / {bound_s}s; over bound")
    } else {
        format!("{age_s}s / {bound_s}s")
    }
}

/// Parse `ssh -G` stdout for `hostname` and `port`. Last occurrence of each wins.
/// A missing port defaults to 22. A missing hostname is an error.
pub fn parse_ssh_g(output: &str) -> Result<ResolvedBuildHost, String> {
    let mut hostname = None;
    let mut port = None;
    for line in output.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("hostname ") {
            let value = rest.trim();
            if !value.is_empty() {
                hostname = Some(value.to_owned());
            }
        } else if let Some(rest) = line.strip_prefix("port ") {
            if let Ok(parsed) = rest.trim().parse::<u16>() {
                if parsed != 0 {
                    port = Some(parsed);
                }
            }
        }
    }
    let hostname = hostname.ok_or_else(|| "ssh -G did not print a hostname".to_string())?;
    Ok(ResolvedBuildHost {
        hostname,
        port: port.unwrap_or(22),
    })
}

/// Parse the 5-minute load from the last line of `/proc/loadavg` or
/// `sysctl -n vm.loadavg` (`{ 1m 5m 15m }`) output.
pub fn parse_load5(output: &str) -> LoadReading {
    output
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .and_then(|line| {
            line.trim()
                .trim_start_matches('{')
                .split_whitespace()
                .nth(1)
        })
        .and_then(|field| field.parse::<f64>().ok())
        .filter(|load| load.is_finite() && *load >= 0.0)
        .ok_or_else(|| "no load average in the output".to_string())
}

/// Resolve `alias` and TCP-connect with injected functions. Never opens an SSH session.
pub fn probe_build_host<R, C>(
    alias: &str,
    timeout: Duration,
    mut resolve: R,
    mut connect: C,
) -> Result<ResolvedBuildHost, ProbeError>
where
    R: FnMut(&str) -> Result<ResolvedBuildHost, String>,
    C: FnMut(&str, u16, Duration) -> Result<(), String>,
{
    let resolved = resolve(alias).map_err(|error| ProbeError {
        alias: alias.to_owned(),
        host: alias.to_owned(),
        port: 22,
        error,
    })?;
    connect(&resolved.hostname, resolved.port, timeout).map_err(|error| ProbeError {
        alias: alias.to_owned(),
        host: resolved.hostname.clone(),
        port: resolved.port,
        error,
    })?;
    Ok(resolved)
}

/// Default TCP probe: DNS plus `connect_timeout`, capped by `timeout` overall.
pub fn tcp_connect(host: &str, port: u16, timeout: Duration) -> Result<(), String> {
    let host_owned = host.to_owned();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("heavy-remote-probe".into())
        .spawn(move || {
            let result = (|| {
                let addr = (host_owned.as_str(), port)
                    .to_socket_addrs()
                    .map_err(|error| error.to_string())?
                    .next()
                    .ok_or_else(|| "no addresses".to_string())?;
                TcpStream::connect_timeout(&addr, timeout)
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })();
            let _ = tx.send(result);
        })
        .map_err(|error| error.to_string())?;
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(_) => Err("timed out".into()),
    }
}

impl Ticket {
    pub fn request_id(&self) -> &str {
        &self.record.request_id
    }

    pub fn pool(&self) -> &str {
        &self.record.pool
    }

    /// Position key within the pool; lower is earlier.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn record(&self) -> &TicketRecord {
        &self.record
    }

    /// One admission attempt; callers poll (about once a second). Under
    /// `heavy.lock`: reap dead tickets, return `None` unless this ticket is
    /// among the first `free` eligible waiters in seq order, then try any free slot
    /// in `0..capacity` without blocking. `free` is `capacity` minus every
    /// currently held slot, including slots above `capacity` still held after
    /// a reduction. On success, records the admission in that slot's holder
    /// file and returns the slot. Project-capped waiters keep their queue
    /// position but do not block other projects with available allowance.
    /// The ticket stays queued until dropped.
    pub fn try_admit(&mut self, capacity: u32) -> Result<Option<SlotGuard>, StoreError> {
        match self.try_admit_with(
            capacity,
            None::<LocalDiskGate<'_, fn(&Path) -> io::Result<FreeSpace>>>,
        )? {
            AdmitAttempt::Admitted(slot) => Ok(Some(slot)),
            AdmitAttempt::Waiting(_) => Ok(None),
        }
    }

    /// Same as [`Self::try_admit`], with an optional local free-space floor checked
    /// only after this ticket would otherwise take a slot. Below the floor the
    /// waiter keeps its FIFO position and does not lock a slot. The probe runs
    /// only when `disk` is `Some`; tests inject a fake instead of `statvfs`.
    pub fn try_admit_with<P>(
        &mut self,
        capacity: u32,
        mut disk: Option<LocalDiskGate<'_, P>>,
    ) -> Result<AdmitAttempt, StoreError>
    where
        P: FnMut(&Path) -> io::Result<FreeSpace>,
    {
        self.try_admit_unless(capacity, || {
            let Some(gate) = disk.as_mut() else {
                return Ok(None);
            };
            let reading = (gate.probe)(gate.path)?;
            Ok(
                (reading.available < gate.floor).then_some(WaitReason::Disk {
                    available: reading.available,
                    floor: gate.floor,
                    path: reading.path,
                }),
            )
        })
    }

    /// Same as [`Self::try_admit`], but only takes a slot while `reading` is
    /// at or below `limit`. Otherwise the waiter keeps its FIFO position and
    /// does not lock a slot; an unreadable load counts as over the limit.
    /// Reading a remote load is slow, so it never happens here under
    /// `heavy.lock`: with no reading, a ticket whose turn it is gets
    /// [`WaitReason::LoadUnread`] and the caller retries with one.
    pub fn try_admit_under_load(
        &mut self,
        capacity: u32,
        limit: u32,
        reading: Option<&LoadReading>,
    ) -> Result<AdmitAttempt, StoreError> {
        self.try_admit_unless(capacity, || {
            Ok(match reading {
                None => Some(WaitReason::LoadUnread),
                Some(Ok(load)) if *load <= f64::from(limit) => None,
                Some(reading) => Some(WaitReason::Load {
                    reading: reading.clone(),
                    limit,
                }),
            })
        })
    }

    /// Shared admission attempt. `hold` runs under `heavy.lock`, only once
    /// this ticket would otherwise take a slot; a reason from it leaves the
    /// ticket queued where it is.
    fn try_admit_unless(
        &mut self,
        capacity: u32,
        hold: impl FnOnce() -> Result<Option<WaitReason>, StoreError>,
    ) -> Result<AdmitAttempt, StoreError> {
        let mut queue = Queue::create(&self.state_dir)?;
        let _lock = queue.lock(&self.state_dir)?;
        let dir = queue
            .pool(self.pool(), false)?
            .ok_or_else(|| invalid("ticket directory is no longer queued"))?;
        let live = reap_pool(&dir)?;
        if !live
            .iter()
            .any(|ticket| ticket.seq == self.seq && ticket.request_id == self.record.request_id)
        {
            return Err(invalid("ticket is no longer queued"));
        }
        let locked = locked_slots(&self.state_dir, &queue.root, self.pool())?;
        let free = capacity.saturating_sub(locked.len() as u32);
        let holding: BTreeSet<&str> = locked
            .iter()
            .filter_map(|slot| slot.request_id.as_deref())
            .collect();
        let mut counts = if self.project_held_cap.is_some() {
            live_project_counts(&self.state_dir, &queue.root, &dir, self.pool(), &live)?
        } else {
            BTreeMap::new()
        };
        let mut limits = BTreeMap::new();
        let mut eligible = 0;
        let mut our_turn = false;
        for ticket in &live {
            if eligible >= free {
                break;
            }
            if holding.contains(ticket.request_id.as_str()) {
                continue;
            }
            if let Some(cap) = self.project_held_cap {
                let Some(bytes) = dir.read(&ticket.name)? else {
                    continue;
                };
                let record = parse_ticket(&self.state_dir, &bytes, self.pool(), &ticket.name)?;
                if let Some(project) = record.project {
                    let limit = match limits.get(&project) {
                        Some(limit) => *limit,
                        None => {
                            let extra = read_grant_locked(queue.grants(false)?, &project)?
                                .map_or(0, |grant| grant.slots(self.pool()));
                            let limit = cap.saturating_add(extra);
                            limits.insert(project.clone(), limit);
                            limit
                        }
                    };
                    let count = counts.entry(project).or_default();
                    if count.held >= limit {
                        continue;
                    }
                    // Reserve an eligible earlier waiter's project allowance
                    // for this attempt, even if it has not polled yet.
                    count.held += 1;
                }
            }
            if ticket.seq == self.seq {
                our_turn = true;
                break;
            }
            eligible += 1;
        }
        if !our_turn {
            return Ok(AdmitAttempt::Waiting(WaitReason::Queue));
        }
        if let Some(reason) = hold()? {
            return Ok(AdmitAttempt::Waiting(reason));
        }
        let locked_indices: BTreeSet<u32> = locked.iter().map(|slot| slot.index).collect();
        for index in 0..capacity {
            if locked_indices.contains(&index) {
                continue;
            }
            let name = slot_name(self.pool(), index);
            let Some(slot) = take_slot(&self.state_dir, &queue.root, &name)? else {
                continue;
            };
            let holder = HolderRecord {
                schema_version: SCHEMA_VERSION,
                request_id: self.record.request_id.clone(),
                admitted_at: mv_core::time::now_stamp(),
                project: self.record.project.clone(),
                task_id: self.record.task_id.clone(),
                role: self.record.role.clone(),
                label: Some(self.record.label.clone()),
                pid: Some(self.record.pid),
                pgid: process_group(),
                cwd: std::env::current_dir()
                    .ok()
                    .and_then(|cwd| cwd.to_str().map(str::to_owned))
                    .filter(|cwd| !bad_text(cwd)),
            };
            let name = holder_name(self.pool(), index);
            // On failure `slot` is dropped, its only descriptor, so the slot is
            // released before the error returns.
            queue.root.write(&name, &holder_bytes(&holder)?)?;
            return Ok(AdmitAttempt::Admitted(SlotGuard {
                slot,
                #[cfg(unix)]
                state_dir: self.state_dir.clone(),
                #[cfg(unix)]
                holder_name: name,
                #[cfg(unix)]
                holder: Box::new(holder),
            }));
        }
        Ok(AdmitAttempt::Waiting(WaitReason::Queue))
    }

    /// Simulate a waiter that died: close the descriptor without unlinking.
    #[cfg(test)]
    fn die_without_unlinking(mut self) {
        self.unlink_on_drop = false;
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        // Unlink first, then close: a reaper that opened the path before the
        // unlink only finds it already gone.
        if self.unlink_on_drop {
            let _ = self.dir.remove(&self.name);
        }
    }
}

/// An admitted slot. Dropping it only *closes* this descriptor and never
/// unlocks explicitly: `flock` belongs to the open file description, so an
/// explicit unlock would also release the copy a still-running child
/// inherited. The slot is free once every descriptor to it is closed. On Windows
/// the command is started from the slot itself: `SlotGuard::into_slot`.
#[derive(Debug)]
pub struct SlotGuard {
    slot: platform::HeldSlot,
    // The rest is for `record_pgid`.
    #[cfg(unix)]
    state_dir: PathBuf,
    #[cfg(unix)]
    holder_name: String,
    // Boxed so `AdmitAttempt::Admitted` stays small.
    #[cfg(unix)]
    holder: Box<HolderRecord>,
}

/// Read-only view of every pool found on disk, sorted by pool name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeavySnapshot {
    pub pools: Vec<PoolSnapshot>,
}

/// One pool. Capacity is configuration and is not stored here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolSnapshot {
    pub pool: String,
    /// Count of slot files currently locked by some process.
    pub held: u32,
    /// At least one slot is held with no live admitted ticket: a descendant
    /// that outlived its wrapper, or a holder caught between taking the slot
    /// and recording it.
    pub orphaned: bool,
    pub holders: Vec<HolderSnapshot>,
    /// Live tickets not holding a slot, in queue order.
    pub waiting: Vec<WaiterSnapshot>,
    /// Every held slot counted in `orphaned`, in slot order.
    pub orphans: Vec<OrphanSnapshot>,
}

/// A slot held with no live admitted ticket, attributed by the slot's last
/// holder record. That record names the last admission, which is the
/// orphan's owner except while a new holder is caught between taking a
/// reused slot and recording it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanSnapshot {
    /// Slot index: `0` is `<pool>.slot.lock`, `k` is `<pool>.slot-<k>.lock`.
    pub slot: u32,
    /// `None` when the slot has no holder record at all.
    pub holder: Option<HolderRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderSnapshot {
    pub ticket: TicketRecord,
    pub admitted_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaiterSnapshot {
    pub ticket: TicketRecord,
    /// 1-based position among waiters.
    pub position: usize,
}

/// Configured view of one pool: store snapshot combined with a read-only probe
/// of `[heavy] host_lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolProjection {
    pub pool: &'static str,
    pub capacity: u32,
    /// Count of held slots, or `1` when `external` (an outside `host_lock`
    /// holder while no slot is held).
    pub held: u32,
    /// Slot held with no live admitted ticket: a descendant that outlived its
    /// wrapper. Never set for an outside `host_lock` holder.
    pub orphaned: bool,
    /// The configured `[heavy] host_lock` is held by something outside this
    /// fleet's queue while the `local` slot itself is free.
    pub external: bool,
    pub holders: Vec<HolderSnapshot>,
    pub waiting: Vec<WaiterSnapshot>,
    /// Attribution for each orphaned slot; empty unless `orphaned`.
    pub orphans: Vec<OrphanSnapshot>,
}

/// Lock-free projection of every configured pool (`local` always, `remote`
/// when `heavy.build_host` is set), combining [`snapshot`] with a read-only
/// probe of `heavy.host_lock`. Creates nothing on disk.
///
/// An outside holder of `host_lock` while every `local` slot is free reports
/// `held = 1`, `external = true`, `orphaned = false`. A real orphan (a slot
/// held with no live admitted ticket) reports `held` as that slot count,
/// `orphaned = true`, `external = false`.
pub fn project_pools(
    state_dir: &Path,
    heavy: &mv_config::load::Heavy,
) -> Result<Vec<PoolProjection>, StoreError> {
    let mut snap_pools = snapshot(state_dir)?.pools;
    let host_held = match heavy.host_lock.as_deref() {
        Some(path) => probe_locked(path)? == Some(true),
        None => false,
    };
    let mut pools = Vec::new();
    for (name, capacity, configured) in [
        ("local", heavy.local_slots, true),
        ("remote", heavy.remote_slots, heavy.build_host.is_some()),
    ] {
        if !configured {
            continue;
        }
        let snap = snap_pools
            .iter()
            .position(|pool| pool.pool == name)
            .map(|index| snap_pools.remove(index));
        let slot_held = snap.as_ref().map_or(0, |pool| pool.held);
        // `heavy run` takes the host lock for the local pool only, after the
        // slot; with every slot free, whoever holds it is outside the queue.
        let external = name == "local" && host_held && slot_held == 0;
        let (orphaned, holders, waiting, orphans) = match snap {
            Some(pool) => (pool.orphaned, pool.holders, pool.waiting, pool.orphans),
            None => (false, Vec::new(), Vec::new(), Vec::new()),
        };
        pools.push(PoolProjection {
            pool: name,
            capacity,
            held: if external { 1 } else { slot_held },
            orphaned,
            external,
            holders,
            waiting,
            orphans,
        });
    }
    Ok(pools)
}

/// Lock-free read for status and the board. Creates nothing — not
/// `heavy/`, a lock, or a slot file — and never waits on `heavy.lock` or a
/// held slot. A missing `heavy/` reads as no pools. Every ticket file is
/// parsed, live or dead, so a malformed one is an error, never an empty
/// pool. Every existing holder record (`<pool>.holder.json` and
/// `<pool>.holder-<k>.json`) is parsed whether or not its slot is locked,
/// so a malformed one is an error. Fails closed, naming the file: a record
/// that is empty, truncated, corrupt, or a future `schema_version` is
/// [`StoreError::CorruptRecord`]; a symlink (never followed), a directory,
/// or an unreadable record is an I/O error naming `heavy/...`. The result
/// may be stale at once; never admit on it.
pub fn snapshot(state_dir: &Path) -> Result<HeavySnapshot, StoreError> {
    let Some(mut queue) = Queue::open(state_dir, false)? else {
        return Ok(HeavySnapshot::default());
    };
    queue.list_pools()?;
    queue.grants(false)?;
    let mut pools = BTreeSet::new();
    for name in queue.root.names()? {
        let name = name.to_string_lossy();
        if let Some((pool, _)) = parse_slot_lock_name(&name).or_else(|| parse_holder_name(&name)) {
            pools.insert(pool.to_string());
        }
    }
    pools.extend(queue.pools.keys().cloned());
    let pools = pools
        .into_iter()
        .map(|pool| {
            let dir = queue.pool(&pool, false)?;
            snapshot_pool(state_dir, &queue.root, dir.as_deref(), &pool)
        })
        .collect::<Result<_, StoreError>>()?;
    Ok(HeavySnapshot { pools })
}

fn snapshot_pool(
    state_dir: &Path,
    root: &QueueDir,
    dir: Option<&QueueDir>,
    pool: &str,
) -> Result<PoolSnapshot, StoreError> {
    let mut live = Vec::new();
    for entry in dir
        .map(list_ticket_names_at)
        .transpose()?
        .unwrap_or_default()
    {
        let dir = dir.expect("listed ticket directory");
        let Some(bytes) = dir.read(&entry.name)? else {
            continue;
        };
        let record = parse_ticket(state_dir, &bytes, pool, &entry.name)?;
        if record.request_id != entry.request_id || record.pool != pool {
            return Err(corrupt_record(
                state_dir,
                ticket_record_path(pool, &entry.name),
                "ticket name does not match its contents",
            ));
        }
        if probe_file(dir.open_file(&entry.name, false)?)? == Some(true) {
            live.push(record);
        }
    }
    // Parse every existing holder record, locked or not, so a malformed
    // file is an error even when its slot is free.
    for index in list_holder_indices(root, pool)? {
        read_holder(state_dir, root, &holder_name(pool, index))?;
    }
    let mut holders = Vec::new();
    let mut orphans = Vec::new();
    let mut held = 0u32;
    for index in list_slot_indices(root, pool)? {
        if !slot_is_held(state_dir, root, &slot_name(pool, index))? {
            continue;
        }
        held += 1;
        let Some(holder) = read_holder(state_dir, root, &holder_name(pool, index))? else {
            orphans.push(OrphanSnapshot {
                slot: index,
                holder: None,
            });
            continue;
        };
        if let Some(position) = live
            .iter()
            .position(|ticket| ticket.request_id == holder.request_id)
        {
            holders.push(HolderSnapshot {
                ticket: live.remove(position),
                admitted_at: holder.admitted_at,
            });
        } else {
            orphans.push(OrphanSnapshot {
                slot: index,
                holder: Some(holder),
            });
        }
    }
    let waiting = live
        .into_iter()
        .enumerate()
        .map(|(index, ticket)| WaiterSnapshot {
            ticket,
            position: index + 1,
        })
        .collect();
    Ok(PoolSnapshot {
        pool: pool.to_string(),
        held,
        orphaned: !orphans.is_empty(),
        holders,
        waiting,
        orphans,
    })
}

/// Project usage in one pool. Counts require live tickets; orphaned slots
/// still consume pool capacity but cannot be attributed to a project.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ProjectCounts {
    held: u32,
    waiting: u32,
}

fn live_project_counts(
    state_dir: &Path,
    root: &QueueDir,
    dir: &QueueDir,
    pool: &str,
    live: &[TicketName],
) -> Result<BTreeMap<String, ProjectCounts>, StoreError> {
    let locked = locked_slots(state_dir, root, pool)?;
    let holding: BTreeSet<&str> = locked
        .iter()
        .filter_map(|slot| slot.request_id.as_deref())
        .collect();
    let mut counts: BTreeMap<String, ProjectCounts> = BTreeMap::new();
    for ticket in live {
        let Some(bytes) = dir.read(&ticket.name)? else {
            continue;
        };
        let record = parse_ticket(state_dir, &bytes, pool, &ticket.name)?;
        if record.pool != pool || record.request_id != ticket.request_id {
            return Err(corrupt_record(
                state_dir,
                ticket_record_path(pool, &ticket.name),
                "ticket name does not match its contents",
            ));
        }
        if let Some(project) = record.project {
            let count = counts.entry(project).or_default();
            if holding.contains(record.request_id.as_str()) {
                count.held += 1;
            } else {
                count.waiting += 1;
            }
        }
    }
    Ok(counts)
}

/// Extra project slots in each pool until `expires_at` (RFC 3339).
/// A new grant replaces all fields of the previous one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectGrant {
    pub project: String,
    pub local_slots: u32,
    pub remote_slots: u32,
    pub expires_at: String,
}

impl ProjectGrant {
    pub fn slots(&self, pool: &str) -> u32 {
        match pool {
            "local" => self.local_slots,
            "remote" => self.remote_slots,
            _ => 0,
        }
    }
}

fn grant_name(project: &str) -> Result<String, StoreError> {
    if !mv_core::id::is_valid_identifier(project) {
        return Err(invalid("invalid grant project name"));
    }
    // Windows does not tell upper and lower case apart in a file name.
    if cfg!(windows) {
        return Ok(format!("{}.json", crate::names::encode(project, true)));
    }
    Ok(format!("{project}.json"))
}

/// The project whose grant [`grant_name`] calls `name`.
fn granted_project(name: &str) -> Option<String> {
    let stem = name.strip_suffix(".json")?;
    if cfg!(windows) {
        return crate::names::decode(stem).ok();
    }
    Some(stem.to_string())
}

#[cfg(test)]
fn grant_path(state_dir: &Path, project: &str) -> Result<PathBuf, StoreError> {
    Ok(heavy_dir(state_dir)
        .join("grants")
        .join(grant_name(project)?))
}

/// Atomically replace a project's grant under the queue mutex. Duration must
/// be positive and at most 24 hours; extras in either pool must be 0..=8.
pub fn set_grant(
    state_dir: &Path,
    project: &str,
    local_slots: u32,
    remote_slots: u32,
    duration: std::time::Duration,
) -> Result<ProjectGrant, StoreError> {
    let name = grant_name(project)?;
    if local_slots > HEAVY_SLOT_CAPACITY_MAX
        || remote_slots > HEAVY_SLOT_CAPACITY_MAX
        || (local_slots == 0 && remote_slots == 0)
        || duration.is_zero()
        || duration > std::time::Duration::from_secs(86_400)
    {
        return Err(invalid(
            "grant needs 1..=8 extra slots and a positive duration at most 24h",
        ));
    }
    let grant = ProjectGrant {
        project: project.to_string(),
        local_slots,
        remote_slots,
        expires_at: mv_core::time::format_seconds_utc(
            time::OffsetDateTime::now_utc() + time::Duration::seconds(duration.as_secs() as i64),
        ),
    };
    let mut queue = Queue::create(state_dir)?;
    let _lock = queue.lock(state_dir)?;
    let dir = queue
        .grants(true)?
        .ok_or_else(|| invalid("grants disappeared"))?;
    let mut bytes = serde_json::to_vec_pretty(&grant)?;
    bytes.push(b'\n');
    dir.write(&name, &bytes)?;
    Ok(grant)
}

/// Remove a grant, including an already expired one. Missing grants are OK.
pub fn revoke_grant(state_dir: &Path, project: &str) -> Result<(), StoreError> {
    let name = grant_name(project)?;
    let mut queue = Queue::create(state_dir)?;
    let _lock = queue.lock(state_dir)?;
    if let Some(dir) = queue.grants(false)? {
        remove_grant_file(dir, &name)?;
    }
    Ok(())
}

fn remove_grant_file(dir: &QueueDir, name: &str) -> io::Result<()> {
    dir.remove(name)?;
    // Windows cannot be asked to make the removal survive a loss of power. A
    // grant that comes back still ends at its expiry.
    #[cfg(unix)]
    dir.sync()?;
    Ok(())
}

// Cleanup shares the caller's pinned grants descriptor and queue mutex.
fn read_grant_locked(
    dir: Option<&QueueDir>,
    project: &str,
) -> Result<Option<ProjectGrant>, StoreError> {
    let name = grant_name(project)?;
    let Some(dir) = dir else { return Ok(None) };
    let Some(bytes) = dir.read(&name)? else {
        return Ok(None);
    };
    let grant: ProjectGrant = serde_json::from_slice(&bytes)?;
    if grant.project != project
        || grant.local_slots > HEAVY_SLOT_CAPACITY_MAX
        || grant.remote_slots > HEAVY_SLOT_CAPACITY_MAX
    {
        return Err(invalid("invalid project grant"));
    }
    let expires = mv_core::time::parse_flexible(&grant.expires_at)
        .map_err(|_| invalid("invalid grant expiry"))?;
    if expires <= time::OffsetDateTime::now_utc() {
        remove_grant_file(dir, &name)?;
        return Ok(None);
    }
    Ok(Some(grant))
}

/// Read active grants, deleting expired ones under the queue mutex. Creates
/// nothing when the grants directory is absent. Queue snapshots remain lock-free.
pub fn active_grants(state_dir: &Path) -> Result<BTreeMap<String, ProjectGrant>, StoreError> {
    let Some(mut queue) = Queue::open(state_dir, false)? else {
        return Ok(BTreeMap::new());
    };
    // Preserve the no-creation behavior when there are no grants.
    if queue.grants(false)?.is_none() {
        return Ok(BTreeMap::new());
    }
    let _lock = queue.lock(state_dir)?;
    let dir = queue.grants(false)?.expect("opened grants directory");
    let mut grants = BTreeMap::new();
    for name in dir.names()? {
        let name = name.to_string_lossy();
        // Staging entries are not grants, but must still be safe files.
        if name.starts_with('.') {
            dir.open_file(&name, false)?;
            continue;
        }
        let project = granted_project(&name)
            .ok_or_else(|| invalid(&format!("invalid grant filename grants/{name}")))?;
        if let Some(grant) = read_grant_locked(Some(dir), &project)? {
            grants.insert(project, grant);
        }
    }
    Ok(grants)
}

/// One currently locked slot, with the holder record's request id when present.
struct SlotProbe {
    index: u32,
    request_id: Option<String>,
}

fn list_slot_indices(root: &QueueDir, pool: &str) -> Result<Vec<u32>, StoreError> {
    list_indices_for(root, pool, parse_slot_lock_name)
}

fn list_holder_indices(root: &QueueDir, pool: &str) -> Result<Vec<u32>, StoreError> {
    list_indices_for(root, pool, parse_holder_name)
}

fn list_indices_for(
    root: &QueueDir,
    pool: &str,
    parse: fn(&str) -> Option<(&str, u32)>,
) -> Result<Vec<u32>, StoreError> {
    let mut indices = Vec::new();
    for name in root.names()? {
        let name = name.to_string_lossy();
        if let Some((found, index)) = parse(&name) {
            if found == pool {
                indices.push(index);
            }
        }
    }
    indices.sort_unstable();
    indices.dedup();
    Ok(indices)
}

fn locked_slots(
    state_dir: &Path,
    root: &QueueDir,
    pool: &str,
) -> Result<Vec<SlotProbe>, StoreError> {
    let mut locked = Vec::new();
    for index in list_slot_indices(root, pool)? {
        if !slot_is_held(state_dir, root, &slot_name(pool, index))? {
            continue;
        }
        locked.push(SlotProbe {
            index,
            request_id: read_holder(state_dir, root, &holder_name(pool, index))?
                .map(|holder| holder.request_id),
        });
    }
    Ok(locked)
}

/// A well-named ticket path, sorted by `seq`.
struct TicketName {
    seq: u64,
    request_id: String,
    name: String,
}

fn ticket_name(seq: u64, request_id: &str) -> String {
    format!("{seq:0SEQ_WIDTH$}-{request_id}.json")
}

fn parse_ticket_name(name: &str) -> Option<(u64, String)> {
    let stem = name.strip_suffix(".json")?;
    let (seq, request_id) = stem.split_at_checked(SEQ_WIDTH)?;
    let request_id = request_id.strip_prefix('-')?;
    if !seq.bytes().all(|b| b.is_ascii_digit()) || !mv_core::id::is_valid_identifier(request_id) {
        return None;
    }
    Some((seq.parse().ok()?, request_id.to_string()))
}

/// Ticket names in `dir`, sorted by `seq`. Dot-names are staging files and
/// skipped; any other unrecognized entry is an error. Missing `dir` is empty.
fn list_ticket_names_at(dir: &QueueDir) -> Result<Vec<TicketName>, StoreError> {
    let mut names = Vec::new();
    for name in dir.names()? {
        let name = name.to_string_lossy();
        // Check dot-files too: a hidden hostile entry must not be silently
        // accepted or followed by a later reaper.
        dir.open_file(&name, false)?;
        if name.starts_with('.') {
            continue;
        }
        let (seq, request_id) = parse_ticket_name(&name)
            .ok_or_else(|| invalid(&format!("bad ticket name {name:?}")))?;
        names.push(TicketName {
            seq,
            request_id,
            name: name.into_owned(),
        });
    }
    names.sort_by(|a, b| (a.seq, &a.request_id).cmp(&(b.seq, &b.request_id)));
    Ok(names)
}

// Retain the existing test helper without giving production code a pathname
// route into the queue.
#[cfg(test)]
fn list_ticket_names(path: &Path) -> Result<Vec<TicketName>, StoreError> {
    let pool = path.file_name().unwrap().to_str().unwrap();
    let state = path.parent().unwrap().parent().unwrap().parent().unwrap();
    let Some(mut queue) = Queue::open(state, false)? else {
        return Ok(Vec::new());
    };
    queue
        .pool(pool, false)?
        .as_deref()
        .map(list_ticket_names_at)
        .transpose()
        .map(Option::unwrap_or_default)
}

/// Reap under heavy.lock. Validate every entry before beginning cleanup, so
/// even a hidden symlink refuses this attempt before any deletion.
fn reap_pool(dir: &QueueDir) -> Result<Vec<TicketName>, StoreError> {
    let tickets = list_ticket_names_at(dir)?;
    for name in dir.names()? {
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            dir.remove(&name)?;
        }
    }
    let mut live = Vec::new();
    for ticket in tickets {
        let Some(file) = dir.open_file(&ticket.name, false)? else {
            continue;
        };
        if try_lock_file(&file)? {
            dir.remove(&ticket.name)?;
        } else {
            live.push(ticket);
        }
    }
    Ok(live)
}

/// `Some(true)` if another descriptor holds `path` locked, `Some(false)` if
/// not, `None` if it does not exist. Opens read-only, never creates, and
/// drops any probe lock at once.
fn probe_locked(path: &Path) -> Result<Option<bool>, StoreError> {
    // This is the separately configured host_lock, outside the queue tree.
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        // Windows' sharing violation: somebody has it open for themself alone.
        Err(error) if cfg!(windows) && error.raw_os_error() == Some(32) => return Ok(Some(true)),
        Err(error) => return Err(error.into()),
    };
    probe_file(Some(file))
}

fn probe_file(file: Option<File>) -> Result<Option<bool>, StoreError> {
    let Some(file) = file else { return Ok(None) };
    Ok(Some(is_file_locked(&file)?))
}

/// A holder record, failing closed: anything but a valid record is
/// [`StoreError::CorruptRecord`] naming the full record path.
fn read_holder(
    state_dir: &Path,
    root: &QueueDir,
    name: &str,
) -> Result<Option<HolderRecord>, StoreError> {
    let Some(bytes) = root.read(name)? else {
        return Ok(None);
    };
    parse_holder(&bytes)
        .map(Some)
        .map_err(|error| corrupt_record(state_dir, Path::new("heavy").join(name), error))
}

fn parse_holder(bytes: &[u8]) -> Result<HolderRecord, StoreError> {
    let holder: HolderRecord = serde_json::from_slice(bytes)?;
    if holder.schema_version != SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema(holder.schema_version));
    }
    if !mv_core::id::is_valid_identifier(&holder.request_id)
        || mv_core::time::parse_flexible(&holder.admitted_at).is_err()
        || holder.project.as_deref().is_some_and(bad_text)
        || holder.label.as_deref().is_some_and(bad_text)
        || holder.cwd.as_deref().is_some_and(bad_text)
        || holder
            .task_id
            .as_deref()
            .is_some_and(|task| !mv_core::id::is_valid_identifier(task))
        || holder
            .role
            .as_deref()
            .is_some_and(|role| Role::from_any_config_key(role).is_err())
        || holder.pid == Some(0)
        || holder.pgid.is_some_and(|pgid| pgid <= 1)
    {
        return Err(invalid("invalid holder record"));
    }
    Ok(holder)
}

fn holder_bytes(holder: &HolderRecord) -> Result<Vec<u8>, StoreError> {
    let mut bytes = serde_json::to_vec_pretty(holder)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Empty, blank, or containing a control character: never a display value.
fn bad_text(text: &str) -> bool {
    text.trim().is_empty() || text.chars().any(char::is_control)
}

/// A ticket record, failing closed: anything but a valid record is
/// [`StoreError::CorruptRecord`] naming the full record path.
fn parse_ticket(
    state_dir: &Path,
    bytes: &[u8],
    pool: &str,
    name: &str,
) -> Result<TicketRecord, StoreError> {
    serde_json::from_slice(bytes)
        .map_err(StoreError::from)
        .and_then(|record: TicketRecord| validate_ticket(&record).map(|()| record))
        .map_err(|error| corrupt_record(state_dir, ticket_record_path(pool, name), error))
}

/// `heavy/tickets/<pool>/<name>`, relative to the state dir.
fn ticket_record_path(pool: &str, name: &str) -> PathBuf {
    Path::new("heavy").join("tickets").join(pool).join(name)
}

fn corrupt_record(state_dir: &Path, path: PathBuf, reason: impl std::fmt::Display) -> StoreError {
    match std::path::absolute(state_dir.join(path)) {
        Ok(path) => StoreError::CorruptRecord {
            path,
            reason: reason.to_string(),
        },
        Err(error) => error.into(),
    }
}

fn validate_ticket(record: &TicketRecord) -> Result<(), StoreError> {
    if record.schema_version != SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema(record.schema_version));
    }
    if !mv_core::id::is_valid_identifier(&record.request_id)
        || !is_valid_pool(&record.pool)
        || bad_text(&record.label)
        || record.project.as_deref().is_some_and(bad_text)
        || record
            .task_id
            .as_deref()
            .is_some_and(|task| !mv_core::id::is_valid_identifier(task))
    {
        return Err(invalid("invalid ticket identity, pool, or label"));
    }
    if let Some(role) = &record.role {
        Role::from_any_config_key(role).map_err(|_| invalid("unknown ticket role"))?;
    }
    if mv_core::time::parse_flexible(&record.queued_at).is_err()
        || record
            .deadline
            .as_deref()
            .is_some_and(|deadline| mv_core::time::parse_flexible(deadline).is_err())
    {
        return Err(invalid("invalid ticket timestamp"));
    }
    Ok(())
}

/// `h-` plus 12 hex digits from the pid, the clock, a process counter, and
/// the state path. Uniqueness among live tickets is checked by the caller.
fn new_request_id(state_dir: &Path) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let mut hasher = Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    hasher.update(state_dir.as_os_str().as_encoded_bytes());
    let digest = hasher.finalize();
    let hex: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    format!("h-{hex}")
}

fn invalid(message: &str) -> StoreError {
    StoreError::Invalid(message.to_string())
}

#[cfg(all(test, unix))]
#[path = "../../../tests/support/non_utf8_names.rs"]
mod non_utf8_names;

#[cfg(all(test, windows))]
mod windows_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::assert_mode;
    #[cfg(unix)]
    use rustix::fs::{flock, FlockOperation};
    #[cfg(unix)]
    use rustix::io::{fcntl_getfd, fcntl_setfd, FdFlags};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    fn meta(label: &str) -> TicketMeta {
        TicketMeta {
            label: label.to_string(),
            ..TicketMeta::default()
        }
    }

    fn queue(dir: &Path, label: &str) -> Ticket {
        enqueue(dir, "local", meta(label)).unwrap()
    }

    /// Hold the slot file at `path` as another process would.
    #[cfg(unix)]
    fn hold_slot(path: &Path) -> platform::HeldSlot {
        let slot = File::create(path).unwrap();
        flock(&slot, FlockOperation::NonBlockingLockExclusive).unwrap();
        slot
    }

    #[cfg(windows)]
    fn hold_slot(path: &Path) -> platform::HeldSlot {
        use mv_core::proc::suite::{Slot, TakeSlot};
        let (folder, name) = slot_in_folder(path);
        match Slot::try_take(&folder, name).unwrap() {
            TakeSlot::Taken(slot) => slot,
            other => panic!("the slot is not free: {other:?}"),
        }
    }

    #[cfg(windows)]
    fn slot_in_folder(path: &Path) -> (mv_core::folder::Folder, &str) {
        let folder = mv_core::folder::Folder::open(path.parent().unwrap()).unwrap();
        (folder, path.file_name().unwrap().to_str().unwrap())
    }

    /// Drop the guard, but not what still holds its slot: on Unix the open file
    /// description, as a wrapped child inherits it, and on Windows the slot.
    fn outlive(guard: SlotGuard) -> platform::HeldSlot {
        #[cfg(unix)]
        {
            guard.slot.try_clone().unwrap()
        }
        #[cfg(windows)]
        {
            guard.into_slot()
        }
    }

    /// Whether the slot file at `path` is held; `None` if it is missing.
    fn slot_lock(path: &Path) -> Option<bool> {
        #[cfg(unix)]
        {
            probe_locked(path).unwrap()
        }
        #[cfg(windows)]
        {
            use mv_core::proc::suite::{slot_state, SlotState};
            let (folder, name) = slot_in_folder(path);
            path.exists()
                .then(|| slot_state(&folder, name).unwrap() != SlotState::Free)
        }
    }

    fn project_meta(project: &str) -> TicketMeta {
        TicketMeta {
            project: Some(project.to_string()),
            ..meta("check")
        }
    }

    // Capture mode, listing and bytes, including nested and dot entries.
    //
    // Unix only, like all that follows down to `enqueue_does_not_overwrite_...`:
    // these change the queue through a hook in the middle of an open, or need
    // plain links, FIFOs, modes and names that are not UTF-8.
    // `heavy_dir_windows` and `windows_tests` have the cases Windows can have.
    #[cfg(unix)]
    fn canary_image(root: &Path) -> Vec<(PathBuf, u32, Option<Vec<u8>>)> {
        std::iter::once(root.to_path_buf())
            .chain(tree(root))
            .map(|path| {
                let metadata = fs::symlink_metadata(&path).unwrap();
                let contents = metadata.is_file().then(|| fs::read(&path).unwrap());
                (
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    metadata.permissions().mode(),
                    contents,
                )
            })
            .collect()
    }

    #[cfg(unix)]
    fn outside_canary(root: &Path) -> PathBuf {
        let outside = root.join("outside");
        fs::create_dir_all(outside.join("local")).unwrap();
        fs::write(outside.join("local/.leftover"), b"keep this staging canary").unwrap();
        fs::write(outside.join(".leftover"), b"keep this canary").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o750)).unwrap();
        outside
    }

    #[cfg(unix)]
    fn assert_refused<T>(result: Result<T, StoreError>, entry: &str) {
        let error = match result {
            Ok(_) => panic!("accepted hostile {entry}"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains(entry),
            "{entry}: error did not name the entry: {error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_queue_directories_are_refused_without_touching_canaries() {
        use std::os::unix::fs::symlink;
        for entry in ["tickets", "tickets/local", "grants"] {
            let temp = tempfile::tempdir().unwrap();
            let state = temp.path().join("state");
            let outside = outside_canary(temp.path());
            let mut ticket = enqueue_capped(&state, "local", project_meta("alpha"), 1, 1).unwrap();
            set_grant(&state, "alpha", 1, 0, Duration::from_secs(60)).unwrap();
            let path = heavy_dir(&state).join(entry);
            fs::rename(&path, heavy_dir(&state).join("saved")).unwrap();
            symlink(&outside, &path).unwrap();
            let before = canary_image(&outside);
            if entry == "grants" {
                drop(enqueue(&state, "local", meta("independent")).unwrap());
            } else {
                assert_refused(enqueue(&state, "local", meta("blocked")), entry);
            }
            assert_refused(ticket.try_admit(1), entry);
            assert_refused(snapshot(&state), entry);
            if entry == "grants" {
                assert_refused(
                    set_grant(&state, "alpha", 1, 0, Duration::from_secs(60)),
                    entry,
                );
                assert_refused(revoke_grant(&state, "alpha"), entry);
                assert_refused(active_grants(&state), entry);
            } else {
                set_grant(&state, "alpha", 1, 0, Duration::from_secs(60)).unwrap();
                assert_eq!(active_grants(&state).unwrap().len(), 1);
                revoke_grant(&state, "alpha").unwrap();
            }
            drop(ticket);
            assert_eq!(
                canary_image(&outside),
                before,
                "outside changed for {entry}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_heavy_anchor_is_refused_without_chmod() {
        let temp = tempfile::tempdir().unwrap();
        let outside = outside_canary(temp.path());
        let state = temp.path().join("state");
        fs::create_dir(&state).unwrap();
        std::os::unix::fs::symlink(&outside, heavy_dir(&state)).unwrap();
        let before = canary_image(&outside);
        assert_refused(enqueue(&state, "local", meta("blocked")), "heavy");
        assert_refused(snapshot(&state), "heavy");
        assert_eq!(canary_image(&outside), before);
    }

    // All file kinds run in a bounded child. Reverting O_NONBLOCK must fail
    // the parent assertion instead of hanging the entire test process on a FIFO.
    #[cfg(unix)]
    #[test]
    fn hostile_queue_files_are_refused_without_hanging() {
        const FLAG: &str = "MV_HEAVY_HOSTILE_FILES_TEST";
        if std::env::var_os(FLAG).is_some() {
            hostile_file_cases();
            return;
        }
        let stderr = tempfile::NamedTempFile::new().unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "heavy_store::tests::hostile_queue_files_are_refused_without_hanging",
                "--nocapture",
            ])
            .env(FLAG, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr.reopen().unwrap()))
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "hostile-file checks failed: {}",
                    stderr_tail(stderr.path(), 40)
                );
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "hostile-file checks hung (possibly a FIFO open): {}",
                    stderr_tail(stderr.path(), 40)
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn hostile_file_cases() {
        for kind in ["symlink", "hardlink", "fifo", "directory"] {
            for entry in [
                "heavy.lock",
                "local.slot.lock",
                "local.holder.json",
                "ticket",
                "staging",
                "grants/alpha.json",
            ] {
                let actions: &[&str] = match entry {
                    "heavy.lock" => &["enqueue", "admit", "snapshot", "set", "revoke", "active"],
                    "local.slot.lock" | "local.holder.json" => &["admit", "snapshot"],
                    "ticket" | "staging" => &["enqueue", "admit", "snapshot", "drop"],
                    _ => &["enqueue", "admit", "set", "revoke", "active"],
                };
                for action in actions {
                    let temp = tempfile::tempdir().unwrap();
                    let state = temp.path().join("state");
                    let outside = outside_canary(temp.path());
                    let mut ticket =
                        enqueue_capped(&state, "local", project_meta("alpha"), 1, 1).unwrap();
                    set_grant(&state, "alpha", 1, 0, Duration::from_secs(60)).unwrap();
                    let (relative, bytes) = match entry {
                        "ticket" => (
                            format!("tickets/local/{}", ticket.name),
                            fs::read(&ticket.path).unwrap(),
                        ),
                        "staging" => (
                            "tickets/local/.tmp-hostile".to_string(),
                            b"staging".to_vec(),
                        ),
                        "local.holder.json" => (
                            entry.to_string(),
                            serde_json::to_vec(&HolderRecord {
                                schema_version: SCHEMA_VERSION,
                                request_id: ticket.request_id().to_string(),
                                admitted_at: mv_core::time::now_stamp(),
                                ..HolderRecord::default()
                            })
                            .unwrap(),
                        ),
                        "grants/alpha.json" => (
                            entry.to_string(),
                            fs::read(grant_path(&state, "alpha").unwrap()).unwrap(),
                        ),
                        _ => (entry.to_string(), b"canary".to_vec()),
                    };
                    let target = outside.join("canary.json");
                    fs::write(&target, bytes).unwrap();
                    let path = heavy_dir(&state).join(&relative);
                    if path.exists() {
                        fs::remove_file(&path).unwrap();
                    }
                    match kind {
                        "symlink" => std::os::unix::fs::symlink(&target, &path).unwrap(),
                        "hardlink" => fs::hard_link(&target, &path).unwrap(),
                        "fifo" => assert!(Command::new("mkfifo")
                            .arg(&path)
                            .status()
                            .unwrap()
                            .success()),
                        "directory" => fs::create_dir(&path).unwrap(),
                        _ => unreachable!(),
                    }
                    let before = canary_image(&outside);
                    match *action {
                        "enqueue" => assert_refused(
                            enqueue_capped(&state, "local", project_meta("alpha"), 1, 1),
                            &relative,
                        ),
                        "admit" => assert_refused(ticket.try_admit(1), &relative),
                        "snapshot" => assert_refused(snapshot(&state), &relative),
                        "set" => assert_refused(
                            set_grant(&state, "alpha", 1, 0, Duration::from_secs(60)),
                            &relative,
                        ),
                        "revoke" => assert_refused(revoke_grant(&state, "alpha"), &relative),
                        "active" => assert_refused(active_grants(&state), &relative),
                        "drop" => {
                            // Drop cannot report errors. It must leave a
                            // hostile replacement alone and close its fd.
                            drop(ticket);
                            assert!(fs::symlink_metadata(&path).is_ok());
                            assert_eq!(canary_image(&outside), before);
                            continue;
                        }
                        _ => unreachable!(),
                    }
                    assert_eq!(canary_image(&outside), before, "{kind} {relative} {action}");
                }
            }
        }
    }

    #[cfg(unix)]
    struct DirectoryHook;

    #[cfg(unix)]
    impl Drop for DirectoryHook {
        fn drop(&mut self) {
            crate::heavy_dir::AFTER_OPEN.with(|hook| *hook.borrow_mut() = None);
            crate::heavy_dir::AFTER_FILE_OPEN.with(|hook| *hook.borrow_mut() = None);
        }
    }

    #[cfg(unix)]
    fn swap_directory_after_open(state: &Path, entry: &str, outside: &Path) -> DirectoryHook {
        let path = heavy_dir(state).join(entry);
        let saved = heavy_dir(state).join("saved");
        let entry = PathBuf::from(entry);
        let outside = outside.to_path_buf();
        let mut swapped = false;
        crate::heavy_dir::AFTER_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |opened| {
                if !swapped && opened == entry.as_path() {
                    fs::rename(&path, &saved).unwrap();
                    std::os::unix::fs::symlink(&outside, &path).unwrap();
                    swapped = true;
                }
            }))
        });
        DirectoryHook
    }

    #[cfg(unix)]
    #[test]
    fn directory_swaps_keep_enqueue_and_drop_on_the_opened_directory() {
        for entry in ["tickets", "tickets/local"] {
            let temp = tempfile::tempdir().unwrap();
            let state = temp.path().join("state");
            drop(queue(&state, "seed"));
            let outside = outside_canary(temp.path());
            let before = canary_image(&outside);
            let _hook = swap_directory_after_open(&state, entry, &outside);
            let ticket = queue(&state, "anchored");
            let saved = heavy_dir(&state).join("saved");
            let original = if entry == "tickets" {
                saved.join("local")
            } else {
                saved
            };
            assert!(original.join(&ticket.name).is_file());
            let name = ticket.name.clone();
            drop(ticket);
            assert!(!original.join(name).exists());
            assert_eq!(canary_image(&outside), before);
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_swaps_keep_admission_and_reaping_on_the_opened_directory() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let mut live = queue(&state, "live");
        let dead = queue(&state, "dead");
        let dead_name = dead.name.clone();
        dead.die_without_unlinking();
        // Both a dead ticket and a staging entry must be reaped after the swap.
        fs::write(
            tickets_dir(&state, "local").join(".tmp-leftover"),
            b"staging",
        )
        .unwrap();
        let outside = outside_canary(temp.path());
        let before = canary_image(&outside);
        let _hook = swap_directory_after_open(&state, "tickets/local", &outside);
        assert!(live.try_admit(1).unwrap().is_some());
        let saved = heavy_dir(&state).join("saved");
        assert!(saved.is_dir(), "directory swap hook did not run");
        assert!(!saved.join(dead_name).exists());
        assert!(!saved.join(".tmp-leftover").exists());
        drop(live);
        assert_eq!(canary_image(&outside), before);
    }

    #[cfg(unix)]
    #[test]
    fn directory_swaps_keep_grant_writes_reads_and_expiry_in_the_opened_directory() {
        for action in ["set", "revoke", "active"] {
            let temp = tempfile::tempdir().unwrap();
            let state = temp.path().join("state");
            let mut grant = set_grant(&state, "alpha", 1, 0, Duration::from_secs(60)).unwrap();
            if action == "active" {
                grant.expires_at = "2000-01-01T00:00:00Z".to_string();
                fs::write(
                    grant_path(&state, "alpha").unwrap(),
                    serde_json::to_vec(&grant).unwrap(),
                )
                .unwrap();
            }
            let outside = outside_canary(temp.path());
            let before = canary_image(&outside);
            let _hook = swap_directory_after_open(&state, "grants", &outside);
            match action {
                "set" => {
                    set_grant(&state, "alpha", 2, 0, Duration::from_secs(60)).unwrap();
                }
                "revoke" => revoke_grant(&state, "alpha").unwrap(),
                "active" => assert!(active_grants(&state).unwrap().is_empty()),
                _ => unreachable!(),
            }
            assert!(
                heavy_dir(&state).join("saved").is_dir(),
                "directory swap hook did not run"
            );
            let original = heavy_dir(&state).join("saved/alpha.json");
            if action == "set" {
                let saved: ProjectGrant =
                    serde_json::from_slice(&fs::read(original).unwrap()).unwrap();
                assert_eq!(saved.local_slots, 2);
            } else {
                assert!(!original.exists());
            }
            assert_eq!(canary_image(&outside), before);
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_swaps_keep_snapshot_reads_in_the_opened_directory() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let ticket = queue(&state, "live");
        let outside = outside_canary(temp.path());
        let before = canary_image(&outside);
        let _hook = swap_directory_after_open(&state, "tickets/local", &outside);
        let snap = snapshot(&state).unwrap();
        assert!(
            heavy_dir(&state).join("saved").is_dir(),
            "directory swap hook did not run"
        );
        assert_eq!(
            snap.pools[0].waiting[0].ticket.request_id,
            ticket.request_id()
        );
        assert_eq!(canary_image(&outside), before);
    }

    #[cfg(unix)]
    fn write_non_utf8_root_entry(state: &Path) {
        use std::os::unix::ffi::OsStrExt;
        fs::write(
            heavy_dir(state).join(std::ffi::OsStr::from_bytes(b"bad-\xff")),
            b"ignored root entry",
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_directories_and_dot_pool_names_do_not_block_operations_skips_when_unavailable() {
        let mut output = Vec::new();
        unrelated_directories_and_dot_pool_names_do_not_block_operations_with_probe(|| {
            non_utf8_names::skip_if_unavailable_into(false, &mut output)
        });
        assert_eq!(output, b"skipping: non-UTF-8 filenames unavailable\n");
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_directories_and_dot_pool_names_do_not_block_operations() {
        unrelated_directories_and_dot_pool_names_do_not_block_operations_with_probe(
            non_utf8_names::skip_if_unavailable,
        );
    }

    #[cfg(unix)]
    fn unrelated_directories_and_dot_pool_names_do_not_block_operations_with_probe(
        skip: impl FnOnce() -> bool,
    ) {
        if skip() {
            return;
        }
        for bad_grants in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let state = temp.path().join("state");
            drop(queue(&state, "seed"));
            let outside = outside_canary(temp.path());
            let before = canary_image(&outside);
            let tickets = heavy_dir(&state).join("tickets");
            fs::write(tickets.join(".DS_Store"), b"Finder metadata").unwrap();
            std::os::unix::fs::symlink(&outside, tickets.join("remote")).unwrap();
            write_non_utf8_root_entry(&state);
            if bad_grants {
                std::os::unix::fs::symlink(&outside, heavy_dir(&state).join("grants")).unwrap();
            }
            let mut ticket = queue(&state, "local only");
            assert!(ticket.try_admit(1).unwrap().is_some());
            if !bad_grants {
                // Grant operations do not inspect even the tickets directory.
                fs::rename(&tickets, heavy_dir(&state).join("saved-tickets")).unwrap();
                std::os::unix::fs::symlink(&outside, &tickets).unwrap();
                set_grant(&state, "alpha", 1, 0, Duration::from_secs(60)).unwrap();
                assert_eq!(active_grants(&state).unwrap().len(), 1);
                revoke_grant(&state, "alpha").unwrap();
            }
            assert_eq!(canary_image(&outside), before);
        }
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_skips_dot_pool_names_and_non_utf8_root_names_skips_when_unavailable() {
        let mut output = Vec::new();
        snapshot_skips_dot_pool_names_and_non_utf8_root_names_with_probe(|| {
            non_utf8_names::skip_if_unavailable_into(false, &mut output)
        });
        assert_eq!(output, b"skipping: non-UTF-8 filenames unavailable\n");
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_skips_dot_pool_names_and_non_utf8_root_names() {
        snapshot_skips_dot_pool_names_and_non_utf8_root_names_with_probe(
            non_utf8_names::skip_if_unavailable,
        );
    }

    #[cfg(unix)]
    fn snapshot_skips_dot_pool_names_and_non_utf8_root_names_with_probe(
        skip: impl FnOnce() -> bool,
    ) {
        if skip() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let ticket = queue(temp.path(), "visible");
        fs::write(
            heavy_dir(temp.path()).join("tickets/.DS_Store"),
            b"metadata",
        )
        .unwrap();
        write_non_utf8_root_entry(temp.path());
        let snap = snapshot(temp.path()).unwrap();
        assert_eq!(
            snap.pools[0].waiting[0].ticket.request_id,
            ticket.request_id()
        );
    }

    #[cfg(unix)]
    #[test]
    fn vanished_or_republished_records_do_not_abort_snapshot_or_admission() {
        use std::sync::atomic::AtomicBool;
        for action in ["snapshot", "admit"] {
            for entry in ["ticket", "holder"] {
                for replace in [false, true] {
                    let temp = tempfile::tempdir().unwrap();
                    let state = temp.path().join("state");
                    let mut holder = queue(&state, "holder");
                    let _slot = holder.try_admit(1).unwrap().unwrap();
                    let other = queue(&state, "other");
                    let mut waiter = queue(&state, "waiter");
                    let relative = if entry == "ticket" {
                        PathBuf::from("tickets/local").join(&other.name)
                    } else {
                        PathBuf::from("local.holder.json")
                    };
                    let target = heavy_dir(&state).join(&relative);
                    let replacement = heavy_dir(&state).join(".replacement");
                    fs::write(&replacement, fs::read(&target).unwrap()).unwrap();
                    let fired = Arc::new(AtomicBool::new(false));
                    let observed = Arc::clone(&fired);
                    crate::heavy_dir::AFTER_FILE_OPEN.with(|hook| {
                        *hook.borrow_mut() = Some(Box::new(move |opened| {
                            if opened == relative.as_path()
                                && !observed.swap(true, Ordering::SeqCst)
                            {
                                if replace {
                                    fs::rename(&replacement, &target).unwrap();
                                } else {
                                    fs::remove_file(&target).unwrap();
                                }
                            }
                        }));
                    });
                    let _hook = DirectoryHook;
                    if action == "snapshot" {
                        let snap = snapshot(&state).unwrap();
                        assert!(snap.pools[0]
                            .waiting
                            .iter()
                            .any(|waiting| { waiting.ticket.request_id == waiter.request_id() }));
                    } else if entry == "ticket" {
                        // There is room for both the earlier waiter and us.
                        assert!(waiter.try_admit(3).unwrap().is_some());
                    } else {
                        // An unreadable holder record leaves its live ticket
                        // counted as an earlier waiter, while its slot stays held.
                        assert!(waiter.try_admit(3).unwrap().is_none());
                        // A readable replacement identifies the holder again;
                        // removal needs room for all three live tickets as well
                        // as the held slot.
                        let capacity = if replace { 3 } else { 4 };
                        assert!(waiter.try_admit(capacity).unwrap().is_some());
                    }
                    assert!(fired.load(Ordering::SeqCst), "hook missed {entry} {action}");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn enqueue_does_not_overwrite_a_ticket_name_created_before_publication() {
        use std::sync::atomic::AtomicBool;
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let dir = tickets_dir(&state, "local");
        let created = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&created);
        // The staging record is complete when publication reopens it. Plant
        // the colliding destination then, after the initial reaping pass.
        crate::heavy_dir::AFTER_FILE_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |opened| {
                if opened.parent() != Some(Path::new("tickets/local")) {
                    return;
                }
                let Some(name) = opened.file_name().and_then(|name| name.to_str()) else {
                    return;
                };
                if !name.starts_with(".tmp-") || observed.load(Ordering::SeqCst) {
                    return;
                }
                let bytes = fs::read(dir.join(name)).unwrap();
                if bytes.is_empty() {
                    return;
                }
                let record: TicketRecord = serde_json::from_slice(&bytes).unwrap();
                fs::write(
                    dir.join(ticket_name(1, &record.request_id)),
                    b"existing ticket",
                )
                .unwrap();
                observed.store(true, Ordering::SeqCst);
            }));
        });
        let _hook = DirectoryHook;
        let error = enqueue(&state, "local", meta("collision")).unwrap_err();
        assert!(created.load(Ordering::SeqCst));
        assert!(
            matches!(error, StoreError::Io(ref error) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        let entries = fs::read_dir(tickets_dir(&state, "local"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 1);
        assert_eq!(fs::read(&entries[0]).unwrap(), b"existing ticket");
    }

    #[test]
    fn oversized_ticket_holder_and_grant_records_are_named_errors() {
        for entry in ["ticket", "holder", "grant"] {
            let temp = tempfile::tempdir().unwrap();
            let state = temp.path().join("state");
            let ticket = queue(&state, "live");
            let relative = match entry {
                "ticket" => Path::new("tickets").join("local").join(&ticket.name),
                "holder" => PathBuf::from("local.holder.json"),
                "grant" => {
                    set_grant(&state, "alpha", 1, 0, Duration::from_secs(60)).unwrap();
                    Path::new("grants").join("alpha.json")
                }
                _ => unreachable!(),
            };
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(heavy_dir(&state).join(&relative))
                .unwrap();
            // A sparse file must be rejected before allocating for its size.
            // Windows would give it real clusters, so a smaller one has to do.
            file.set_len(if cfg!(windows) { 1 << 20 } else { 1 << 32 })
                .unwrap();
            let error = if entry == "grant" {
                active_grants(&state).unwrap_err()
            } else {
                snapshot(&state).unwrap_err()
            }
            .to_string();
            assert!(error.contains(relative.to_str().unwrap()), "{error}");
            assert!(error.contains("queue record exceeds 64 KiB"), "{error}");
        }
    }

    #[test]
    fn project_caps_are_per_pool_and_per_project() {
        let dir = tempfile::tempdir().unwrap();
        let mut alpha = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap();
        let _alpha_slot = alpha.try_admit(2).unwrap().unwrap();
        let _waiting = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap();
        let mut beta = enqueue_capped(dir.path(), "local", project_meta("beta"), 1, 1).unwrap();
        let _beta_slot = beta
            .try_admit(2)
            .unwrap()
            .expect("capped alpha must leave beta's allowance available");
        let error = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap_err();
        assert!(matches!(
            error,
            StoreError::ProjectBusy {
                held: 1,
                waiting: 1,
                held_cap: 1,
                waiting_cap: 1,
                ..
            }
        ));
        let mut remote = enqueue_capped(dir.path(), "remote", project_meta("alpha"), 1, 1).unwrap();
        assert!(remote.try_admit(1).unwrap().is_some());
        assert_eq!(snapshot(dir.path()).unwrap().pools[0].waiting.len(), 1);
    }

    #[test]
    fn dead_tickets_do_not_count_and_unattributed_runs_are_uncapped() {
        let dir = tempfile::tempdir().unwrap();
        let dead = enqueue_capped(dir.path(), "local", project_meta("alpha"), 0, 1).unwrap();
        let path = dead.path.clone();
        dead.die_without_unlinking();
        let _live = enqueue_capped(dir.path(), "local", project_meta("alpha"), 0, 1).unwrap();
        assert!(!path.exists());
        let _outside = enqueue_capped(dir.path(), "local", meta("outside"), 0, 0).unwrap();
        let _another = enqueue_capped(dir.path(), "local", meta("another"), 0, 0).unwrap();
        let mut remote = enqueue_capped(dir.path(), "remote", meta("remote"), 0, 0).unwrap();
        assert!(remote.try_admit(1).unwrap().is_some());
    }

    #[test]
    fn racing_project_waiters_check_and_enqueue_under_one_lock() {
        let dir = tempfile::tempdir().unwrap();
        let mut holder = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap();
        let _slot = holder.try_admit(1).unwrap().unwrap();
        let barrier = std::sync::Barrier::new(2);
        let results = thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(StoreError::ProjectBusy { .. })))
                .count(),
            1
        );
        assert_eq!(snapshot(dir.path()).unwrap().pools[0].waiting.len(), 1);
    }

    #[test]
    fn eligible_fifo_reserves_project_allowance_for_earlier_waiters() {
        let dir = tempfile::tempdir().unwrap();
        let mut first = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap();
        let mut second = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap();
        let mut other = enqueue_capped(dir.path(), "local", project_meta("beta"), 1, 1).unwrap();
        assert!(
            second.try_admit(2).unwrap().is_none(),
            "second must not take the first alpha allowance"
        );
        let other_slot = other.try_admit(2).unwrap().unwrap();
        let first_slot = first.try_admit(2).unwrap().unwrap();
        assert!(second.try_admit(2).unwrap().is_none());
        drop(first_slot);
        drop(first);
        wait_for_slot_release(dir.path(), 1);
        assert!(second.try_admit(2).unwrap().is_some());
        drop(other_slot);
    }

    #[test]
    fn grants_raise_caps_until_expiry_and_replacement_and_revoke_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut holder = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap();
        let _slot = holder.try_admit(4).unwrap().unwrap();
        let mut waiter = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap();
        assert!(
            waiter.try_admit(4).unwrap().is_none(),
            "project held cap must apply even with free pool slots"
        );
        assert!(enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).is_err());
        let grant = set_grant(dir.path(), "alpha", 1, 0, Duration::from_secs(60)).unwrap();
        assert_eq!(active_grants(dir.path()).unwrap()["alpha"], grant);
        assert_eq!(grant.slots("remote"), 0);
        let extra = waiter.try_admit(4).unwrap().unwrap();
        let _first = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap();
        let _second = enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).unwrap();
        assert!(enqueue_capped(dir.path(), "local", project_meta("alpha"), 1, 1).is_err());
        drop(extra);
        let path = grant_path(dir.path(), "alpha").unwrap();
        let mut expired = grant;
        expired.expires_at = "2000-01-01T00:00:00Z".into();
        fs::write(&path, serde_json::to_vec(&expired).unwrap()).unwrap();
        assert!(
            waiter.try_admit(4).unwrap().is_none(),
            "queued requests must recheck expired grants"
        );
        assert!(!path.exists());
        assert!(active_grants(dir.path()).unwrap().is_empty());
        set_grant(dir.path(), "alpha", 1, 1, Duration::from_secs(60)).unwrap();
        let replacement = set_grant(dir.path(), "alpha", 0, 2, Duration::from_secs(60)).unwrap();
        assert_eq!(replacement.slots("local"), 0);
        assert_eq!(active_grants(dir.path()).unwrap()["alpha"], replacement);
        revoke_grant(dir.path(), "alpha").unwrap();
        revoke_grant(dir.path(), "alpha").unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn grant_validation_and_status_expiry_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        assert!(active_grants(dir.path()).unwrap().is_empty());
        assert!(!heavy_dir(dir.path()).exists());
        for (project, slots, seconds) in [
            ("../alpha", 1, 60),
            ("alpha", 9, 60),
            ("alpha", 0, 60),
            ("alpha", 1, 0),
            ("alpha", 1, 86_401),
        ] {
            assert!(
                set_grant(dir.path(), project, slots, 0, Duration::from_secs(seconds)).is_err()
            );
        }
        assert!(set_grant(dir.path(), "alpha", 0, 9, Duration::from_secs(60)).is_err());
        assert!(!heavy_dir(dir.path()).exists());
        let mut grant = set_grant(dir.path(), "alpha", 8, 8, Duration::from_secs(86_400)).unwrap();
        assert_eq!(active_grants(dir.path()).unwrap()["alpha"], grant);
        let path = grant_path(dir.path(), "alpha").unwrap();
        for (local_slots, remote_slots) in [(9, 0), (0, 9)] {
            let oversized = ProjectGrant {
                local_slots,
                remote_slots,
                ..grant.clone()
            };
            fs::write(&path, serde_json::to_vec(&oversized).unwrap()).unwrap();
            assert!(active_grants(dir.path()).is_err());
        }
        grant.expires_at = "2000-01-01T00:00:00Z".into();
        fs::write(&path, serde_json::to_vec(&grant).unwrap()).unwrap();
        assert!(active_grants(dir.path()).unwrap().is_empty());
        assert!(!path.exists());
    }

    /// Every path under `root`, for "creates nothing" assertions.
    fn tree(root: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path.clone());
                }
                out.push(path);
            }
        }
        out.sort();
        out
    }

    #[test]
    fn fifo_a_later_waiter_never_overtakes_a_live_earlier_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let mut b = queue(dir.path(), "b");
        assert!(a.seq() < b.seq());
        // The slot is free and A has not polled yet: B still waits.
        assert!(b.try_admit(1).unwrap().is_none());
        assert!(b.try_admit(1).unwrap().is_none());
        let guard = a
            .try_admit(1)
            .unwrap()
            .expect("head of the queue is admitted");
        assert!(b.try_admit(1).unwrap().is_none());
        drop(guard);
        drop(a);
        wait_for_slot_release(dir.path(), 0);
        assert!(b.try_admit(1).unwrap().is_some());
    }

    #[test]
    fn fifo_order_holds_for_three_waiters() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let mut b = queue(dir.path(), "b");
        let mut c = queue(dir.path(), "c");
        assert!(c.try_admit(1).unwrap().is_none());
        assert!(b.try_admit(1).unwrap().is_none());
        let guard_a = a.try_admit(1).unwrap().expect("a admitted first");
        assert!(c.try_admit(1).unwrap().is_none());
        assert!(b.try_admit(1).unwrap().is_none());
        drop(guard_a);
        drop(a);
        wait_for_slot_release(dir.path(), 0);
        assert!(c.try_admit(1).unwrap().is_none(), "c overtook b");
        let guard_b = b.try_admit(1).unwrap().expect("b admitted second");
        assert!(c.try_admit(1).unwrap().is_none());
        drop(guard_b);
        drop(b);
        wait_for_slot_release(dir.path(), 0);
        assert!(c.try_admit(1).unwrap().is_some(), "c admitted third");
    }

    #[test]
    fn seq_follows_the_highest_live_ticket_and_drop_unlinks() {
        let dir = tempfile::tempdir().unwrap();
        let a = queue(dir.path(), "a");
        let b = queue(dir.path(), "b");
        assert_eq!((a.seq(), b.seq()), (1, 2));
        let b_path = b.path.clone();
        drop(b);
        assert!(!b_path.exists());
        let c = queue(dir.path(), "c");
        assert_eq!(c.seq(), 2);
        assert_ne!(a.request_id(), c.request_id());
        assert!(c
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("000000000002-h-"));
    }

    #[test]
    fn dropping_a_ticket_without_unlinking_is_reaped_and_the_next_waiter_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let a = queue(dir.path(), "a");
        let mut b = queue(dir.path(), "b");
        let a_path = a.path.clone();
        a.die_without_unlinking();
        assert!(a_path.exists(), "the dead ticket is left behind");
        assert!(b.try_admit(1).unwrap().is_some());
        assert!(!a_path.exists(), "the dead ticket was reaped");
    }

    #[test]
    fn an_inherited_slot_descriptor_keeps_the_slot_held_after_guard_and_ticket_drop() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let mut b = queue(dir.path(), "b");
        let guard = a.try_admit(1).unwrap().unwrap();
        let inherited = outlive(guard);
        drop(a);
        assert!(
            b.try_admit(1).unwrap().is_none(),
            "admitted past a live child"
        );
        let pool = &snapshot(dir.path()).unwrap().pools[0];
        assert_eq!(pool.held, 1);
        assert!(pool.orphaned);
        assert!(pool.holders.is_empty());
        assert_eq!(pool.waiting[0].ticket.label, "b");
        drop(inherited);
        wait_for_slot_release(dir.path(), 0);
        assert!(b.try_admit(1).unwrap().is_some());
    }

    #[test]
    fn an_orphaned_slot_is_attributed_from_its_holder_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = enqueue(
            dir.path(),
            "local",
            TicketMeta {
                project: Some("alpha".into()),
                task_id: Some("20261221-builder-aaaaaa".into()),
                role: Some("builder".into()),
                label: "cargo test".into(),
                deadline: None,
            },
        )
        .unwrap();
        let request_id = a.request_id().to_string();
        let guard = a.try_admit(1).unwrap().unwrap();
        let inherited = outlive(guard);
        drop(a);
        let pool = &snapshot(dir.path()).unwrap().pools[0];
        assert!(pool.orphaned);
        assert!(pool.holders.is_empty());
        assert_eq!(pool.orphans.len(), 1);
        assert_eq!(pool.orphans[0].slot, 0);
        let holder = pool.orphans[0].holder.as_ref().expect("attributed orphan");
        assert_eq!(holder.request_id, request_id);
        assert_eq!(holder.project.as_deref(), Some("alpha"));
        assert_eq!(holder.task_id.as_deref(), Some("20261221-builder-aaaaaa"));
        assert_eq!(holder.role.as_deref(), Some("builder"));
        assert_eq!(holder.label.as_deref(), Some("cargo test"));
        assert_eq!(holder.pid, Some(std::process::id()));
        #[cfg(unix)]
        {
            let own_group = rustix::process::getpgrp().as_raw_nonzero().get() as u32;
            assert_eq!(holder.pgid, Some(own_group).filter(|pgid| *pgid > 1));
        }
        #[cfg(windows)]
        assert_eq!(holder.pgid, None);
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(holder.cwd.as_deref(), cwd.to_str());
        drop(inherited);
        wait_for_slot_release(dir.path(), 0);
        let pool = &snapshot(dir.path()).unwrap().pools[0];
        assert!(!pool.orphaned);
        assert!(pool.orphans.is_empty(), "a free slot is never an orphan");
    }

    #[test]
    fn an_old_format_holder_record_still_reads_without_attribution() {
        let dir = tempfile::tempdir().unwrap();
        let ticket = queue(dir.path(), "live");
        let _slot = hold_slot(&slot_path(dir.path(), "local"));
        let stamp = mv_core::time::now_stamp();
        let old = |request_id: &str| {
            format!(
                "{{\n  \"schema_version\": 1,\n  \"request_id\": \"{request_id}\",\n  \"admitted_at\": \"{stamp}\"\n}}\n"
            )
        };
        // Its ticket is live: an ordinary holder, exactly as before.
        fs::write(holder_path(dir.path(), "local"), old(ticket.request_id())).unwrap();
        let pool = &snapshot(dir.path()).unwrap().pools[0];
        assert!(!pool.orphaned);
        assert_eq!(pool.holders[0].ticket, *ticket.record());
        assert_eq!(pool.holders[0].admitted_at, stamp);
        // Its ticket is gone: an orphan with no attribution, never an error.
        fs::write(holder_path(dir.path(), "local"), old("h-000000000000")).unwrap();
        let pool = &snapshot(dir.path()).unwrap().pools[0];
        assert!(pool.orphaned);
        assert_eq!(
            pool.orphans,
            vec![OrphanSnapshot {
                slot: 0,
                holder: Some(HolderRecord {
                    schema_version: 1,
                    request_id: "h-000000000000".into(),
                    admitted_at: stamp.clone(),
                    ..HolderRecord::default()
                }),
            }]
        );
        // No record at all is still an orphan, with nothing to attribute.
        fs::remove_file(holder_path(dir.path(), "local")).unwrap();
        let pool = &snapshot(dir.path()).unwrap().pools[0];
        assert_eq!(
            pool.orphans,
            vec![OrphanSnapshot {
                slot: 0,
                holder: None
            }]
        );
    }

    // Unix only: Windows has neither process groups nor a slot to inherit.
    #[cfg(unix)]
    #[test]
    fn record_pgid_replaces_only_the_recorded_group() {
        let dir = tempfile::tempdir().unwrap();
        let mut ticket = queue(dir.path(), "grouped");
        let mut guard = ticket.try_admit(1).unwrap().unwrap();
        let before: HolderRecord =
            serde_json::from_slice(&fs::read(holder_path(dir.path(), "local")).unwrap()).unwrap();
        guard.record_pgid(424_242).unwrap();
        let after: HolderRecord =
            serde_json::from_slice(&fs::read(holder_path(dir.path(), "local")).unwrap()).unwrap();
        assert_eq!(after.pgid, Some(424_242));
        assert_eq!(
            HolderRecord {
                pgid: before.pgid,
                ..after
            },
            before
        );
        assert!(guard.record_pgid(1).is_err(), "group 1 is never recorded");
        assert!(guard.record_pgid(0).is_err());
        let mode = fs::metadata(holder_path(dir.path(), "local"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn same_schema_extensions_survive_snapshot_and_admission() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let mut held = enqueue_capped(state, "local", project_meta("alpha"), 1, 1).unwrap();
        let _guard = held.try_admit(2).unwrap().unwrap();
        let grant = set_grant(state, "alpha", 1, 0, Duration::from_secs(60)).unwrap();
        let extend = |path: &Path| {
            let mut record: serde_json::Value =
                serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            record["future_field"] = serde_json::json!({"nested": [null, true, 7, "value"]});
            let bytes = serde_json::to_vec(&record).unwrap();
            // Keep the ticket's locked inode alive.
            fs::write(path, &bytes).unwrap();
            bytes
        };
        let holder = holder_path(state, "local");
        let holder_bytes = extend(&holder);
        let held_bytes = extend(&held.path);
        let grant_path = grant_path(state, "alpha").unwrap();
        let grant_bytes = extend(&grant_path);

        let pool = &snapshot(state).unwrap().pools[0];
        assert_eq!(pool.holders[0].ticket, *held.record());
        assert_eq!(active_grants(state).unwrap()["alpha"], grant);

        // Enqueue counts live foreign tickets and locked holders, then reads
        // the grant. Admission reads all three again for project allowances.
        let mut waiter = enqueue_capped(state, "local", project_meta("alpha"), 1, 1).unwrap();
        let waiter_bytes = extend(&waiter.path);
        let pool = &snapshot(state).unwrap().pools[0];
        assert_eq!(pool.waiting[0].ticket, *waiter.record());
        #[cfg_attr(windows, allow(unused_mut, unused_variables))]
        let mut admitted = waiter
            .try_admit(2)
            .unwrap()
            .expect("grant permits admission");
        #[cfg(unix)]
        admitted.record_pgid(424_242).unwrap();
        assert_eq!(snapshot(state).unwrap().pools[0].holders.len(), 2);

        // Readers never rewrite foreign records. The pgid update writes only
        // the new slot owner's in-memory holder, leaving these bytes intact.
        for (path, bytes) in [
            (&holder, holder_bytes),
            (&held.path, held_bytes),
            (&grant_path, grant_bytes),
            (&waiter.path, waiter_bytes),
        ] {
            assert_eq!(fs::read(path).unwrap(), bytes, "{} changed", path.display());
        }
    }

    #[test]
    fn future_schema_extensions_are_refused_by_snapshot_and_admission() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let mut held = enqueue_capped(state, "local", project_meta("alpha"), 1, 1).unwrap();
        let _guard = held.try_admit(2).unwrap().unwrap();
        let mut waiter = enqueue_capped(state, "local", project_meta("beta"), 1, 1).unwrap();
        let holder = holder_path(state, "local");
        for path in [&holder, &held.path] {
            let original = fs::read(path).unwrap();
            let mut record: serde_json::Value = serde_json::from_slice(&original).unwrap();
            record["schema_version"] = serde_json::json!(2);
            record["future_field"] = serde_json::json!(true);
            let bytes = serde_json::to_vec(&record).unwrap();
            fs::write(path, &bytes).unwrap();
            if path == &holder {
                assert!(matches!(
                    parse_holder(&bytes),
                    Err(StoreError::UnsupportedSchema(2))
                ));
            } else {
                let record: TicketRecord = serde_json::from_slice(&bytes).unwrap();
                assert!(matches!(
                    validate_ticket(&record),
                    Err(StoreError::UnsupportedSchema(2))
                ));
            }
            for error in [
                snapshot(state).unwrap_err(),
                waiter.try_admit(2).unwrap_err(),
                enqueue_capped(state, "local", project_meta("beta"), 1, 1).unwrap_err(),
            ] {
                assert!(
                    matches!(
                        &error,
                        StoreError::CorruptRecord { reason, .. }
                            if reason == &StoreError::UnsupportedSchema(2).to_string()
                    ),
                    "{error:?}"
                );
            }
            assert_eq!(fs::read(path).unwrap(), bytes);
            fs::write(path, original).unwrap();
        }
    }

    #[test]
    fn invalid_holder_attribution_is_a_snapshot_error() {
        for (field, value) in [
            ("project", serde_json::json!(" ")),
            ("label", serde_json::json!("a\u{1b}[2J")),
            ("cwd", serde_json::json!("/x\ny")),
            ("task_id", serde_json::json!("../escape")),
            ("role", serde_json::json!("no-such-role")),
            ("pid", serde_json::json!(0)),
            ("pgid", serde_json::json!(1)),
            ("pgid", serde_json::json!(0)),
        ] {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(heavy_dir(dir.path())).unwrap();
            let mut record = serde_json::json!({
                "schema_version": 1,
                "request_id": "h-000000000000",
                "admitted_at": mv_core::time::now_stamp(),
            });
            record[field] = value;
            fs::write(
                holder_path(dir.path(), "local"),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
            assert!(snapshot(dir.path()).is_err(), "{field} accepted: {record}");
        }
    }

    // Unix only: Windows has neither process groups nor a slot to inherit.
    #[cfg(unix)]
    #[test]
    fn inheritable_fd_clears_close_on_exec() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let guard = a.try_admit(1).unwrap().unwrap();
        assert!(fcntl_getfd(&guard.slot).unwrap().contains(FdFlags::CLOEXEC));
        let fd = guard.inheritable_fd().unwrap();
        assert!(!fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC));
        assert!(fcntl_getfd(&a._file).unwrap().contains(FdFlags::CLOEXEC));
        // Re-mark it so a helper spawned by a concurrent test cannot inherit it.
        fcntl_setfd(&guard.slot, FdFlags::CLOEXEC).unwrap();
    }

    #[test]
    fn snapshot_of_a_missing_dir_creates_nothing_and_shows_no_pools() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(snapshot(dir.path()).unwrap(), HeavySnapshot::default());
        assert!(tree(dir.path()).is_empty());
        let absent = dir.path().join("never-used");
        assert_eq!(snapshot(&absent).unwrap(), HeavySnapshot::default());
        assert!(!absent.exists());
    }

    #[test]
    fn snapshot_reports_holder_and_waiters_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = enqueue(
            dir.path(),
            "local",
            TicketMeta {
                project: Some("alpha".into()),
                task_id: Some("20261206-builder-aaaaaa".into()),
                role: Some("builder".into()),
                label: "cargo test".into(),
                deadline: None,
            },
        )
        .unwrap();
        let b = queue(dir.path(), "b");
        let c = enqueue(dir.path(), "remote", meta("c")).unwrap();
        let _guard = a.try_admit(1).unwrap().unwrap();
        let before = tree(dir.path());

        let snap = snapshot(dir.path()).unwrap();
        assert_eq!(tree(dir.path()), before);
        let pools: Vec<_> = snap.pools.iter().map(|p| p.pool.as_str()).collect();
        assert_eq!(pools, ["local", "remote"]);
        let local = &snap.pools[0];
        assert_eq!(local.held, 1);
        assert!(!local.orphaned);
        assert_eq!(local.holders.len(), 1);
        assert_eq!(local.holders[0].ticket, *a.record());
        assert_eq!(local.holders[0].ticket.pid, std::process::id());
        assert_eq!(local.waiting.len(), 1);
        assert_eq!(local.waiting[0].ticket, *b.record());
        assert_eq!(local.waiting[0].position, 1);
        let remote = &snap.pools[1];
        assert_eq!(remote.held, 0);
        assert!(!remote.orphaned);
        assert_eq!(remote.waiting[0].ticket, *c.record());
    }

    #[test]
    fn snapshot_reports_remote_slot_before_and_after_holder_publication() {
        let dir = tempfile::tempdir().unwrap();
        let ticket = enqueue(dir.path(), "remote", meta("remote-job")).unwrap();
        let _slot = hold_slot(&slot_path(dir.path(), "remote"));

        // Admission locks the slot before publishing its holder record.
        // Model both a first admission and reuse of a previous holder's slot.
        for stale in [false, true] {
            if stale {
                let previous = enqueue(dir.path(), "remote", meta("previous")).unwrap();
                let record = HolderRecord {
                    schema_version: SCHEMA_VERSION,
                    request_id: previous.request_id().to_string(),
                    admitted_at: mv_core::time::now_stamp(),
                    ..HolderRecord::default()
                };
                fs::write(
                    holder_path(dir.path(), "remote"),
                    serde_json::to_vec(&record).unwrap(),
                )
                .unwrap();
                drop(previous);
            }
            let pool = &snapshot(dir.path()).unwrap().pools[0];
            assert_eq!(pool.held, 1);
            assert!(pool.orphaned);
            assert!(pool.holders.is_empty());
            assert_eq!(pool.waiting.len(), 1);
            assert_eq!(pool.waiting[0].ticket, *ticket.record());
        }

        let record = HolderRecord {
            schema_version: SCHEMA_VERSION,
            request_id: ticket.request_id().to_string(),
            admitted_at: mv_core::time::now_stamp(),
            ..HolderRecord::default()
        };
        fs::write(
            holder_path(dir.path(), "remote"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        let pool = &snapshot(dir.path()).unwrap().pools[0];
        assert_eq!(pool.held, 1);
        assert!(!pool.orphaned);
        assert_eq!(pool.holders.len(), 1);
        assert_eq!(pool.holders[0].ticket, *ticket.record());
        assert_eq!(pool.holders[0].admitted_at, record.admitted_at);
        assert!(pool.waiting.is_empty());
    }

    #[test]
    fn snapshot_skips_dead_tickets_and_a_stale_holder_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let guard = a.try_admit(1).unwrap().unwrap();
        drop(guard);
        let b = queue(dir.path(), "b");
        b.die_without_unlinking();
        wait_for_slot_release(dir.path(), 0);
        let pool = &snapshot(dir.path()).unwrap().pools[0];
        assert_eq!(pool.held, 0);
        assert!(!pool.orphaned);
        assert!(
            pool.holders.is_empty(),
            "holder.json is stale once the slot is free"
        );
        assert_eq!(pool.waiting.len(), 1);
        assert_eq!(pool.waiting[0].ticket.label, "a");
    }

    #[test]
    fn snapshot_does_not_wait_for_heavy_lock_or_a_held_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let _guard = a.try_admit(1).unwrap().unwrap();
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let lock = lock_path(dir.path());
        let holder = thread::spawn(move || {
            let _guard = mv_core::lock::acquire_default(&lock, "heavy").unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx
            .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
            .unwrap();
        let started = Instant::now();
        let snap = snapshot(dir.path());
        let waited = started.elapsed();
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(snap.unwrap().pools[0].held, 1);
        // Half of `LOCK_ACQUIRE_TIMEOUT`: a snapshot that took the held lock
        // would wait the full timeout, while a lock-free read slowed by a
        // loaded host still finishes well inside this.
        assert!(
            waited < mv_core::lock::LOCK_ACQUIRE_TIMEOUT / 2,
            "waited {waited:?}"
        );
    }

    #[test]
    fn a_malformed_ticket_is_a_snapshot_error_never_an_empty_pool() {
        let dir = tempfile::tempdir().unwrap();
        let a = queue(dir.path(), "a");
        let good = fs::read(&a.path).unwrap();
        drop(a);
        let path = tickets_dir(dir.path(), "local").join("000000000001-h-000000000000.json");
        let mut wrong_schema: serde_json::Value = serde_json::from_slice(&good).unwrap();
        wrong_schema["schema_version"] = serde_json::json!(2);
        for text in [
            "{".to_string(),
            String::new(),
            "null".into(),
            "{}".into(),
            wrong_schema.to_string(),
            // Valid JSON whose request_id disagrees with the file name.
            String::from_utf8(good.clone()).unwrap(),
        ] {
            fs::write(&path, &text).unwrap();
            assert!(snapshot(dir.path()).is_err(), "{text:?}");
        }
        fs::remove_file(&path).unwrap();
        fs::write(tickets_dir(dir.path(), "local").join("garbage"), "").unwrap();
        assert!(snapshot(dir.path()).is_err());
    }

    /// Card `20261221-b-52f062` fail-closed matrix: every damaged ticket or
    /// holder state is a snapshot error naming the file, never an empty
    /// pool, and the snapshot leaves the file as found.
    #[test]
    fn damaged_ticket_and_holder_states_fail_closed_naming_the_file() {
        let dir = crate::gauge::target_tempdir();
        let state = crate::names::canonical(dir.path()).unwrap();
        let state = state.as_path();
        let mut held = queue(state, "held");
        let guard = held.try_admit(1).unwrap().expect("first ticket admits");
        let a = queue(state, "a");
        let ticket_bytes = fs::read(&a.path).unwrap();
        let holder = holder_path(state, "local");
        let holder_bytes = fs::read(&holder).unwrap();
        let ticket_name = a.path.file_name().unwrap().to_str().unwrap().to_string();

        // No final newline: complete records still parse.
        fs::write(&a.path, ticket_bytes.strip_suffix(b"\n").unwrap()).unwrap();
        fs::write(&holder, holder_bytes.strip_suffix(b"\n").unwrap()).unwrap();
        let pool = &snapshot(state).unwrap().pools[0];
        assert_eq!(pool.waiting.len(), 1);
        assert_eq!(pool.holders.len(), 1);
        fs::write(&holder, &holder_bytes).unwrap();

        let expect_named = |case: &str, named: &str| {
            let error = snapshot(state).unwrap_err();
            assert!(error.to_string().contains(named), "{case}: {error}");
        };
        let mut future_ticket: serde_json::Value = serde_json::from_slice(&ticket_bytes).unwrap();
        future_ticket["schema_version"] = serde_json::json!(2);
        let mut future_holder: serde_json::Value = serde_json::from_slice(&holder_bytes).unwrap();
        future_holder["schema_version"] = serde_json::json!(2);
        for (case, ticket, holder_text) in [
            ("empty", String::new(), String::new()),
            (
                "corrupt",
                "{\"schema_version\": 1,".to_string(),
                "{\"pid\":".to_string(),
            ),
            (
                "future schema",
                future_ticket.to_string(),
                future_holder.to_string(),
            ),
        ] {
            // Same inode, so `a` keeps its lock and stays a live ticket.
            fs::write(&a.path, &ticket).unwrap();
            let error = snapshot(state).unwrap_err();
            assert!(
                matches!(&error, StoreError::CorruptRecord { path, .. }
                    if path == &state.join("heavy/tickets/local").join(&ticket_name)),
                "{case}: {error:?}"
            );
            assert!(error.to_string().ends_with(&format!(
                "; inspect {}; restore a valid record before retrying (do not remove active tickets or holders)",
                a.path.display()
            )), "{case}: {error}");
            assert_eq!(fs::read(&a.path).unwrap(), ticket.as_bytes(), "{case}");
            fs::write(&a.path, &ticket_bytes).unwrap();

            fs::write(&holder, &holder_text).unwrap();
            let error = snapshot(state).unwrap_err();
            assert!(
                matches!(&error, StoreError::CorruptRecord { path, .. }
                    if path == &holder),
                "{case}: {error:?}"
            );
            assert!(error.to_string().ends_with(&format!(
                "; inspect {}; restore a valid record before retrying (do not remove active tickets or holders)",
                holder.display()
            )), "{case}: {error}");
            assert_eq!(fs::read(&holder).unwrap(), holder_text.as_bytes(), "{case}");
            fs::write(&holder, &holder_bytes).unwrap();
        }
        assert_eq!(snapshot(state).unwrap().pools[0].waiting.len(), 1);

        // Symlink and directory where a record belongs.
        let elsewhere = state.join("elsewhere.json");
        for (path, named, good) in [
            (a.path.clone(), ticket_name.as_str(), &ticket_bytes),
            (holder.clone(), "local.holder.json", &holder_bytes),
        ] {
            fs::write(&elsewhere, good).unwrap();
            fs::remove_file(&path).unwrap();
            crate::testing::link(&elsewhere, &path);
            expect_named("symlink", named);
            crate::testing::unlink(&path);
            fs::create_dir(&path).unwrap();
            expect_named("directory", named);
            fs::remove_dir(&path).unwrap();
            fs::write(&path, good).unwrap();
        }
        // The replaced ticket file is no longer `a`'s locked inode.
        drop(a);
        let a = queue(state, "a2");
        let ticket_name = a.path.file_name().unwrap().to_str().unwrap().to_string();
        assert_eq!(snapshot(state).unwrap().pools[0].waiting.len(), 1);

        let mut unreadable = vec![(holder.clone(), "local.holder.json")];
        // Windows cannot open a file for this process alone that its ticket has
        // open already.
        if cfg!(unix) {
            unreadable.push((a.path.clone(), ticket_name.as_str()));
        }
        for (path, named) in unreadable {
            let Some(closed) = crate::testing::Unreadable::new(&path) else {
                eprintln!(
                    "note: skipping heavy-store mode-000 cases; this process reads mode-000 files"
                );
                break;
            };
            let error = snapshot(state).unwrap_err();
            drop(closed);
            assert!(error.to_string().contains(named), "mode 000: {error}");
        }
        drop((a, guard, held));
    }

    #[test]
    fn a_malformed_holder_record_is_a_snapshot_error() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(heavy_dir(dir.path())).unwrap();
        fs::write(holder_path(dir.path(), "local"), "{\"schema_version\":1}").unwrap();
        assert!(snapshot(dir.path()).is_err());
    }

    #[test]
    fn a_malformed_indexed_holder_record_is_a_snapshot_error() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(heavy_dir(dir.path())).unwrap();
        fs::write(
            holder_path_at(dir.path(), "local", 1),
            "{\"schema_version\":1}",
        )
        .unwrap();
        assert!(snapshot(dir.path()).is_err());
    }

    #[test]
    fn invalid_pool_and_meta_are_refused_before_anything_is_written() {
        let dir = tempfile::tempdir().unwrap();
        for pool in ["", "Local", "../x", "-a", "a/b"] {
            assert!(enqueue(dir.path(), pool, meta("x")).is_err(), "{pool:?}");
        }
        assert!(enqueue(dir.path(), "local", meta(" ")).is_err());
        let bad_role = TicketMeta {
            role: Some("wizard".into()),
            ..meta("x")
        };
        assert!(enqueue(dir.path(), "local", bad_role).is_err());
        assert!(tree(&tickets_dir(dir.path(), "local")).is_empty());
    }

    #[test]
    fn store_files_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let _guard = a.try_admit(1).unwrap().unwrap();
        assert_mode(&heavy_dir(dir.path()), 0o700);
        assert_mode(&tickets_dir(dir.path(), "local"), 0o700);
        assert_mode(&a.path, 0o600);
        assert_mode(&slot_path(dir.path(), "local"), 0o600);
        assert_mode(&holder_path(dir.path(), "local"), 0o600);
    }

    #[test]
    fn project_pools_reports_external_host_lock_not_orphaned() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("outside.lock");
        let heavy = mv_config::load::Heavy {
            host_lock: Some(lock_path.clone()),
            build_host: Some("remote-alias".into()),
            ..mv_config::load::Heavy::default()
        };

        let idle = project_pools(dir.path(), &heavy).unwrap();
        assert_eq!(idle.len(), 2);
        assert_eq!(idle[0].pool, "local");
        assert_eq!(idle[0].held, 0);
        assert!(!idle[0].orphaned);
        assert!(!idle[0].external);
        assert_eq!(idle[1].pool, "remote");
        assert_eq!(idle[1].held, 0);
        assert!(!idle[1].orphaned);
        assert!(!idle[1].external);
        assert!(!lock_path.exists());

        let file = File::create(&lock_path).unwrap();
        assert!(try_lock_file(&file).unwrap());
        let projected = project_pools(dir.path(), &heavy).unwrap();
        assert_eq!(projected[0].held, 1);
        assert!(!projected[0].orphaned);
        assert!(projected[0].external);
        assert!(projected[0].holders.is_empty());
        assert_eq!(projected[1].held, 0);
        assert!(!projected[1].orphaned);
        assert!(!projected[1].external);

        drop(file);
        until(
            || probe_locked(&lock_path).unwrap() == Some(false),
            "external host lock stayed held after its descriptor dropped",
        );
        let after = project_pools(dir.path(), &heavy).unwrap();
        assert_eq!(after[0].held, 0);
        assert!(!after[0].orphaned);
        assert!(!after[0].external);
    }

    #[test]
    fn project_pools_reports_real_orphan_even_with_host_lock_held() {
        let dir = tempfile::tempdir().unwrap();
        let lock_path = dir.path().join("outside.lock");
        let heavy = mv_config::load::Heavy {
            host_lock: Some(lock_path.clone()),
            ..mv_config::load::Heavy::default()
        };
        let mut a = queue(dir.path(), "a");
        let guard = a.try_admit(1).unwrap().unwrap();
        let inherited = outlive(guard);
        drop(a);
        let host = File::create(&lock_path).unwrap();
        assert!(try_lock_file(&host).unwrap());

        let projected = project_pools(dir.path(), &heavy).unwrap();
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].held, 1);
        assert!(projected[0].orphaned);
        assert!(!projected[0].external);
        assert!(projected[0].holders.is_empty());

        drop(inherited);
        drop(host);
    }

    // ---- cross-process: a real holder or waiter that is SIGKILLed ----

    const HELPER_MODE: &str = "MV_STATE_HEAVY_TEST_MODE";
    const HELPER_STATE: &str = "MV_STATE_HEAVY_TEST_STATE";
    const HELPER_READY: &str = "MV_STATE_HEAVY_TEST_READY";
    const HELPER_HOLD: &str = "MV_STATE_HEAVY_TEST_HOLD";
    const HELPER_CAPACITY: &str = "MV_STATE_HEAVY_TEST_CAPACITY";
    const HELPER_SYNC_TIMEOUT: Duration = Duration::from_secs(30);
    const HELPER_POLL: Duration = Duration::from_millis(20);

    fn wait_while_present(path: &Path) {
        while path.exists() {
            thread::sleep(HELPER_POLL);
        }
    }

    fn until(mut pred: impl FnMut() -> bool, message: &str) {
        let deadline = Instant::now() + HELPER_SYNC_TIMEOUT;
        while !pred() {
            assert!(Instant::now() < deadline, "{message}");
            thread::sleep(HELPER_POLL);
        }
    }

    /// Re-exec'd helper: enqueue, optionally admit, write READY, then block
    /// until the test removes HOLD (or SIGKILLs this process). `hold-inherit`
    /// also spawns a child that inherits the slot and waits on the same HOLD
    /// file so it outlives a killed wrapper.
    #[test]
    fn heavy_helper_process() {
        let Ok(mode) = std::env::var(HELPER_MODE) else {
            return;
        };
        let state = PathBuf::from(std::env::var(HELPER_STATE).unwrap());
        let ready = PathBuf::from(std::env::var(HELPER_READY).unwrap());
        let hold = PathBuf::from(std::env::var(HELPER_HOLD).unwrap());
        let capacity: u32 = std::env::var(HELPER_CAPACITY)
            .ok()
            .and_then(|raw| raw.parse().ok())
            .unwrap_or(1);
        let mut ticket = enqueue(&state, "local", meta(&format!("helper-{mode}"))).unwrap();
        #[cfg(unix)]
        let mut inheritor = None;
        let _guard = match mode.as_str() {
            "wait" => None,
            "hold" | "hold-inherit" => {
                let guard = ticket
                    .try_admit(capacity)
                    .unwrap()
                    .expect("helper is the head");
                #[cfg(unix)]
                if mode == "hold-inherit" {
                    guard.inheritable_fd().unwrap();
                    // The parent kills this helper first, so this child
                    // outlives it, holding the inherited slot until the test
                    // removes HOLD. Its stderr is this helper's: a file, so
                    // outliving the helper never holds a pipe open.
                    inheritor = Some(
                        Command::new("sh")
                            .arg("-c")
                            .arg("while [ -f \"$1\" ]; do sleep 0.02; done")
                            .arg("hold")
                            .arg(&hold)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .spawn()
                            .unwrap(),
                    );
                }
                Some(guard)
            }
            other => panic!("unknown helper mode {other}"),
        };
        fs::write(&ready, b"").unwrap();
        wait_while_present(&hold);
        #[cfg(unix)]
        if let Some(mut inheritor) = inheritor {
            let _ = inheritor.wait();
        }
    }

    /// Our own tracked child, killed and reaped on drop if a test fails.
    /// `hold` exists until `release` or drop; the helper (and any
    /// inherited-slot child) block until it is gone.
    struct Helper {
        child: Child,
        hold: PathBuf,
        stderr: tempfile::TempPath,
    }

    /// The last `lines` lines of a helper's captured stderr, or why it
    /// could not be read.
    fn stderr_tail(path: &Path, lines: usize) -> String {
        match fs::read(path) {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                let all: Vec<&str> = text.lines().collect();
                all[all.len().saturating_sub(lines)..].join("\n")
            }
            Err(error) => format!("<could not read stderr: {error}>"),
        }
    }

    impl Helper {
        fn spawn(state: &Path, mode: &str) -> Helper {
            Self::spawn_with_capacity(state, mode, 1)
        }

        fn spawn_with_capacity(state: &Path, mode: &str, capacity: u32) -> Helper {
            let ready = state.join(format!("ready-{mode}"));
            let hold = state.join(format!("hold-{mode}"));
            fs::write(&hold, b"").unwrap();
            // Card `20261212-b-dd1ba7`: stderr goes to a file, never a pipe
            // (a `hold-inherit` child outlives this helper), so an early exit
            // reports the helper's own panic instead of a bare status.
            let stderr = tempfile::Builder::new()
                .prefix("heavy-helper-stderr-")
                .tempfile()
                .unwrap()
                .into_temp_path();
            let child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "heavy_store::tests::heavy_helper_process",
                    "--nocapture",
                ])
                .env(HELPER_MODE, mode)
                .env(HELPER_STATE, state)
                .env(HELPER_READY, &ready)
                .env(HELPER_HOLD, &hold)
                .env(HELPER_CAPACITY, capacity.to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::from(fs::File::create(&stderr).unwrap()))
                .spawn()
                .unwrap();
            let mut helper = Helper {
                child,
                hold,
                stderr,
            };
            until(
                || {
                    if let Some(status) = helper.child.try_wait().unwrap() {
                        panic!(
                            "helper exited before ready with {status}; stderr (last 40 lines):\n{}",
                            stderr_tail(&helper.stderr, 40)
                        );
                    }
                    ready.exists()
                },
                "helper never signalled ready (slot held or ticket queued)",
            );
            fs::remove_file(&ready).unwrap();
            helper
        }

        fn pid(&self) -> u32 {
            self.child.id()
        }

        fn kill(&mut self) {
            self.child.kill().unwrap();
            self.child.wait().unwrap();
        }

        /// [`Self::kill`]. Microsoft gives no time by which the locks of a killed
        /// process are gone, so there also wait until only this many slots are
        /// held and this many tickets wait.
        fn kill_until_dead(&mut self, state: &Path, held: u32, waiting: usize) {
            self.kill();
            if cfg!(windows) {
                until(
                    || {
                        let pool = &snapshot(state).unwrap().pools[0];
                        (pool.held, pool.waiting.len()) == (held, waiting)
                    },
                    "the locks of a killed process stay",
                );
            }
        }

        #[cfg(unix)]
        fn release(&self) {
            let _ = fs::remove_file(&self.hold);
        }
    }

    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = fs::remove_file(&self.hold);
        }
    }

    fn live_ticket_files(state: &Path) -> usize {
        list_ticket_names(&tickets_dir(state, "local"))
            .unwrap()
            .len()
    }

    #[test]
    fn a_killed_holder_process_frees_the_slot_without_releasing() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::spawn(dir.path(), "hold");
        let mut b = queue(dir.path(), "b");
        assert!(b.try_admit(1).unwrap().is_none());
        let pool = &snapshot(dir.path()).unwrap().pools[0];
        assert_eq!(pool.held, 1);
        assert!(!pool.orphaned);
        assert_eq!(pool.holders[0].ticket.pid, helper.pid());
        helper.kill_until_dead(dir.path(), 0, 1);
        assert_eq!(
            live_ticket_files(dir.path()),
            2,
            "dead ticket still on disk"
        );
        assert!(
            b.try_admit(1).unwrap().is_some(),
            "a killed holder's slot stayed held"
        );
        assert_eq!(
            live_ticket_files(dir.path()),
            1,
            "dead holder's ticket reaped"
        );
    }

    #[test]
    fn a_killed_waiter_process_ticket_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let mut helper = Helper::spawn(dir.path(), "wait");
        let mut c = queue(dir.path(), "c");
        let guard = a.try_admit(1).unwrap().unwrap();
        assert_eq!(snapshot(dir.path()).unwrap().pools[0].waiting.len(), 2);
        helper.kill_until_dead(dir.path(), 1, 1);
        assert_eq!(snapshot(dir.path()).unwrap().pools[0].waiting.len(), 1);
        drop(guard);
        drop(a);
        wait_for_slot_release(dir.path(), 0);
        assert!(
            c.try_admit(1).unwrap().is_some(),
            "queued behind a dead waiter"
        );
        assert_eq!(live_ticket_files(dir.path()), 1);
    }

    // Unix only: Windows has neither process groups nor a slot to inherit.
    #[cfg(unix)]
    #[test]
    fn a_child_that_inherited_the_slot_keeps_it_until_it_exits() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::spawn(dir.path(), "hold-inherit");
        let mut b = queue(dir.path(), "b");
        helper.kill();
        // The wrapper is gone, but its child still holds the inherited slot
        // until the test removes HOLD.
        assert!(
            b.try_admit(1).unwrap().is_none(),
            "admitted past a live child"
        );
        assert!(snapshot(dir.path()).unwrap().pools[0].orphaned);
        helper.release();
        until(
            || b.try_admit(1).unwrap().is_some(),
            "slot never freed after child exit",
        );
    }

    #[test]
    fn capacity_two_admits_two_waiters_and_the_third_waits() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let mut b = queue(dir.path(), "b");
        let mut c = queue(dir.path(), "c");
        let guard_a = a.try_admit(2).unwrap().expect("a takes a free slot");
        let guard_b = b.try_admit(2).unwrap().expect("b takes the second slot");
        let snap = snapshot(dir.path()).unwrap();
        assert_eq!(snap.pools[0].held, 2, "a and b must hold concurrently");
        assert_eq!(snap.pools[0].holders.len(), 2);
        assert!(
            c.try_admit(2).unwrap().is_none(),
            "c admitted past capacity"
        );
        drop(guard_a);
        drop(a);
        wait_for_slot_release(dir.path(), 0);
        assert!(
            c.try_admit(2).unwrap().is_some(),
            "c waited after a release"
        );
        drop(guard_b);
    }

    #[test]
    fn fifo_with_capacity_two_admits_only_the_earliest_waiter_when_one_slot_frees() {
        let dir = tempfile::tempdir().unwrap();
        let mut h1 = queue(dir.path(), "h1");
        let mut h2 = queue(dir.path(), "h2");
        let mut waiter_a = queue(dir.path(), "a");
        let mut waiter_b = queue(dir.path(), "b");
        let guard_h1 = h1.try_admit(2).unwrap().expect("h1 holds a slot");
        let guard_h2 = h2.try_admit(2).unwrap().expect("h2 holds a slot");
        assert!(waiter_a.try_admit(2).unwrap().is_none());
        assert!(waiter_b.try_admit(2).unwrap().is_none());
        let h1_ticket = h1.path.clone();
        drop(guard_h1);
        drop(h1);
        // The ticket unlink is synchronous; only the slot's flock can
        // outlive the drop (see `wait_for_slot_release`).
        assert!(!h1_ticket.exists(), "h1's ticket outlived its drop");
        wait_for_slot_release(dir.path(), 0);
        assert!(
            waiter_b.try_admit(2).unwrap().is_none(),
            "b jumped a after one slot freed"
        );
        assert!(
            waiter_a.try_admit(2).unwrap().is_some(),
            "a was not admitted to the freed slot"
        );
        // a's guard dropped with that statement: slot 0 is free again, but
        // a is still queued ahead of b.
        wait_for_slot_release(dir.path(), 0);
        assert!(waiter_b.try_admit(2).unwrap().is_none());
        drop(guard_h2);
        drop(h2);
        wait_for_slot_release(dir.path(), 1);
        assert!(waiter_b.try_admit(2).unwrap().is_some());
    }

    /// Bounded wait until no descriptor anywhere still holds slot `index`'s
    /// lock. A slot's `flock` lasts until the last descriptor to its open
    /// file description closes, and a child that a concurrent test thread is
    /// spawning can briefly share this process's descriptors, so the slot
    /// may stay held for a moment after its guard drops (card
    /// `20261221-b-712d70`). Production waiters simply poll again.
    fn wait_for_slot_release(state: &Path, index: u32) {
        let slot = slot_path_at(state, "local", index);
        until(
            || slot_lock(&slot) == Some(false),
            &format!(
                "{} still locked after its guard and ticket dropped",
                slot.display()
            ),
        );
    }

    /// Card `20261221-b-712d70`, made deterministic: a second descriptor to a
    /// released slot's open file description, as a child mid-spawn briefly
    /// holds, keeps its `flock` after the guard and ticket drop. That is the
    /// CI failure (the earliest waiter is not admitted), and FIFO order
    /// still holds once the last descriptor closes.
    #[test]
    fn a_released_slot_still_referenced_elsewhere_stays_held_and_fifo_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let mut h1 = queue(dir.path(), "h1");
        let mut h2 = queue(dir.path(), "h2");
        let mut waiter_a = queue(dir.path(), "a");
        let mut waiter_b = queue(dir.path(), "b");
        let guard_h1 = h1.try_admit(2).unwrap().expect("h1 holds slot 0");
        let _guard_h2 = h2.try_admit(2).unwrap().expect("h2 holds slot 1");
        let h1_id = h1.request_id().to_string();
        let h1_ticket = h1.path.clone();
        let lingering = outlive(guard_h1);
        drop(h1);
        // On disk right after the drop: the ticket is gone, slot 0's holder
        // record is stale but still names h1, and the slot is still locked
        // through the other descriptor.
        assert!(!h1_ticket.exists(), "h1's ticket outlived its drop");
        assert_eq!(live_ticket_files(dir.path()), 3);
        let holder = parse_holder(&fs::read(holder_path(dir.path(), "local")).unwrap()).unwrap();
        assert_eq!(holder.request_id, h1_id);
        assert_eq!(slot_lock(&slot_path(dir.path(), "local")), Some(true));
        assert!(waiter_b.try_admit(2).unwrap().is_none(), "b jumped a");
        assert!(
            waiter_a.try_admit(2).unwrap().is_none(),
            "a admitted past a slot another descriptor still locks"
        );
        drop(lingering);
        wait_for_slot_release(dir.path(), 0);
        assert!(
            waiter_b.try_admit(2).unwrap().is_none(),
            "b jumped a after the last descriptor closed"
        );
        let _guard_a = waiter_a
            .try_admit(2)
            .unwrap()
            .expect("a takes slot 0 once the last descriptor closes");
        assert!(
            waiter_b.try_admit(2).unwrap().is_none(),
            "b admitted past capacity"
        );
    }

    #[test]
    fn capacity_one_keeps_slot_zero_file_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let _guard = a.try_admit(1).unwrap().unwrap();
        let heavy = heavy_dir(dir.path());
        assert!(heavy.join("local.slot.lock").exists());
        assert!(heavy.join("local.holder.json").exists());
        assert!(!heavy.join("local.slot-1.lock").exists());
        assert!(!heavy.join("local.holder-1.json").exists());
        assert_eq!(
            slot_path(dir.path(), "local"),
            heavy.join("local.slot.lock")
        );
        assert_eq!(
            holder_path(dir.path(), "local"),
            heavy.join("local.holder.json")
        );
    }

    #[test]
    fn snapshot_lists_two_holders_and_parses_slot_k_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let mut b = queue(dir.path(), "b");
        let _guard_a = a.try_admit(2).unwrap().unwrap();
        let _guard_b = b.try_admit(2).unwrap().unwrap();
        let heavy = heavy_dir(dir.path());
        assert!(heavy.join("local.slot.lock").exists());
        assert!(heavy.join("local.slot-1.lock").exists());
        assert!(heavy.join("local.holder-1.json").exists());
        let snap = snapshot(dir.path()).unwrap();
        assert_eq!(snap.pools.len(), 1);
        assert_eq!(snap.pools[0].pool, "local");
        assert_eq!(snap.pools[0].held, 2);
        assert!(!snap.pools[0].orphaned);
        assert_eq!(snap.pools[0].holders.len(), 2);
        let labels: Vec<&str> = snap.pools[0]
            .holders
            .iter()
            .map(|holder| holder.ticket.label.as_str())
            .collect();
        assert!(labels.contains(&"a") && labels.contains(&"b"), "{labels:?}");
        assert!(snap.pools.iter().all(|pool| pool.pool == "local"));
    }

    #[test]
    fn snapshot_discovers_a_pool_from_slot_k_files_without_naming_it_slot_k() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(heavy_dir(dir.path())).unwrap();
        let slot = hold_slot(&slot_path_at(dir.path(), "local", 1));
        let snap = snapshot(dir.path()).unwrap();
        assert_eq!(snap.pools.len(), 1);
        assert_eq!(snap.pools[0].pool, "local");
        assert_eq!(snap.pools[0].held, 1);
        assert!(snap.pools[0].orphaned);
        assert!(snap.pools[0].holders.is_empty());
        drop(slot);
    }

    #[test]
    fn parse_slot_and_holder_names_accept_both_forms() {
        assert_eq!(parse_slot_lock_name("local.slot.lock"), Some(("local", 0)));
        assert_eq!(
            parse_slot_lock_name("local.slot-1.lock"),
            Some(("local", 1))
        );
        assert_eq!(
            parse_slot_lock_name("local.slot-3.lock"),
            Some(("local", 3))
        );
        assert_eq!(parse_slot_lock_name("local.slot-1"), None);
        assert_eq!(parse_slot_lock_name("local.slot-01.lock"), None);
        assert_eq!(parse_slot_lock_name("local.slot-0.lock"), None);
        assert_eq!(parse_holder_name("local.holder.json"), Some(("local", 0)));
        assert_eq!(parse_holder_name("local.holder-1.json"), Some(("local", 1)));
        assert_eq!(parse_holder_name("local.slot-1.lock"), None);
        assert!(is_valid_pool("local"));
        assert!(!is_valid_pool("local.slot-1"));
    }

    #[test]
    fn lowered_capacity_does_not_panic_while_higher_slots_are_held() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let mut b = queue(dir.path(), "b");
        let mut c = queue(dir.path(), "c");
        let guard_a = a.try_admit(2).unwrap().unwrap();
        let guard_b = b.try_admit(2).unwrap().unwrap();
        assert!(c.try_admit(1).unwrap().is_none());
        drop(guard_b);
        drop(b);
        assert!(
            c.try_admit(1).unwrap().is_none(),
            "admitted while a higher slot leftover kept held at capacity"
        );
        drop(guard_a);
        drop(a);
        wait_for_slot_release(dir.path(), 0);
        wait_for_slot_release(dir.path(), 1);
        let guard_c = c
            .try_admit(1)
            .unwrap()
            .expect("slot 0 is free at capacity 1");
        assert!(heavy_dir(dir.path()).join("local.slot.lock").exists());
        drop(guard_c);
    }

    #[test]
    fn a_killed_holder_frees_a_slot_under_capacity_two() {
        let dir = tempfile::tempdir().unwrap();
        let mut helper = Helper::spawn_with_capacity(dir.path(), "hold", 2);
        let mut a = queue(dir.path(), "a");
        let _guard = a.try_admit(2).unwrap().expect("second slot");
        let mut b = queue(dir.path(), "b");
        assert!(b.try_admit(2).unwrap().is_none());
        assert_eq!(snapshot(dir.path()).unwrap().pools[0].held, 2);
        helper.kill_until_dead(dir.path(), 1, 1);
        assert!(
            b.try_admit(2).unwrap().is_some(),
            "killed holder's slot stayed held under capacity 2"
        );
    }

    fn disk_gate<'a>(
        floor: u64,
        path: &'a Path,
        available: &'a std::cell::Cell<u64>,
        calls: &'a std::cell::Cell<u32>,
    ) -> LocalDiskGate<'a, impl FnMut(&Path) -> io::Result<FreeSpace> + 'a> {
        LocalDiskGate {
            floor,
            path,
            probe: move |probed: &Path| {
                calls.set(calls.get() + 1);
                Ok(FreeSpace {
                    path: probed.to_path_buf(),
                    available: available.get(),
                })
            },
        }
    }

    fn local_snapshot(dir: &Path) -> PoolSnapshot {
        snapshot(dir)
            .unwrap()
            .pools
            .into_iter()
            .find(|pool| pool.pool == "local")
            .expect("local pool")
    }

    #[test]
    fn below_the_floor_holds_fifo_position_and_admits_when_space_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let mut first = queue(path, "first");
        let mut second = queue(path, "second");
        let available = std::cell::Cell::new(1u64);
        let calls = std::cell::Cell::new(0);
        match first
            .try_admit_with(1, Some(disk_gate(20, path, &available, &calls)))
            .unwrap()
        {
            AdmitAttempt::Waiting(WaitReason::Disk {
                available: 1,
                floor: 20,
                path: measured,
            }) => assert_eq!(measured, path),
            other => panic!("expected disk hold, got {other:?}"),
        }
        assert_eq!(calls.get(), 1);
        let snap = local_snapshot(path);
        assert_eq!(snap.held, 0);
        assert_eq!(
            snap.waiting
                .iter()
                .map(|waiter| waiter.ticket.label.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        match second
            .try_admit_with(1, Some(disk_gate(20, path, &available, &calls)))
            .unwrap()
        {
            AdmitAttempt::Waiting(WaitReason::Queue) => {}
            other => panic!("second overtook first: {other:?}"),
        }
        assert_eq!(calls.get(), 1, "second is not yet eligible, so no probe");
        available.set(20);
        let slot = match first
            .try_admit_with(1, Some(disk_gate(20, path, &available, &calls)))
            .unwrap()
        {
            AdmitAttempt::Admitted(slot) => slot,
            other => panic!("expected admit after recovery, got {other:?}"),
        };
        assert_eq!(calls.get(), 2);
        match second
            .try_admit_with(1, Some(disk_gate(20, path, &available, &calls)))
            .unwrap()
        {
            AdmitAttempt::Waiting(WaitReason::Queue) => {}
            other => panic!("second admitted while first still held: {other:?}"),
        }
        drop(slot);
        drop(first);
        wait_for_slot_release(path, 0);
        match second
            .try_admit_with(1, Some(disk_gate(20, path, &available, &calls)))
            .unwrap()
        {
            AdmitAttempt::Admitted(_) => {}
            other => panic!("second should admit after first releases: {other:?}"),
        }
    }

    #[test]
    fn a_loaded_build_host_holds_fifo_position_until_the_load_drops() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let mut first = queue(path, "first");
        let mut second = queue(path, "second");
        let over: LoadReading = Ok(53.9);
        let unread: LoadReading = Err("ssh failed".into());
        let at_limit: LoadReading = Ok(48.0);
        let reason = |attempt: AdmitAttempt| match attempt {
            AdmitAttempt::Waiting(reason) => reason,
            other => panic!("expected a wait, got {other:?}"),
        };
        assert_eq!(
            reason(first.try_admit_under_load(1, 48, None).unwrap()),
            WaitReason::LoadUnread
        );
        for reading in [&over, &unread] {
            assert_eq!(
                reason(first.try_admit_under_load(1, 48, Some(reading)).unwrap()),
                WaitReason::Load {
                    reading: reading.clone(),
                    limit: 48
                }
            );
            // Even with a good reading, the next waiter cannot pass the head.
            assert_eq!(
                reason(second.try_admit_under_load(1, 48, Some(&at_limit)).unwrap()),
                WaitReason::Queue
            );
            let snap = local_snapshot(path);
            assert_eq!(snap.held, 0);
            assert_eq!(
                snap.waiting
                    .iter()
                    .map(|waiter| waiter.ticket.label.as_str())
                    .collect::<Vec<_>>(),
                ["first", "second"]
            );
        }
        assert_eq!(
            reason(second.try_admit_under_load(1, 48, None).unwrap()),
            WaitReason::Queue,
            "a waiter whose turn it is not needs no reading"
        );
        match first.try_admit_under_load(1, 48, Some(&at_limit)).unwrap() {
            AdmitAttempt::Admitted(_) => {}
            other => panic!("load == limit must admit: {other:?}"),
        }
    }

    #[test]
    fn parse_load5_reads_linux_and_macos_output() {
        assert_eq!(parse_load5("60.12 53.90 40.01 3/912 4242\n"), Ok(53.9));
        assert_eq!(parse_load5("{ 1.50 2.25 3.75 }\n"), Ok(2.25));
        assert_eq!(parse_load5("{1.50 2.25 3.75}\n"), Ok(2.25));
        assert_eq!(parse_load5("welcome to host\n0.10 0.20 0.30\n\n"), Ok(0.2));
        for raw in ["", "\n", "1.0", "a b c", "1 nan 2", "1 inf 2", "1 -2 3"] {
            assert!(parse_load5(raw).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn unset_floor_admits_without_probing() {
        let dir = tempfile::tempdir().unwrap();
        let mut ticket = queue(dir.path(), "unset");
        let slot = match ticket
            .try_admit_with(
                1,
                None::<LocalDiskGate<'_, fn(&Path) -> io::Result<FreeSpace>>>,
            )
            .unwrap()
        {
            AdmitAttempt::Admitted(slot) => slot,
            other => panic!("unset floor must admit: {other:?}"),
        };
        let mut probed = queue(dir.path(), "must-not-probe");
        let calls = std::cell::Cell::new(0);
        let available = std::cell::Cell::new(0u64);
        match probed
            .try_admit_with(1, Some(disk_gate(1, dir.path(), &available, &calls)))
            .unwrap()
        {
            AdmitAttempt::Waiting(WaitReason::Queue) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(calls.get(), 0, "a Queue wait must not call the probe");
        drop(slot);
        drop(ticket);
        wait_for_slot_release(dir.path(), 0);
        assert!(
            probed.try_admit(1).unwrap().is_some(),
            "try_admit without a floor is unchanged once a slot is free"
        );
    }

    #[test]
    fn equal_to_the_floor_admits_and_probe_errors_surface() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let mut ticket = queue(path, "equal");
        let available = std::cell::Cell::new(20u64);
        let calls = std::cell::Cell::new(0);
        match ticket
            .try_admit_with(1, Some(disk_gate(20, path, &available, &calls)))
            .unwrap()
        {
            AdmitAttempt::Admitted(_) => {}
            other => panic!("available == floor must admit: {other:?}"),
        }
        drop(ticket);
        wait_for_slot_release(path, 0);
        let mut failing = queue(path, "failing");
        let err = failing
            .try_admit_with(
                1,
                Some(LocalDiskGate {
                    floor: 1,
                    path,
                    probe: |_path: &Path| Err(io::Error::other("injected probe")),
                }),
            )
            .unwrap_err();
        assert!(err.to_string().contains("injected probe"), "{err}");
        assert_eq!(local_snapshot(path).held, 0);
    }

    #[test]
    fn free_space_reads_unprivileged_bytes_for_a_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let reading = free_space(dir.path()).unwrap();
        assert_eq!(reading.path, dir.path());
    }

    #[test]
    fn remote_runtime_bound_uses_the_injected_clock() {
        let started = Instant::now();
        let bound = Duration::from_secs(2);
        assert!(!remote_runtime_exceeded(
            started,
            started + Duration::from_secs(1),
            bound
        ));
        assert!(remote_runtime_exceeded(
            started,
            started + Duration::from_secs(2),
            bound
        ));
        assert_eq!(
            remote_runtime_elapsed(started, started + Duration::from_millis(1500)),
            Duration::from_millis(1500)
        );
        let under = remote_holder_age(Duration::from_secs(10), Duration::from_secs(30));
        assert!(!under.over_bound);
        assert_eq!(remote_holder_age_text(under), "10s / 30s");
        let over = remote_holder_age(Duration::from_secs(45), Duration::from_secs(30));
        assert!(over.over_bound);
        assert_eq!(remote_holder_age_text(over), "45s / 30s; over bound");
        assert_eq!(
            remote_runtime_exceeded_message(Duration::from_secs(30), Duration::from_secs(45)),
            "remote run exceeded remote_max_runtime 30s after 45s"
        );
    }

    #[test]
    fn parse_ssh_g_reads_hostname_and_port_last_wins() {
        let dump =
            "user operator\nhostname first.example\nport 22\nhostname 127.0.0.1\nport 2222\n";
        let resolved = parse_ssh_g(dump).unwrap();
        assert_eq!(resolved.hostname, "127.0.0.1");
        assert_eq!(resolved.port, 2222);
        let default_port = parse_ssh_g("hostname build.internal\n").unwrap();
        assert_eq!(default_port.hostname, "build.internal");
        assert_eq!(default_port.port, 22);
        assert!(parse_ssh_g("port 22\n").unwrap_err().contains("hostname"));
    }

    #[test]
    fn probe_build_host_uses_injected_resolve_and_connect() {
        let resolved = ResolvedBuildHost {
            hostname: "127.0.0.1".into(),
            port: 9,
        };
        let ok = probe_build_host(
            "build-alias",
            Duration::from_secs(1),
            |_alias| Ok(resolved.clone()),
            |host, port, timeout| {
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 9);
                assert_eq!(timeout, Duration::from_secs(1));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(ok, resolved);

        let resolve_err = probe_build_host(
            "missing",
            Duration::from_secs(1),
            |_alias| Err("ssh -G: not found".into()),
            |_host, _port, _timeout| panic!("connect must not run"),
        )
        .unwrap_err();
        assert_eq!(
            resolve_err.message(),
            "build_host missing unreachable (missing:22: ssh -G: not found)"
        );

        let connect_err = probe_build_host(
            "build-alias",
            Duration::from_secs(1),
            |_alias| Ok(resolved.clone()),
            |_host, _port, _timeout| Err("connection refused".into()),
        )
        .unwrap_err();
        assert_eq!(
            connect_err.message(),
            "build_host build-alias unreachable (127.0.0.1:9: connection refused)"
        );
    }
}
