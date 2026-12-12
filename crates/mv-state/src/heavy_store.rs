//! Heavy-job slots: a FIFO admission queue in `<fleet state>/heavy/`.
//!
//! A slot is held only while a live process holds an exclusive `flock` on
//! the pool's slot file, and that descriptor is meant to be *inherited* by
//! the wrapped child ([`SlotGuard::inheritable_fd`]), so the kernel frees the
//! slot when the last process of the job exits. There is no lease, TTL, pid
//! probe, or sweep: a killed holder's slot is released by the kernel, and a
//! descendant that outlives its wrapper keeps the slot held until it exits
//! (shown as [`PoolSnapshot::orphaned`]).
//!
//! Layout (the directory is created `0700`, every file `0600`):
//!
//! ```text
//! heavy/heavy.lock                  short mutex: ticket creation, reaping, admission
//! heavy/<pool>.slot.lock            slot 0; exclusive flock held for the job's lifetime
//! heavy/<pool>.holder.json          slot 0's last admission (request_id, admitted_at)
//! heavy/<pool>.slot-<k>.lock        slots 1..N-1
//! heavy/<pool>.holder-<k>.json      slots 1..N-1 last admission
//! heavy/grants/<project>.json       per-pool extra slots and expiry
//! heavy/tickets/<pool>/<seq:012>-<request_id>.json   one per live waiter or holder
//! ```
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

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mv_config::roles::Role;
use rustix::fs::{flock, FlockOperation};
use rustix::io::{fcntl_getfd, fcntl_setfd, Errno, FdFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Current on-disk schema of tickets and holder records.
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
    #[error("invalid heavy-slot state: {0}")]
    Invalid(String),
    #[error("project {project} pool {pool} is busy: held {held}/{held_cap}, waiting {waiting}/{waiting_cap} (per-project cap); adjust it with `multiverse heavy grant {project} --slots N --pool {pool} --for 1h` (N=1..=4, replaces any active grant)")]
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
#[serde(deny_unknown_fields)]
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

/// `<pool>.holder.json`: current only while `request_id`'s ticket is live
/// and the slot is held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HolderRecord {
    schema_version: u32,
    request_id: String,
    admitted_at: String,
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

fn slot_path_at(state_dir: &Path, pool: &str, index: u32) -> PathBuf {
    let name = if index == 0 {
        format!("{pool}.slot.lock")
    } else {
        format!("{pool}.slot-{index}.lock")
    };
    heavy_dir(state_dir).join(name)
}

fn holder_path_at(state_dir: &Path, pool: &str, index: u32) -> PathBuf {
    let name = if index == 0 {
        format!("{pool}.holder.json")
    } else {
        format!("{pool}.holder-{index}.json")
    };
    heavy_dir(state_dir).join(name)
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
/// letter or digit.
pub fn is_valid_pool(pool: &str) -> bool {
    !pool.is_empty()
        && pool.len() <= POOL_MAX_LEN
        && !pool.starts_with('-')
        && pool
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A queued request. Holds the ticket's `flock` until dropped; dropping it
/// unlinks the ticket file. The descriptor is close-on-exec, so a wrapped
/// child never inherits the ticket.
#[derive(Debug)]
pub struct Ticket {
    state_dir: PathBuf,
    path: PathBuf,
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
    let _lock = mv_core::lock::acquire_default(&lock_path(state_dir), "heavy")?;
    let dir = tickets_dir(state_dir, pool);
    create_private_dir(&dir)?;
    let live = reap_pool(&dir)?;
    if let (Some(project), Some((held_cap, waiting_cap))) = (&meta.project, caps) {
        let counts = live_project_counts(state_dir, pool, &live)?;
        let counts = counts.get(project).copied().unwrap_or_default();
        let extra = read_grant_locked(state_dir, project)?.map_or(0, |grant| grant.slots(pool));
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
    let path = dir.join(ticket_name(seq, &record.request_id));
    let mut staged = tempfile::Builder::new().prefix(".tmp").tempfile_in(&dir)?;
    flock(staged.as_file(), FlockOperation::NonBlockingLockExclusive).map_err(io::Error::from)?;
    staged
        .as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    staged.as_file_mut().write_all(&bytes)?;
    staged.as_file().sync_all()?;
    let file = staged
        .persist_noclobber(&path)
        .map_err(|error| error.error)?;
    mv_core::atomic::fsync_dir(&dir)?;

    Ok(Ticket {
        state_dir: state_dir.to_path_buf(),
        path,
        seq,
        record,
        _file: file,
        unlink_on_drop: true,
        project_held_cap: caps.map(|(held, _)| held),
    })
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
        let _lock = mv_core::lock::acquire_default(&lock_path(&self.state_dir), "heavy")?;
        let live = reap_pool(&tickets_dir(&self.state_dir, self.pool()))?;
        if !live
            .iter()
            .any(|ticket| ticket.seq == self.seq && ticket.request_id == self.record.request_id)
        {
            return Err(invalid("ticket is no longer queued"));
        }
        let locked = locked_slots(&self.state_dir, self.pool())?;
        let free = capacity.saturating_sub(locked.len() as u32);
        let holding: BTreeSet<&str> = locked
            .iter()
            .filter_map(|slot| slot.request_id.as_deref())
            .collect();
        let mut counts = if self.project_held_cap.is_some() {
            live_project_counts(&self.state_dir, self.pool(), &live)?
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
                let bytes = match fs::read(&ticket.path) {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                let record = parse_ticket(&bytes)?;
                if let Some(project) = record.project {
                    let limit = match limits.get(&project) {
                        Some(limit) => *limit,
                        None => {
                            let extra = read_grant_locked(&self.state_dir, &project)?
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
            return Ok(None);
        }
        let locked_indices: BTreeSet<u32> = locked.iter().map(|slot| slot.index).collect();
        for index in 0..capacity {
            if locked_indices.contains(&index) {
                continue;
            }
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .mode(0o600)
                .open(slot_path_at(&self.state_dir, self.pool(), index))?;
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {}
                Err(Errno::AGAIN) | Err(Errno::ACCESS) => continue,
                Err(errno) => return Err(io::Error::from(errno).into()),
            }
            let holder = HolderRecord {
                schema_version: SCHEMA_VERSION,
                request_id: self.record.request_id.clone(),
                admitted_at: mv_core::time::now_stamp(),
            };
            let mut bytes = serde_json::to_vec_pretty(&holder)?;
            bytes.push(b'\n');
            // On failure `file` is dropped, its only descriptor, so the slot is
            // released before the error returns.
            mv_core::atomic::write_atomic(
                &holder_path_at(&self.state_dir, self.pool(), index),
                &bytes,
            )?;
            return Ok(Some(SlotGuard { file }));
        }
        Ok(None)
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
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// An admitted slot. Dropping it only *closes* this descriptor and never
/// unlocks explicitly: `flock` belongs to the open file description, so an
/// explicit unlock would also release the copy a still-running child
/// inherited. The slot is free once every descriptor to it is closed.
#[derive(Debug)]
pub struct SlotGuard {
    file: File,
}

impl SlotGuard {
    /// Clear `FD_CLOEXEC` so a child spawned after this call inherits the
    /// slot and keeps it held until it exits. The flag is per-descriptor and
    /// process-wide, so any child spawned from any thread afterwards inherits
    /// it too; call it immediately before spawning the wrapped command.
    pub fn inheritable_fd(&self) -> io::Result<BorrowedFd<'_>> {
        let flags = fcntl_getfd(&self.file)?;
        fcntl_setfd(&self.file, flags.difference(FdFlags::CLOEXEC))?;
        Ok(self.file.as_fd())
    }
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
        let (orphaned, holders, waiting) = match snap {
            Some(pool) => (pool.orphaned, pool.holders, pool.waiting),
            None => (false, Vec::new(), Vec::new()),
        };
        pools.push(PoolProjection {
            pool: name,
            capacity,
            held: if external { 1 } else { slot_held },
            orphaned,
            external,
            holders,
            waiting,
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
/// so a malformed one is an error. The result may be stale at once; never
/// admit on it.
pub fn snapshot(state_dir: &Path) -> Result<HeavySnapshot, StoreError> {
    let heavy = heavy_dir(state_dir);
    let mut pools = BTreeSet::new();
    let entries = match fs::read_dir(&heavy) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(HeavySnapshot::default())
        }
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if let Some((pool, _)) = parse_slot_lock_name(&name).or_else(|| parse_holder_name(&name)) {
            pools.insert(pool.to_string());
        }
    }
    match fs::read_dir(heavy.join("tickets")) {
        Ok(entries) => {
            for entry in entries {
                let name = entry?.file_name();
                let name = name.to_string_lossy();
                if !is_valid_pool(&name) {
                    return Err(invalid(&format!("invalid pool directory {name:?}")));
                }
                pools.insert(name.into_owned());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let pools = pools
        .into_iter()
        .map(|pool| snapshot_pool(state_dir, &pool))
        .collect::<Result<_, _>>()?;
    Ok(HeavySnapshot { pools })
}

fn snapshot_pool(state_dir: &Path, pool: &str) -> Result<PoolSnapshot, StoreError> {
    let mut live = Vec::new();
    for entry in list_ticket_names(&tickets_dir(state_dir, pool))? {
        let bytes = match fs::read(&entry.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let record = parse_ticket(&bytes)?;
        if record.request_id != entry.request_id || record.pool != pool {
            return Err(invalid("ticket name does not match its contents"));
        }
        if probe_locked(&entry.path)? == Some(true) {
            live.push(record);
        }
    }
    // Parse every existing holder record, locked or not, so a malformed
    // file is an error even when its slot is free.
    for index in list_holder_indices(state_dir, pool)? {
        read_holder(&holder_path_at(state_dir, pool, index))?;
    }
    let mut holders = Vec::new();
    let mut held = 0u32;
    let mut orphaned = false;
    for index in list_slot_indices(state_dir, pool)? {
        if probe_locked(&slot_path_at(state_dir, pool, index))? != Some(true) {
            continue;
        }
        held += 1;
        let Some(holder) = read_holder(&holder_path_at(state_dir, pool, index))? else {
            orphaned = true;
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
            orphaned = true;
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
        orphaned,
        holders,
        waiting,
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
    pool: &str,
    live: &[TicketName],
) -> Result<BTreeMap<String, ProjectCounts>, StoreError> {
    let locked = locked_slots(state_dir, pool)?;
    let holding: BTreeSet<&str> = locked
        .iter()
        .filter_map(|slot| slot.request_id.as_deref())
        .collect();
    let mut counts: BTreeMap<String, ProjectCounts> = BTreeMap::new();
    for ticket in live {
        let bytes = match fs::read(&ticket.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let record = parse_ticket(&bytes)?;
        if record.pool != pool || record.request_id != ticket.request_id {
            return Err(invalid("ticket name does not match its contents"));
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
#[serde(deny_unknown_fields)]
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

fn grant_path(state_dir: &Path, project: &str) -> Result<PathBuf, StoreError> {
    if !mv_core::id::is_valid_identifier(project) {
        return Err(invalid("invalid grant project name"));
    }
    Ok(heavy_dir(state_dir)
        .join("grants")
        .join(format!("{project}.json")))
}

/// Atomically replace a project's grant under the queue mutex. Duration must
/// be positive and at most 24 hours; extras in either pool must be 0..=4.
pub fn set_grant(
    state_dir: &Path,
    project: &str,
    local_slots: u32,
    remote_slots: u32,
    duration: std::time::Duration,
) -> Result<ProjectGrant, StoreError> {
    let path = grant_path(state_dir, project)?;
    if local_slots > 4
        || remote_slots > 4
        || (local_slots == 0 && remote_slots == 0)
        || duration.is_zero()
        || duration > std::time::Duration::from_secs(86_400)
    {
        return Err(invalid(
            "grant needs 1..=4 extra slots and a positive duration at most 24h",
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
    let _lock = mv_core::lock::acquire_default(&lock_path(state_dir), "heavy")?;
    create_private_dir(path.parent().expect("grant directory"))?;
    let mut bytes = serde_json::to_vec_pretty(&grant)?;
    bytes.push(b'\n');
    mv_core::atomic::write_atomic(&path, &bytes)?;
    Ok(grant)
}

/// Remove a grant, including an already expired one. Missing grants are OK.
pub fn revoke_grant(state_dir: &Path, project: &str) -> Result<(), StoreError> {
    let path = grant_path(state_dir, project)?;
    let _lock = mv_core::lock::acquire_default(&lock_path(state_dir), "heavy")?;
    remove_grant_file(&path)?;
    Ok(())
}

fn remove_grant_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => mv_core::atomic::fsync_dir(path.parent().expect("grant directory")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

// Caller holds heavy.lock, so expiry cleanup cannot remove a replacement.
fn read_grant_locked(state_dir: &Path, project: &str) -> Result<Option<ProjectGrant>, StoreError> {
    let path = grant_path(state_dir, project)?;
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let grant: ProjectGrant = serde_json::from_slice(&bytes)?;
    if grant.project != project || grant.local_slots > 4 || grant.remote_slots > 4 {
        return Err(invalid("invalid project grant"));
    }
    let expires = mv_core::time::parse_flexible(&grant.expires_at)
        .map_err(|_| invalid("invalid grant expiry"))?;
    if expires <= time::OffsetDateTime::now_utc() {
        remove_grant_file(&path)?;
        return Ok(None);
    }
    Ok(Some(grant))
}

/// Read active grants, deleting expired ones under the queue mutex. Creates
/// nothing when the grants directory is absent. Queue snapshots remain lock-free.
pub fn active_grants(state_dir: &Path) -> Result<BTreeMap<String, ProjectGrant>, StoreError> {
    let dir = heavy_dir(state_dir).join("grants");
    if !dir.try_exists()? {
        return Ok(BTreeMap::new());
    }
    let _lock = mv_core::lock::acquire_default(&lock_path(state_dir), "heavy")?;
    let mut grants = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let project = name
            .strip_suffix(".json")
            .ok_or_else(|| invalid("invalid grant filename"))?;
        if let Some(grant) = read_grant_locked(state_dir, project)? {
            grants.insert(project.to_string(), grant);
        }
    }
    Ok(grants)
}

/// One currently locked slot, with the holder record's request id when present.
struct SlotProbe {
    index: u32,
    request_id: Option<String>,
}

fn list_slot_indices(state_dir: &Path, pool: &str) -> Result<Vec<u32>, StoreError> {
    list_indices_for(state_dir, pool, parse_slot_lock_name)
}

fn list_holder_indices(state_dir: &Path, pool: &str) -> Result<Vec<u32>, StoreError> {
    list_indices_for(state_dir, pool, parse_holder_name)
}

fn list_indices_for(
    state_dir: &Path,
    pool: &str,
    parse: fn(&str) -> Option<(&str, u32)>,
) -> Result<Vec<u32>, StoreError> {
    let entries = match fs::read_dir(heavy_dir(state_dir)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut indices = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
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

fn locked_slots(state_dir: &Path, pool: &str) -> Result<Vec<SlotProbe>, StoreError> {
    let mut locked = Vec::new();
    for index in list_slot_indices(state_dir, pool)? {
        if probe_locked(&slot_path_at(state_dir, pool, index))? != Some(true) {
            continue;
        }
        locked.push(SlotProbe {
            index,
            request_id: read_holder(&holder_path_at(state_dir, pool, index))?
                .map(|holder| holder.request_id),
        });
    }
    Ok(locked)
}

/// A well-named ticket path, sorted by `seq`.
struct TicketName {
    seq: u64,
    request_id: String,
    path: PathBuf,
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
fn list_ticket_names(dir: &Path) -> Result<Vec<TicketName>, StoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let (seq, request_id) = parse_ticket_name(&name)
            .ok_or_else(|| invalid(&format!("bad ticket name {name:?}")))?;
        names.push(TicketName {
            seq,
            request_id,
            path: entry.path(),
        });
    }
    names.sort_by(|a, b| (a.seq, &a.request_id).cmp(&(b.seq, &b.request_id)));
    Ok(names)
}

/// Under `heavy.lock` only: unlink every ticket whose lock can be taken
/// (its owner is dead) and every staging leftover (creation happens under
/// the same lock, so its creator is gone). Returns the live tickets.
fn reap_pool(dir: &Path) -> Result<Vec<TicketName>, StoreError> {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with('.') {
                remove_if_present(&entry.path())?;
            }
        }
    }
    let mut live = Vec::new();
    for ticket in list_ticket_names(dir)? {
        let file = match File::open(&ticket.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            // Unlink while still holding the lock, then close.
            Ok(()) => remove_if_present(&ticket.path)?,
            Err(Errno::AGAIN) | Err(Errno::ACCESS) => live.push(ticket),
            Err(errno) => return Err(io::Error::from(errno).into()),
        }
    }
    Ok(live)
}

/// `Some(true)` if another descriptor holds `path` locked, `Some(false)` if
/// not, `None` if it does not exist. Opens read-only, never creates, and
/// drops any probe lock at once.
fn probe_locked(path: &Path) -> Result<Option<bool>, StoreError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    match flock(&file, FlockOperation::NonBlockingLockShared) {
        Ok(()) => {
            let _ = flock(&file, FlockOperation::Unlock);
            Ok(Some(false))
        }
        Err(Errno::AGAIN) | Err(Errno::ACCESS) => Ok(Some(true)),
        Err(errno) => Err(io::Error::from(errno).into()),
    }
}

fn read_holder(path: &Path) -> Result<Option<HolderRecord>, StoreError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let holder: HolderRecord = serde_json::from_slice(&bytes)?;
    if holder.schema_version != SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema(holder.schema_version));
    }
    if !mv_core::id::is_valid_identifier(&holder.request_id)
        || mv_core::time::parse_flexible(&holder.admitted_at).is_err()
    {
        return Err(invalid("invalid holder record"));
    }
    Ok(Some(holder))
}

fn parse_ticket(bytes: &[u8]) -> Result<TicketRecord, StoreError> {
    let record: TicketRecord = serde_json::from_slice(bytes)?;
    validate_ticket(&record)?;
    Ok(record)
}

fn validate_ticket(record: &TicketRecord) -> Result<(), StoreError> {
    if record.schema_version != SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema(record.schema_version));
    }
    let bad_text = |text: &str| text.trim().is_empty() || text.chars().any(char::is_control);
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

fn create_private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn invalid(message: &str) -> StoreError {
    StoreError::Invalid(message.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn project_meta(project: &str) -> TicketMeta {
        TicketMeta {
            project: Some(project.to_string()),
            ..meta("check")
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
            ("alpha", 5, 60),
            ("alpha", 0, 60),
            ("alpha", 1, 0),
            ("alpha", 1, 86_401),
        ] {
            assert!(
                set_grant(dir.path(), project, slots, 0, Duration::from_secs(seconds)).is_err()
            );
        }
        assert!(!heavy_dir(dir.path()).exists());
        let mut grant = set_grant(dir.path(), "alpha", 4, 4, Duration::from_secs(86_400)).unwrap();
        grant.expires_at = "2000-01-01T00:00:00Z".into();
        let path = grant_path(dir.path(), "alpha").unwrap();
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
        assert!(c.try_admit(1).unwrap().is_none(), "c overtook b");
        let guard_b = b.try_admit(1).unwrap().expect("b admitted second");
        assert!(c.try_admit(1).unwrap().is_none());
        drop(guard_b);
        drop(b);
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
        // The same open file description, as a wrapped child would inherit.
        let inherited = guard.file.try_clone().unwrap();
        drop(guard);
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
        assert!(b.try_admit(1).unwrap().is_some());
    }

    #[test]
    fn inheritable_fd_clears_close_on_exec() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let guard = a.try_admit(1).unwrap().unwrap();
        assert!(fcntl_getfd(&guard.file).unwrap().contains(FdFlags::CLOEXEC));
        let fd = guard.inheritable_fd().unwrap();
        assert!(!fcntl_getfd(fd).unwrap().contains(FdFlags::CLOEXEC));
        assert!(fcntl_getfd(&a._file).unwrap().contains(FdFlags::CLOEXEC));
        // Re-mark it so a helper spawned by a concurrent test cannot inherit it.
        fcntl_setfd(&guard.file, FdFlags::CLOEXEC).unwrap();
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
    fn snapshot_skips_dead_tickets_and_a_stale_holder_record() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = queue(dir.path(), "a");
        let guard = a.try_admit(1).unwrap().unwrap();
        drop(guard);
        let b = queue(dir.path(), "b");
        b.die_without_unlinking();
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
        let mut extra = wrong_schema.clone();
        extra["schema_version"] = serde_json::json!(1);
        extra["priority"] = serde_json::json!(9);
        for text in [
            "{".to_string(),
            String::new(),
            "null".into(),
            "{}".into(),
            wrong_schema.to_string(),
            extra.to_string(),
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
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&heavy_dir(dir.path())), 0o700);
        assert_eq!(mode(&tickets_dir(dir.path(), "local")), 0o700);
        assert_eq!(mode(&a.path), 0o600);
        assert_eq!(mode(&slot_path(dir.path(), "local")), 0o600);
        assert_eq!(mode(&holder_path(dir.path(), "local")), 0o600);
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
        flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
        let projected = project_pools(dir.path(), &heavy).unwrap();
        assert_eq!(projected[0].held, 1);
        assert!(!projected[0].orphaned);
        assert!(projected[0].external);
        assert!(projected[0].holders.is_empty());
        assert_eq!(projected[1].held, 0);
        assert!(!projected[1].orphaned);
        assert!(!projected[1].external);

        drop(file);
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
        let inherited = guard.file.try_clone().unwrap();
        drop(guard);
        drop(a);
        let host = File::create(&lock_path).unwrap();
        flock(&host, FlockOperation::NonBlockingLockExclusive).unwrap();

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
        let mut inheritor = None;
        let _guard = match mode.as_str() {
            "wait" => None,
            "hold" | "hold-inherit" => {
                let guard = ticket
                    .try_admit(capacity)
                    .unwrap()
                    .expect("helper is the head");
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
        helper.kill();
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
        helper.kill();
        assert_eq!(snapshot(dir.path()).unwrap().pools[0].waiting.len(), 1);
        drop(guard);
        drop(a);
        assert!(
            c.try_admit(1).unwrap().is_some(),
            "queued behind a dead waiter"
        );
        assert_eq!(live_ticket_files(dir.path()), 1);
    }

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
        drop(guard_h1);
        drop(h1);
        assert!(
            waiter_b.try_admit(2).unwrap().is_none(),
            "b jumped a after one slot freed"
        );
        assert!(waiter_a.try_admit(2).unwrap().is_some());
        assert!(waiter_b.try_admit(2).unwrap().is_none());
        drop(guard_h2);
        drop(h2);
        assert!(waiter_b.try_admit(2).unwrap().is_some());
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
        let slot = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .open(slot_path_at(dir.path(), "local", 1))
            .unwrap();
        flock(&slot, FlockOperation::NonBlockingLockExclusive).unwrap();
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
        helper.kill();
        assert!(
            b.try_admit(2).unwrap().is_some(),
            "killed holder's slot stayed held under capacity 2"
        );
    }
}
