//! Authoritative fleet reservations in `<fleet state>/grant-state.json`.
//!
//! Every transaction and lock-scoped read uses the existing fleet
//! `dispatch.lock`, never a grant-specific lock. Pass the same resolved fleet
//! state directory used by dispatch; a caller already holding that lock on
//! this thread may reenter it. Acquire the fleet lock before any project lock,
//! never in reverse order. Read-only projections may use [`load_snapshot`]
//! instead, which takes no lock: saves replace the JSON by rename, so a
//! reader sees either the previous or the next complete state.
//! No environment lookup, admission decision, notification, or Herdr I/O lives
//! here. Callers must finish safety checks before consuming a lane.
//!
//! Schema 1 uses Unix seconds and caller-supplied stable identifiers. Missing
//! state means no grants; corrupt/unsupported state is an error, never zero
//! reservations. Expired entries can await sweep in `active`; use
//! [`GrantState::active_at`] for time-aware projections. Only successful,
//! changed transactions replace the JSON (0600, same-directory staging,
//! fsync, rename, directory fsync). As with `mv_core::atomic`, an error syncing
//! the directory *after* rename has an indeterminate durability outcome.
//!
//! Readers are forward-compatible within a schema version: [`GrantState`] and
//! [`Grant`] ignore unknown fields, so a file written by a newer binary still
//! loads, while an unrecognized `schema_version` is still refused. A field
//! added to either must be optional with `#[serde(default)]` and must never
//! change the meaning of an existing field; a semantic change bumps
//! [`SCHEMA_VERSION`] instead. Unknown fields are not preserved: the next
//! changed transaction rewrites the file from the known fields only. The
//! nested notice records still reject unknown fields.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use mv_config::roles::Role;
use serde::{Deserialize, Serialize};

/// Current on-disk schema; unrecognized versions must not be overwritten.
pub const SCHEMA_VERSION: u32 = 1;
/// Retain the newest terminal grants, ordered by `(finished_at, id)`.
pub const HISTORY_LIMIT: usize = 256;

/// Filesystem, lock, schema, and grant validation failures.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Lock(#[from] mv_core::lock::LockError),
    #[error("invalid grant JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported grant schema version {0}")]
    UnsupportedSchema(u32),
    #[error("invalid grant state: {0}")]
    Invalid(String),
}

/// A grant's persisted lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantStatus {
    Active,
    Exhausted,
    Revoked,
    Expired,
}

/// Notification delivery is separate for activity mail and the Nexus nudge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeChannel {
    Mail,
    Nudge,
}

/// `InFlight` is deliberately not automatically retried after a crash: the
/// external effect may already have happened. Delivery must use the stable
/// [`Grant::notice_key`] as its idempotency key where supported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeStatus {
    #[default]
    Pending,
    InFlight,
    Delivered,
    Failed,
    Skipped,
}

/// One initial delivery and at most one explicit retry after a known failure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoticeAttempt {
    pub attempts: u8,
    pub status: NoticeStatus,
}

/// Independent, durable mail/nudge progress; creation never sends either.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoticeState {
    pub mail: NoticeAttempt,
    pub nudge: NoticeAttempt,
}

/// A reservation, or an immutable capacity record after termination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub project: String,
    pub total_lanes: u32,
    pub consumed_lanes: u32,
    pub remaining_lanes: u32,
    /// Unused lanes released on expiry/revoke, never running workers.
    pub released_unused: u32,
    pub created_at: i64,
    pub expires_at: i64,
    pub finished_at: Option<i64>,
    pub seat: Option<String>,
    pub role: Option<String>,
    pub operator: String,
    /// Callers must redact sensitive text before creating a grant.
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
    pub status: GrantStatus,
    pub notice: NoticeState,
}

impl Grant {
    /// Expiry is exclusive: at exactly `expires_at`, no lane is available.
    pub fn is_active(&self, now: i64) -> bool {
        self.status == GrantStatus::Active && self.expires_at > now && self.remaining_lanes > 0
    }

    /// Stable across notice attempts and independent of grant history order.
    pub fn notice_key(&self) -> String {
        format!("grant:{}", self.id)
    }
}

/// Serialized snapshot. Mutations are only persisted through [`with_locked`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantState {
    pub schema_version: u32,
    pub active: BTreeMap<String, Grant>,
    pub history: Vec<Grant>,
}

impl Default for GrantState {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            active: BTreeMap::new(),
            history: Vec::new(),
        }
    }
}

impl GrantState {
    /// Time-aware active reservations, in stable ID order, without writes.
    pub fn active_at(&self, now: i64) -> impl Iterator<Item = &Grant> {
        self.active
            .values()
            .filter(move |grant| grant.is_active(now))
    }
}

/// Already validated project/seat existence belongs to the caller's config
/// layer. The store checks positive lanes, finite future expiry, required
/// names, ID uniqueness within retained state, and current role spelling.
#[derive(Debug, Clone)]
pub struct NewGrant {
    /// Mint a globally unique ID at the caller; pruned IDs are not tombstoned.
    pub id: String,
    pub project: String,
    pub lanes: u32,
    pub expires_at: i64,
    pub seat: Option<String>,
    pub role: Option<String>,
    pub operator: String,
    pub reason: String,
    pub card: Option<String>,
    pub brief: Option<String>,
}

/// Available only inside a fleet-lock-scoped transaction. Returning an error
/// from the closure rolls back all its in-memory changes, including consume.
/// Do not nest independent transactions on this same store inside a closure.
pub struct LockedGrants {
    state: GrantState,
}

impl LockedGrants {
    /// Inspect reservations/history without exposing mutable raw state.
    pub fn snapshot(&self) -> &GrantState {
        &self.state
    }

