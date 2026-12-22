//! Durable fleet lifecycle manifest (`<state_dir>/lifecycle/upgrade-resume.json`),
//! its sibling advisory lock, and strict schema/reference validation.
//!
//! This module owns only the on-disk contract for cross-project upgrade prep
//! and resume — no CLI orchestration, no Herdr calls, and no passdown prompts.
//! Every write is validated, serialized deterministically (pretty JSON with
//! fixed struct field order, `BTreeMap` keys, and a trailing newline), and
//! committed atomically via same-directory temp file, fsync, mode `0600`,
//! rename, and parent-directory fsync ([`mv_core::atomic::write_atomic`]).
//!
//! Unlike fail-open diagnostic stores (`breaker_store`, `seatstate_store`),
//! reads here **fail closed**: corrupt or truncated JSON, unknown schema
//! versions, mismatched `state_dir` or project paths, symlinked manifest
//! entries, and broken project/ask/queue references all return typed errors
//! so a caller can never resume a different fleet or treat partial state as
//! safe.
//!
//! Within one schema version, readers tolerate additive fields and retain
//! unknown enum strings as explicit unknown states. Orchestration must keep
//! projects untouched rather than close or recover them in an unknown state.
//! Breaking changes require a schema version bump; older readers refuse newer
//! versions with an unsupported-version error. Unknown fields are ignored and
//! dropped by an older rewrite. This is acceptable because prep produces the
//! manifest for resume to consume, not a shared extensible store to maintain.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use mv_config::roles::Role;
use mv_core::atomic::{fsync_dir, write_atomic};
use mv_core::id::is_valid_identifier;
use mv_core::lock::{self, LockError, LockGuard, LOCK_ACQUIRE_TIMEOUT};
use mv_core::secure_open::open_regular;
use mv_core::time::parse_flexible;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Subdirectory under the fleet state dir (`HERDR_PLUGIN_STATE_DIR` /
/// `MULTIVERSE_STATE_DIR`) that holds lifecycle manifests and locks.
pub const LIFECYCLE_DIR_NAME: &str = "lifecycle";

/// Canonical manifest filename inside [`LIFECYCLE_DIR_NAME`].
pub const MANIFEST_FILENAME: &str = "upgrade-resume.json";

/// Sibling advisory lock file guarding manifest reads/writes and lifecycle
/// orchestration spans.
pub const LOCK_FILENAME: &str = "upgrade-resume.lock";

/// Supported schema version for [`LifecycleManifest`]. Readers refuse any
/// other version rather than guessing at forward/backward compatibility.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Fixed `kind` discriminator for upgrade-resume manifests.
pub const MANIFEST_KIND: &str = "upgrade-resume";

/// Directory under `state_dir` holding lifecycle state:
/// `<state_dir>/lifecycle`.
pub fn lifecycle_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(LIFECYCLE_DIR_NAME)
}

/// On-disk path of the upgrade-resume manifest:
/// `<state_dir>/lifecycle/upgrade-resume.json`.
pub fn manifest_path(state_dir: &Path) -> PathBuf {
    lifecycle_dir(state_dir).join(MANIFEST_FILENAME)
}

/// On-disk path of the lifecycle lock:
/// `<state_dir>/lifecycle/upgrade-resume.lock`.
pub fn lock_path(state_dir: &Path) -> PathBuf {
    lifecycle_dir(state_dir).join(LOCK_FILENAME)
}

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

/// Lifecycle state of an upgrade-resume manifest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManifestState {
    /// Prep is in progress (projects are wrapping/rescuing/closing).
    Preparing,
    /// All required projects are wrapped, rescued, and closed; safe to shut down.
    Ready,
    /// Resume is actively reopening projects and replaying recorded references.
    Resuming,
    /// Prep or resume encountered an error; manifest is retained for retry.
    Failed,
    /// Resume completed and cleared the prep-owned halt.
    Consumed,
    /// State introduced by a newer writer; never authorizes lifecycle actions.
    #[serde(untagged)]
    Unknown(String),
}

impl ManifestState {
    /// Wire string representation of this state.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Preparing => "preparing",
            Self::Ready => "ready",
            Self::Resuming => "resuming",
            Self::Failed => "failed",
            Self::Consumed => "consumed",
            Self::Unknown(value) => value,
        }
    }

    /// Whether this manifest has finished its lifecycle and is no longer active.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Consumed)
    }
}

impl fmt::Display for ManifestState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ManifestState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "preparing" => Ok(Self::Preparing),
            "ready" => Ok(Self::Ready),
            "resuming" => Ok(Self::Resuming),
            "failed" => Ok(Self::Failed),
            "consumed" => Ok(Self::Consumed),
            other => Err(format!(
                "unknown manifest state {other:?}; expected one of: preparing, ready, resuming, failed, consumed"
            )),
        }
    }
}

/// Recorded state of a project's `.multiverse/passdown.state` sidecar.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PassdownState {
    /// No sidecar present.
    None,
    /// Fleet wrap initiated; waiting for the Nexus to write `wrapped`.
    Pending,
    /// Fleet wrap finished and `PASSDOWN.md` written.
    Wrapped,
    /// BRING-UP completed after resume.
    Up,
    /// Quota park initiated.
    QuotaPending,
    /// Quota park wrapped.
    QuotaWrapped,
    /// Sidecar state introduced by a newer writer; keep the project untouched.
    #[serde(untagged)]
    Unknown(String),
}

impl PassdownState {
    /// Wire string representation matching `.multiverse/passdown.state`.
    pub fn as_str(&self) -> &str {
        match self {
            Self::None => "none",
            Self::Pending => "pending",
            Self::Wrapped => "wrapped",
            Self::Up => "up",
            Self::QuotaPending => "quota-pending",
            Self::QuotaWrapped => "quota-wrapped",
            Self::Unknown(value) => value,
        }
    }
}

impl fmt::Display for PassdownState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Fleet-level capacity and halt ownership metadata recorded at prep time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetSnapshot {
    /// Configured fleet concurrency cap (`max_concurrent`).
    pub max_concurrent: u32,
    /// Optional per-seat cap snapshot for diagnostics, sorted by seat name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub seat_caps: BTreeMap<String, u32>,
    /// Exact halt reason written by upgrade-prep (required when
    /// `halt_owned_by_prep` is `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halt_reason: Option<String>,
    /// Whether upgrade-prep owns the fleet halt and resume may clear it.
    pub halt_owned_by_prep: bool,
    /// Optional ownership token bound to the prep-owned halt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub halt_owner_token: Option<String>,
}

/// Reference to a project's passdown sidecar state and document path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassdownRef {
    /// Sidecar state observed for this project.
    pub state: PassdownState,
    /// Project-relative path to the passdown document (e.g. `.multiverse/PASSDOWN.md`).
    pub path: String,
}

/// Reference to a backlog card annotation recorded as a restart note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartNoteRef {
    /// Backlog card identifier (e.g. `20261204-b-4fcc7b`).
    pub card: String,
    /// Non-empty restart note text or summary linked to `card`.
    pub annotation: String,
}

/// Reference to an open activity ask held by a project's routing log.
///
/// Message bodies remain in each project's `.multiverse/routing.log`; the
/// manifest records only the `(holder, asker, seq)` coordinate for idempotent
/// replay on resume.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAskRef {
    /// Project holding the ask in its own routing log (must match the
    /// enclosing project's `name`).
    pub holder: String,
    /// Project that originated the ask.
    pub asker: String,
    /// 1-based sequence number in `holder`'s routing log.
    pub seq: u64,
}

/// Unread inbox sequence range recorded for a project at prep time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMailRange {
    /// Last-read inbox cursor (0 if nothing read yet).
    pub cursor: u64,
    /// Highest sequence number present at snapshot time (`>= cursor`).
    pub high_water: u64,
}

/// Opt-in production stack stop/backup state for one project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProdStopState {
    /// Whether this project explicitly opted in to stopping its production stack.
    pub requested: bool,
    /// Whether the project's pre-stop backup was verified before stopping.
    pub backup_verified: bool,
    /// Whether the project's production stack was stopped (requires both
    /// `requested` and `backup_verified`).
    pub stopped: bool,
}

/// Project-local operator opt-in. Missing means production stays running.
pub const PROD_STOP_REQUEST_FILE: &str = ".multiverse/upgrade-prod-stop.json";

/// Nexus-written backup/stop receipt for the current prep attempt.
pub const PROD_STOP_RECEIPT_FILE: &str = ".multiverse/upgrade-prod-result.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProdStopRequest {
    requested: bool,
}

/// Evidence reported by the Nexus, bound to one manifest preparation attempt.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProdStopReceipt {
    /// Manifest creation timestamp supplied by the wrap prompt.
    pub attempt: String,
    /// True only after the backup was verified and recorded before stopping.
    pub backup_verified: bool,
    /// True only after a non-destructive compose down completed successfully.
    pub stopped: bool,
}

fn read_prod_json<T: serde::de::DeserializeOwned>(
    repository: &Path,
    relative: &str,
) -> io::Result<Option<T>> {
    let reader = match open_regular(repository, Path::new(relative), "production stop record") {
        Ok(reader) => reader,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_reader(reader)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// Read an explicit operator request without inferring it from PASSDOWN prose.
pub fn prod_stop_requested(repository: &Path) -> io::Result<bool> {
    Ok(
        read_prod_json::<ProdStopRequest>(repository, PROD_STOP_REQUEST_FILE)?
            .is_some_and(|request| request.requested),
    )
}

/// Require a current, successful backup/stop receipt before claiming readiness.
/// The CLI never runs project-specific backup or compose commands itself.
pub fn confirmed_prod_stop(repository: &Path, attempt: &str) -> io::Result<ProdStopState> {
    let receipt = read_prod_json::<ProdStopReceipt>(repository, PROD_STOP_RECEIPT_FILE)?
        .ok_or_else(|| io::Error::other("missing production backup/stop receipt"))?;
    if receipt.attempt != attempt || !receipt.backup_verified || !receipt.stopped {
        return Err(io::Error::other(
            "production backup/stop not confirmed for this prep attempt",
        ));
    }
    Ok(ProdStopState {
        requested: true,
        backup_verified: true,
        stopped: true,
    })
}

/// Per-lane artifact rescue outcome recorded before closing a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneRescueReport {
    /// Lane task identifier (unique within a project's `rescue_reports`).
    pub lane: String,
    /// Project-relative paths of artifacts copied into the project `.multiverse/`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copied: Vec<String>,
    /// Project-relative paths of regenerable caches skipped during rescue.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    /// Rescue error or conflict recorded for this lane, if rescue did not succeed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Per-project lifecycle snapshot inside [`LifecycleManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSnapshot {
    /// Configured project identifier (unique within the manifest).
    pub name: String,
    /// Historical names of this project (`[projects.<name>].previous_names`),
    /// so upgrade recovery opens its append-only routing log with the same
    /// aliases every other history reader uses. Defaults to empty, and is
    /// omitted when empty, so manifests and recovery sidecars written before
    /// this field existed still load and unrenamed projects stay
    /// byte-identical.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_names: Vec<String>,
    /// Absolute path to the project root (unique within the manifest).
    pub path: String,
    /// Whether this entry is the fleet hub (at most one per manifest).
    pub hub: bool,
    /// Whether the project's workspace was open when prep started.
    pub was_open: bool,
    /// Deterministic close order (hub closes last).
    pub close_order: u32,
    /// Ordered next-step notes captured from the Nexus wrap/PASSDOWN.
    #[serde(default)]
    pub next_steps: Vec<String>,
    /// Passdown sidecar state and relative path.
    pub passdown: PassdownRef,
    /// Backlog card restart-note references.
    #[serde(default)]
    pub restart_notes: Vec<RestartNoteRef>,
    /// Open ask references held by this project.
    #[serde(default)]
    pub pending_asks: Vec<PendingAskRef>,
    /// Recorded unread mail cursor range, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_mail: Option<PendingMailRange>,
    /// Opt-in production stack stop state.
    pub prod_stop: ProdStopState,
    /// Named failure reason if prep or resume failed for this project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// Per-lane artifact rescue reports captured before closing this project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rescue_reports: Vec<LaneRescueReport>,
    /// Lane artifact rescue conflicts retained for operator/retry visibility.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rescue_conflicts: Vec<String>,
}

/// Waiting dispatch-queue ticket metadata captured at upgrade-prep.
/// Never carries the frozen brief body; tickets stay on disk through an
/// upgrade and resume only verifies they are still present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchQueueEntry {
    /// Task identifier for the queued dispatch.
    pub task_id: String,
    /// Target project name.
    pub project: String,
    /// Current role config key (e.g. `builder`, `seer`, `scout`).
    pub role: String,
    /// On-disk ticket sequence number (1-based, from the ticket file name).
    pub seq: u64,
    /// RFC 3339 timestamp when the ticket was enqueued.
    pub enqueued_at: String,
    /// Frozen seat names, in chain order, when the ticket recorded any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seat_chain: Vec<String>,
}