    /// Create a reservation without applying fleet or project capacity caps.
    pub fn create(&mut self, request: NewGrant, now: i64) -> Result<Grant, StoreError> {
        if self.find(&request.id).is_some() {
            return Err(invalid("duplicate grant id"));
        }
        if let Some(role) = &request.role {
            Role::from_config_key(role).map_err(|_| invalid("unknown current role"))?;
        }
        let grant = Grant {
            id: request.id,
            project: request.project,
            total_lanes: request.lanes,
            consumed_lanes: 0,
            remaining_lanes: request.lanes,
            released_unused: 0,
            created_at: now,
            expires_at: request.expires_at,
            finished_at: None,
            seat: request.seat,
            role: request.role,
            operator: request.operator,
            reason: request.reason,
            card: request.card,
            brief: request.brief,
            status: GrantStatus::Active,
            notice: NoticeState::default(),
        };
        validate_grant(&grant)?;
        self.state.active.insert(grant.id.clone(), grant.clone());
        Ok(grant)
    }

    /// Consume exactly one lane from the named, unexpired grant if project,
    /// optional required seat, and optional required role all match. The
    /// caller is responsible for admission and launch safety; an error from
    /// the surrounding transaction does not burn the lane.
    pub fn consume(
        &mut self,
        id: &str,
        project: &str,
        seat: Option<&str>,
        role: Option<&str>,
        now: i64,
    ) -> Option<Grant> {
        let grant = self.state.active.get_mut(id)?;
        if !grant.is_active(now)
            || grant.project != project
            || grant
                .seat
                .as_deref()
                .is_some_and(|required| Some(required) != seat)
            || grant
                .role
                .as_deref()
                .is_some_and(|required| Some(required) != role)
        {
            return None;
        }
        grant.consumed_lanes += 1;
        grant.remaining_lanes -= 1;
        if grant.remaining_lanes == 0 {
            return Some(self.finish(id, GrantStatus::Exhausted, now));
        }
        Some(grant.clone())
    }

    /// Release only unused lanes. A grant already due for expiry is recorded
    /// as expired; repeated revoke of a terminal/unknown ID is a no-op.
    pub fn revoke(&mut self, id: &str, now: i64) -> Option<Grant> {
        let grant = self.state.active.get(id)?;
        let status = if grant.expires_at <= now {
            GrantStatus::Expired
        } else {
            GrantStatus::Revoked
        };
        Some(self.finish(id, status, now))
    }

    /// Terminate due grants once; results are in ID order for sweep reports.
    /// For dry-run, filter `snapshot().active` without calling this method.
    pub fn expire(&mut self, now: i64) -> Vec<Grant> {
        let ids: Vec<_> = self
            .state
            .active
            .values()
            .filter(|grant| grant.expires_at <= now)
            .map(|grant| grant.id.clone())
            .collect();
        ids.into_iter()
            .map(|id| self.finish(&id, GrantStatus::Expired, now))
            .collect()
    }

    /// Durably claim an external delivery attempt. Commit this transaction
    /// before sending; complete in a separate transaction. `None` means no
    /// safe attempt remains. A second claim cannot duplicate an in-flight or
    /// successful delivery, including after all grant lanes are consumed.
    pub fn claim_notice(
        &mut self,
        id: &str,
        channel: NoticeChannel,
    ) -> Result<Option<u8>, StoreError> {
        let attempt = self.notice_mut(id, channel)?;
        if !matches!(attempt.status, NoticeStatus::Pending | NoticeStatus::Failed)
            || attempt.attempts >= 2
        {
            return Ok(None);
        }
        attempt.attempts += 1;
        attempt.status = NoticeStatus::InFlight;
        Ok(Some(attempt.attempts))
    }

    /// Finish only the matching claimed attempt. Duplicate/stale completions
    /// return false rather than changing a newer delivery's outcome.
    pub fn complete_notice(
        &mut self,
        id: &str,
        channel: NoticeChannel,
        attempt_number: u8,
        outcome: NoticeStatus,
    ) -> Result<bool, StoreError> {
        if !matches!(
            outcome,
            NoticeStatus::Delivered | NoticeStatus::Failed | NoticeStatus::Skipped
        ) {
            return Err(invalid(
                "notice completion must be delivered, failed, or skipped",
            ));
        }
        let attempt = self.notice_mut(id, channel)?;
        if attempt.status != NoticeStatus::InFlight || attempt.attempts != attempt_number {
            return Ok(false);
        }
        attempt.status = outcome;
        Ok(true)
    }

    /// Take back the matching claimed attempt because nothing was sent, so it
    /// does not count toward the limit in [`Self::claim_notice`]. A stale
    /// release returns false and changes nothing.
    pub fn release_notice(
        &mut self,
        id: &str,
        channel: NoticeChannel,
        attempt_number: u8,
    ) -> Result<bool, StoreError> {
        let attempt = self.notice_mut(id, channel)?;
        if attempt.status != NoticeStatus::InFlight || attempt.attempts != attempt_number {
            return Ok(false);
        }
        attempt.attempts -= 1;
        attempt.status = if attempt.attempts == 0 {
            NoticeStatus::Pending
        } else {
            NoticeStatus::Failed
        };
        Ok(true)
    }

    fn find(&self, id: &str) -> Option<&Grant> {
        self.state
            .active
            .get(id)
            .or_else(|| self.state.history.iter().find(|grant| grant.id == id))
    }

    fn notice_mut(
        &mut self,
        id: &str,
        channel: NoticeChannel,
    ) -> Result<&mut NoticeAttempt, StoreError> {
        let grant = self
            .state
            .active
            .get_mut(id)
            .or_else(|| self.state.history.iter_mut().find(|grant| grant.id == id))
            .ok_or_else(|| invalid("unknown grant id"))?;
        Ok(match channel {
            NoticeChannel::Mail => &mut grant.notice.mail,
            NoticeChannel::Nudge => &mut grant.notice.nudge,
        })
    }

    fn finish(&mut self, id: &str, status: GrantStatus, now: i64) -> Grant {
        let mut grant = self
            .state
            .active
            .remove(id)
            .expect("active grant checked by caller");
        grant.released_unused = grant.remaining_lanes;
        grant.remaining_lanes = 0;
        grant.status = status;
        // A clock stepped back past `created_at` must not fail validation and
        // leave the grant impossible to revoke until the clock catches up.
        grant.finished_at = Some(now.max(grant.created_at));
        self.state.history.push(grant.clone());
        self.state
            .history
            .sort_by(|a, b| (a.finished_at, &a.id).cmp(&(b.finished_at, &b.id)));
        let excess = self.state.history.len().saturating_sub(HISTORY_LIMIT);
        self.state.history.drain(..excess);
        grant
    }
}

/// Rename every active and historical grant belonging to `old` to `new`.
/// Returns the number of grants updated.
pub fn rename_project_in_state(state: &mut GrantState, old: &str, new: &str) -> usize {
    let mut updated = 0;
    for grant in state.active.values_mut() {
        if grant.project == old {
            grant.project = new.to_string();
            updated += 1;
        }
    }
    for grant in &mut state.history {
        if grant.project == old {
            grant.project = new.to_string();
            updated += 1;
        }
    }
    updated
}

/// Validate and serialize `state` into the exact JSON bytes `save` writes.
pub fn serialize_state(state: &GrantState) -> Result<Vec<u8>, StoreError> {
    validate_state(state)?;
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// JSON authority in the caller's resolved fleet runtime state directory.
pub fn store_path(state_dir: &Path) -> PathBuf {
    state_dir.join("grant-state.json")
}

/// The existing dispatch lock, shared by locked reads, grant operations, and
/// admission.
pub fn lock_path(state_dir: &Path) -> PathBuf {
    state_dir.join("dispatch.lock")
}

/// Lock-scoped listing read. Does not expire entries or create/rewrite JSON.
pub fn load(state_dir: &Path) -> Result<GrantState, StoreError> {
    with_locked(state_dir, |store| Ok(store.snapshot().clone()))
}

/// Lock-free read for display projections that must not wait behind a
/// dispatch holding the fleet lock. Saves replace the JSON atomically, so
/// this sees one complete committed state, validated as [`load`] would. It
/// creates nothing — not the state directory, `dispatch.lock`, or the JSON.
/// The snapshot may be stale by the time it is used, so never base a grant
/// mutation or admission decision on it; use [`with_locked`] for those.
pub fn load_snapshot(state_dir: &Path) -> Result<GrantState, StoreError> {
    load_unlocked(&store_path(state_dir))
}

/// Run a transaction under the fleet dispatch lock, atomically saving only on
/// success and only if changed. Keep any enclosing dispatch lock alive until
/// the admission/launch sequence completes. Reentrant locking requires the
/// same resolved directory spelling as that enclosing lock.
pub fn with_locked<T>(
    state_dir: &Path,
    f: impl FnOnce(&mut LockedGrants) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    transact(state_dir, f, save_unlocked)
}

fn transact<T>(
    state_dir: &Path,
    f: impl FnOnce(&mut LockedGrants) -> Result<T, StoreError>,
    save: impl FnOnce(&Path, &GrantState) -> Result<(), StoreError>,
) -> Result<T, StoreError> {
    let _lock = mv_core::lock::acquire_default(&lock_path(state_dir), "fleet")?;
    let path = store_path(state_dir);
    let state = load_unlocked(&path)?;
    let previous = state.clone();
    let mut store = LockedGrants { state };
    let result = f(&mut store)?;
    if store.state != previous {
        validate_state(&store.state)?;
        save(&path, &store.state)?;
    }
    Ok(result)
}

fn load_unlocked(path: &Path) -> Result<GrantState, StoreError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(GrantState::default()),
        Err(error) => return Err(error.into()),
    };
    let state: GrantState = serde_json::from_slice(&bytes)?;
    validate_state(&state)?;
    Ok(state)
}

fn save_unlocked(path: &Path, state: &GrantState) -> Result<(), StoreError> {
    save_staged(path, state, |file, bytes| file.write_all(bytes))
}

// The staging seam lets unit tests exercise a real partial-write failure,
// without process-global environment hooks or changing fleet permissions.
fn save_staged(
    path: &Path,
    state: &GrantState,
    write: impl FnOnce(&mut fs::File, &[u8]) -> io::Result<()>,
) -> Result<(), StoreError> {
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    let dir = path
        .parent()
        .ok_or_else(|| invalid("missing state directory"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut staged = tempfile::NamedTempFile::new_in(dir)?;
        write(staged.as_file_mut(), &bytes)?;
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        staged.as_file().sync_all()?;
        staged.persist(path).map_err(|error| error.error)?;
        mv_core::atomic::fsync_dir(dir)?;
    }
    #[cfg(windows)]
    {
        // Private from its creation, and the rename is written through.
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("missing state file name"))?;
        let folder = mv_core::folder::Folder::open(dir)?;
        let (mut file, staged) = folder.stage()?;
        write(&mut file, &bytes)?;
        file.sync_all()?;
        folder.publish(&staged, name, true)?;
    }
    Ok(())
}

fn invalid(message: &str) -> StoreError {
    StoreError::Invalid(message.to_string())
}