/// Durable heavy-slot admission queue entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeavySlotQueueEntry {
    /// Unique identifier for this queued dispatch request.
    pub request_id: String,
    /// Target project name (must match a project in the manifest).
    pub project: String,
    /// Task identifier for the queued dispatch.
    pub task_id: String,
    /// Current role config key (e.g. `builder`, `seer`, `scout`).
    pub role: String,
    /// RFC 3339 timestamp when the request was queued.
    pub queued_at: String,
    /// Optional RFC 3339 expiration deadline (`>= queued_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<String>,
}

/// Schema-versioned upgrade-resume manifest stored under
/// `<state_dir>/lifecycle/upgrade-resume.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleManifest {
    /// Schema version (must equal [`MANIFEST_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Manifest kind discriminator (must equal [`MANIFEST_KIND`]).
    pub kind: String,
    /// Current lifecycle state (`preparing`, `ready`, `resuming`, `failed`, `consumed`).
    pub state: ManifestState,
    /// Absolute fleet state directory this manifest belongs to.
    pub state_dir: String,
    /// RFC 3339 timestamp when prep created the manifest.
    pub created_at: String,
    /// Optional RFC 3339 timestamp of the latest update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// Optional RFC 3339 prep deadline (`>= created_at`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_at: Option<String>,
    /// Absolute path to the fleet `config.toml` that produced this manifest.
    pub config_path: String,
    /// Fleet-wide cap and halt ownership snapshot.
    pub fleet: FleetSnapshot,
    /// Selected/open projects included in this lifecycle event.
    pub projects: Vec<ProjectSnapshot>,
    /// Whether durable heavy-slot queue restoration is supported. When `false`,
    /// `heavy_slot_queue` must be empty.
    pub queue_supported: bool,
    /// Queued heavy-slot requests to restore on resume.
    pub heavy_slot_queue: Vec<HeavySlotQueueEntry>,
    /// Whether dispatch-queue ticket metadata was snapshotted. When `false`,
    /// `dispatch_queue` must be empty. Older manifests omit this key.
    #[serde(default, skip_serializing_if = "is_false")]
    pub dispatch_queue_supported: bool,
    /// Waiting dispatch-queue tickets (metadata only, never the brief body)
    /// recorded at upgrade-prep. Tickets stay on disk through an upgrade.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatch_queue: Vec<DispatchQueueEntry>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl LifecycleManifest {
    /// Build a new v1 manifest in [`ManifestState::Preparing`].
    pub fn new_preparing(
        state_dir: impl Into<String>,
        config_path: impl Into<String>,
        created_at: impl Into<String>,
        fleet: FleetSnapshot,
    ) -> Self {
        Self {
            schema_version: MANIFEST_SCHEMA_VERSION,
            kind: MANIFEST_KIND.to_string(),
            state: ManifestState::Preparing,
            state_dir: state_dir.into(),
            created_at: created_at.into(),
            updated_at: None,
            deadline_at: None,
            config_path: config_path.into(),
            fleet,
            projects: Vec::new(),
            queue_supported: false,
            heavy_slot_queue: Vec::new(),
            dispatch_queue_supported: false,
            dispatch_queue: Vec::new(),
        }
    }

    /// Validate schema version, kind, timestamps, fleet fields, state
    /// invariants, and all project/ask/mail/restart-note/queue references.
    pub fn validate(&self) -> Result<(), LifecycleManifestError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(LifecycleManifestError::UnsupportedSchemaVersion {
                found: u64::from(self.schema_version),
                supported: MANIFEST_SCHEMA_VERSION,
            });
        }
        if self.kind != MANIFEST_KIND {
            return Err(LifecycleManifestError::UnsupportedKind {
                found: self.kind.clone(),
                expected: MANIFEST_KIND.to_string(),
            });
        }

        validate_absolute_path("state_dir", &self.state_dir)?;
        validate_absolute_path("config_path", &self.config_path)?;

        let created_at = parse_timestamp("created_at", &self.created_at)?;
        if let Some(updated_at) = self.updated_at.as_deref() {
            parse_timestamp("updated_at", updated_at)?;
        }
        if let Some(deadline_at) = self.deadline_at.as_deref() {
            let deadline = parse_timestamp("deadline_at", deadline_at)?;
            if deadline < created_at {
                return Err(LifecycleManifestError::InvalidField {
                    field: "deadline_at".to_string(),
                    reason: "deadline precedes created_at".to_string(),
                });
            }
        }

        self.validate_fleet()?;
        let project_names = self.validate_projects()?;
        self.validate_queue(&project_names)?;
        self.validate_dispatch_queue()?;

        if self.state == ManifestState::Ready {
            for project in &self.projects {
                if let Some(failure) = project.failure.as_deref() {
                    return Err(LifecycleManifestError::InvalidManifestState {
                        state: self.state.clone(),
                        reason: format!(
                            "project {:?} still carries a failure ({failure:?})",
                            project.name
                        ),
                    });
                }
                if !project.rescue_conflicts.is_empty() {
                    return Err(LifecycleManifestError::InvalidManifestState {
                        state: self.state.clone(),
                        reason: format!(
                            "project {:?} still has {} rescue conflict(s)",
                            project.name,
                            project.rescue_conflicts.len()
                        ),
                    });
                }
                if let Some(failed_lane) = project
                    .rescue_reports
                    .iter()
                    .find(|report| report.error.is_some())
                {
                    return Err(LifecycleManifestError::InvalidManifestState {
                        state: self.state.clone(),
                        reason: format!(
                            "project {:?} lane {:?} still carries a rescue error ({:?})",
                            project.name,
                            failed_lane.lane,
                            failed_lane.error.as_deref().unwrap_or("")
                        ),
                    });
                }
            }
        }

        Ok(())
    }

    /// Run [`Self::validate`] and verify that `self.state_dir` resolves to the
    /// same fleet state directory as `expected_state_dir`.
    pub fn validate_for_state_dir(
        &self,
        expected_state_dir: &Path,
    ) -> Result<(), LifecycleManifestError> {
        self.validate()?;
        let recorded = resolve_best_effort(Path::new(&self.state_dir));
        let expected = resolve_abs_best_effort(expected_state_dir);
        if recorded != expected {
            return Err(LifecycleManifestError::StateDirMismatch {
                recorded: PathBuf::from(&self.state_dir),
                expected: expected_state_dir.to_path_buf(),
            });
        }
        Ok(())
    }

    /// Verify that every project recorded in this manifest exists in
    /// `expected_projects` and that its recorded path resolves to the same
    /// directory.
    ///
    /// Extra projects present in `expected_projects` that were not recorded in
    /// the manifest are ignored (only open/selected projects are written at
    /// prep time).
    pub fn verify_project_paths<P: AsRef<Path>>(
        &self,
        expected_projects: &BTreeMap<String, P>,
    ) -> Result<(), LifecycleManifestError> {
        for project in &self.projects {
            let Some(expected_path) = expected_projects.get(&project.name) else {
                return Err(LifecycleManifestError::UnknownProject {
                    project: project.name.clone(),
                });
            };
            let recorded = resolve_best_effort(Path::new(&project.path));
            let expected = resolve_abs_best_effort(expected_path.as_ref());
            if recorded != expected {
                return Err(LifecycleManifestError::ProjectPathMismatch {
                    project: project.name.clone(),
                    recorded: PathBuf::from(&project.path),
                    expected: expected_path.as_ref().to_path_buf(),
                });
            }
        }
        Ok(())
    }

    fn validate_fleet(&self) -> Result<(), LifecycleManifestError> {
        for (seat, cap) in &self.fleet.seat_caps {
            if !is_valid_identifier(seat) {
                return Err(LifecycleManifestError::InvalidField {
                    field: format!("fleet.seat_caps[{seat:?}]"),
                    reason: "seat name is not a valid identifier".to_string(),
                });
            }
            if *cap == 0 {
                return Err(LifecycleManifestError::InvalidField {
                    field: format!("fleet.seat_caps[{seat:?}]"),
                    reason: "seat cap must be >= 1".to_string(),
                });
            }
        }
        if let Some(reason) = self.fleet.halt_reason.as_deref() {
            validate_non_empty_text("fleet.halt_reason", reason)?;
        }
        if self.fleet.halt_owned_by_prep && self.fleet.halt_reason.is_none() {
            return Err(LifecycleManifestError::InvalidField {
                field: "fleet.halt_reason".to_string(),
                reason: "required when fleet.halt_owned_by_prep is true".to_string(),
            });
        }
        if let Some(token) = self.fleet.halt_owner_token.as_deref() {
            if !is_valid_identifier(token) {
                return Err(LifecycleManifestError::InvalidField {
                    field: "fleet.halt_owner_token".to_string(),
                    reason: format!("{token:?} is not a valid identifier"),
                });
            }
        }
        Ok(())
    }

    fn validate_projects(&self) -> Result<HashSet<&str>, LifecycleManifestError> {
        let mut seen_names: HashSet<&str> = HashSet::with_capacity(self.projects.len());
        let mut seen_paths: HashSet<PathBuf> = HashSet::with_capacity(self.projects.len());
        let mut hub_count = 0usize;

        for project in &self.projects {
            if !is_valid_identifier(&project.name) {
                return Err(LifecycleManifestError::InvalidProjectReference {
                    project: project.name.clone(),
                    reason: "project name is not a valid identifier".to_string(),
                });
            }
            if !seen_names.insert(project.name.as_str()) {
                return Err(LifecycleManifestError::DuplicateProject {
                    project: project.name.clone(),
                });
            }

            validate_absolute_path(&format!("projects[{}].path", project.name), &project.path)?;
            let resolved_path = resolve_best_effort(Path::new(&project.path));
            if !seen_paths.insert(resolved_path) {
                return Err(LifecycleManifestError::DuplicateProjectPath {
                    project: project.name.clone(),
                    path: PathBuf::from(&project.path),
                });
            }

            if project.hub {
                hub_count += 1;
                if hub_count > 1 {
                    return Err(LifecycleManifestError::MultipleHubs);
                }
            }

            validate_relative_contained_path(
                &format!("projects[{}].passdown.path", project.name),
                &project.passdown.path,
            )?;

            for (idx, step) in project.next_steps.iter().enumerate() {
                validate_non_empty_text(
                    &format!("projects[{}].next_steps[{idx}]", project.name),
                    step,
                )?;
            }

            for (idx, note) in project.restart_notes.iter().enumerate() {
                if !is_valid_identifier(&note.card) {
                    return Err(LifecycleManifestError::InvalidProjectReference {
                        project: project.name.clone(),
                        reason: format!(
                            "restart_notes[{idx}].card {:?} is not a valid identifier",
                            note.card
                        ),
                    });
                }
                validate_non_empty_text(
                    &format!("projects[{}].restart_notes[{idx}].annotation", project.name),
                    &note.annotation,
                )?;
            }

            for alias in &project.previous_names {
                if !is_valid_identifier(alias) || alias == &project.name {
                    return Err(LifecycleManifestError::InvalidField {
                        field: format!("projects[{}].previous_names", project.name),
                        reason: format!("{alias:?} is not a valid alias"),
                    });
                }
            }

            let mut seen_ask_seqs: HashSet<u64> =
                HashSet::with_capacity(project.pending_asks.len());
            for ask in &project.pending_asks {
                if !is_valid_identifier(&ask.holder) {
                    return Err(LifecycleManifestError::InvalidAskReference {
                        project: project.name.clone(),
                        reason: format!("holder {:?} is not a valid identifier", ask.holder),
                    });
                }
                if ask.holder != project.name {
                    return Err(LifecycleManifestError::InvalidAskReference {
                        project: project.name.clone(),
                        reason: format!(
                            "holder {:?} does not match enclosing project {:?}",
                            ask.holder, project.name
                        ),
                    });
                }
                if !is_valid_identifier(&ask.asker) {
                    return Err(LifecycleManifestError::InvalidAskReference {
                        project: project.name.clone(),
                        reason: format!("asker {:?} is not a valid identifier", ask.asker),
                    });
                }
                if ask.seq == 0 {
                    return Err(LifecycleManifestError::InvalidAskReference {
                        project: project.name.clone(),
                        reason: "ask sequence number must be >= 1".to_string(),
                    });
                }
                if !seen_ask_seqs.insert(ask.seq) {
                    return Err(LifecycleManifestError::DuplicateAskReference {
                        project: project.name.clone(),
                        seq: ask.seq,
                    });
                }
            }

            if let Some(mail) = project.pending_mail {
                if mail.cursor > mail.high_water {
                    return Err(LifecycleManifestError::InvalidMailRange {
                        project: project.name.clone(),
                        cursor: mail.cursor,
                        high_water: mail.high_water,
                    });
                }
            }

            if project.prod_stop.stopped
                && (!project.prod_stop.requested || !project.prod_stop.backup_verified)
            {
                return Err(LifecycleManifestError::InvalidProdStopState {
                    project: project.name.clone(),
                    reason:
                        "prod_stop.stopped requires both requested=true and backup_verified=true"
                            .to_string(),
                });
            }

            if let Some(failure) = project.failure.as_deref() {
                validate_non_empty_text(&format!("projects[{}].failure", project.name), failure)?;
            }

            let mut seen_rescue_lanes: HashSet<&str> =
                HashSet::with_capacity(project.rescue_reports.len());
            for (idx, report) in project.rescue_reports.iter().enumerate() {
                if !is_valid_identifier(&report.lane) {
                    return Err(LifecycleManifestError::InvalidProjectReference {
                        project: project.name.clone(),
                        reason: format!(
                            "rescue_reports[{idx}].lane {:?} is not a valid identifier",
                            report.lane
                        ),
                    });
                }
                if !seen_rescue_lanes.insert(report.lane.as_str()) {
                    return Err(LifecycleManifestError::InvalidProjectReference {
                        project: project.name.clone(),
                        reason: format!(
                            "duplicate rescue_reports entry for lane {:?}",
                            report.lane
                        ),
                    });
                }
                for (path_idx, copied_path) in report.copied.iter().enumerate() {
                    validate_relative_contained_path(
                        &format!(
                            "projects[{}].rescue_reports[{idx}].copied[{path_idx}]",
                            project.name
                        ),
                        copied_path,
                    )?;
                }
                for (path_idx, skipped_path) in report.skipped.iter().enumerate() {
                    validate_relative_contained_path(
                        &format!(
                            "projects[{}].rescue_reports[{idx}].skipped[{path_idx}]",
                            project.name
                        ),
                        skipped_path,
                    )?;
                }
                if let Some(err_text) = report.error.as_deref() {
                    validate_non_empty_text(
                        &format!("projects[{}].rescue_reports[{idx}].error", project.name),
                        err_text,
                    )?;
                }
            }

            for (idx, conflict) in project.rescue_conflicts.iter().enumerate() {
                validate_non_empty_text(
                    &format!("projects[{}].rescue_conflicts[{idx}]", project.name),
                    conflict,
                )?;
            }
        }

        Ok(seen_names)
    }

    fn validate_queue(&self, known_projects: &HashSet<&str>) -> Result<(), LifecycleManifestError> {
        if !self.queue_supported && !self.heavy_slot_queue.is_empty() {
            return Err(LifecycleManifestError::QueueUnsupportedWithEntries {
                count: self.heavy_slot_queue.len(),
            });
        }

        let mut seen_requests: HashSet<&str> = HashSet::with_capacity(self.heavy_slot_queue.len());
        for entry in &self.heavy_slot_queue {
            if !is_valid_identifier(&entry.request_id) {
                return Err(LifecycleManifestError::InvalidQueueReference {
                    request_id: entry.request_id.clone(),
                    reason: "request_id is not a valid identifier".to_string(),
                });
            }
            if !seen_requests.insert(entry.request_id.as_str()) {
                return Err(LifecycleManifestError::DuplicateQueueRequest {
                    request_id: entry.request_id.clone(),
                });
            }
            if !is_valid_identifier(&entry.project) {
                return Err(LifecycleManifestError::InvalidQueueReference {
                    request_id: entry.request_id.clone(),
                    reason: format!("project {:?} is not a valid identifier", entry.project),
                });
            }
            if !known_projects.contains(entry.project.as_str()) {
                return Err(LifecycleManifestError::InvalidQueueReference {
                    request_id: entry.request_id.clone(),
                    reason: format!(
                        "project {:?} is not present in manifest projects",
                        entry.project
                    ),
                });
            }
            if !is_valid_identifier(&entry.task_id) {
                return Err(LifecycleManifestError::InvalidQueueReference {
                    request_id: entry.request_id.clone(),
                    reason: format!("task_id {:?} is not a valid identifier", entry.task_id),
                });
            }
            if Role::from_config_key(&entry.role).is_err() {
                return Err(LifecycleManifestError::InvalidQueueReference {
                    request_id: entry.request_id.clone(),
                    reason: format!("role {:?} is not a known current role key", entry.role),
                });
            }
            let queued_at = parse_flexible(&entry.queued_at).map_err(|err| {
                LifecycleManifestError::InvalidQueueReference {
                    request_id: entry.request_id.clone(),
                    reason: format!("invalid queued_at timestamp: {err}"),
                }
            })?;
            if let Some(deadline_str) = entry.deadline.as_deref() {
                let deadline = parse_flexible(deadline_str).map_err(|err| {
                    LifecycleManifestError::InvalidQueueReference {
                        request_id: entry.request_id.clone(),
                        reason: format!("invalid deadline timestamp: {err}"),
                    }
                })?;
                if deadline < queued_at {
                    return Err(LifecycleManifestError::InvalidQueueReference {
                        request_id: entry.request_id.clone(),
                        reason: "deadline precedes queued_at".to_string(),
                    });
                }
            }
        }

        Ok(())
    }

    fn validate_dispatch_queue(&self) -> Result<(), LifecycleManifestError> {
        if !self.dispatch_queue_supported && !self.dispatch_queue.is_empty() {
            return Err(
                LifecycleManifestError::DispatchQueueUnsupportedWithEntries {
                    count: self.dispatch_queue.len(),
                },
            );
        }

        let mut seen_tasks: HashSet<&str> = HashSet::with_capacity(self.dispatch_queue.len());
        for entry in &self.dispatch_queue {
            if !is_valid_identifier(&entry.task_id) {
                return Err(LifecycleManifestError::InvalidDispatchQueueReference {
                    task_id: entry.task_id.clone(),
                    reason: "task_id is not a valid identifier".to_string(),
                });
            }
            if !seen_tasks.insert(entry.task_id.as_str()) {
                return Err(LifecycleManifestError::DuplicateDispatchQueueTask {
                    task_id: entry.task_id.clone(),
                });
            }
            if !is_valid_identifier(&entry.project) {
                return Err(LifecycleManifestError::InvalidDispatchQueueReference {
                    task_id: entry.task_id.clone(),
                    reason: format!("project {:?} is not a valid identifier", entry.project),
                });
            }
            if Role::from_config_key(&entry.role).is_err() {
                return Err(LifecycleManifestError::InvalidDispatchQueueReference {
                    task_id: entry.task_id.clone(),
                    reason: format!("role {:?} is not a known current role key", entry.role),
                });
            }
            if entry.seq < 1 {
                return Err(LifecycleManifestError::InvalidDispatchQueueReference {
                    task_id: entry.task_id.clone(),
                    reason: "seq must be >= 1".to_string(),
                });
            }
            if parse_flexible(&entry.enqueued_at).is_err() {
                return Err(LifecycleManifestError::InvalidDispatchQueueReference {
                    task_id: entry.task_id.clone(),
                    reason: "invalid enqueued_at timestamp".to_string(),
                });
            }
            if entry
                .seat_chain
                .iter()
                .any(|seat| !is_valid_identifier(seat))
            {
                return Err(LifecycleManifestError::InvalidDispatchQueueReference {
                    task_id: entry.task_id.clone(),
                    reason: "seat_chain contains an invalid identifier".to_string(),
                });
            }
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Every failure mode for reading, validating, locking, or writing the
/// lifecycle manifest.
#[derive(Debug, thiserror::Error)]
pub enum LifecycleManifestError {
    /// The manifest bytes are not valid UTF-8, not valid JSON, truncated,
    /// missing required fields, or carry unexpected fields.
    #[error("corrupt lifecycle manifest: {0}")]
    Corrupt(String),

    /// The manifest carries a `schema_version` this binary does not support.
    #[error("unsupported lifecycle manifest schema_version {found} (supported: {supported})")]
    UnsupportedSchemaVersion { found: u64, supported: u32 },

    /// The manifest carries an unrecognized `kind`.
    #[error("unsupported lifecycle manifest kind {found:?} (expected {expected:?})")]
    UnsupportedKind { found: String, expected: String },

    /// The manifest's recorded `state_dir` does not match the fleet state
    /// directory being read or written.
    #[error(
        "lifecycle manifest state_dir {recorded:?} does not match active fleet state dir {expected:?}"
    )]
    StateDirMismatch {
        recorded: PathBuf,
        expected: PathBuf,
    },

    /// A project recorded in the manifest is not configured in the active fleet.
    #[error("lifecycle manifest references unknown project {project:?}")]
    UnknownProject { project: String },

    /// A project's recorded path in the manifest does not match the fleet's
    /// configured path for that project.
    #[error(
        "lifecycle manifest path {recorded:?} for project {project:?} does not match expected path {expected:?}"
    )]
    ProjectPathMismatch {
        project: String,
        recorded: PathBuf,
        expected: PathBuf,
    },

    /// A top-level or fleet field failed validation.
    #[error("invalid lifecycle manifest field {field}: {reason}")]
    InvalidField { field: String, reason: String },

    /// A manifest's `state` contradicts its recorded project outcomes (e.g.
    /// `ready` while a project has a failure or rescue conflict).
    #[error("invalid lifecycle manifest state {state}: {reason}")]
    InvalidManifestState {
        state: ManifestState,
        reason: String,
    },

    /// A project entry failed identifier or reference validation.
    #[error("invalid project reference for {project:?}: {reason}")]
    InvalidProjectReference { project: String, reason: String },

    /// Two project entries share the same name.
    #[error("duplicate project {project:?} in lifecycle manifest")]
    DuplicateProject { project: String },

    /// Two project entries resolve to the same on-disk path.
    #[error("duplicate project path {path:?} (project {project:?}) in lifecycle manifest")]
    DuplicateProjectPath { project: String, path: PathBuf },

    /// More than one project entry is marked `hub: true`.
    #[error("lifecycle manifest contains more than one hub project")]
    MultipleHubs,

    /// An ask reference failed validation.
    #[error("invalid ask reference in project {project:?}: {reason}")]
    InvalidAskReference { project: String, reason: String },

    /// Two ask references in the same project point to the same sequence number.
    #[error("duplicate ask reference {project}#{seq} in lifecycle manifest")]
    DuplicateAskReference { project: String, seq: u64 },

    /// A project's unread mail range has `cursor > high_water`.
    #[error(
        "invalid mail range in project {project:?}: cursor {cursor} exceeds high_water {high_water}"
    )]
    InvalidMailRange {
        project: String,
        cursor: u64,
        high_water: u64,
    },

    /// A project's `prod_stop` flags violate the opt-in/backup-before-stop invariant.
    #[error("invalid prod_stop state in project {project:?}: {reason}")]
    InvalidProdStopState { project: String, reason: String },

    /// `queue_supported` is `false` while `heavy_slot_queue` is non-empty.
    #[error(
        "lifecycle manifest has {count} heavy_slot_queue entry(ies) while queue_supported is false"
    )]
    QueueUnsupportedWithEntries { count: usize },

    /// A heavy-slot queue entry failed validation.
    #[error("invalid heavy_slot_queue entry {request_id:?}: {reason}")]
    InvalidQueueReference { request_id: String, reason: String },

    /// Two heavy-slot queue entries share the same `request_id`.
    #[error("duplicate heavy_slot_queue request_id {request_id:?}")]
    DuplicateQueueRequest { request_id: String },

    /// `dispatch_queue_supported` is `false` while `dispatch_queue` is non-empty.
    #[error(
        "lifecycle manifest has {count} dispatch_queue entry(ies) while dispatch_queue_supported is false"
    )]
    DispatchQueueUnsupportedWithEntries { count: usize },

    /// A dispatch-queue entry failed validation.
    #[error("invalid dispatch_queue entry {task_id:?}: {reason}")]
    InvalidDispatchQueueReference { task_id: String, reason: String },

    /// Two dispatch-queue entries share the same `task_id`.
    #[error("duplicate dispatch_queue task_id {task_id:?}")]
    DuplicateDispatchQueueTask { task_id: String },

    /// Another thread or process held the lifecycle lock past the timeout.
    #[error(
        "timed out acquiring lifecycle lock {path:?} after {timeout:?} (held by pid {holder_pid:?})"
    )]
    LockTimeout {
        path: PathBuf,
        timeout: Duration,
        holder_pid: Option<i32>,
    },

    /// Underlying filesystem error (including symlink refusal on read).
    #[error("lifecycle manifest I/O error: {0}")]
    Io(#[from] io::Error),
}

// ---------------------------------------------------------------------------
// Locking
// ---------------------------------------------------------------------------

/// Exclusive advisory lock on `<state_dir>/lifecycle/upgrade-resume.lock`.
///
/// Reentrant on the same thread (backed by [`mv_core::lock::acquire`]) so a
/// caller holding this guard across a read-modify-write span can call [`save`]
/// or [`remove`] without deadlocking, while concurrent threads and processes
/// block until release or timeout.
pub struct LifecycleLock {
    _guard: LockGuard,
    path: PathBuf,
}

impl LifecycleLock {
    /// Path of the underlying lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Acquire the fleet lifecycle lock using the fleet's default timeout
/// ([`LOCK_ACQUIRE_TIMEOUT`]).
pub fn acquire_lock(state_dir: &Path) -> Result<LifecycleLock, LifecycleManifestError> {
    acquire_lock_with_timeout(state_dir, LOCK_ACQUIRE_TIMEOUT)
}

/// Acquire the fleet lifecycle lock with an explicit bounded timeout.
///
/// Creates `<state_dir>/lifecycle` at mode `0700` on Unix if absent, and
/// records the current PID into the lock file on a best-effort basis for
/// timeout diagnostics.
pub fn acquire_lock_with_timeout(
    state_dir: &Path,
    timeout: Duration,
) -> Result<LifecycleLock, LifecycleManifestError> {
    let dir = lifecycle_dir(state_dir);
    fs::create_dir_all(&dir)?;
    set_dir_owner_only(&dir)?;

    // Canonicalize the lock path after ensuring its directory exists so
    // `mv_core::lock`'s thread-local reentrancy table sees the same key even
    // when reached via a symlink alias (e.g. `/var` vs `/private/var`).
    let resolved_lock = resolve_abs_best_effort(&dir).join(LOCK_FILENAME);
    let guard =
        lock::acquire(&resolved_lock, "lifecycle", timeout).map_err(|error| match error {
            LockError::Timeout(timeout_err) => LifecycleManifestError::LockTimeout {
                path: lock_path(state_dir),
                timeout: timeout_err.timeout,
                holder_pid: fs::read_to_string(&resolved_lock)
                    .ok()
                    .and_then(|text| text.trim().parse().ok()),
            },
            LockError::Io(io_err) => LifecycleManifestError::Io(io_err),
        })?;

    // Best-effort holder-PID diagnostics, written through the held lock
    // descriptor rather than by path: `mv_core::lock` already opened it
    // `O_NOFOLLOW` and set its `0600` mode on the descriptor, and a path
    // could have been swapped for a symlink since. A reentrant guard holds
    // no descriptor of its own; the outermost acquire already wrote the PID.
    if let Some(mut file) = guard.file() {
        let _ = file
            .set_len(0)
            .and_then(|()| file.write_all(format!("{}\n", std::process::id()).as_bytes()));
    }

    Ok(LifecycleLock {
        _guard: guard,
        path: lock_path(state_dir),
    })
}

// ---------------------------------------------------------------------------
// Serialization & storage
// ---------------------------------------------------------------------------

/// Validate `manifest` and serialize it to deterministic, byte-stable JSON
/// (pretty-printed, fixed field order, sorted map keys, trailing newline).
pub fn to_bytes(manifest: &LifecycleManifest) -> Result<Vec<u8>, LifecycleManifestError> {
    manifest.validate()?;
    let mut bytes = serde_json::to_vec_pretty(manifest).map_err(|err| {
        LifecycleManifestError::Corrupt(format!("failed to serialize manifest: {err}"))
    })?;
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    Ok(bytes)
}

/// Parse and strictly validate raw manifest bytes against `expected_state_dir`.
///
/// Checks `schema_version` and `kind` before full v1 deserialization so a
/// future schema version carrying new fields is always reported as
/// [`LifecycleManifestError::UnsupportedSchemaVersion`] rather than a generic
/// field error.
pub fn parse_bytes(
    bytes: &[u8],
    expected_state_dir: &Path,
) -> Result<LifecycleManifest, LifecycleManifestError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|err| LifecycleManifestError::Corrupt(format!("invalid UTF-8: {err}")))?;
    let value: Value = serde_json::from_str(text)
        .map_err(|err| LifecycleManifestError::Corrupt(format!("invalid JSON: {err}")))?;

    let obj = value.as_object().ok_or_else(|| {
        LifecycleManifestError::Corrupt("manifest top-level value must be a JSON object".into())
    })?;

    // Inspect schema_version first so incompatible versions produce
    // UnsupportedSchemaVersion before interpreting any version-specific fields.
    let raw_version = obj.get("schema_version").ok_or_else(|| {
        LifecycleManifestError::Corrupt("missing required field \"schema_version\"".into())
    })?;
    let version = raw_version.as_u64().ok_or_else(|| {
        LifecycleManifestError::Corrupt(format!(
            "\"schema_version\" must be a non-negative integer, found {raw_version}"
        ))
    })?;
    if version != u64::from(MANIFEST_SCHEMA_VERSION) {
        return Err(LifecycleManifestError::UnsupportedSchemaVersion {
            found: version,
            supported: MANIFEST_SCHEMA_VERSION,
        });
    }

    let raw_kind = obj
        .get("kind")
        .ok_or_else(|| LifecycleManifestError::Corrupt("missing required field \"kind\"".into()))?;
    let kind = raw_kind.as_str().ok_or_else(|| {
        LifecycleManifestError::Corrupt(format!("\"kind\" must be a string, found {raw_kind}"))
    })?;
    if kind != MANIFEST_KIND {
        return Err(LifecycleManifestError::UnsupportedKind {
            found: kind.to_string(),
            expected: MANIFEST_KIND.to_string(),
        });
    }

    let manifest: LifecycleManifest = serde_json::from_value(value)
        .map_err(|err| LifecycleManifestError::Corrupt(format!("manifest schema error: {err}")))?;

    manifest.validate_for_state_dir(expected_state_dir)?;
    Ok(manifest)
}