fn validate_grant(grant: &Grant) -> Result<(), StoreError> {
    if !mv_core::id::is_valid_identifier(&grant.id)
        || grant.project.trim().is_empty()
        || grant.operator.trim().is_empty()
        || grant
            .seat
            .as_ref()
            .is_some_and(|seat| seat.trim().is_empty())
        || grant.total_lanes == 0
        || grant.expires_at <= grant.created_at
    {
        return Err(invalid("invalid grant identity, lanes, or expiry"));
    }
    if let Some(role) = &grant.role {
        Role::from_any_config_key(role).map_err(|_| invalid("unknown stored role"))?;
    }
    if grant
        .card
        .as_ref()
        .is_some_and(|card| !mv_core::id::is_valid_identifier(card))
        || grant.brief.as_ref().is_some_and(|brief| {
            brief.trim().is_empty() || brief.bytes().any(|b| matches!(b, 0 | b'\n' | b'\r'))
        })
    {
        return Err(invalid("invalid grant card or brief"));
    }
    let accounted = grant
        .consumed_lanes
        .checked_add(grant.remaining_lanes)
        .and_then(|count| count.checked_add(grant.released_unused));
    if accounted != Some(grant.total_lanes) {
        return Err(invalid("inconsistent grant lane counts"));
    }
    let valid_status = match grant.status {
        GrantStatus::Active => {
            grant.remaining_lanes > 0 && grant.released_unused == 0 && grant.finished_at.is_none()
        }
        GrantStatus::Exhausted => {
            grant.consumed_lanes == grant.total_lanes
                && grant.remaining_lanes == 0
                && grant.released_unused == 0
                && grant.finished_at.is_some()
        }
        GrantStatus::Revoked | GrantStatus::Expired => {
            grant.remaining_lanes == 0 && grant.finished_at.is_some()
        }
    };
    if !valid_status
        || grant
            .finished_at
            .is_some_and(|finished| finished < grant.created_at)
    {
        return Err(invalid("inconsistent grant lifecycle"));
    }
    for attempt in [&grant.notice.mail, &grant.notice.nudge] {
        if attempt.attempts > 2
            || (attempt.status == NoticeStatus::Pending) != (attempt.attempts == 0)
        {
            return Err(invalid("inconsistent notice attempts"));
        }
    }
    Ok(())
}

fn validate_state(state: &GrantState) -> Result<(), StoreError> {
    if state.schema_version != SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema(state.schema_version));
    }
    if state.history.len() > HISTORY_LIMIT {
        return Err(invalid("grant history exceeds limit"));
    }
    let mut ids = BTreeSet::new();
    for (id, grant) in &state.active {
        if id != &grant.id || grant.status != GrantStatus::Active {
            return Err(invalid("invalid active grant entry"));
        }
    }
    for grant in state.active.values().chain(state.history.iter()) {
        validate_grant(grant)?;
        if !ids.insert(&grant.id) {
            return Err(invalid("duplicate grant id"));
        }
    }
    if state
        .history
        .iter()
        .any(|grant| grant.status == GrantStatus::Active)
        || state
            .history
            .windows(2)
            .any(|pair| (pair[0].finished_at, &pair[0].id) > (pair[1].finished_at, &pair[1].id))
    {
        return Err(invalid("invalid terminal grant history"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    fn request(id: &str, lanes: u32) -> NewGrant {
        NewGrant {
            id: id.into(),
            project: "project-a".into(),
            lanes,
            expires_at: 100,
            seat: None,
            role: None,
            operator: "operator".into(),
            reason: "operator reservation".into(),
            card: None,
            brief: None,
        }
    }

    fn create(dir: &Path, id: &str, lanes: u32) -> Grant {
        with_locked(dir, |store| store.create(request(id, lanes), 10)).unwrap()
    }

    #[test]
    fn missing_state_is_empty_and_listing_does_not_create_json() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), GrantState::default());
        assert!(!store_path(dir.path()).exists());
        assert!(lock_path(dir.path()).exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn snapshot_of_missing_state_is_empty_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_snapshot(dir.path()).unwrap(), GrantState::default());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        let absent = dir.path().join("never-dispatched");
        assert_eq!(load_snapshot(&absent).unwrap(), GrantState::default());
        assert!(!absent.exists());
    }

    #[test]
    fn snapshot_does_not_wait_for_a_held_fleet_lock() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 2);
        let (held_tx, held_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let lock = lock_path(dir.path());
        let holder = thread::spawn(move || {
            let _guard = mv_core::lock::acquire_default(&lock, "fleet").unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx
            .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
            .unwrap();
        let started = std::time::Instant::now();
        let state = load_snapshot(dir.path());
        let waited = started.elapsed();
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(state.unwrap().active["g"].remaining_lanes, 2);
        // Half of `LOCK_ACQUIRE_TIMEOUT`: a snapshot that took the held lock
        // would wait the full timeout, while a lock-free read slowed by a
        // loaded host still finishes well inside this.
        assert!(
            waited < mv_core::lock::LOCK_ACQUIRE_TIMEOUT / 2,
            "waited {waited:?}"
        );
    }

    #[test]
    fn corrupt_snapshot_is_an_error_never_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        for text in ["{", "", "null", "{}", "[]"] {
            fs::write(&path, text).unwrap();
            assert!(load_snapshot(dir.path()).is_err(), "{text:?}");
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(load_snapshot(dir.path()).is_err());
        assert!(!lock_path(dir.path()).exists());
    }

    #[test]
    fn corrupt_state_is_an_error_and_cannot_be_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        for text in ["{", "", "null", "{}", "[]"] {
            fs::write(&path, text).unwrap();
            assert!(load(dir.path()).is_err());
            assert!(with_locked(dir.path(), |store| store.create(request("new", 1), 10)).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn schema_and_semantic_corruption_are_rejected_without_writes() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 2);
        let path = store_path(dir.path());
        let good: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for (field, value) in [
            ("remaining_lanes", serde_json::json!(99)),
            ("expires_at", serde_json::json!(5)),
            ("status", serde_json::json!("revoked")),
            ("id", serde_json::json!("another-id")),
            ("role", serde_json::json!("unknown-role")),
        ] {
            let mut corrupt = good.clone();
            corrupt["active"]["g"][field] = value;
            let bytes = serde_json::to_vec(&corrupt).unwrap();
            fs::write(&path, &bytes).unwrap();
            assert!(load(dir.path()).is_err(), "accepted corrupt field {field}");
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        let mut unsupported = good;
        unsupported["schema_version"] = serde_json::json!(SCHEMA_VERSION + 1);
        fs::write(&path, serde_json::to_vec(&unsupported).unwrap()).unwrap();
        assert!(matches!(
            load(dir.path()),
            Err(StoreError::UnsupportedSchema(_))
        ));
    }

    #[test]
    fn io_errors_are_not_an_empty_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(store_path(dir.path())).unwrap();
        assert!(matches!(load(dir.path()), Err(StoreError::Io(_))));
    }

    #[test]
    fn create_round_trips_all_fields_and_rejects_duplicate_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut input = request("grant-1", 3);
        input.seat = Some("seat-a".into());
        input.role = Some("builder".into());
        let grant = with_locked(dir.path(), |store| store.create(input, 10)).unwrap();
        assert_eq!(load(dir.path()).unwrap().active["grant-1"], grant);
        assert_eq!(grant.total_lanes, 3);
        assert_eq!(grant.remaining_lanes, 3);
        assert_eq!(grant.consumed_lanes, 0);
        assert_eq!(grant.released_unused, 0);
        assert_eq!(grant.status, GrantStatus::Active);
        assert_eq!(grant.notice_key(), "grant:grant-1");
        assert!(with_locked(dir.path(), |store| store.create(request("grant-1", 1), 11)).is_err());
        with_locked(dir.path(), |store| {
            store.revoke("grant-1", 11);
            Ok(())
        })
        .unwrap();
        assert!(with_locked(dir.path(), |store| store.create(request("grant-1", 1), 12)).is_err());
    }

    #[test]
    fn new_input_requires_positive_lanes_future_expiry_and_current_roles() {
        let dir = tempfile::tempdir().unwrap();
        let mut invalids = vec![request("zero", 0)];
        let mut past = request("past", 1);
        past.expires_at = 10;
        invalids.push(past);
        let mut legacy = request("legacy", 1);
        legacy.role = Some("fixer".into());
        invalids.push(legacy);
        let mut bad_id = request("../grant", 1);
        bad_id.operator = String::new();
        invalids.push(bad_id);
        for input in invalids {
            assert!(with_locked(dir.path(), |store| store.create(input, 10)).is_err());
        }
        assert!(!store_path(dir.path()).exists());
    }

    #[test]
    fn history_reader_accepts_legacy_roles() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "legacy", 1);
        with_locked(dir.path(), |store| {
            store.revoke("legacy", 20);
            Ok(())
        })
        .unwrap();
        let path = store_path(dir.path());
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["history"][0]["role"] = serde_json::json!("fixer");
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(
            load(dir.path()).unwrap().history[0].role.as_deref(),
            Some("fixer")
        );
    }

    #[test]
    fn consume_requires_matching_project_and_explicit_seat_and_role() {
        let dir = tempfile::tempdir().unwrap();
        let mut input = request("specific", 2);
        input.role = Some("builder".into());
        input.seat = Some("seat-a".into());
        with_locked(dir.path(), |store| store.create(input, 10)).unwrap();
        for (project, seat, role) in [
            ("project-b", Some("seat-a"), Some("builder")),
            ("project-a", None, Some("builder")),
            ("project-a", Some("seat-b"), Some("builder")),
            ("project-a", Some("seat-a"), None),
            ("project-a", Some("seat-a"), Some("scout")),
        ] {
            assert!(with_locked(dir.path(), |store| Ok(
                store.consume("specific", project, seat, role, 20)
            ))
            .unwrap()
            .is_none());
        }
        let used = with_locked(dir.path(), |store| {
            Ok(store.consume("specific", "project-a", Some("seat-a"), Some("builder"), 20))
        })
        .unwrap()
        .unwrap();
        assert_eq!((used.consumed_lanes, used.remaining_lanes), (1, 1));
        let last = with_locked(dir.path(), |store| {
            Ok(store.consume("specific", "project-a", Some("seat-a"), Some("builder"), 21))
        })
        .unwrap()
        .unwrap();
        assert_eq!(last.status, GrantStatus::Exhausted);
        assert_eq!(last.released_unused, 0);
        let state = load(dir.path()).unwrap();
        assert!(state.active.is_empty());
        assert_eq!(state.history, vec![last]);
    }

    #[test]
    fn expiry_boundary_blocks_consumption_and_releases_only_unused_lanes() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 3);
        with_locked(dir.path(), |store| {
            assert!(store.consume("g", "project-a", None, None, 99).is_some());
            Ok(())
        })
        .unwrap();
        let before = fs::read(store_path(dir.path())).unwrap();
        with_locked(dir.path(), |store| {
            assert_eq!(store.snapshot().active_at(99).count(), 1);
            assert_eq!(store.snapshot().active_at(100).count(), 0);
            assert!(store.consume("g", "project-a", None, None, 100).is_none());
            assert!(store.expire(99).is_empty());
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read(store_path(dir.path())).unwrap(), before);
        let expired = with_locked(dir.path(), |store| Ok(store.expire(100))).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].status, GrantStatus::Expired);
        assert_eq!(expired[0].finished_at, Some(100));
        assert_eq!(expired[0].consumed_lanes, 1);
        assert_eq!(expired[0].remaining_lanes, 0);
        assert_eq!(expired[0].released_unused, 2);
        assert!(with_locked(dir.path(), |store| Ok(store.expire(101)))
            .unwrap()
            .is_empty());
        assert_eq!(load(dir.path()).unwrap().history, expired);
    }

    #[test]
    fn revoke_retains_consumed_lanes_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 4);
        let revoked = with_locked(dir.path(), |store| {
            store.consume("g", "project-a", None, None, 20).unwrap();
            Ok(store.revoke("g", 21).unwrap())
        })
        .unwrap();
        assert_eq!(revoked.status, GrantStatus::Revoked);
        assert_eq!(
            (
                revoked.consumed_lanes,
                revoked.remaining_lanes,
                revoked.released_unused
            ),
            (1, 0, 3)
        );
        with_locked(dir.path(), |store| {
            assert!(store.revoke("g", 22).is_none());
            assert!(store.revoke("unknown", 22).is_none());
            assert!(store.consume("g", "project-a", None, None, 22).is_none());
            Ok(())
        })
        .unwrap();
        assert_eq!(load(dir.path()).unwrap().history, vec![revoked]);
    }

    /// Finding A29: `now` before `created_at` made the store refuse to save.
    #[test]
    fn revoke_after_a_backward_clock_step_finishes_at_creation_time() {
        let dir = mv_core::test_support::private_tempdir();
        create(dir.path(), "g", 4);
        let revoked = with_locked(dir.path(), |store| Ok(store.revoke("g", 5).unwrap())).unwrap();
        assert_eq!(revoked.status, GrantStatus::Revoked);
        assert_eq!(revoked.finished_at, Some(revoked.created_at));
        let state = load(dir.path()).unwrap();
        assert!(state.active.is_empty());
        assert_eq!(state.history, std::slice::from_ref(&revoked));
    }

    #[test]
    fn revoke_after_deadline_records_expiry() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 1);
        let terminal = with_locked(dir.path(), |store| Ok(store.revoke("g", 100)))
            .unwrap()
            .unwrap();
        assert_eq!(terminal.status, GrantStatus::Expired);
        assert_eq!(terminal.released_unused, 1);
    }

    #[test]
    fn failed_transaction_does_not_burn_a_lane() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 1);
        let before = fs::read(store_path(dir.path())).unwrap();
        let result: Result<(), StoreError> = with_locked(dir.path(), |store| {
            assert!(store.consume("g", "project-a", None, None, 20).is_some());
            Err(invalid("launch refused"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(store_path(dir.path())).unwrap(), before);
        assert_eq!(load(dir.path()).unwrap().active["g"].remaining_lanes, 1);
    }

    #[test]
    fn concurrent_consumers_cannot_both_obtain_the_last_lane() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "last", 1);
        let (first_loaded_tx, first_loaded_rx) = mpsc::channel();
        let (second_started_tx, second_started_rx) = mpsc::channel();
        let (second_loaded_tx, second_loaded_rx) = mpsc::channel();
        let first_dir = dir.path().to_owned();
        let first = thread::spawn(move || {
            with_locked(&first_dir, |store| {
                first_loaded_tx.send(()).unwrap();
                second_started_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                // With the lock, the second reader cannot enter until this
                // transaction commits. Without it, both snapshots contain
                // the last lane before either consume is allowed to finish.
                let _ = second_loaded_rx.recv_timeout(Duration::from_secs(2));
                Ok(store.consume("last", "project-a", None, None, 20).is_some())
            })
            .unwrap()
        });
        first_loaded_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        let second_dir = dir.path().to_owned();
        let second = thread::spawn(move || {
            second_started_tx.send(()).unwrap();
            with_locked(&second_dir, |store| {
                let _ = second_loaded_tx.send(());
                Ok(store.consume("last", "project-a", None, None, 20).is_some())
            })
            .unwrap()
        });
        let obtained = usize::from(first.join().unwrap()) + usize::from(second.join().unwrap());
        assert_eq!(obtained, 1, "two consumers obtained the last lane");
        let state = load(dir.path()).unwrap();
        assert!(state.active.is_empty());
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].consumed_lanes, 1);
    }

    #[test]
    fn existing_dispatch_lock_is_reentrant_and_no_second_lock_is_created() {
        let dir = tempfile::tempdir().unwrap();
        let _fleet =
            mv_core::lock::acquire_default(&dir.path().join("dispatch.lock"), "fleet").unwrap();
        create(dir.path(), "g", 1);
        assert_eq!(load(dir.path()).unwrap().active.len(), 1);
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, vec!["dispatch.lock", "grant-state.json"]);
    }

    #[test]
    fn partial_staged_write_failure_preserves_previous_state_and_cleans_tempfile() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 1);
        let path = store_path(dir.path());
        let before = fs::read(&path).unwrap();
        let result = transact(
            dir.path(),
            |store| Ok(store.consume("g", "project-a", None, None, 20)),
            |path, state| {
                save_staged(path, state, |file, bytes| {
                    file.write_all(&bytes[..bytes.len() / 2])?;
                    Err(io::Error::other(
                        "injected disk-full error during staged write",
                    ))
                })
            },
        );
        assert!(matches!(result, Err(StoreError::Io(_))));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(load(dir.path()).unwrap().active["g"].remaining_lanes, 1);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        // The same operation can succeed after the transient failure.
        with_locked(dir.path(), |store| {
            Ok(store.consume("g", "project-a", None, None, 20))
        })
        .unwrap()
        .unwrap();
        assert!(load(dir.path()).unwrap().active.is_empty());
    }

    #[test]
    fn replacement_is_whole_file_owner_only_and_listing_preserves_mtime() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 10);
        let path = store_path(dir.path());
        let before = fs::read(&path).unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        load(dir.path()).unwrap();
        with_locked(dir.path(), |store| Ok(store.expire(20))).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        assert_eq!(fs::read(&path).unwrap(), before);
        with_locked(dir.path(), |store| Ok(store.revoke("g", 20))).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_ne!(bytes, before);
        assert_eq!(bytes.last(), Some(&b'\n'));
        let state = load(dir.path()).unwrap();
        let mut expected = serde_json::to_vec_pretty(&state).unwrap();
        expected.push(b'\n');
        assert_eq!(bytes, expected);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        crate::testing::assert_mode(&path, 0o600);
    }

    #[test]
    fn history_is_bounded_and_deterministic_even_with_equal_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        with_locked(dir.path(), |store| {
            for index in (0..HISTORY_LIMIT + 3).rev() {
                let id = format!("g-{index:04}");
                store.create(request(&id, 1), 10)?;
                store.revoke(&id, 20).unwrap();
            }
            Ok(())
        })
        .unwrap();
        let state = load(dir.path()).unwrap();
        assert_eq!(state.history.len(), HISTORY_LIMIT);
        assert_eq!(state.history[0].id, "g-0003");
        assert!(state.history.windows(2).all(|pair| pair[0].id < pair[1].id));
    }

    #[test]
    fn notices_are_durable_independent_and_allow_only_one_safe_retry() {
        let dir = tempfile::tempdir().unwrap();
        let grant = create(dir.path(), "g", 1);
        let key = grant.notice_key();
        let first = with_locked(dir.path(), |store| {
            store.claim_notice("g", NoticeChannel::Mail)
        })
        .unwrap();
        assert_eq!(first, Some(1));
        with_locked(dir.path(), |store| {
            assert_eq!(store.claim_notice("g", NoticeChannel::Mail)?, None);
            // Notice progress survives the reservation becoming terminal.
            store.consume("g", "project-a", None, None, 20).unwrap();
            assert!(store.complete_notice("g", NoticeChannel::Mail, 1, NoticeStatus::Failed)?);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            with_locked(dir.path(), |store| store
                .claim_notice("g", NoticeChannel::Mail))
            .unwrap(),
            Some(2)
        );
        with_locked(dir.path(), |store| {
            assert!(!store.complete_notice(
                "g",
                NoticeChannel::Mail,
                1,
                NoticeStatus::Delivered
            )?);
            assert!(store.complete_notice("g", NoticeChannel::Mail, 2, NoticeStatus::Delivered)?);
            assert!(!store.complete_notice("g", NoticeChannel::Mail, 2, NoticeStatus::Failed)?);
            assert_eq!(store.claim_notice("g", NoticeChannel::Mail)?, None);
            assert_eq!(store.claim_notice("g", NoticeChannel::Nudge)?, Some(1));
            assert!(store.complete_notice("g", NoticeChannel::Nudge, 1, NoticeStatus::Skipped)?);
            assert_eq!(store.claim_notice("g", NoticeChannel::Nudge)?, None);
            Ok(())
        })
        .unwrap();
        let state = load(dir.path()).unwrap();
        let terminal = &state.history[0];
        assert_eq!(terminal.notice_key(), key);
        assert_eq!(terminal.notice.mail.status, NoticeStatus::Delivered);
        assert_eq!(terminal.notice.mail.attempts, 2);
        assert_eq!(terminal.notice.nudge.status, NoticeStatus::Skipped);
    }

    #[test]
    fn a_released_notice_attempt_does_not_count_toward_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 1);
        let claim = || {
            with_locked(dir.path(), |store| {
                store.claim_notice("g", NoticeChannel::Nudge)
            })
            .unwrap()
        };
        let release = |number| {
            with_locked(dir.path(), |store| {
                store.release_notice("g", NoticeChannel::Nudge, number)
            })
            .unwrap()
        };
        for _ in 0..3 {
            assert_eq!(claim(), Some(1));
            assert!(!release(2), "a stale release changes nothing");
            assert!(release(1));
            assert!(!release(1), "nothing is in flight any more");
        }
        assert_eq!(claim(), Some(1));
        with_locked(dir.path(), |store| {
            store.complete_notice("g", NoticeChannel::Nudge, 1, NoticeStatus::Failed)
        })
        .unwrap();
        assert_eq!(claim(), Some(2));
        assert!(release(2));
        // The store is written and read back at each step, so both released
        // states also pass its own validation.
        let nudge = load(dir.path()).unwrap().active["g"].notice.nudge.clone();
        assert_eq!((nudge.status, nudge.attempts), (NoticeStatus::Failed, 1));
        assert_eq!(claim(), Some(2));
    }

    #[test]
    fn notices_do_not_retry_after_two_known_failures_or_ambiguous_delivery() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "g", 1);
        for expected in [1, 2] {
            assert_eq!(
                with_locked(dir.path(), |store| store
                    .claim_notice("g", NoticeChannel::Mail))
                .unwrap(),
                Some(expected)
            );
            with_locked(dir.path(), |store| {
                store.complete_notice("g", NoticeChannel::Mail, expected, NoticeStatus::Failed)
            })
            .unwrap();
        }
        assert_eq!(
            with_locked(dir.path(), |store| store
                .claim_notice("g", NoticeChannel::Mail))
            .unwrap(),
            None
        );
        with_locked(dir.path(), |store| {
            store.claim_notice("g", NoticeChannel::Nudge)
        })
        .unwrap();
        assert_eq!(
            with_locked(dir.path(), |store| store
                .claim_notice("g", NoticeChannel::Nudge))
            .unwrap(),
            None
        );
        assert!(with_locked(dir.path(), |store| store
            .claim_notice("unknown", NoticeChannel::Mail))
        .is_err());
    }

    #[test]
    fn old_grant_state_without_card_or_brief_still_loads_and_new_fields_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        // Exact schema v1 payload from before `card` and `brief` existed.
        let legacy = serde_json::json!({
            "schema_version": 1,
            "active": {
                "20261206-grant-aaaaaa": {
                    "id": "20261206-grant-aaaaaa",
                    "project": "project-a",
                    "total_lanes": 1,
                    "consumed_lanes": 0,
                    "remaining_lanes": 1,
                    "released_unused": 0,
                    "created_at": 10,
                    "expires_at": 100,
                    "finished_at": null,
                    "seat": null,
                    "role": null,
                    "operator": "operator",
                    "reason": "operator grant",
                    "status": "active",
                    "notice": {
                        "mail": { "attempts": 0, "status": "pending" },
                        "nudge": { "attempts": 0, "status": "pending" }
                    }
                }
            },
            "history": [
                {
                    "id": "20261206-grant-bbbbbb",
                    "project": "project-a",
                    "total_lanes": 1,
                    "consumed_lanes": 0,
                    "remaining_lanes": 0,
                    "released_unused": 1,
                    "created_at": 10,
                    "expires_at": 100,
                    "finished_at": 50,
                    "seat": null,
                    "role": null,
                    "operator": "operator",
                    "reason": "operator grant",
                    "status": "revoked",
                    "notice": {
                        "mail": { "attempts": 1, "status": "delivered" },
                        "nudge": { "attempts": 1, "status": "delivered" }
                    }
                }
            ]
        });
        fs::write(&path, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();

        let loaded = load(dir.path()).unwrap();
        assert_eq!(loaded, load_snapshot(dir.path()).unwrap());
        let active = &loaded.active["20261206-grant-aaaaaa"];
        assert_eq!(active.card, None);
        assert_eq!(active.brief, None);
        assert_eq!(loaded.history[0].card, None);
        assert_eq!(loaded.history[0].brief, None);

        // Creating a new grant with card and brief persists and round-trips both,
        // while grants without them omit the optional keys on disk.
        let mut with_target = request("20261206-grant-cccccc", 1);
        with_target.card = Some("20261206-b-123456".into());
        with_target.brief = Some("docs/briefs/job.md".into());
        let created = with_locked(dir.path(), |store| store.create(with_target, 10)).unwrap();
        let raw_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(raw_json["active"]["20261206-grant-aaaaaa"]
            .get("card")
            .is_none());
        assert!(raw_json["active"]["20261206-grant-aaaaaa"]
            .get("brief")
            .is_none());
        assert_eq!(
            raw_json["active"]["20261206-grant-cccccc"]["card"],
            serde_json::json!("20261206-b-123456")
        );
        assert_eq!(
            raw_json["active"]["20261206-grant-cccccc"]["brief"],
            serde_json::json!("docs/briefs/job.md")
        );
        let reloaded = load(dir.path()).unwrap();
        assert_eq!(reloaded.active["20261206-grant-cccccc"], created);
        assert_eq!(
            reloaded.active["20261206-grant-cccccc"].card.as_deref(),
            Some("20261206-b-123456")
        );
        assert_eq!(
            reloaded.active["20261206-grant-cccccc"].brief.as_deref(),
            Some("docs/briefs/job.md")
        );

        // Invalid card or brief values are rejected before writing.
        let mut bad_card = request("20261206-grant-ddddde", 1);
        bad_card.card = Some("../bad".into());
        assert!(with_locked(dir.path(), |store| store.create(bad_card, 10)).is_err());

        let mut bad_brief = request("20261206-grant-dddddf", 1);
        bad_brief.brief = Some("line1\nline2".into());
        assert!(with_locked(dir.path(), |store| store.create(bad_brief, 10)).is_err());
    }

    #[test]
    fn unknown_grant_and_top_level_fields_load_and_round_trip_but_new_schema_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        let mut with_target = request("g", 2);
        with_target.card = Some("20261206-b-123456".into());
        with_target.brief = Some("docs/briefs/job.md".into());
        let created = with_locked(dir.path(), |store| store.create(with_target, 10)).unwrap();
        let known: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();

        // A newer binary's schema v1 file with fields this binary does not know.
        let mut newer = known.clone();
        newer["future_top_level"] = serde_json::json!({ "nested": [1, 2] });
        newer["active"]["g"]["future_grant_field"] = serde_json::json!("value");
        let bytes = serde_json::to_vec(&newer).unwrap();
        fs::write(&path, &bytes).unwrap();

        let loaded = load(dir.path()).unwrap();
        assert_eq!(loaded, load_snapshot(dir.path()).unwrap());
        assert_eq!(loaded.active["g"], created);
        assert_eq!(
            loaded.active["g"].card.as_deref(),
            Some("20261206-b-123456")
        );
        assert_eq!(
            loaded.active["g"].brief.as_deref(),
            Some("docs/briefs/job.md")
        );
        // An unchanged read leaves the newer file untouched.
        assert_eq!(fs::read(&path).unwrap(), bytes);

        // A changed transaction succeeds and rewrites only the known fields:
        // unknown fields are deliberately dropped on write.
        with_locked(dir.path(), |store| {
            Ok(store.consume("g", "project-a", None, None, 11))
        })
        .unwrap()
        .unwrap();
        let rewritten: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(rewritten.get("future_top_level").is_none());
        assert!(rewritten["active"]["g"].get("future_grant_field").is_none());
        assert_eq!(
            rewritten["active"]["g"]["card"],
            known["active"]["g"]["card"]
        );
        assert_eq!(
            rewritten["active"]["g"]["brief"],
            known["active"]["g"]["brief"]
        );
        let reloaded = load(dir.path()).unwrap();
        assert_eq!(reloaded.active["g"].consumed_lanes, 1);
        assert_eq!(reloaded.active["g"].card, created.card);
        assert_eq!(reloaded.active["g"].brief, created.brief);

        // An unrecognized schema version is still refused and never rewritten.
        let mut unsupported = newer;
        unsupported["schema_version"] = serde_json::json!(2);
        let bytes = serde_json::to_vec(&unsupported).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            load(dir.path()),
            Err(StoreError::UnsupportedSchema(2))
        ));
        assert!(matches!(
            load_snapshot(dir.path()),
            Err(StoreError::UnsupportedSchema(2))
        ));
        assert!(with_locked(dir.path(), |store| Ok(store.revoke("g", 12))).is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