/// Load and validate `<state_dir>/lifecycle/upgrade-resume.json`.
///
/// Returns `Ok(None)` when the manifest file (or its parent directory) does
/// not exist — leftover temp files in `<state_dir>/lifecycle/` are ignored and
/// never read as a manifest. Refuses symlinks, non-regular files, corrupt
/// bytes, unknown schema versions, mismatched `state_dir`, and broken
/// references.
pub fn load(state_dir: &Path) -> Result<Option<LifecycleManifest>, LifecycleManifestError> {
    let io_error = |err: io::Error| {
        LifecycleManifestError::Io(io::Error::new(
            err.kind(),
            format!("{}: {err}", manifest_path(state_dir).display()),
        ))
    };
    let resolved_state_dir = match state_dir.canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_error(err)),
    };

    let rel = Path::new(LIFECYCLE_DIR_NAME).join(MANIFEST_FILENAME);
    let mut reader = match open_regular(&resolved_state_dir, &rel, "lifecycle manifest") {
        Ok(reader) => reader,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_error(err)),
    };

    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map_err(io_error)?;
    let manifest = parse_bytes(&bytes, state_dir)?;
    Ok(Some(manifest))
}

/// Load the manifest from `state_dir` and additionally verify that every
/// recorded project matches `expected_projects` (name and resolved path).
pub fn load_verified<P: AsRef<Path>>(
    state_dir: &Path,
    expected_projects: &BTreeMap<String, P>,
) -> Result<Option<LifecycleManifest>, LifecycleManifestError> {
    let Some(manifest) = load(state_dir)? else {
        return Ok(None);
    };
    manifest.verify_project_paths(expected_projects)?;
    Ok(Some(manifest))
}

/// Validate and atomically write `manifest` to
/// `<state_dir>/lifecycle/upgrade-resume.json` under the lifecycle lock
/// (default timeout), with mode `0600` on the file and `0700` on the
/// `lifecycle` directory.
pub fn save(state_dir: &Path, manifest: &LifecycleManifest) -> Result<(), LifecycleManifestError> {
    save_with_timeout(state_dir, manifest, LOCK_ACQUIRE_TIMEOUT)
}

/// Like [`save`], with an explicit lock acquisition timeout.
pub fn save_with_timeout(
    state_dir: &Path,
    manifest: &LifecycleManifest,
    timeout: Duration,
) -> Result<(), LifecycleManifestError> {
    manifest.validate_for_state_dir(state_dir)?;
    let bytes = to_bytes(manifest)?;

    let _lock = acquire_lock_with_timeout(state_dir, timeout)?;
    let path = manifest_path(state_dir);
    write_atomic(&path, &bytes)?;
    Ok(())
}

/// Remove `<state_dir>/lifecycle/upgrade-resume.json` under the lifecycle lock
/// (default timeout), returning `Ok(true)` if a file was removed or `Ok(false)`
/// if none existed.
pub fn remove(state_dir: &Path) -> Result<bool, LifecycleManifestError> {
    remove_with_timeout(state_dir, LOCK_ACQUIRE_TIMEOUT)
}

/// Like [`remove`], with an explicit lock acquisition timeout.
pub fn remove_with_timeout(
    state_dir: &Path,
    timeout: Duration,
) -> Result<bool, LifecycleManifestError> {
    let _lock = acquire_lock_with_timeout(state_dir, timeout)?;
    let path = manifest_path(state_dir);
    match fs::remove_file(&path) {
        Ok(()) => {
            if let Some(parent) = path.parent() {
                fsync_dir(parent)?;
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(LifecycleManifestError::Io(err)),
    }
}

/// Rename project `old` to `new` (and optionally update its stored `path`)
/// inside an upgrade-resume manifest: `projects[].name` (recording `old`
/// in that snapshot's `previous_names`), `projects[].path`,
/// `projects[].pending_asks[].holder`, `heavy_slot_queue[].project`, and
/// `dispatch_queue[].project`.
/// Returns `true` if any field changed.
///
/// `pending_asks[].asker` is deliberately left alone: it is the raw
/// `from_project` of the original message in the holder's append-only
/// routing log, which replay matches byte-for-byte, and that log keeps the
/// pre-rename name forever.
pub fn rename_project_in_manifest(
    manifest: &mut LifecycleManifest,
    old: &str,
    new: &str,
    new_path: Option<&Path>,
) -> bool {
    let mut changed = false;
    for project in &mut manifest.projects {
        changed |= rename_project_in_snapshot(project, old, new, new_path);
    }
    for entry in &mut manifest.heavy_slot_queue {
        if entry.project == old {
            entry.project = new.to_string();
            changed = true;
        }
    }
    for entry in &mut manifest.dispatch_queue {
        if entry.project == old {
            entry.project = new.to_string();
            changed = true;
        }
    }
    changed
}

/// Rename one [`ProjectSnapshot`] (a manifest entry or a project's own
/// `.multiverse/upgrade-recovery.json` copy) from `old` to `new`: its
/// `name`, `previous_names` (gains `old`, drops `new`), optional `path`,
/// and the `holder` of every pending ask it holds. Returns `true` if any
/// field changed; a snapshot for another project is left untouched.
pub fn rename_project_in_snapshot(
    project: &mut ProjectSnapshot,
    old: &str,
    new: &str,
    new_path: Option<&Path>,
) -> bool {
    if project.name != old {
        return false;
    }
    project.name = new.to_string();
    project.previous_names.retain(|alias| alias != new);
    if !project.previous_names.iter().any(|alias| alias == old) {
        project.previous_names.push(old.to_string());
    }
    if let Some(path) = new_path {
        project.path = path.to_string_lossy().into_owned();
    }
    for ask in &mut project.pending_asks {
        if ask.holder == old {
            ask.holder = new.to_string();
        }
    }
    true
}

/// Validate `manifest` against `state_dir` and serialize to the exact bytes [`save`] writes.
pub fn serialize_manifest(
    state_dir: &Path,
    manifest: &LifecycleManifest,
) -> Result<Vec<u8>, LifecycleManifestError> {
    manifest.validate_for_state_dir(state_dir)?;
    to_bytes(manifest)
}

// ---------------------------------------------------------------------------
// Internal validation & path helpers
// ---------------------------------------------------------------------------

fn validate_non_empty_text(field: &str, value: &str) -> Result<(), LifecycleManifestError> {
    if value.contains('\0') {
        return Err(LifecycleManifestError::InvalidField {
            field: field.to_string(),
            reason: "must not contain NUL bytes".to_string(),
        });
    }
    if value.trim().is_empty() {
        return Err(LifecycleManifestError::InvalidField {
            field: field.to_string(),
            reason: "must not be empty or blank".to_string(),
        });
    }
    Ok(())
}

fn validate_absolute_path(field: &str, value: &str) -> Result<(), LifecycleManifestError> {
    validate_non_empty_text(field, value)?;
    if !Path::new(value).is_absolute() {
        return Err(LifecycleManifestError::InvalidField {
            field: field.to_string(),
            reason: format!("{value:?} must be an absolute path"),
        });
    }
    Ok(())
}

fn validate_relative_contained_path(
    field: &str,
    value: &str,
) -> Result<(), LifecycleManifestError> {
    validate_non_empty_text(field, value)?;
    let path = Path::new(value);
    if path.is_absolute() {
        return Err(LifecycleManifestError::InvalidField {
            field: field.to_string(),
            reason: format!("{value:?} must be a relative path inside the project root"),
        });
    }
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(LifecycleManifestError::InvalidField {
                    field: field.to_string(),
                    reason: format!("{value:?} must stay strictly inside the project root"),
                });
            }
        }
    }
    if !has_normal {
        return Err(LifecycleManifestError::InvalidField {
            field: field.to_string(),
            reason: format!("{value:?} must name a file inside the project root"),
        });
    }
    Ok(())
}

fn parse_timestamp(
    field: &str,
    value: &str,
) -> Result<time::OffsetDateTime, LifecycleManifestError> {
    parse_flexible(value).map_err(|err| LifecycleManifestError::InvalidField {
        field: field.to_string(),
        reason: err.to_string(),
    })
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_best_effort(path: &Path) -> PathBuf {
    let lexical = normalize_lexical(path);
    if let Ok(resolved) = lexical.canonicalize() {
        return resolved;
    }
    let mut tail = Vec::new();
    let mut current = lexical.as_path();
    while let Some(file_name) = current.file_name() {
        tail.push(file_name.to_os_string());
        let Some(parent) = current.parent() else {
            break;
        };
        if let Ok(resolved_parent) = parent.canonicalize() {
            let mut out = resolved_parent;
            for part in tail.into_iter().rev() {
                out.push(part);
            }
            return out;
        }
        current = parent;
    }
    lexical
}

fn resolve_abs_best_effort(path: &Path) -> PathBuf {
    if path.is_absolute() {
        resolve_best_effort(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        resolve_best_effort(&cwd.join(path))
    } else {
        resolve_best_effort(path)
    }
}

#[cfg(unix)]
fn set_dir_owner_only(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_dir_owner_only(_dir: &Path) -> io::Result<()> {
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn production_policy_and_receipts_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!prod_stop_requested(root).unwrap());
        fs::create_dir(root.join(".multiverse")).unwrap();
        let request = root.join(PROD_STOP_REQUEST_FILE);
        fs::write(&request, r#"{"requested":true}"#).unwrap();
        assert!(prod_stop_requested(root).unwrap());
        for invalid in [
            "{",
            r#"{"requested":"true"}"#,
            r#"{"requested":true,"command":"down"}"#,
        ] {
            fs::write(&request, invalid).unwrap();
            assert!(prod_stop_requested(root).is_err());
        }
        assert!(confirmed_prod_stop(root, "current").is_err());
        let receipt = root.join(PROD_STOP_RECEIPT_FILE);
        for (attempt, backup_verified, stopped) in [
            ("old", true, true),
            ("current", false, true),
            ("current", true, false),
            ("current", false, false),
        ] {
            fs::write(
                &receipt,
                serde_json::to_vec(&ProdStopReceipt {
                    attempt: attempt.into(),
                    backup_verified,
                    stopped,
                })
                .unwrap(),
            )
            .unwrap();
            assert!(confirmed_prod_stop(root, "current").is_err());
        }
        fs::write(
            &receipt,
            serde_json::to_vec(&ProdStopReceipt {
                attempt: "current".into(),
                backup_verified: true,
                stopped: true,
            })
            .unwrap(),
        )
        .unwrap();
        assert!(confirmed_prod_stop(root, "current").unwrap().stopped);
        #[cfg(unix)]
        {
            fs::remove_file(&request).unwrap();
            std::os::unix::fs::symlink(&receipt, &request).unwrap();
            assert!(prod_stop_requested(root).is_err());
            fs::remove_file(&receipt).unwrap();
            std::os::unix::fs::symlink(&request, &receipt).unwrap();
            assert!(confirmed_prod_stop(root, "current").is_err());
        }
    }

    fn sample_manifest(
        state_dir: &Path,
        project_a: &Path,
        project_hub: &Path,
    ) -> LifecycleManifest {
        let mut seat_caps = BTreeMap::new();
        seat_caps.insert("claude-1".to_string(), 2);
        seat_caps.insert("codex-1".to_string(), 1);

        LifecycleManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            kind: MANIFEST_KIND.to_string(),
            state: ManifestState::Ready,
            state_dir: state_dir.to_string_lossy().into_owned(),
            created_at: "2026-12-04T18:00:00+00:00".to_string(),
            updated_at: Some("2026-12-04T18:05:00+00:00".to_string()),
            deadline_at: Some("2026-12-04T18:30:00+00:00".to_string()),
            config_path: state_dir.join("config.toml").to_string_lossy().into_owned(),
            fleet: FleetSnapshot {
                max_concurrent: 4,
                seat_caps,
                halt_reason: Some("fleet upgrade-prep: maintenance".to_string()),
                halt_owned_by_prep: true,
                halt_owner_token: Some("prep-20261204-abc123".to_string()),
            },
            projects: vec![
                ProjectSnapshot {
                    name: "alpha".to_string(),
                    previous_names: Vec::new(),
                    path: project_a.to_string_lossy().into_owned(),
                    hub: false,
                    was_open: true,
                    close_order: 10,
                    next_steps: vec!["Run cargo test after resume".to_string()],
                    passdown: PassdownRef {
                        state: PassdownState::Wrapped,
                        path: ".multiverse/PASSDOWN.md".to_string(),
                    },
                    restart_notes: vec![RestartNoteRef {
                        card: "20261204-b-4fcc7b".to_string(),
                        annotation: "Paused cleanly before host upgrade".to_string(),
                    }],
                    pending_asks: vec![PendingAskRef {
                        holder: "alpha".to_string(),
                        asker: "hub".to_string(),
                        seq: 12,
                    }],
                    pending_mail: Some(PendingMailRange {
                        cursor: 42,
                        high_water: 47,
                    }),
                    prod_stop: ProdStopState {
                        requested: true,
                        backup_verified: true,
                        stopped: true,
                    },
                    failure: None,
                    rescue_reports: Vec::new(),
                    rescue_conflicts: Vec::new(),
                },
                ProjectSnapshot {
                    name: "hub".to_string(),
                    previous_names: Vec::new(),
                    path: project_hub.to_string_lossy().into_owned(),
                    hub: true,
                    was_open: true,
                    close_order: 100,
                    next_steps: vec!["Confirm all projects report up".to_string()],
                    passdown: PassdownRef {
                        state: PassdownState::Wrapped,
                        path: ".multiverse/PASSDOWN.md".to_string(),
                    },
                    restart_notes: Vec::new(),
                    pending_asks: Vec::new(),
                    pending_mail: Some(PendingMailRange {
                        cursor: 10,
                        high_water: 10,
                    }),
                    prod_stop: ProdStopState::default(),
                    failure: None,
                    rescue_reports: Vec::new(),
                    rescue_conflicts: Vec::new(),
                },
            ],
            queue_supported: true,
            heavy_slot_queue: vec![HeavySlotQueueEntry {
                request_id: "req-001".to_string(),
                project: "alpha".to_string(),
                task_id: "20261204-builder-51166b".to_string(),
                role: "builder".to_string(),
                queued_at: "2026-12-04T18:01:00+00:00".to_string(),
                deadline: Some("2026-12-04T18:20:00+00:00".to_string()),
            }],
            dispatch_queue_supported: true,
            dispatch_queue: vec![DispatchQueueEntry {
                task_id: "20261209-builder-aaaaaa".to_string(),
                project: "alpha".to_string(),
                role: "builder".to_string(),
                seq: 1,
                enqueued_at: "2026-12-04T18:02:00+00:00".to_string(),
                seat_chain: vec!["seat-a".to_string()],
            }],
        }
    }

    #[test]
    fn byte_stable_round_trip_across_all_states() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("projects/alpha");
        let proj_hub = dir.path().join("projects/hub");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_hub).unwrap();

        for state in [
            ManifestState::Preparing,
            ManifestState::Ready,
            ManifestState::Resuming,
            ManifestState::Failed,
            ManifestState::Consumed,
        ] {
            let mut manifest = sample_manifest(dir.path(), &proj_a, &proj_hub);
            manifest.state = state.clone();

            let expected_bytes = to_bytes(&manifest).unwrap();
            save(dir.path(), &manifest).unwrap();

            let disk_bytes = fs::read(manifest_path(dir.path())).unwrap();
            assert_eq!(
                disk_bytes, expected_bytes,
                "on-disk bytes drifted for {state}"
            );
            assert!(disk_bytes.ends_with(b"\n"));

            let loaded = load(dir.path()).unwrap().expect("manifest should exist");
            assert_eq!(loaded, manifest);
            assert_eq!(to_bytes(&loaded).unwrap(), disk_bytes);
        }
    }

    #[test]
    fn additive_manifest_fields_are_ignored_with_known_fields_intact() {
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = sample_manifest(
            dir.path(),
            &dir.path().join("alpha"),
            &dir.path().join("hub"),
        );
        manifest.projects[0].rescue_reports.push(LaneRescueReport {
            lane: "20261204-builder-abcdef".to_string(),
            copied: Vec::new(),
            skipped: Vec::new(),
            error: None,
        });
        let mut value = serde_json::to_value(&manifest).unwrap();
        for pointer in [
            "",
            "/fleet",
            "/projects/0",
            "/projects/0/passdown",
            "/projects/0/restart_notes/0",
            "/projects/0/pending_asks/0",
            "/projects/0/pending_mail",
            "/projects/0/prod_stop",
            "/projects/0/rescue_reports/0",
            "/dispatch_queue/0",
            "/heavy_slot_queue/0",
        ] {
            value
                .pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert(
                    "future_field".to_string(),
                    serde_json::json!({"nested": [true, 17, "future"]}),
                );
        }
        let path = manifest_path(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let loaded = load(dir.path()).unwrap().unwrap();
        assert_eq!(loaded, manifest);
        // Older rewrites intentionally discard extensions and keep today's format.
        assert_eq!(to_bytes(&loaded).unwrap(), to_bytes(&manifest).unwrap());
    }

    #[test]
    fn unknown_manifest_and_passdown_states_load_as_explicit_unknowns() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = sample_manifest(
            dir.path(),
            &dir.path().join("alpha"),
            &dir.path().join("hub"),
        );
        let mut value = serde_json::to_value(&manifest).unwrap();
        value["future_top"] = serde_json::json!(true);
        value["projects"][0]["future_project"] = serde_json::json!([1, 2]);
        value["projects"][0]["passdown"]["state"] = serde_json::json!("future-wrap");
        let bytes = serde_json::to_vec(&value).unwrap();
        let loaded = parse_bytes(&bytes, dir.path()).unwrap();
        assert_eq!(loaded.state, ManifestState::Ready);
        assert_eq!(
            loaded.projects[0].passdown.state,
            PassdownState::Unknown("future-wrap".to_string())
        );
        assert_eq!(loaded.projects[0].name, manifest.projects[0].name);

        value["state"] = serde_json::json!("future-prep");
        let loaded = parse_bytes(&serde_json::to_vec(&value).unwrap(), dir.path()).unwrap();
        assert_eq!(
            loaded.state,
            ManifestState::Unknown("future-prep".to_string())
        );
        assert!(!loaded.state.is_terminal());
        assert_eq!(loaded.state.as_str(), "future-prep");
        assert_eq!(loaded.projects[0].passdown.state.as_str(), "future-wrap");
    }

    #[test]
    fn lifecycle_state_wire_strings_remain_unchanged() {
        for (state, wire) in [
            (ManifestState::Preparing, "preparing"),
            (ManifestState::Ready, "ready"),
            (ManifestState::Resuming, "resuming"),
            (ManifestState::Failed, "failed"),
            (ManifestState::Consumed, "consumed"),
            (ManifestState::Unknown("future-prep".into()), "future-prep"),
        ] {
            let json = serde_json::json!(wire);
            assert_eq!(serde_json::to_value(&state).unwrap(), json);
            assert_eq!(
                serde_json::from_value::<ManifestState>(json).unwrap(),
                state
            );
        }
        for (state, wire) in [
            (PassdownState::None, "none"),
            (PassdownState::Pending, "pending"),
            (PassdownState::Wrapped, "wrapped"),
            (PassdownState::Up, "up"),
            (PassdownState::QuotaPending, "quota-pending"),
            (PassdownState::QuotaWrapped, "quota-wrapped"),
            (PassdownState::Unknown("future-wrap".into()), "future-wrap"),
        ] {
            let json = serde_json::json!(wire);
            assert_eq!(serde_json::to_value(&state).unwrap(), json);
            assert_eq!(
                serde_json::from_value::<PassdownState>(json).unwrap(),
                state
            );
        }
        for value in [
            serde_json::json!(null),
            serde_json::json!(42),
            serde_json::json!({"future": true}),
        ] {
            assert!(serde_json::from_value::<ManifestState>(value.clone()).is_err());
            assert!(serde_json::from_value::<PassdownState>(value).is_err());
        }
    }

    #[test]
    fn missing_manifest_loads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);
        assert_eq!(load(&dir.path().join("does-not-exist")).unwrap(), None);
    }

    #[test]
    fn directory_manifest_is_refused_with_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = manifest_path(&root);
        fs::create_dir_all(&path).unwrap();

        let err = load(&root).unwrap_err();
        assert!(matches!(err, LifecycleManifestError::Io(_)));
        assert!(err.to_string().contains(path.to_str().unwrap()));
        assert!(path.is_dir());
    }

    #[test]
    fn corrupt_and_truncated_manifests_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = manifest_path(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        let cases: &[(&str, &[u8])] = &[
            ("empty", b""),
            (
                "truncated object",
                b"{\"schema_version\": 1, \"kind\": \"upgrade-",
            ),
            ("invalid utf-8", &[0xff, 0xfe, 0x00]),
            ("non-object json", b"[1, 2, 3]"),
            ("missing schema_version", b"{\"kind\": \"upgrade-resume\"}"),
            (
                "non-integer schema_version",
                b"{\"schema_version\": \"1\", \"kind\": \"upgrade-resume\"}",
            ),
            (
                "missing required fields with unknown state",
                br#"{"schema_version":1,"kind":"upgrade-resume","state":"bogus"}"#,
            ),
        ];

        for (label, payload) in cases {
            fs::write(&path, payload).unwrap();
            let err = load(dir.path()).unwrap_err();
            assert!(
                matches!(err, LifecycleManifestError::Corrupt(_)),
                "case {label}: expected Corrupt, got {err:?}"
            );
        }
    }

    #[test]
    fn unknown_schema_versions_and_kinds_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = manifest_path(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        for bad_version in [0u64, 2, 99] {
            // Include a hypothetical v2-only field to prove schema_version is
            // checked before strict v1 deserialization.
            let payload = format!(
                "{{\"schema_version\": {bad_version}, \"kind\": \"upgrade-resume\", \"future_field\": true}}\n"
            );
            fs::write(&path, payload).unwrap();
            let err = load(dir.path()).unwrap_err();
            assert!(
                matches!(
                    err,
                    LifecycleManifestError::UnsupportedSchemaVersion {
                        found,
                        supported: MANIFEST_SCHEMA_VERSION,
                    } if found == bad_version
                ),
                "version {bad_version}: expected UnsupportedSchemaVersion, got {err:?}"
            );
        }

        fs::write(
            &path,
            b"{\"schema_version\": 1, \"kind\": \"something-else\"}\n",
        )
        .unwrap();
        let err = load(dir.path()).unwrap_err();
        assert!(matches!(
            err,
            LifecycleManifestError::UnsupportedKind { ref found, .. } if found == "something-else"
        ));
    }

    #[test]
    fn concurrent_lock_times_out_and_recovers_after_release() {
        let dir = tempfile::tempdir().unwrap();
        let guard = acquire_lock_with_timeout(dir.path(), Duration::from_secs(5)).unwrap();

        let state_dir = dir.path().to_path_buf();
        let proj_a = dir.path().join("alpha");
        let proj_hub = dir.path().join("hub");
        let manifest_for_thread = sample_manifest(dir.path(), &proj_a, &proj_hub);
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            tx.send(()).unwrap();
            let lock_err = acquire_lock_with_timeout(&state_dir, Duration::from_millis(120));
            let save_err =
                save_with_timeout(&state_dir, &manifest_for_thread, Duration::from_millis(120));
            (lock_err, save_err)
        });

        rx.recv().unwrap();
        let (lock_result, save_result) = handle.join().unwrap();
        match lock_result {
            Err(LifecycleManifestError::LockTimeout {
                path, holder_pid, ..
            }) => {
                assert_eq!(path, lock_path(dir.path()));
                assert_eq!(holder_pid, Some(std::process::id() as i32));
            }
            Ok(_) => panic!("second thread acquired an already-held lifecycle lock"),
            Err(other) => panic!("expected LockTimeout, got {other:?}"),
        }
        assert!(
            matches!(save_result, Err(LifecycleManifestError::LockTimeout { .. })),
            "expected save_with_timeout to time out while lock held, got {save_result:?}"
        );
        assert_eq!(
            load(dir.path()).unwrap(),
            None,
            "timed-out save must not create a manifest"
        );

        // Same-thread reentrant save succeeds while outer guard is held.
        let manifest = sample_manifest(dir.path(), &proj_a, &proj_hub);
        save_with_timeout(dir.path(), &manifest, Duration::from_millis(100)).unwrap();

        drop(guard);

        // Another thread can now acquire immediately after release.
        let state_dir = dir.path().to_path_buf();
        let acquired = thread::spawn(move || {
            acquire_lock_with_timeout(&state_dir, Duration::from_secs(2)).is_ok()
        })
        .join()
        .unwrap();
        assert!(acquired);
    }

    #[test]
    fn lifecycle_lock_is_released_when_its_holder_panics() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_path_buf();
        let rewritten = thread::spawn(move || {
            let unwound = std::panic::catch_unwind(|| {
                let _lock = acquire_lock_with_timeout(&state_dir, Duration::from_secs(5)).unwrap();
                panic!("holder panics while holding the lifecycle lock");
            });
            assert!(unwound.is_err());
            // This thread no longer counts as a holder: acquiring again
            // takes a real descriptor, so it restamps the PID marker
            // rather than returning as a silent reentrant no-op.
            fs::write(lock_path(&state_dir), b"stale\n").unwrap();
            let _lock = acquire_lock_with_timeout(&state_dir, Duration::from_secs(5)).unwrap();
            fs::read_to_string(lock_path(&state_dir)).unwrap()
        })
        .join()
        .unwrap();
        assert_eq!(rewritten, format!("{}\n", std::process::id()));

        let state_dir = dir.path().to_path_buf();
        let acquired = thread::spawn(move || {
            acquire_lock_with_timeout(&state_dir, Duration::from_millis(500)).is_ok()
        })
        .join()
        .unwrap();
        assert!(acquired, "another thread could not acquire after a panic");
    }

    #[cfg(unix)]
    #[test]
    fn a_lifecycle_lock_path_occupied_by_a_directory_maps_to_io_and_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = lock_path(dir.path());
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("inside"), b"keep me\n").unwrap();

        match acquire_lock_with_timeout(dir.path(), Duration::from_secs(5)) {
            Err(LifecycleManifestError::Io(err)) => assert_eq!(
                err.raw_os_error(),
                Some(rustix::io::Errno::ISDIR.raw_os_error()),
                "{err}"
            ),
            Ok(_) => panic!("took a directory as the lifecycle lock"),
            Err(other) => panic!("expected LifecycleManifestError::Io, got {other:?}"),
        }
        assert!(fs::symlink_metadata(&path).unwrap().is_dir());
        assert_eq!(fs::read(path.join("inside")).unwrap(), b"keep me\n");
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        assert_eq!(fs::read_dir(lifecycle_dir(dir.path())).unwrap().count(), 1);

        // A refused open leaves nothing marked held: once the directory
        // is gone, the next acquire takes a real lock and stamps its PID.
        fs::remove_file(path.join("inside")).unwrap();
        fs::remove_dir(&path).unwrap();
        let _lock = acquire_lock_with_timeout(dir.path(), Duration::from_secs(5)).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{}\n", std::process::id())
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_pid_is_written_through_the_held_descriptor_not_the_path() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let guard = acquire_lock_with_timeout(dir.path(), Duration::from_secs(5)).unwrap();

        let lock_file = lock_path(dir.path());
        assert_eq!(
            fs::read_to_string(&lock_file).unwrap(),
            format!("{}\n", std::process::id()),
            "the holder PID is recorded in the lock file"
        );
        assert_eq!(
            fs::metadata(&lock_file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Swap the lock path for a symlink to a canary while the lock is
        // held, then re-enter it on this thread, as a nested `save` does.
        // Falsifier: a by-path chmod or PID write would follow the symlink
        // and rewrite the canary's content and mode.
        let canary = dir.path().join("canary");
        fs::write(&canary, b"keep me\n").unwrap();
        fs::set_permissions(&canary, fs::Permissions::from_mode(0o644)).unwrap();
        fs::remove_file(&lock_file).unwrap();
        symlink(&canary, &lock_file).unwrap();

        let reentrant = acquire_lock_with_timeout(dir.path(), Duration::from_secs(5)).unwrap();

        assert_eq!(fs::read(&canary).unwrap(), b"keep me\n");
        assert_eq!(
            fs::metadata(&canary).unwrap().permissions().mode() & 0o777,
            0o644
        );

        drop(reentrant);
        drop(guard);
    }

    #[test]
    fn atomic_replacement_and_leftover_temp_file_never_reads_as_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let lifecycle = lifecycle_dir(dir.path());
        fs::create_dir_all(&lifecycle).unwrap();

        // Falsifier (crash between temp write and rename): a leftover temp
        // file without a committed manifest must never read as a manifest.
        fs::write(lifecycle.join(".tmpAbCdEf"), b"{\"schema_version\": 1").unwrap();
        fs::write(
            lifecycle.join("upgrade-resume.json.tmp"),
            b"{\"schema_version\": 1, \"kind\": \"upgrade-resume\"}",
        )
        .unwrap();
        assert_eq!(load(dir.path()).unwrap(), None);

        // Write first valid manifest.
        let proj_a = dir.path().join("alpha");
        let proj_hub = dir.path().join("hub");
        let mut first = sample_manifest(dir.path(), &proj_a, &proj_hub);
        first.state = ManifestState::Preparing;
        save(dir.path(), &first).unwrap();

        // Plant another partial temp file next to the committed manifest and
        // confirm load still reads the committed manifest intact.
        fs::write(lifecycle.join(".tmpPartialCrash"), b"{corrupt partial").unwrap();
        assert_eq!(load(dir.path()).unwrap().unwrap(), first);

        // Remove our planted temp files and confirm atomic replacement itself
        // leaves no stray temp files behind.
        fs::remove_file(lifecycle.join(".tmpAbCdEf")).unwrap();
        fs::remove_file(lifecycle.join("upgrade-resume.json.tmp")).unwrap();
        fs::remove_file(lifecycle.join(".tmpPartialCrash")).unwrap();

        let mut second = first.clone();
        second.state = ManifestState::Ready;
        save(dir.path(), &second).unwrap();
        assert_eq!(load(dir.path()).unwrap().unwrap(), second);

        let entries: Vec<String> = fs::read_dir(&lifecycle)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        for name in &entries {
            assert!(
                name == MANIFEST_FILENAME || name == LOCK_FILENAME,
                "unexpected leftover entry after atomic replace: {name:?}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn manifest_is_written_at_mode_0600_inside_mode_0700_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("alpha");
        let proj_hub = dir.path().join("hub");
        let manifest = sample_manifest(dir.path(), &proj_a, &proj_hub);

        save(dir.path(), &manifest).unwrap();

        let dir_mode = fs::metadata(lifecycle_dir(dir.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "lifecycle dir must be owner-only (0700)");

        let file_mode = fs::metadata(manifest_path(dir.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "manifest file must be owner-only (0600)");

        let lock_mode = fs::metadata(lock_path(dir.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(lock_mode, 0o600, "lock file must be owner-only (0600)");
    }

    #[test]
    fn falsifier_mismatched_state_dir_is_refused() {
        let fleet_a = tempfile::tempdir().unwrap();
        let fleet_b = tempfile::tempdir().unwrap();
        let proj_a = fleet_a.path().join("alpha");
        let proj_hub = fleet_a.path().join("hub");

        let manifest_a = sample_manifest(fleet_a.path(), &proj_a, &proj_hub);
        save(fleet_a.path(), &manifest_a).unwrap();

        // Copy fleet A's valid manifest verbatim into fleet B's state dir.
        let dest = manifest_path(fleet_b.path());
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(manifest_path(fleet_a.path()), &dest).unwrap();

        // Reading fleet B must refuse fleet A's manifest.
        let err = load(fleet_b.path()).unwrap_err();
        assert!(
            matches!(err, LifecycleManifestError::StateDirMismatch { .. }),
            "expected StateDirMismatch, got {err:?}"
        );

        // Saving fleet A's manifest into fleet B must also be refused before writing.
        let save_err = save(fleet_b.path(), &manifest_a).unwrap_err();
        assert!(
            matches!(save_err, LifecycleManifestError::StateDirMismatch { .. }),
            "expected StateDirMismatch on save, got {save_err:?}"
        );
    }

    #[test]
    fn falsifier_mismatched_project_paths_and_unknown_projects_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("projects/alpha");
        let proj_a_moved = dir.path().join("projects/alpha-other");
        let proj_hub = dir.path().join("projects/hub");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_a_moved).unwrap();
        fs::create_dir_all(&proj_hub).unwrap();

        let manifest = sample_manifest(dir.path(), &proj_a, &proj_hub);
        save(dir.path(), &manifest).unwrap();

        // Matching fleet map (including an extra non-open project) succeeds.
        let mut expected = BTreeMap::new();
        expected.insert("alpha".to_string(), proj_a.clone());
        expected.insert("hub".to_string(), proj_hub.clone());
        expected.insert("beta".to_string(), dir.path().join("projects/beta"));
        assert_eq!(
            load_verified(dir.path(), &expected).unwrap().unwrap(),
            manifest
        );

        // Mismatched project path is refused.
        let mut moved = expected.clone();
        moved.insert("alpha".to_string(), proj_a_moved);
        let err = load_verified(dir.path(), &moved).unwrap_err();
        assert!(
            matches!(
                err,
                LifecycleManifestError::ProjectPathMismatch { ref project, .. } if project == "alpha"
            ),
            "expected ProjectPathMismatch, got {err:?}"
        );

        // Manifest project missing from fleet config is refused.
        let mut missing = expected;
        missing.remove("alpha");
        let err = load_verified(dir.path(), &missing).unwrap_err();
        assert!(
            matches!(
                err,
                LifecycleManifestError::UnknownProject { ref project } if project == "alpha"
            ),
            "expected UnknownProject, got {err:?}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn symlink_alias_to_same_state_dir_matches_while_symlinked_manifest_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real_state = dir.path().join("real-state");
        let link_state = dir.path().join("link-state");
        fs::create_dir_all(&real_state).unwrap();
        std::os::unix::fs::symlink(&real_state, &link_state).unwrap();

        let proj_a = dir.path().join("alpha");
        let proj_hub = dir.path().join("hub");
        let manifest = sample_manifest(&real_state, &proj_a, &proj_hub);
        save(&real_state, &manifest).unwrap();

        // Reaching the exact same state dir through a symlink alias succeeds.
        assert_eq!(load(&link_state).unwrap().unwrap(), manifest);

        // Replacing upgrade-resume.json itself with a symlink is refused.
        let target = dir.path().join("outside.json");
        fs::copy(manifest_path(&real_state), &target).unwrap();
        fs::remove_file(manifest_path(&real_state)).unwrap();
        std::os::unix::fs::symlink(&target, manifest_path(&real_state)).unwrap();

        let err = load(&real_state).unwrap_err();
        assert!(
            matches!(err, LifecycleManifestError::Io(ref io_err) if io_err.kind() == io::ErrorKind::PermissionDenied),
            "expected PermissionDenied symlink refusal, got {err:?}"
        );
    }

    #[test]
    fn validates_project_ask_mail_prod_stop_and_queue_references() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("alpha");
        let proj_hub = dir.path().join("hub");
        let base = sample_manifest(dir.path(), &proj_a, &proj_hub);

        // Relative project path refused.
        let mut m = base.clone();
        m.projects[0].path = "relative/alpha".to_string();
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidField { .. })
        ));

        // Passdown path traversal refused.
        let mut m = base.clone();
        m.projects[0].passdown.path = "../escape/PASSDOWN.md".to_string();
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidField { .. })
        ));

        // Duplicate project name refused.
        let mut m = base.clone();
        let mut dup = m.projects[0].clone();
        dup.path = dir.path().join("alpha-2").to_string_lossy().into_owned();
        m.projects.push(dup);
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::DuplicateProject { .. })
        ));

        // Duplicate project path refused.
        let mut m = base.clone();
        let mut dup_path = m.projects[0].clone();
        dup_path.name = "beta".to_string();
        dup_path.pending_asks[0].holder = "beta".to_string();
        m.projects.push(dup_path);
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::DuplicateProjectPath { .. })
        ));

        // Multiple hubs refused.
        let mut m = base.clone();
        m.projects[0].hub = true;
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::MultipleHubs)
        ));

        // Ask holder mismatch refused.
        let mut m = base.clone();
        m.projects[0].pending_asks[0].holder = "hub".to_string();
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidAskReference { .. })
        ));

        // Ask seq == 0 refused.
        let mut m = base.clone();
        m.projects[0].pending_asks[0].seq = 0;
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidAskReference { .. })
        ));

        // Duplicate ask seq in same project refused.
        let mut m = base.clone();
        let dup_ask = m.projects[0].pending_asks[0].clone();
        m.projects[0].pending_asks.push(dup_ask);
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::DuplicateAskReference { seq: 12, .. })
        ));

        // Mail cursor > high_water refused.
        let mut m = base.clone();
        m.projects[0].pending_mail = Some(PendingMailRange {
            cursor: 50,
            high_water: 47,
        });
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidMailRange { .. })
        ));

        // prod_stop stopped without backup_verified refused.
        let mut m = base.clone();
        m.projects[0].prod_stop = ProdStopState {
            requested: true,
            backup_verified: false,
            stopped: true,
        };
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidProdStopState { .. })
        ));

        // Queue entries with queue_supported == false refused.
        let mut m = base.clone();
        m.queue_supported = false;
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::QueueUnsupportedWithEntries { count: 1 })
        ));

        // Queue entry referencing unknown project refused.
        let mut m = base.clone();
        m.heavy_slot_queue[0].project = "ghost".to_string();
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidQueueReference { .. })
        ));

        // Queue entry with retired role key refused (write surface uses new role names).
        let mut m = base.clone();
        m.heavy_slot_queue[0].role = "fixer".to_string();
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidQueueReference { .. })
        ));

        // Queue entry with deadline before queued_at refused.
        let mut m = base.clone();
        m.heavy_slot_queue[0].deadline = Some("2026-12-04T17:59:59+00:00".to_string());
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidQueueReference { .. })
        ));

        // Duplicate queue request_id refused.
        let mut m = base.clone();
        let dup_req = m.heavy_slot_queue[0].clone();
        m.heavy_slot_queue.push(dup_req);
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::DuplicateQueueRequest { .. })
        ));

        // Non-empty dispatch_queue with dispatch_queue_supported == false refused.
        let mut m = base.clone();
        m.dispatch_queue_supported = false;
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::DispatchQueueUnsupportedWithEntries { count: 1 })
        ));

        // Empty dispatch_queue is valid whether or not the flag is set.
        let mut m = base.clone();
        m.dispatch_queue.clear();
        m.dispatch_queue_supported = false;
        assert!(m.validate().is_ok());
        m.dispatch_queue_supported = true;
        assert!(m.validate().is_ok());

        // Duplicate dispatch_queue task_id refused.
        let mut m = base.clone();
        let dup_ticket = m.dispatch_queue[0].clone();
        m.dispatch_queue.push(dup_ticket);
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::DuplicateDispatchQueueTask { .. })
        ));

        // Ready manifest cannot carry a project failure or rescue conflict.
        let mut m = base.clone();
        m.state = ManifestState::Ready;
        m.projects[0].failure = Some("timed out waiting for wrapped".to_string());
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidManifestState {
                state: ManifestState::Ready,
                ..
            })
        ));

        // Same failure is valid while in Failed or Preparing state.
        m.state = ManifestState::Failed;
        assert!(m.validate().is_ok());

        // Invalid restart note card id refused.
        let mut m = base.clone();
        m.projects[0].restart_notes[0].card = "../bad".to_string();
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidProjectReference { .. })
        ));

        // Blank restart note annotation refused.
        let mut m = base.clone();
        m.projects[0].restart_notes[0].annotation = "   ".to_string();
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidField { .. })
        ));

        // halt_owned_by_prep requires non-empty halt_reason.
        let mut m = base;
        m.fleet.halt_reason = None;
        assert!(matches!(
            m.validate(),
            Err(LifecycleManifestError::InvalidField { .. })
        ));
    }

    #[test]
    fn new_preparing_and_state_parsing_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = LifecycleManifest::new_preparing(
            dir.path().to_string_lossy(),
            dir.path().join("config.toml").to_string_lossy(),
            "2026-12-04T18:00:00+00:00",
            FleetSnapshot {
                max_concurrent: 3,
                seat_caps: BTreeMap::new(),
                halt_reason: Some("fleet upgrade-prep: scheduled".to_string()),
                halt_owned_by_prep: true,
                halt_owner_token: None,
            },
        );
        assert_eq!(manifest.state, ManifestState::Preparing);
        assert!(!manifest.queue_supported);
        assert!(manifest.heavy_slot_queue.is_empty());
        assert!(!manifest.dispatch_queue_supported);
        assert!(manifest.dispatch_queue.is_empty());
        save(dir.path(), &manifest).unwrap();
        assert_eq!(load(dir.path()).unwrap().unwrap(), manifest);

        for state in [
            ManifestState::Preparing,
            ManifestState::Ready,
            ManifestState::Resuming,
            ManifestState::Failed,
            ManifestState::Consumed,
        ] {
            assert_eq!(state.to_string().parse::<ManifestState>().unwrap(), state);
            assert_eq!(state.is_terminal(), state == ManifestState::Consumed);
        }
        assert!("unknown".parse::<ManifestState>().is_err());
    }

    #[test]
    fn a_manifest_without_dispatch_queue_fields_loads() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path();
        let config_path = state_dir.join("config.toml");
        let payload = format!(
            r#"{{"schema_version":1,"kind":"upgrade-resume","state":"preparing","state_dir":{state},"created_at":"2026-12-04T18:00:00+00:00","config_path":{config},"fleet":{{"max_concurrent":1,"halt_owned_by_prep":false}},"projects":[],"queue_supported":false,"heavy_slot_queue":[]}}"#,
            state = serde_json::to_string(&state_dir.to_string_lossy().into_owned()).unwrap(),
            config = serde_json::to_string(&config_path.to_string_lossy().into_owned()).unwrap(),
        );
        fs::create_dir_all(lifecycle_dir(state_dir)).unwrap();
        fs::write(manifest_path(state_dir), payload.as_bytes()).unwrap();
        let loaded = load(state_dir).unwrap().expect("older manifest must load");
        assert!(!loaded.dispatch_queue_supported);
        assert!(loaded.dispatch_queue.is_empty());
    }

    #[test]
    fn remove_deletes_manifest_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("alpha");
        let proj_hub = dir.path().join("hub");
        let manifest = sample_manifest(dir.path(), &proj_a, &proj_hub);

        assert!(!remove(dir.path()).unwrap());
        save(dir.path(), &manifest).unwrap();
        assert!(load(dir.path()).unwrap().is_some());

        assert!(remove(dir.path()).unwrap());
        assert_eq!(load(dir.path()).unwrap(), None);
        assert!(!remove(dir.path()).unwrap());
    }

    #[test]
    fn rescue_reports_round_trip_and_validate() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("alpha");
        let proj_hub = dir.path().join("hub");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_hub).unwrap();

        let mut manifest = sample_manifest(dir.path(), &proj_a, &proj_hub);
        manifest.projects[0].rescue_reports = vec![LaneRescueReport {
            lane: "20261205-builder-111111".to_string(),
            copied: vec![".multiverse/tasks/20261205-builder-111111/result.md".to_string()],
            skipped: vec![
                ".multiverse/worktrees/20261205-builder-111111/.multiverse/tasks/20261205-builder-111111/venv".to_string(),
            ],
            error: None,
        }];
        save(dir.path(), &manifest).unwrap();
        assert_eq!(load(dir.path()).unwrap().unwrap(), manifest);

        // A Ready manifest cannot carry a lane rescue error even if
        // rescue_conflicts was left empty.
        let mut ready_with_err = manifest.clone();
        ready_with_err.state = ManifestState::Ready;
        ready_with_err.projects[0].rescue_reports[0].error =
            Some("rescue conflict: result.md".to_string());
        assert!(matches!(
            ready_with_err.validate(),
            Err(LifecycleManifestError::InvalidManifestState {
                state: ManifestState::Ready,
                ..
            })
        ));

        // Same lane error is valid while Failed or Preparing.
        ready_with_err.state = ManifestState::Failed;
        assert!(ready_with_err.validate().is_ok());

        // Duplicate lane report refused.
        let mut dup = manifest.clone();
        let copy = dup.projects[0].rescue_reports[0].clone();
        dup.projects[0].rescue_reports.push(copy);
        assert!(matches!(
            dup.validate(),
            Err(LifecycleManifestError::InvalidProjectReference { .. })
        ));

        // Invalid lane identifier refused.
        let mut bad_lane = manifest.clone();
        bad_lane.projects[0].rescue_reports[0].lane = "../escape".to_string();
        assert!(matches!(
            bad_lane.validate(),
            Err(LifecycleManifestError::InvalidProjectReference { .. })
        ));

        // Path traversal in copied or skipped refused.
        let mut bad_copied = manifest.clone();
        bad_copied.projects[0].rescue_reports[0].copied = vec!["../outside.md".to_string()];
        assert!(matches!(
            bad_copied.validate(),
            Err(LifecycleManifestError::InvalidField { .. })
        ));

        let mut bad_skipped = manifest.clone();
        bad_skipped.projects[0].rescue_reports[0].skipped = vec!["/abs/venv".to_string()];
        assert!(matches!(
            bad_skipped.validate(),
            Err(LifecycleManifestError::InvalidField { .. })
        ));

        // Blank error text refused.
        let mut blank_err = manifest;
        blank_err.state = ManifestState::Failed;
        blank_err.projects[0].rescue_reports[0].error = Some("   ".to_string());
        assert!(matches!(
            blank_err.validate(),
            Err(LifecycleManifestError::InvalidField { .. })
        ));
    }

    #[test]
    fn rename_records_alias_rewrites_holder_and_keeps_raw_asker() {
        let dir = tempfile::tempdir().unwrap();
        let proj_a = dir.path().join("alpha");
        let proj_hub = dir.path().join("hub");
        let mut manifest = sample_manifest(dir.path(), &proj_a, &proj_hub);
        // A manifest written before `previous_names` existed omits the key
        // and must still load; an unrenamed snapshot still serializes
        // without it (byte-compatible with older readers).
        let legacy = to_bytes(&manifest).unwrap();
        assert!(!String::from_utf8_lossy(&legacy).contains("previous_names"));
        assert_eq!(parse_bytes(&legacy, dir.path()).unwrap(), manifest);

        // `hub` asked `alpha`; also make alpha the asker of an ask hub holds.
        manifest.projects[1].pending_asks.push(PendingAskRef {
            holder: "hub".to_string(),
            asker: "alpha".to_string(),
            seq: 3,
        });
        let moved = dir.path().join("beta");
        assert!(rename_project_in_manifest(
            &mut manifest,
            "alpha",
            "beta",
            Some(&moved)
        ));
        let beta = &manifest.projects[0];
        assert_eq!(beta.name, "beta");
        assert_eq!(beta.previous_names, vec!["alpha".to_string()]);
        assert_eq!(beta.path, moved.to_string_lossy());
        assert_eq!(beta.pending_asks[0].holder, "beta");
        assert_eq!(beta.pending_asks[0].asker, "hub");
        // The asker is the raw `from_project` in hub's append-only log.
        assert_eq!(manifest.projects[1].pending_asks[0].asker, "alpha");
        assert_eq!(manifest.heavy_slot_queue[0].project, "beta");
        assert_eq!(manifest.dispatch_queue[0].project, "beta");
        let bytes = to_bytes(&manifest).unwrap();
        assert_eq!(parse_bytes(&bytes, dir.path()).unwrap(), manifest);

        // Renaming back drops the self-alias and records the other name.
        assert!(rename_project_in_manifest(
            &mut manifest,
            "beta",
            "alpha",
            None
        ));
        assert_eq!(
            manifest.projects[0].previous_names,
            vec!["beta".to_string()]
        );
    }
}
