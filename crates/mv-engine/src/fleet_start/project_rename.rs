//! Transactional project rename: `multiverse projects rename <old> <new>
//! [--path <new-dir>] [--dry-run] [--wait <dur>]`.
//!
//! Renames a registered project across config, fleet state, standing
//! directives, optional repo directory (with `git worktree repair`), the
//! Herdr workspace tab label, and live Nexus/lane agent names without
//! rewriting append-only project logs
//! (`routing.log`). Instead, `<old>` is recorded in
//! `[projects.<new>].previous_names` so readers attach pre-rename history to
//! `<new>` and report clear `renamed to <new>` messages on old-name lookups.
//!
//! # Locking
//!
//! A non-dry-run rename reads, plans, backs up, applies, and (on failure)
//! rolls back every store while holding that store's own lock, acquired in
//! this one global order and released in reverse:
//!
//! 1. lifecycle lock (`<state>/lifecycle/upgrade-resume.lock`) — manifest
//!    and each project's `.multiverse/upgrade-recovery.json` sidecar
//!    (upgrade prep/resume hold it across their own sidecar writes);
//! 2. config lock (`<config.toml>.lock`);
//! 3. fleet lock (`<state>/dispatch.lock`) — `grant-state.json`, dispatch;
//! 4. dispatch-queue lock (`<state>/dispatch-queue/queue.lock`) — waiting
//!    tickets, only when `dispatch-queue/` already exists (a missing
//!    directory is skipped and nothing is created);
//! 5. breaker lock (`<state>/breaker-state.json.lock`);
//! 6. hub episode lock (`<hub>/.multiverse/notify-state.json.lock`);
//! 7. fleet notify rate lock (`<state>/notify-state.json.lock`) —
//!    `notify-state.json` and `notify-outbox.jsonl`;
//! 8. with `--path` only, the project's routing-log lock
//!    (`<old root>/.multiverse/routing.log.lock`), so no mail append can
//!    interleave with the repo move.
//!
//! Existing nested holders agree with this order: dispatch takes breaker
//! after the fleet lock, sweep takes the fleet notify lock (picker push)
//! and the hub routing log while holding the hub episode lock, and upgrade
//! prep/resume take the routing log while holding the lifecycle lock.
//!
//! Mail writers do not take the config lock. A sender that resolved the
//! old config before the rename can still append an `<old>`-addressed row
//! afterwards; without `--path` that row lands in the same routing log and
//! alias-aware readers attach it to `<new>` (no loss). With `--path`, a
//! routing-log handle opened for the old root refuses to append once the
//! root has moved (`ProjectLog`'s moved-root check), so the sender fails
//! loudly instead of writing into an orphaned directory.
//!
//! # Windows
//!
//! `--path` is refused there. The rename holds the routing-log lock inside the
//! directory it would move, and Windows moves no directory with an open file in
//! it. Every file that is rewritten or restored becomes private, whatever its
//! access list was.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use mv_config::edit;
use mv_config::load::{self, Config};
use mv_config::roles::Role;
use mv_core::atomic::{flush_entries, write_atomic};
use mv_core::lock;
use mv_herdr::argv;
use mv_herdr::listing::{parse_herdr_listing, HerdrListing, NeedsCwd};
use mv_state::activity::HUB_PROJECT_NAME;
use mv_state::{
    breaker_store, grant_store, heavy_store, lifecycle, notify, notify_episodes, queue_store, tasks,
};
#[cfg(test)]
use serde_json::Value;
use toml_edit::DocumentMut;

use super::{rename_agent, rename_workspace, FleetState};
use crate::directives;
use crate::runner::{naming, Herdr};

const POLL_INTERVAL: Duration = Duration::from_millis(200);
const LISTING_TIMEOUT: Duration = Duration::from_secs(10);

/// Input parameters for a project rename operation.
#[derive(Debug, Clone)]
pub struct RenameRequest {
    pub config_path: PathBuf,
    pub state_dir: PathBuf,
    pub old_name: String,
    pub new_name: String,
    pub new_path: Option<PathBuf>,
    pub dry_run: bool,
    pub wait: Option<Duration>,
}

/// Typed failure so `mv-cli` maps config/lookup issues to exit 3 and
/// operational refusals / rollback failures to exit 1.
#[derive(Debug, thiserror::Error)]
pub enum RenameError {
    /// Unknown routing history cannot establish that a project is stopped.
    #[error("cannot verify project {project:?}: {error}; refusing rename")]
    RoutingHistoryUnreadable {
        project: String,
        error: mv_state::log::HistoryUnreadable,
    },
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Refused(String),
}

/// Result of a dry-run or applied rename.
#[derive(Debug, Clone)]
pub struct RenameOutcome {
    pub dry_run: bool,
    pub plan_lines: Vec<String>,
    pub backup_dir: Option<PathBuf>,
    pub warnings: Vec<String>,
}

/// Deterministic failure-injection points for testing rollback without
/// touching production behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailPoint {
    AfterConfigWrite,
    AfterStateWrite(usize),
    AfterDirectiveMove,
    AfterRepoMove,
    /// Run the real `git worktree repair` for the first registered worktree
    /// only (mutating its pointer files), then fail.
    DuringWorktreeRepair,
    AfterWorktreeRepair,
}

#[derive(Debug, Clone)]
struct FileUpdate {
    label: String,
    path: PathBuf,
    new_bytes: Vec<u8>,
    original_mode: FileMode,
}

#[derive(Debug, Clone)]
struct DirectiveMove {
    from: PathBuf,
    to: PathBuf,
}

#[derive(Debug, Clone)]
struct WorktreeRecord {
    /// Path to `.git/worktrees/<id>/gitdir` under the old repo root.
    admin_gitdir_rel: PathBuf,
    /// Worktree root path after moving the repo (`old -> new` for internal
    /// worktrees, unchanged for external worktrees).
    post_move_wt_dir: PathBuf,
    /// Original `<wt>/.git` file path (before move) for backup/rollback.
    pre_move_wt_git_file: PathBuf,
}

#[derive(Debug, Clone)]
struct RepoMove {
    from: PathBuf,
    to: PathBuf,
    worktrees: Vec<WorktreeRecord>,
}

#[derive(Debug, Clone)]
struct WorkspaceRename {
    workspace_id: String,
    old_label: String,
    new_label: String,
}

#[derive(Debug, Clone)]
struct AgentRename {
    pane_id: String,
    old_name: String,
    new_name: String,
}

#[derive(Debug, Clone)]
struct RenamePlan {
    config_update: FileUpdate,
    state_updates: Vec<FileUpdate>,
    directive_move: Option<DirectiveMove>,
    repo_move: Option<RepoMove>,
    workspace_rename: Option<WorkspaceRename>,
    agent_renames: Vec<AgentRename>,
    plan_lines: Vec<String>,
    /// What the plan had to leave out; passed on in [`RenameOutcome`].
    warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct BackedUpFile {
    original_path: PathBuf,
    backup_path: PathBuf,
    original_mode: FileMode,
}

/// Run `projects rename` end-to-end with no injected failure.
pub fn execute_rename(
    request: &RenameRequest,
    herdr: &mut impl Herdr,
) -> Result<RenameOutcome, RenameError> {
    execute_rename_with_hook(request, herdr, None)
}

/// Run `projects rename`, optionally injecting a failure at `fail_at` to test
/// byte-identical rollback from backup.
pub fn execute_rename_with_hook(
    request: &RenameRequest,
    herdr: &mut impl Herdr,
    fail_at: Option<FailPoint>,
) -> Result<RenameOutcome, RenameError> {
    execute_rename_inner(request, herdr, fail_at, &|| {}, &|| {})
}

/// Every lock an applying rename holds, in the module doc's global order.
/// Fields drop in declaration order, so they release in reverse.
struct RenameLocks {
    _routing: Option<lock::LockGuard>,
    _notify: lock::LockGuard,
    _episodes: Option<lock::LockGuard>,
    _breaker: lock::LockGuard,
    _queue: Option<lock::LockGuard>,
    _fleet: lock::LockGuard,
    _config: lock::LockGuard,
    _lifecycle: lifecycle::LifecycleLock,
}

/// `after_plan` runs once the plan is built under every store lock and
/// before backup; `after_repo_move` runs immediately after `fs::rename`
/// moves the repository directory and before worktree repair — both are
/// test seams for deterministic concurrent-writer checks.
fn execute_rename_inner(
    request: &RenameRequest,
    herdr: &mut impl Herdr,
    fail_at: Option<FailPoint>,
    after_plan: &dyn Fn(),
    after_repo_move: &dyn Fn(),
) -> Result<RenameOutcome, RenameError> {
    if !request.config_path.is_file() {
        return Err(RenameError::Config(format!(
            "no config file found at {}; run `multiverse doctor`",
            request.config_path.display()
        )));
    }
    let canonical_config = fs::canonicalize(&request.config_path).map_err(|error| {
        RenameError::Config(format!(
            "cannot resolve {}: {error}",
            request.config_path.display()
        ))
    })?;

    // Step 1: initial validation & wait-for-idle loop (without holding locks).
    let initial_config =
        load::load_config(&canonical_config).map_err(|e| RenameError::Config(e.to_string()))?;
    validate_names_and_paths(&initial_config, request)?;

    let project_root = initial_config
        .projects
        .get(&request.old_name)
        .and_then(|p| p.path.value())
        .map(PathBuf::from);
    wait_for_no_running_lanes(
        &initial_config,
        &request.state_dir,
        &request.old_name,
        project_root.as_deref(),
        request.wait,
        request.dry_run,
        herdr,
    )?;

    if request.dry_run {
        // Planning only reads; no lock files, quarantines, or writes.
        let plan = build_plan(&canonical_config, &initial_config, request, herdr)?;
        return Ok(RenameOutcome {
            dry_run: true,
            plan_lines: plan.plan_lines,
            backup_dir: None,
            warnings: plan.warnings,
        });
    }

    // Step 2: take every store lock in the module doc's global order, then
    // reload and re-verify so a concurrent writer cannot slip in between
    // check, plan, backup, and apply.
    let lock_err = |what: &str, e: &dyn std::fmt::Display| {
        RenameError::Refused(format!("could not acquire {what} lock: {e}"))
    };
    let lifecycle_lock =
        lifecycle::acquire_lock(&request.state_dir).map_err(|e| lock_err("lifecycle", &e))?;
    let mut config_lock_path = canonical_config.as_os_str().to_owned();
    config_lock_path.push(".lock");
    let config_lock =
        lock::acquire_sidecar_preserving_parent(Path::new(&config_lock_path), "config rename")
            .map_err(|e| lock_err("config", &e))?;
    let fleet_lock = lock::acquire_default(&grant_store::lock_path(&request.state_dir), "fleet")
        .map_err(|e| lock_err("fleet", &e))?;
    let queue_lock = if queue_store::queue_dir(&request.state_dir).is_dir() {
        Some(
            lock::acquire_default(
                &queue_store::lock_path(&request.state_dir),
                "dispatch-queue",
            )
            .map_err(|e| lock_err("dispatch-queue", &e))?,
        )
    } else {
        None
    };

    let config =
        load::load_config(&canonical_config).map_err(|e| RenameError::Config(e.to_string()))?;
    validate_names_and_paths(&config, request)?;
    let locked_project_root = config
        .projects
        .get(&request.old_name)
        .and_then(|p| p.path.value())
        .map(PathBuf::from);

    let breaker_lock =
        breaker_store::acquire_lock(&request.state_dir).map_err(|e| lock_err("breaker", &e))?;
    let episodes_lock = match hub_root(&config) {
        Some(hub) if hub.is_dir() => Some(
            notify_episodes::lock_blocking(&hub).map_err(|e| lock_err("hub notify episode", &e))?,
        ),
        _ => None,
    };
    let notify_lock =
        notify::lock_rate_state(&request.state_dir).map_err(|e| lock_err("notify", &e))?;
    let routing_lock = match (&request.new_path, &locked_project_root) {
        (Some(_), Some(root)) if root.is_dir() => Some(
            lock::acquire(
                &root.join(".multiverse").join("routing.log.lock"),
                "activity",
                mv_state::activity::LOCK_TIMEOUT,
            )
            .map_err(|e| lock_err("project routing log", &e))?,
        ),
        _ => None,
    };
    let _locks = RenameLocks {
        _routing: routing_lock,
        _notify: notify_lock,
        _episodes: episodes_lock,
        _breaker: breaker_lock,
        _queue: queue_lock,
        _fleet: fleet_lock,
        _config: config_lock,
        _lifecycle: lifecycle_lock,
    };

    let running = find_running_lanes(
        &config,
        &request.state_dir,
        &request.old_name,
        locked_project_root.as_deref(),
        herdr,
    )?;
    if !running.is_empty() {
        return Err(RenameError::Refused(format!(
            "cannot rename project {:?}: running lane(s) detected: {} (retry with --wait <dur>)",
            request.old_name,
            running.join(", ")
        )));
    }

    let plan = build_plan(&canonical_config, &config, request, herdr)?;
    after_plan();

    // Step 3: write timestamped backup under state_dir BEFORE changing anything.
    let (backup_dir, backups, worktree_backups) = create_backup(
        &request.state_dir,
        &request.old_name,
        &request.new_name,
        &plan,
    )?;

    // Step 4: apply all filesystem/state changes; roll back from backup on ANY error.
    let mut applied = AppliedSteps::default();
    if let Err(apply_err) = apply_plan(&plan, fail_at, &mut applied, after_repo_move) {
        let rollback_errors = rollback(&plan, &backups, &worktree_backups, &applied);
        let rollback_note = if rollback_errors.is_empty() {
            "all changes were rolled back from backup".to_string()
        } else {
            format!(
                "rollback encountered errors: {}",
                rollback_errors.join("; ")
            )
        };
        return Err(RenameError::Refused(format!(
            "rename failed: {apply_err}; {rollback_note} (backup kept at {})",
            backup_dir.display()
        )));
    }

    // Step 5: rename Herdr workspace label and live agents. Failure is a
    // warning, NEVER a rollback.
    let mut warnings = plan.warnings.clone();
    if let Some(ws) = &plan.workspace_rename {
        if let Err(err) = rename_workspace(herdr, &ws.workspace_id, &ws.new_label) {
            warnings.push(format!(
                "Herdr workspace {} ({}) could not be renamed to {}: {err}",
                ws.workspace_id, ws.old_label, ws.new_label
            ));
        }
    }
    for agent in &plan.agent_renames {
        if let Err(err) = rename_agent(herdr, &agent.pane_id, &agent.new_name) {
            warnings.push(format!(
                "Herdr agent {} ({}) could not be renamed to {}: {err}",
                agent.pane_id, agent.old_name, agent.new_name
            ));
        }
    }

    Ok(RenameOutcome {
        dry_run: false,
        plan_lines: plan.plan_lines,
        backup_dir: Some(backup_dir),
        warnings,
    })
}

fn hub_root(config: &Config) -> Option<PathBuf> {
    config
        .projects
        .get(HUB_PROJECT_NAME)
        .and_then(|p| p.path.value())
        .map(PathBuf::from)
}

fn validate_names_and_paths(config: &Config, request: &RenameRequest) -> Result<(), RenameError> {
    let old = request.old_name.as_str();
    let new = request.new_name.as_str();

    if !config.projects.contains_key(old) {
        if let Some(current) = config.renamed_to(old) {
            return Err(RenameError::Config(format!(
                "project {old} was renamed to {current}; use {current} instead"
            )));
        }
        let mut known: Vec<&str> = config.projects.keys().map(String::as_str).collect();
        known.sort_unstable();
        let known_str = if known.is_empty() {
            "(none)".to_string()
        } else {
            known.join(", ")
        };
        return Err(RenameError::Config(format!(
            "no such project: {old}; configured: {known_str} (see `multiverse projects`)"
        )));
    }
    if old == HUB_PROJECT_NAME {
        return Err(RenameError::Refused(format!(
            "cannot rename the built-in hub project {HUB_PROJECT_NAME:?}"
        )));
    }
    if !mv_core::id::is_valid_identifier(new) {
        return Err(RenameError::Refused(format!(
            "invalid project name {new:?}: must match ^[A-Za-z0-9][A-Za-z0-9._-]{{0,63}}$"
        )));
    }
    if new == HUB_PROJECT_NAME {
        return Err(RenameError::Refused(format!(
            "cannot rename a project to the reserved hub name {HUB_PROJECT_NAME:?}"
        )));
    }
    if new == old {
        return Err(RenameError::Refused(format!(
            "project is already named {old:?}"
        )));
    }
    if config.projects.contains_key(new) {
        return Err(RenameError::Refused(format!(
            "project {new:?} already exists in config"
        )));
    }
    if let Some(owner) = config.renamed_to(new) {
        if owner != old {
            return Err(RenameError::Refused(format!(
                "project name {new:?} is already a historical alias (previous_names) for project {owner:?}"
            )));
        }
    }

    // Directives target collision / symlink safety check.
    let dir_root = directives::directives_root(&request.state_dir);
    let old_dir_file = directives::directives_path(&dir_root, old)
        .map_err(|e| RenameError::Refused(e.to_string()))?;
    let new_dir_file = directives::directives_path(&dir_root, new)
        .map_err(|e| RenameError::Refused(e.to_string()))?;
    if let Ok(meta) = fs::symlink_metadata(&old_dir_file) {
        if meta.file_type().is_symlink() {
            return Err(RenameError::Refused(format!(
                "refusing symlinked directive file {}",
                old_dir_file.display()
            )));
        }
        if fs::symlink_metadata(&new_dir_file).is_ok() {
            return Err(RenameError::Refused(format!(
                "directive file for {new:?} already exists at {}",
                new_dir_file.display()
            )));
        }
    }

    // Validate `--path <new-dir>` if requested.
    if let Some(raw_target) = &request.new_path {
        if cfg!(windows) {
            return Err(RenameError::Refused(format!(
                "moving the directory of project {old:?} with --path is not supported on Windows yet; \
                 rename the project without --path"
            )));
        }
        let project = &config.projects[old];
        let old_raw = project.path.value().ok_or_else(|| {
            RenameError::Config(format!("project {old:?} has an unfilled path placeholder"))
        })?;
        let old_path = fs::canonicalize(old_raw).map_err(|e| {
            RenameError::Refused(format!(
                "project {old:?} directory {old_raw:?} cannot be resolved: {e}"
            ))
        })?;
        if !old_path.is_dir() {
            return Err(RenameError::Refused(format!(
                "project {old:?} path {} is not a directory",
                old_path.display()
            )));
        }
        let target = resolve_new_dir(raw_target)?;
        if fs::symlink_metadata(&target).is_ok() {
            return Err(RenameError::Refused(format!(
                "target path {} already exists",
                target.display()
            )));
        }
        if target.starts_with(&old_path) {
            return Err(RenameError::Refused(format!(
                "cannot move {} into a subdirectory of itself ({})",
                old_path.display(),
                target.display()
            )));
        }
        let target_parent = target.parent().ok_or_else(|| {
            RenameError::Refused(format!(
                "target path {} has no parent directory",
                target.display()
            ))
        })?;
        let parent_meta = fs::metadata(target_parent).map_err(|e| {
            RenameError::Refused(format!(
                "target parent directory {} does not exist or is unreadable: {e}",
                target_parent.display()
            ))
        })?;
        if !parent_meta.is_dir() {
            return Err(RenameError::Refused(format!(
                "target parent {} is not a directory",
                target_parent.display()
            )));
        }
        #[cfg(unix)]
        {
            let old_meta = fs::metadata(&old_path).map_err(|e| {
                RenameError::Refused(format!("cannot stat {}: {e}", old_path.display()))
            })?;
            check_same_filesystem(old_meta.dev(), parent_meta.dev(), &old_path, &target)?;
        }

        for (other_name, other_project) in &config.projects {
            if other_name == old {
                continue;
            }
            if let Some(other_raw) = other_project.path.value() {
                let other_resolved =
                    fs::canonicalize(other_raw).unwrap_or_else(|_| PathBuf::from(other_raw));
                if other_resolved == target {
                    return Err(RenameError::Refused(format!(
                        "target path {} is already registered to project {other_name:?}",
                        target.display()
                    )));
                }
            }
        }
    }

    Ok(())
}

/// Separate helper so cross-device refusal is directly unit-testable on a
/// single-mount host.
#[cfg(unix)]
pub(crate) fn check_same_filesystem(
    old_dev: u64,
    target_parent_dev: u64,
    old_path: &Path,
    target_path: &Path,
) -> Result<(), RenameError> {
    if old_dev != target_parent_dev {
        return Err(RenameError::Refused(format!(
            "cannot move {} to {}: paths are on different filesystems (cross-device rename refused)",
            old_path.display(),
            target_path.display()
        )));
    }
    Ok(())
}

/// Resolve a `--path <new-dir>` argument: expand `~`, resolve against cwd,
/// canonicalize the existing parent directory, and join the final component.
fn resolve_new_dir(raw: &Path) -> Result<PathBuf, RenameError> {
    let raw_str = raw.to_string_lossy();
    if raw_str.trim().is_empty() || raw_str.contains('\0') {
        return Err(RenameError::Refused("--path must not be empty".into()));
    }
    let home = load::home_dir_from_env();
    let expanded = if raw_str == "~" {
        home
    } else if let Some(rest) = raw_str.strip_prefix("~/") {
        home.join(rest)
    } else {
        raw.to_path_buf()
    };
    let cwd = std::env::current_dir()
        .map_err(|e| RenameError::Refused(format!("cannot read current directory: {e}")))?;
    let abs = load::resolve_config_path(&expanded, &cwd);
    let file_name = abs.file_name().ok_or_else(|| {
        RenameError::Refused(format!("--path {} must name a directory", raw.display()))
    })?;
    let parent = abs.parent().ok_or_else(|| {
        RenameError::Refused(format!("--path {} has no parent directory", raw.display()))
    })?;
    let canonical_parent = fs::canonicalize(parent).map_err(|e| {
        RenameError::Refused(format!(
            "target parent directory {} does not exist or is unreadable: {e}",
            parent.display()
        ))
    })?;
    Ok(canonical_parent.join(file_name))
}

fn wait_for_no_running_lanes(
    config: &Config,
    state_dir: &Path,
    project_name: &str,
    project_root: Option<&Path>,
    wait: Option<Duration>,
    dry_run: bool,
    herdr: &mut impl Herdr,
) -> Result<(), RenameError> {
    let deadline = wait.map(|d| Instant::now() + d);
    loop {
        // Fail closed: a source that cannot be read never reads as idle.
        let running = find_running_lanes(config, state_dir, project_name, project_root, herdr)?;
        if running.is_empty() {
            return Ok(());
        }
        if dry_run {
            return Err(RenameError::Refused(format!(
                "cannot rename project {project_name:?}: running lane(s) detected: {} (retry with --wait <dur>)",
                running.join(", ")
            )));
        }
        match deadline {
            Some(end) if Instant::now() < end => {
                let remaining = end.saturating_duration_since(Instant::now());
                thread::sleep(POLL_INTERVAL.min(remaining));
            }
            Some(_) => {
                return Err(RenameError::Refused(format!(
                    "timed out waiting for running lane(s) of {project_name:?} to finish: {}",
                    running.join(", ")
                )));
            }
            None => {
                return Err(RenameError::Refused(format!(
                    "cannot rename project {project_name:?}: running lane(s) detected: {} (retry with --wait <dur>)",
                    running.join(", ")
                )));
            }
        }
    }
}

/// Detect any running or in-flight worker lane for `project_name`.
///
/// Checks three sources:
/// 1. Project routing log + status files (`mv_state::tasks::sweep_tasks`):
///    any task that is neither recorded nor has a terminal status file.
/// 2. Live Herdr worker agents (`herdr agent list`, excluding Nexus sessions):
///    any worker attributed to `project_name` whose status is not settled or
///    whose task is not terminal.
/// 3. Live heavy-slot tickets (`heavy_store::snapshot`) naming `project_name`.
///
/// Fails closed: a Herdr transport failure, a nonzero or protocol-error
/// reply, a payload without a `result.agents` array, or an unreadable heavy
/// slot directory is an error, never "no lanes running" — the rename
/// promises to refuse while lanes run, so an unknown answer refuses too.
pub fn find_running_lanes(
    config: &Config,
    state_dir: &Path,
    project_name: &str,
    project_root: Option<&Path>,
    herdr: &mut impl Herdr,
) -> Result<Vec<String>, RenameError> {
    let mut running = Vec::new();
    let mut terminal_panes = std::collections::HashSet::new();
    let mut terminal_agents = std::collections::HashSet::new();
    let mut reported_tasks = std::collections::HashSet::new();

    if let Some(root) = project_root {
        if root.exists() {
            for task in tasks::sweep_tasks_checked(root).map_err(|error| {
                RenameError::RoutingHistoryUnreadable {
                    project: project_name.to_string(),
                    error,
                }
            })? {
                let is_terminal = task.recorded || task.file_status.is_some();
                if is_terminal {
                    if let Some(pane) = task.pane {
                        terminal_panes.insert(pane);
                    }
                    if let Some(agent) = task.agent {
                        terminal_agents.insert(agent);
                    }
                } else {
                    reported_tasks.insert(task.task_id.clone());
                    let detail = match &task.pane {
                        Some(pane) => format!("task {} (pane {pane})", task.task_id),
                        None => format!("task {} (no terminal status)", task.task_id),
                    };
                    running.push(detail);
                }
            }
        }
    }

    let unavailable = |detail: String| {
        RenameError::Refused(format!(
            "cannot verify that project {project_name:?} has no running lanes: {detail}; refusing rename"
        ))
    };
    {
        let result = herdr
            .call(&argv::agent_list(), LISTING_TIMEOUT)
            .map_err(|e| unavailable(format!("`herdr agent list` failed: {e}")))?;
        if !result.ok() {
            return Err(unavailable(format!(
                "`herdr agent list` returned exit {}: {}",
                result.returncode,
                result.message()
            )));
        }
        let payload = result.payload.as_ref().ok_or_else(|| {
            unavailable("`herdr agent list` reply has no result.agents array".to_string())
        })?;
        let agents =
            parse_herdr_listing(&payload.to_string(), HerdrListing::Agents, NeedsCwd::Always)
                .map_err(unavailable)?;
        {
            let canonical_wt_root = project_root
                .and_then(|r| fs::canonicalize(r).ok())
                .map(|r| r.join(".multiverse").join("worktrees"));
            for agent in &agents {
                let name = agent.name.as_deref().unwrap_or_default();
                let pane_id = agent.pane_id.as_str();
                let status = agent.agent_status.as_deref().unwrap_or("unknown");
                let cwd = agent.foreground_cwd.as_deref().or(agent.cwd.as_deref());

                if is_nexus_agent(config, project_name, name) {
                    continue;
                }
                let in_project_worktree = canonical_wt_root.as_ref().is_some_and(|wt_root| {
                    cwd.and_then(|c| fs::canonicalize(c).ok())
                        .is_some_and(|c| c.starts_with(wt_root))
                });
                let named_worker = is_project_worker_name(config, project_name, name);
                if !in_project_worktree && !named_worker {
                    continue;
                }

                let settled_status = matches!(status, "idle" | "done");
                let known_terminal =
                    terminal_panes.contains(pane_id) || terminal_agents.contains(name);
                if settled_status && known_terminal {
                    continue;
                }
                let label = if name.is_empty() { pane_id } else { name };
                let entry = format!("agent {label} ({status})");
                if !running
                    .iter()
                    .any(|r| r.contains(pane_id) && !pane_id.is_empty())
                {
                    running.push(entry);
                }
            }
        }
    }

    let snap = heavy_store::snapshot(state_dir)
        .map_err(|e| unavailable(format!("cannot read heavy-slot state: {e}")))?;
    {
        for pool in snap.pools {
            let tickets = pool
                .holders
                .into_iter()
                .map(|h| h.ticket)
                .chain(pool.waiting.into_iter().map(|w| w.ticket));
            for record in tickets {
                if record.project.as_deref() == Some(project_name) {
                    let id = record.task_id.unwrap_or(record.request_id);
                    if !reported_tasks.contains(&id) {
                        running.push(format!("heavy-slot job {id} (pool {})", pool.pool));
                    }
                }
            }
        }
    }

    Ok(running)
}

fn is_nexus_agent(config: &Config, project_name: &str, agent_name: &str) -> bool {
    if agent_name == project_name {
        return true;
    }
    let Some(project) = config.projects.get(project_name) else {
        return false;
    };
    let short = project.short.as_deref().unwrap_or("");
    config
        .nexus_account(project_name)
        .into_iter()
        .any(|account| {
            [
                super::nexus_agent_name(project_name, &account.short, short),
                super::nexus_legacy_agent_name(project_name, &account.short, short),
            ]
            .into_iter()
            .filter_map(Result::ok)
            .any(|candidate| candidate == agent_name)
        })
}

fn is_project_worker_name(config: &Config, project_name: &str, agent_name: &str) -> bool {
    if agent_name.is_empty() {
        return false;
    }
    let Some(project) = config.projects.get(project_name) else {
        return false;
    };
    let short = project.short.as_deref().unwrap_or("");
    for (role, accounts) in &project.chains {
        if *role == Role::Nexus {
            continue;
        }
        let role_codes = [
            &role.config_key()[..role.config_key().len().min(4)],
            &role.legacy_config_key()[..role.legacy_config_key().len().min(4)],
        ];
        for account_name in accounts {
            let Some(account) = config.accounts.get(account_name) else {
                continue;
            };
            for role_code in role_codes {
                if let Ok(base) =
                    naming::agent_name(project_name, role_code, None, &account.short, short)
                {
                    if agent_name == base
                        || agent_name
                            .strip_prefix(&base)
                            .and_then(|s| s.strip_prefix('-'))
                            .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Four-character role codes `naming::agent_name` receives from start
/// (Nexus current + Python-era) and dispatch (each role's config key),
/// plus the truncated legacy config keys `is_project_worker_name` already
/// uses so a live pane minted under either vocabulary still remaps.
fn naming_role_codes() -> BTreeSet<&'static str> {
    let mut codes = BTreeSet::new();
    for role in Role::ALL {
        let current = role.config_key();
        let legacy = role.legacy_config_key();
        codes.insert(&current[..current.len().min(4)]);
        codes.insert(&legacy[..legacy.len().min(4)]);
    }
    codes
}

/// Seat shorts `naming::agent_name` can have been called with for this
/// project: every configured account, plus the empty seat start uses when
/// no Nexus account is seated.
fn naming_seats(config: &Config) -> Vec<&str> {
    let mut seats: Vec<&str> = config
        .accounts
        .values()
        .map(|account| account.short.as_str())
        .collect();
    seats.push("");
    seats.sort_unstable();
    seats.dedup();
    seats
}

/// Old live name → new live name, each side minted by `naming::agent_name`
/// with the same role/seat/instance/short. Names that do not change (a
/// configured project `short` does not include the slug) are omitted.
fn agent_rename_map(config: &Config, old: &str, new: &str) -> BTreeMap<String, String> {
    let short = config
        .projects
        .get(old)
        .and_then(|project| project.short.as_deref())
        .unwrap_or("");
    let seats = naming_seats(config);
    let mut map = BTreeMap::new();
    for code in naming_role_codes() {
        for seat in &seats {
            for instance in 1..=naming::MAX_NAME_INSTANCE {
                let suffix = instance.to_string();
                let instance_arg = (instance > 1).then_some(suffix.as_str());
                let Ok(old_name) = naming::agent_name(old, code, instance_arg, seat, short) else {
                    continue;
                };
                let Ok(new_name) = naming::agent_name(new, code, instance_arg, seat, short) else {
                    continue;
                };
                if old_name != new_name {
                    map.entry(old_name).or_insert(new_name);
                }
            }
        }
    }
    map
}

fn planned_agent_renames(
    config: &Config,
    old: &str,
    new: &str,
    fleet: &FleetState,
) -> Vec<AgentRename> {
    let names = agent_rename_map(config, old, new);
    let mut out = Vec::new();
    for (name, pane_id) in fleet.named_agents() {
        let Some(new_name) = names.get(name) else {
            continue;
        };
        out.push(AgentRename {
            pane_id: pane_id.to_string(),
            old_name: name.to_string(),
            new_name: new_name.clone(),
        });
    }
    out.sort_by(|a, b| (&a.old_name, &a.pane_id).cmp(&(&b.old_name, &b.pane_id)));
    out
}

fn build_plan(
    canonical_config: &Path,
    config: &Config,
    request: &RenameRequest,
    herdr: &mut impl Herdr,
) -> Result<RenamePlan, RenameError> {
    let old = request.old_name.as_str();
    let new = request.new_name.as_str();
    let mut plan_lines = Vec::new();

    // Optional repo move + worktree discovery.
    let (repo_move, old_canonical_root, new_canonical_root) =
        if let Some(raw_target) = &request.new_path {
            let old_raw = config.projects[old].path.value().expect("validated above");
            let from = fs::canonicalize(old_raw)
                .map_err(|e| RenameError::Refused(format!("cannot resolve {old_raw:?}: {e}")))?;
            let to = resolve_new_dir(raw_target)?;
            let worktrees = discover_worktrees(&from, &to)?;
            plan_lines.push(format!(
                "move repo: {} -> {} ({} registered worktree(s) to repair)",
                from.display(),
                to.display(),
                worktrees.len()
            ));
            (
                Some(RepoMove {
                    from: from.clone(),
                    to: to.clone(),
                    worktrees,
                }),
                Some(from),
                Some(to),
            )
        } else {
            let existing = config.projects[old]
                .path
                .value()
                .map(|raw| fs::canonicalize(raw).unwrap_or_else(|_| PathBuf::from(raw)));
            (None, existing, None)
        };

    // 1. config.toml update.
    let config_text = fs::read_to_string(canonical_config).map_err(|e| {
        RenameError::Refused(format!(
            "could not read {}: {e}",
            canonical_config.display()
        ))
    })?;
    let mut doc: DocumentMut = config_text.parse().map_err(|e| {
        RenameError::Config(format!(
            "could not parse {}: {e}",
            canonical_config.display()
        ))
    })?;
    let new_path_str = new_canonical_root
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let config_changes = edit::rename_project(&mut doc, old, new, new_path_str.as_deref())
        .map_err(|e| RenameError::Config(e.to_string()))?;
    // `toml_edit` renders every line break as `\n`; keep a CRLF config
    // CRLF, and refuse one that mixes both rather than rewriting every
    // line ending (card `20261221-b-888ed4`).
    let new_config_text = mv_config::migrate::restore_line_endings(&config_text, doc.to_string())
        .ok_or_else(|| {
            RenameError::Config(format!(
                "refusing rename: {} mixes CRLF and LF line endings; convert it to one style and re-run",
                canonical_config.display()
            ))
        })?;
    // Validate edited config before touching anything!
    load::load_config_str(&new_config_text, canonical_config).map_err(|e| {
        RenameError::Config(format!(
            "refusing rename: edited config would not reload cleanly: {e}"
        ))
    })?;
    plan_lines.extend(config_changes);
    let config_update = FileUpdate {
        label: "config.toml".to_string(),
        path: canonical_config.to_path_buf(),
        new_bytes: new_config_text.into_bytes(),
        original_mode: FileMode::of(canonical_config),
    };

    // 2. Fleet state files.
    let mut state_updates = Vec::new();

    // 2a. grant-state.json
    let grant_path = grant_store::store_path(&request.state_dir);
    if grant_path.is_file() {
        let mut grants = grant_store::load_snapshot(&request.state_dir)
            .map_err(|e| RenameError::Refused(format!("cannot load grant-state.json: {e}")))?;
        let count = grant_store::rename_project_in_state(&mut grants, old, new);
        if count > 0 {
            let bytes = grant_store::serialize_state(&grants).map_err(|e| {
                RenameError::Refused(format!("cannot serialize grant-state.json: {e}"))
            })?;
            plan_lines.push(format!(
                "rewrite {}: update {count} grant(s) ({old} -> {new})",
                grant_path.display()
            ));
            state_updates.push(FileUpdate {
                label: "grant-state.json".to_string(),
                original_mode: FileMode::of(&grant_path),
                path: grant_path,
                new_bytes: bytes,
            });
        }
    }

    // 2b. fleet notify-state.json — raw JSON, so unmodelled keys survive.
    let notify_state_path = request.state_dir.join("notify-state.json");
    if let Some(text) = read_optional_text(&notify_state_path)? {
        let renamed = notify::rename_project_in_state_text(&text, old, new).map_err(|e| {
            RenameError::Refused(format!(
                "cannot rewrite {}: {e}",
                notify_state_path.display()
            ))
        })?;
        if let Some(bytes) = renamed {
            plan_lines.push(format!(
                "rewrite {}: rename rate-limit key {old} -> {new}",
                notify_state_path.display()
            ));
            state_updates.push(FileUpdate {
                label: "notify-state.json".to_string(),
                original_mode: FileMode::of(&notify_state_path),
                path: notify_state_path,
                new_bytes: bytes,
            });
        }
    }

    // 2c. fleet notify-outbox.jsonl — line by line; untouched lines stay
    // byte-identical, and an unparseable row naming the project refuses.
    let outbox_path = request.state_dir.join("notify-outbox.jsonl");
    if let Some(text) = read_optional_text(&outbox_path)? {
        let renamed = notify::rename_project_in_outbox_text(
            &text,
            old,
            new,
            old_canonical_root.as_deref(),
            new_canonical_root.as_deref(),
        )
        .map_err(|e| {
            RenameError::Refused(format!("cannot rewrite {}: {e}", outbox_path.display()))
        })?;
        if let Some((bytes, count)) = renamed {
            plan_lines.push(format!(
                "rewrite {}: update {count} queued notification(s) ({old} -> {new})",
                outbox_path.display()
            ));
            state_updates.push(FileUpdate {
                label: "notify-outbox.jsonl".to_string(),
                original_mode: FileMode::of(&outbox_path),
                path: outbox_path,
                new_bytes: bytes,
            });
        }
    }

    // 2d. hub <hub>/.multiverse/notify-state.json (picker episodes). Pure
    // read: a corrupt table is left exactly as it is (never quarantined
    // here) — it holds nothing this rename could carry over, and the next
    // sweep recovers it under its own lock.
    if let Some(hub) = hub_root(config) {
        let ep_path = notify_episodes::state_path(&hub);
        match fs::read_to_string(&ep_path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => plan_lines.push(format!(
                "leave untouched: {} is unreadable ({e}); no picker episodes renamed",
                ep_path.display()
            )),
            Ok(text) => match notify_episodes::rename_project_in_table_text(&text, old, new) {
                Ok(None) => {}
                Ok(Some((bytes, count))) => {
                    plan_lines.push(format!(
                        "rewrite {}: rename {count} picker episode(s) ({old} -> {new})",
                        ep_path.display()
                    ));
                    state_updates.push(FileUpdate {
                        label: "hub-notify-episodes.json".to_string(),
                        original_mode: FileMode::of(&ep_path),
                        path: ep_path,
                        new_bytes: bytes,
                    });
                }
                Err(
                    e @ (notify_episodes::EpisodeRenameError::Collision(_)
                    | notify_episodes::EpisodeRenameError::UnsafeSpan(_)),
                ) => {
                    return Err(RenameError::Refused(format!(
                        "cannot rewrite {}: {e}",
                        ep_path.display()
                    )));
                }
                Err(e) => plan_lines.push(format!(
                    "leave untouched: {} is not a valid episode table ({e}); no picker episodes renamed",
                    ep_path.display()
                )),
            },
        }
    }

    // 2e. breaker-state.json (only when `--path` moves the repo directory).
    // Parsed strictly (the store's own loader fails open to an empty map);
    // entries keep unknown fields through `BreakerEntry::extra`.
    if let (Some(old_root), Some(new_root)) = (&old_canonical_root, &new_canonical_root) {
        let breaker_path = breaker_store::store_path(&request.state_dir);
        if let Some(text) = read_optional_text(&breaker_path)? {
            match serde_json::from_str::<breaker_store::BreakerMap>(&text) {
                Err(e) => plan_lines.push(format!(
                    "leave untouched: {} is not valid breaker state ({e}); no paths rewritten",
                    breaker_path.display()
                )),
                Ok(mut map) => {
                    let count = breaker_store::rewrite_project_paths(&mut map, old_root, new_root);
                    if count > 0 {
                        let bytes = breaker_store::serialize_breaker_map(&map);
                        plan_lines.push(format!(
                            "rewrite {}: update {count} path reference(s) ({} -> {})",
                            breaker_path.display(),
                            old_root.display(),
                            new_root.display()
                        ));
                        state_updates.push(FileUpdate {
                            label: "breaker-state.json".to_string(),
                            original_mode: FileMode::of(&breaker_path),
                            path: breaker_path,
                            new_bytes: bytes,
                        });
                    }
                }
            }
        }
    }

    // 2f. lifecycle/upgrade-resume.json
    let manifest_path = lifecycle::manifest_path(&request.state_dir);
    if manifest_path.is_file() {
        if let Some(mut manifest) = lifecycle::load(&request.state_dir)
            .map_err(|e| RenameError::Refused(format!("cannot load lifecycle manifest: {e}")))?
        {
            if lifecycle::rename_project_in_manifest(
                &mut manifest,
                old,
                new,
                new_canonical_root.as_deref(),
            ) {
                let bytes =
                    lifecycle::serialize_manifest(&request.state_dir, &manifest).map_err(|e| {
                        RenameError::Refused(format!("cannot serialize lifecycle manifest: {e}"))
                    })?;
                plan_lines.push(format!(
                    "rewrite {}: update project snapshot ({old} -> {new}, previous_names += {old})",
                    manifest_path.display()
                ));
                state_updates.push(FileUpdate {
                    label: "upgrade-resume.json".to_string(),
                    original_mode: FileMode::of(&manifest_path),
                    path: manifest_path,
                    new_bytes: bytes,
                });
            }
        }
    }

    // 2g. dispatch-queue tickets. Missing directory: skip (create nothing).
    // telemetry.jsonl is append-only history and is left byte-identical.
    // `--path` cannot rewrite frozen `requests/<id>.json` `project_path` or
    // the brief, so a waiting ticket for `<old>` would drain against the
    // vanished root; refuse the same way running lanes refuse.
    let queue = queue_store::QueueStore::new(&request.state_dir);
    let ticket_rewrites = queue
        .planned_project_rewrites(old, new)
        .map_err(|e| RenameError::Refused(format!("cannot rewrite dispatch-queue tickets: {e}")))?;
    if !ticket_rewrites.is_empty() {
        if request.new_path.is_some() {
            let mut ids = Vec::with_capacity(ticket_rewrites.len());
            for (path, bytes) in &ticket_rewrites {
                let ticket: queue_store::Ticket = serde_json::from_slice(bytes).map_err(|e| {
                    RenameError::Refused(format!(
                        "cannot parse dispatch-queue ticket {}: {e}",
                        path.display()
                    ))
                })?;
                ids.push(ticket.task_id);
            }
            ids.sort();
            return Err(RenameError::Refused(format!(
                "cannot rename project {old:?} with --path: {} queued ticket(s) still have frozen dispatch requests pointing at the old path ({}); run `multiverse queue cancel <id>` for each and re-dispatch after the rename",
                ids.len(),
                ids.join(", "),
            )));
        }
        plan_lines.push(format!(
            "rewrite {}: update {} waiting ticket(s) ({old} -> {new})",
            queue_store::tickets_dir(&request.state_dir).display(),
            ticket_rewrites.len()
        ));
        for (path, new_bytes) in ticket_rewrites {
            let label = path
                .file_name()
                .map(|name| format!("dispatch-queue-{}", name.to_string_lossy()))
                .unwrap_or_else(|| "dispatch-queue-ticket.json".to_string());
            state_updates.push(FileUpdate {
                label,
                original_mode: FileMode::of(&path),
                path,
                new_bytes,
            });
        }
    }

    // 2h. <project>/.multiverse/upgrade-recovery.json — the seed's private
    // copy of this project's manifest entry. Written at its pre-move
    // location; a `--path` move then carries it along with the repo.
    if let Some(root) = &old_canonical_root {
        let sidecar = mv_core::path::join(root, crate::nexus_seed::UPGRADE_RECOVERY_FILE);
        if fs::symlink_metadata(&sidecar).is_ok_and(|m| !m.file_type().is_file()) {
            return Err(RenameError::Refused(format!(
                "refusing non-regular upgrade recovery file {}",
                sidecar.display()
            )));
        }
        if let Some(text) = read_optional_text(&sidecar)? {
            match serde_json::from_str::<lifecycle::ProjectSnapshot>(&text) {
                Err(e) => plan_lines.push(format!(
                    "leave untouched: {} is not a valid recovery snapshot ({e})",
                    sidecar.display()
                )),
                Ok(mut snapshot) => {
                    if lifecycle::rename_project_in_snapshot(
                        &mut snapshot,
                        old,
                        new,
                        new_canonical_root.as_deref(),
                    ) {
                        // Same bytes `nexus_seed::persist_upgrade_recovery` writes.
                        let bytes = serde_json::to_vec_pretty(&snapshot).map_err(|e| {
                            RenameError::Refused(format!(
                                "cannot serialize {}: {e}",
                                sidecar.display()
                            ))
                        })?;
                        plan_lines.push(format!(
                            "rewrite {}: update recovery snapshot ({old} -> {new}, previous_names += {old})",
                            sidecar.display()
                        ));
                        state_updates.push(FileUpdate {
                            label: "upgrade-recovery.json".to_string(),
                            original_mode: FileMode::of(&sidecar),
                            path: sidecar,
                            new_bytes: bytes,
                        });
                    }
                }
            }
        }
    }

    // 3. Standing directives move (<directives_root>/<old>.md -> <new>.md).
    let dir_root = directives::directives_root(&request.state_dir);
    let old_directive = directives::directives_path(&dir_root, old)
        .map_err(|e| RenameError::Refused(e.to_string()))?;
    let new_directive = directives::directives_path(&dir_root, new)
        .map_err(|e| RenameError::Refused(e.to_string()))?;
    let directive_move = if old_directive.is_file() {
        plan_lines.push(format!(
            "move directive: {} -> {}",
            old_directive.display(),
            new_directive.display()
        ));
        Some(DirectiveMove {
            from: old_directive,
            to: new_directive,
        })
    } else {
        None
    };

    // 4. Herdr workspace label and live agent names from one FleetState
    // fetch. Agent names are reminted with `naming::agent_name`, never a
    // string replace on the old slug.
    let mut warnings = Vec::new();
    let (workspace_rename, agent_renames) = match FleetState::fetch(herdr, true) {
        Ok(fleet) => {
            let workspace_rename = fleet.workspace_id_by_label(old).map(|workspace_id| {
                plan_lines.push(format!(
                    "herdr workspace rename: {workspace_id} ({old} -> {new})"
                ));
                WorkspaceRename {
                    workspace_id,
                    old_label: old.to_string(),
                    new_label: new.to_string(),
                }
            });
            let agent_renames = planned_agent_renames(config, old, new, &fleet);
            for agent in &agent_renames {
                plan_lines.push(format!(
                    "herdr agent rename: {} ({} -> {})",
                    agent.pane_id, agent.old_name, agent.new_name
                ));
            }
            (workspace_rename, agent_renames)
        }
        Err(error) => {
            warnings.push(format!(
                "Herdr fleet could not be listed ({error}); its workspace and live agents \
                 keep their {old} names"
            ));
            (None, Vec::new())
        }
    };

    plan_lines.push(format!(
        "leave untouched: append-only .multiverse/routing.log and cursors (resolved via previous_names = [\"{old}\"])"
    ));

    Ok(RenamePlan {
        config_update,
        state_updates,
        directive_move,
        repo_move,
        workspace_rename,
        agent_renames,
        plan_lines,
        warnings,
    })
}

/// Inventory every registered linked worktree before anything is backed up.
/// Each `.git/worktrees/<id>` admin entry must be a real directory with a
/// regular `gitdir` file naming the checkout's `.git` pointer (absolute, or
/// relative to the admin entry as `worktree.useRelativePaths` writes it);
/// anything else refuses the rename instead of being skipped, so backup and
/// rollback cover every pointer `git worktree repair` could rewrite. A
/// checkout whose directory is gone (prunable) is recorded and left alone.
fn discover_worktrees(
    old_root: &Path,
    new_root: &Path,
) -> Result<Vec<WorktreeRecord>, RenameError> {
    let wt_admin_dir = old_root.join(".git").join("worktrees");
    if !wt_admin_dir.is_dir() {
        return Ok(Vec::new());
    }
    let refuse = |detail: String| {
        RenameError::Refused(format!(
            "cannot move repo with an unrecognised worktree registration: {detail}"
        ))
    };
    let mut entries = Vec::new();
    for entry in fs::read_dir(&wt_admin_dir).map_err(|e| {
        RenameError::Refused(format!("could not read {}: {e}", wt_admin_dir.display()))
    })? {
        let entry = entry.map_err(|e| {
            RenameError::Refused(format!("could not read {}: {e}", wt_admin_dir.display()))
        })?;
        entries.push(entry.path());
    }
    entries.sort();

    let mut out = Vec::new();
    for entry in entries {
        let name = entry
            .file_name()
            .expect("read_dir entries have a file name")
            .to_os_string();
        let is_dir = fs::symlink_metadata(&entry).is_ok_and(|m| m.file_type().is_dir());
        if !is_dir {
            return Err(refuse(format!("{} is not a directory", entry.display())));
        }
        let gitdir_file = entry.join("gitdir");
        let is_regular = fs::symlink_metadata(&gitdir_file).is_ok_and(|m| m.file_type().is_file());
        if !is_regular {
            return Err(refuse(format!(
                "{} is missing or not a regular file",
                gitdir_file.display()
            )));
        }
        let raw = fs::read_to_string(&gitdir_file).map_err(|e| {
            RenameError::Refused(format!("could not read {}: {e}", gitdir_file.display()))
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(refuse(format!("{} is empty", gitdir_file.display())));
        }
        let pointer = Path::new(trimmed);
        let wt_git_file = if pointer.is_absolute() {
            pointer.to_path_buf()
        } else {
            entry.join(pointer)
        };
        let Some(wt_dir) = wt_git_file.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Err(refuse(format!(
                "{} names no worktree directory",
                gitdir_file.display()
            )));
        };
        if let Ok(meta) = fs::symlink_metadata(&wt_git_file) {
            if !meta.file_type().is_file() {
                return Err(refuse(format!(
                    "{} is not a regular `.git` pointer file",
                    wt_git_file.display()
                )));
            }
        }
        let canonical_wt_dir = fs::canonicalize(wt_dir).unwrap_or_else(|_| wt_dir.to_path_buf());
        let post_move_wt_dir = match canonical_wt_dir.strip_prefix(old_root) {
            Ok(rel) => new_root.join(rel),
            Err(_) => canonical_wt_dir.clone(),
        };
        out.push(WorktreeRecord {
            admin_gitdir_rel: PathBuf::from(".git")
                .join("worktrees")
                .join(name)
                .join("gitdir"),
            post_move_wt_dir,
            pre_move_wt_git_file: canonical_wt_dir.join(".git"),
        });
    }
    Ok(out)
}

fn create_backup_dir(what: &str, dir: &Path) -> Result<(), RenameError> {
    let refused = |doing: &str, e: io::Error| {
        RenameError::Refused(format!(
            "could not {doing} backup {what} {}: {e}",
            dir.display()
        ))
    };
    fs::create_dir_all(dir).map_err(|e| refused("create", e))?;
    let private = mv_core::private::restrict_dir(dir);
    // On Unix a mode that cannot be set has never stopped a rename.
    if cfg!(windows) {
        private.map_err(|e| refused("restrict access to", e))?;
    }
    Ok(())
}

fn create_backup(
    state_dir: &Path,
    old_name: &str,
    new_name: &str,
    plan: &RenamePlan,
) -> Result<(PathBuf, Vec<BackedUpFile>, Vec<BackedUpFile>), RenameError> {
    let backups_root = state_dir.join("backups");
    create_backup_dir("root", &backups_root)?;

    let now = mv_core::time::now_utc();
    let stamp = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second(),
    );
    let base_name = format!("rename-{old_name}-to-{new_name}-{stamp}");
    let mut backup_dir = backups_root.join(&base_name);
    let mut suffix = 1u32;
    while backup_dir.exists() {
        backup_dir = backups_root.join(format!("{base_name}-{suffix}"));
        suffix += 1;
    }
    create_backup_dir("dir", &backup_dir)?;

    let mut backed_up = Vec::new();
    let mut manifest_entries = BTreeMap::new();
    let mut seq = 0usize;

    let mut backup_one =
        |label: &str, src: &Path, mode: FileMode| -> Result<BackedUpFile, RenameError> {
            seq += 1;
            let bytes = fs::read(src).map_err(|e| {
                RenameError::Refused(format!("could not read {} for backup: {e}", src.display()))
            })?;
            let file_name = format!("{seq:02}-{label}");
            let dst = backup_dir.join(&file_name);
            write_atomic(&dst, &bytes).map_err(|e| {
                RenameError::Refused(format!(
                    "could not write backup file {}: {e}",
                    dst.display()
                ))
            })?;
            manifest_entries.insert(file_name, src.to_string_lossy().into_owned());
            Ok(BackedUpFile {
                original_path: src.to_path_buf(),
                backup_path: dst,
                original_mode: mode,
            })
        };

    backed_up.push(backup_one(
        &plan.config_update.label,
        &plan.config_update.path,
        plan.config_update.original_mode,
    )?);
    for update in &plan.state_updates {
        backed_up.push(backup_one(
            &update.label,
            &update.path,
            update.original_mode,
        )?);
    }
    if let Some(dir_move) = &plan.directive_move {
        let mode = FileMode::of(&dir_move.from);
        backed_up.push(backup_one("directive.md", &dir_move.from, mode)?);
    }

    // Back up worktree pointer files so rollback restores them byte-identically too.
    let mut worktree_backups = Vec::new();
    if let Some(repo_move) = &plan.repo_move {
        for (idx, wt) in repo_move.worktrees.iter().enumerate() {
            let admin_file = repo_move.from.join(&wt.admin_gitdir_rel);
            if admin_file.is_file() {
                let mode = FileMode::of(&admin_file);
                worktree_backups.push(backup_one(
                    &format!("wt-admin-{idx}.gitdir"),
                    &admin_file,
                    mode,
                )?);
            }
            if wt.pre_move_wt_git_file.is_file() {
                let mode = FileMode::of(&wt.pre_move_wt_git_file);
                worktree_backups.push(backup_one(
                    &format!("wt-checkout-{idx}.git"),
                    &wt.pre_move_wt_git_file,
                    mode,
                )?);
            }
        }
    }

    let manifest_json = serde_json::to_vec_pretty(&serde_json::json!({
        "old_name": old_name,
        "new_name": new_name,
        "created_at": mv_core::time::format_seconds_utc(now),
        "files": manifest_entries,
    }))
    .expect("backup manifest always serializes");
    let mut manifest_bytes = manifest_json;
    manifest_bytes.push(b'\n');
    write_atomic(&backup_dir.join("manifest.json"), &manifest_bytes)
        .map_err(|e| RenameError::Refused(format!("could not write backup manifest: {e}")))?;
    let _ = flush_entries(&backup_dir);

    Ok((backup_dir, backed_up, worktree_backups))
}

#[derive(Debug, Default)]
struct AppliedSteps {
    written_paths: std::collections::HashSet<PathBuf>,
    directive_moved: bool,
    repo_moved: bool,
    worktrees_repaired: bool,
}

fn apply_plan(
    plan: &RenamePlan,
    fail_at: Option<FailPoint>,
    applied: &mut AppliedSteps,
    after_repo_move: &dyn Fn(),
) -> Result<(), String> {
    // 1. Write config.toml
    write_file_preserving_mode(&plan.config_update)?;
    applied
        .written_paths
        .insert(plan.config_update.path.clone());
    if fail_at == Some(FailPoint::AfterConfigWrite) {
        return Err("injected failure after config.toml write".to_string());
    }

    // 2. Write fleet state files
    for (idx, update) in plan.state_updates.iter().enumerate() {
        write_file_preserving_mode(update)?;
        applied.written_paths.insert(update.path.clone());
        if fail_at == Some(FailPoint::AfterStateWrite(idx)) {
            return Err(format!("injected failure after {} write", update.label));
        }
    }

    // 3. Move standing directives file
    if let Some(dir_move) = &plan.directive_move {
        fs::rename(&dir_move.from, &dir_move.to).map_err(|e| {
            format!(
                "could not move {} to {}: {e}",
                dir_move.from.display(),
                dir_move.to.display()
            )
        })?;
        applied.directive_moved = true;
        if let Some(parent) = dir_move.to.parent() {
            let _ = flush_entries(parent);
        }
        if fail_at == Some(FailPoint::AfterDirectiveMove) {
            return Err("injected failure after directive move".to_string());
        }
    }

    // 4. Move repo dir + repair git worktrees
    if let Some(repo_move) = &plan.repo_move {
        fs::rename(&repo_move.from, &repo_move.to).map_err(|e| {
            format!(
                "could not move repo {} to {}: {e}",
                repo_move.from.display(),
                repo_move.to.display()
            )
        })?;
        applied.repo_moved = true;
        if let Some(parent) = repo_move.to.parent() {
            let _ = flush_entries(parent);
        }
        after_repo_move();
        if fail_at == Some(FailPoint::AfterRepoMove) {
            return Err("injected failure after repo move".to_string());
        }
        // Set before git runs: a repair that fails part-way may already have
        // rewritten some pointer files, and rollback must restore them all.
        applied.worktrees_repaired = true;
        if fail_at == Some(FailPoint::DuringWorktreeRepair) {
            repair_git_worktrees(
                &repo_move.to,
                &repo_move.worktrees[..1.min(repo_move.worktrees.len())],
            )?;
            return Err("injected failure during git worktree repair".to_string());
        }
        repair_git_worktrees(&repo_move.to, &repo_move.worktrees)?;
        if fail_at == Some(FailPoint::AfterWorktreeRepair) {
            return Err("injected failure after git worktree repair".to_string());
        }
    }

    Ok(())
}

fn repair_git_worktrees(repo_root: &Path, worktrees: &[WorktreeRecord]) -> Result<(), String> {
    if worktrees.is_empty() {
        return Ok(());
    }
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root).arg("worktree").arg("repair");
    for wt in worktrees {
        if wt.post_move_wt_dir.exists() {
            cmd.arg(&wt.post_move_wt_dir);
        }
    }
    let output = cmd
        .output()
        .map_err(|e| format!("could not run `git worktree repair`: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!(
            "`git worktree repair` failed (exit {:?}): {stderr}",
            output.status.code()
        ));
    }
    Ok(())
}

fn rollback(
    plan: &RenamePlan,
    backups: &[BackedUpFile],
    worktree_backups: &[BackedUpFile],
    applied: &AppliedSteps,
) -> Vec<String> {
    let mut errors = Vec::new();

    // Reverse step 4: move repo back if it was moved, then restore worktree pointer files.
    if applied.repo_moved {
        if let Some(repo_move) = &plan.repo_move {
            if fs::symlink_metadata(&repo_move.from).is_ok() {
                errors.push(format!(
                    "could not move repo back from {} to {}: the old path exists again",
                    repo_move.to.display(),
                    repo_move.from.display()
                ));
            } else if let Err(e) = fs::rename(&repo_move.to, &repo_move.from) {
                errors.push(format!(
                    "could not move repo back from {} to {}: {e}",
                    repo_move.to.display(),
                    repo_move.from.display()
                ));
            }
            if applied.worktrees_repaired {
                for wb in worktree_backups {
                    if let Err(e) = restore_backed_up_file(wb) {
                        errors.push(e);
                    }
                }
            }
        }
    }

    // Reverse step 3: move directive back only if it was actually moved.
    if applied.directive_moved {
        if let Some(dir_move) = &plan.directive_move {
            if dir_move.to.exists() && !dir_move.from.exists() {
                if let Err(e) = fs::rename(&dir_move.to, &dir_move.from) {
                    errors.push(format!(
                        "could not move directive back from {} to {}: {e}",
                        dir_move.to.display(),
                        dir_move.from.display()
                    ));
                }
            } else if dir_move.to.exists() {
                let _ = fs::remove_file(&dir_move.to);
            }
        }
    }

    // Reverse steps 2 & 1: restore only files that were actually written.
    for entry in backups.iter().rev() {
        if applied.written_paths.contains(&entry.original_path) {
            if let Err(e) = restore_backed_up_file(entry) {
                errors.push(e);
            }
        }
    }

    errors
}

fn restore_backed_up_file(entry: &BackedUpFile) -> Result<(), String> {
    let bytes = fs::read(&entry.backup_path)
        .map_err(|e| format!("could not read backup {}: {e}", entry.backup_path.display()))?;
    write_atomic(&entry.original_path, &bytes)
        .map_err(|e| format!("could not restore {}: {e}", entry.original_path.display()))?;
    entry.original_mode.set_on(&entry.original_path);
    Ok(())
}

fn write_file_preserving_mode(update: &FileUpdate) -> Result<(), String> {
    write_atomic(&update.path, &update.new_bytes)
        .map_err(|e| format!("could not write {}: {e}", update.path.display()))?;
    update.original_mode.set_on(&update.path);
    Ok(())
}

/// Read a UTF-8 state file, `None` when it does not exist. Any other read
/// failure refuses the rename rather than planning against unknown bytes.
fn read_optional_text(path: &Path) -> Result<Option<String>, RenameError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(RenameError::Refused(format!(
            "cannot read {}: {e}",
            path.display()
        ))),
    }
}

/// The permission bits a rewritten file keeps, if they could be read.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct FileMode(Option<u32>);

#[cfg(unix)]
impl FileMode {
    fn of(path: &Path) -> Self {
        Self(
            fs::metadata(path)
                .ok()
                .map(|m| m.permissions().mode() & 0o777),
        )
    }

    fn set_on(self, path: &Path) {
        if let Self(Some(mode)) = self {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
        }
    }
}

/// Windows has no such bits. [`write_atomic`] has already made the new file
/// private there, which is what every file of this program is.
#[cfg(windows)]
#[derive(Debug, Clone, Copy)]
struct FileMode;

#[cfg(windows)]
impl FileMode {
    fn of(_: &Path) -> Self {
        Self
    }

    fn set_on(self, _: &Path) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::RunnerError;
    use mv_herdr::argv::HerdrCommand;
    use mv_herdr::envelope::CommandResult;

    /// How the fake answers `herdr agent list`.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum AgentList {
        Ok,
        TransportError,
        Nonzero,
        Malformed,
    }

    struct FakeHerdr {
        workspaces: Vec<Value>,
        agents: Vec<Value>,
        agent_list: AgentList,
        fail_workspace_list: bool,
        fail_rename: bool,
        fail_agent_rename: bool,
        renamed: Vec<(String, String)>,
        agent_renamed: Vec<(String, String)>,
    }

    impl FakeHerdr {
        fn empty() -> Self {
            Self {
                workspaces: Vec::new(),
                agents: Vec::new(),
                agent_list: AgentList::Ok,
                fail_workspace_list: false,
                fail_rename: false,
                fail_agent_rename: false,
                renamed: Vec::new(),
                agent_renamed: Vec::new(),
            }
        }
    }

    fn live_agent(name: &str, pane_id: &str) -> Value {
        serde_json::json!({
            "name": name,
            "pane_id": pane_id,
            "agent_status": "idle",
            "cwd": "/",
        })
    }

    impl Herdr for FakeHerdr {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let group = command.argv.get(1).map(String::as_str).unwrap_or("");
            let action = command.argv.get(2).map(String::as_str).unwrap_or("");
            match (group, action) {
                ("workspace", "list") if self.fail_workspace_list => Err(RunnerError::Io(
                    io::Error::new(io::ErrorKind::ConnectionRefused, "socket unavailable"),
                )),
                ("workspace", "list") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(serde_json::json!({
                        "result": { "workspaces": self.workspaces }
                    })),
                    protocol_error: None,
                }),
                ("pane", "list") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(serde_json::json!({ "result": { "panes": [] } })),
                    protocol_error: None,
                }),
                ("agent", "list") => match self.agent_list {
                    AgentList::TransportError => Err(RunnerError::Io(io::Error::new(
                        io::ErrorKind::ConnectionRefused,
                        "socket unavailable",
                    ))),
                    AgentList::Nonzero => Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 1,
                        stdout: String::new(),
                        stderr: "server busy".into(),
                        payload: None,
                        protocol_error: None,
                    }),
                    AgentList::Malformed => Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: Some(serde_json::json!({ "result": { "agents": "nope" } })),
                        protocol_error: None,
                    }),
                    AgentList::Ok => Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: Some(serde_json::json!({ "result": { "agents": self.agents } })),
                        protocol_error: None,
                    }),
                },
                ("workspace", "rename") => {
                    if self.fail_rename {
                        return Ok(CommandResult {
                            argv: command.argv.clone(),
                            returncode: 1,
                            stdout: String::new(),
                            stderr: "herdr workspace rename refused".into(),
                            payload: None,
                            protocol_error: None,
                        });
                    }
                    let id = command.argv.get(3).cloned().unwrap_or_default();
                    let label = command.argv.get(4).cloned().unwrap_or_default();
                    self.renamed.push((id, label));
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    })
                }
                ("agent", "rename") => {
                    if self.fail_agent_rename {
                        return Ok(CommandResult {
                            argv: command.argv.clone(),
                            returncode: 1,
                            stdout: String::new(),
                            stderr: "herdr agent rename refused".into(),
                            payload: None,
                            protocol_error: None,
                        });
                    }
                    let mut idx = 3;
                    if command.argv.get(idx).map(String::as_str) == Some("--") {
                        idx += 1;
                    }
                    let pane = command.argv.get(idx).cloned().unwrap_or_default();
                    let name = command.argv.get(idx + 1).cloned().unwrap_or_default();
                    self.agent_renamed.push((pane, name));
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    })
                }
                _ => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
            }
        }
    }

    #[cfg(unix)]
    fn init_git_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        // Fixture repos plant `.git/worktrees` admin entries that auto gc /
        // `git maintenance` would otherwise prune after later git commands.
        run(&["config", "gc.auto", "0"]);
        run(&["config", "maintenance.auto", "false"]);
        run(&["config", "gc.worktreePruneExpire", "never"]);
        run(&["config", "user.email", "test@example.invalid"]);
        run(&["config", "user.name", "Test"]);
        fs::write(dir.join("README.md"), "hello\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "init"]);
    }

    // Unix only: Windows refuses `--path`, see the test below.
    #[cfg(unix)]
    #[test]
    fn cross_device_check_refuses_different_devices() {
        let err = check_same_filesystem(1, 2, Path::new("/a"), Path::new("/b")).unwrap_err();
        assert!(matches!(err, RenameError::Refused(_)));
        assert!(err.to_string().contains("different filesystems"));
        assert!(check_same_filesystem(7, 7, Path::new("/a"), Path::new("/b")).is_ok());
    }

    #[cfg(unix)]
    fn add_worktree(repo: &Path, branch: &str, dir: &Path) {
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        assert!(Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "add", "-q", "-b", branch])
            .arg(dir)
            .status()
            .unwrap()
            .success());
    }

    #[cfg(unix)]
    /// Bytes and permission bits of every worktree pointer file: each
    /// `.git/worktrees/*/gitdir` under `repo` plus each linked checkout's
    /// `.git` file, keyed by path.
    fn pointer_files(repo: &Path, checkouts: &[&Path]) -> BTreeMap<PathBuf, (Vec<u8>, u32)> {
        let mut out = BTreeMap::new();
        let mut record = |path: PathBuf| {
            let bytes = fs::read(&path).unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            out.insert(path, (bytes, mode));
        };
        for entry in fs::read_dir(repo.join(".git/worktrees")).unwrap() {
            record(entry.unwrap().path().join("gitdir"));
        }
        for checkout in checkouts {
            record(checkout.join(".git"));
        }
        record(repo.join(".git/config"));
        out
    }

    // Unix only: Windows refuses `--path`, see the test below.
    #[cfg(unix)]
    #[test]
    fn injected_failure_midway_restores_every_file_byte_identically() {
        let tmp = mv_core::test_support::private_tempdir();
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        let repo = tmp.path().join("alpha");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        init_git_repo(&repo);

        // One worktree inside the repo (moves with it) and one outside it
        // (stays put, but its pointers name the repo), so repo move + repair
        // rollback covers both kinds of pointer.
        let wt = repo.join(".multiverse").join("worktrees").join("lane1");
        add_worktree(&repo, "multiverse/lane1", &wt);
        let external = tmp.path().join("external-lane");
        add_worktree(&repo, "multiverse/external", &external);
        // A distinctive mode must survive restore too.
        fs::set_permissions(external.join(".git"), fs::Permissions::from_mode(0o640)).unwrap();

        let config_path = config_dir.join("config.toml");
        let config_bytes = format!(
            "# keep comment\n[projects.alpha]\npath = {:?}\n",
            repo.to_string_lossy()
        );
        fs::write(&config_path, &config_bytes).unwrap();

        // Seed grant-state.json and directive.
        grant_store::with_locked(&state_dir, |g| {
            g.create(
                grant_store::NewGrant {
                    id: "g-1".into(),
                    project: "alpha".into(),
                    lanes: 1,
                    expires_at: mv_core::time::now_utc().unix_timestamp() + 3600,
                    seat: None,
                    role: None,
                    operator: "op".into(),
                    reason: "test".into(),
                    card: None,
                    brief: None,
                },
                mv_core::time::now_utc().unix_timestamp(),
            )
        })
        .unwrap();
        let dir_root = state_dir.join("directives");
        fs::create_dir_all(&dir_root).unwrap();
        let old_dir_file = dir_root.join("alpha.md");
        fs::write(&old_dir_file, "stand fast\n").unwrap();

        let grant_before = fs::read(grant_store::store_path(&state_dir)).unwrap();
        let config_before = fs::read(&config_path).unwrap();
        let dir_before = fs::read(&old_dir_file).unwrap();
        let pointers_before = pointer_files(&repo, &[&wt, &external]);
        assert_eq!(pointers_before.len(), 5, "{pointers_before:?}");

        let target_repo = tmp.path().join("beta");
        let req = RenameRequest {
            config_path: config_path.clone(),
            state_dir: state_dir.clone(),
            old_name: "alpha".into(),
            new_name: "beta".into(),
            new_path: Some(target_repo.clone()),
            dry_run: false,
            wait: None,
        };

        for fail_point in [
            FailPoint::AfterConfigWrite,
            FailPoint::AfterStateWrite(0),
            FailPoint::AfterDirectiveMove,
            FailPoint::AfterRepoMove,
            FailPoint::DuringWorktreeRepair,
            FailPoint::AfterWorktreeRepair,
        ] {
            let mut herdr = FakeHerdr::empty();
            let err = execute_rename_with_hook(&req, &mut herdr, Some(fail_point)).unwrap_err();
            assert!(
                matches!(err, RenameError::Refused(_)),
                "fail_point {fail_point:?}: {err}"
            );
            assert!(
                err.to_string()
                    .contains("all changes were rolled back from backup"),
                "fail_point {fail_point:?}: {err}"
            );
            assert_eq!(fs::read(&config_path).unwrap(), config_before);
            assert_eq!(
                fs::read(grant_store::store_path(&state_dir)).unwrap(),
                grant_before
            );
            assert_eq!(fs::read(&old_dir_file).unwrap(), dir_before);
            assert!(!dir_root.join("beta.md").exists());
            assert!(repo.is_dir(), "fail_point {fail_point:?}");
            assert!(!target_repo.exists(), "fail_point {fail_point:?}");
            assert_eq!(
                pointer_files(&repo, &[&wt, &external]),
                pointers_before,
                "fail_point {fail_point:?}: worktree pointers must be byte- and mode-identical"
            );
        }

        // Sanity check that the repair failpoints really mutate pointers
        // before failing: a successful rename rewrites the external
        // checkout's `.git`, which the assertions above saw restored.
        let mut herdr = FakeHerdr::empty();
        execute_rename(&req, &mut herdr).unwrap();
        assert_ne!(
            fs::read(external.join(".git")).unwrap(),
            pointers_before[&external.join(".git")].0
        );
        let status = Command::new("git")
            .arg("-C")
            .arg(&external)
            .args(["status", "--short"])
            .status()
            .unwrap();
        assert!(status.success());
    }

    // Unix only: Windows refuses `--path`, see the test below.
    #[cfg(unix)]
    #[test]
    fn unrecognised_worktree_registration_refuses_before_backup() {
        let tmp = mv_core::test_support::private_tempdir();
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        let repo = tmp.path().join("alpha");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        init_git_repo(&repo);
        // `locked` plus a symlink `gitdir`: prune keeps the admin entry,
        // discover_worktrees still refuses it as unrecognised.
        let broken = repo.join(".git/worktrees/broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("locked"), "test fixture\n").unwrap();
        std::os::unix::fs::symlink("not-a-checkout", broken.join("gitdir")).unwrap();
        let config_path = config_dir.join("config.toml");
        fs::write(
            &config_path,
            format!("[projects.alpha]\npath = {:?}\n", repo.to_string_lossy()),
        )
        .unwrap();
        let req = RenameRequest {
            config_path,
            state_dir: state_dir.clone(),
            old_name: "alpha".into(),
            new_name: "beta".into(),
            new_path: Some(tmp.path().join("beta")),
            dry_run: false,
            wait: None,
        };
        let err = execute_rename(&req, &mut FakeHerdr::empty()).unwrap_err();
        assert!(err.to_string().contains("unrecognised worktree"), "{err}");
        assert!(repo.is_dir());
        assert!(!state_dir.join("backups").exists(), "refused before backup");
    }

    // Unix only: these are mode bits.
    #[cfg(unix)]
    #[test]
    fn rename_preserves_existing_config_directory_mode() {
        let dir = mv_core::test_support::private_tempdir();
        let config_dir = dir.path().join("config");
        let state_dir = dir.path().join("state");
        let project = dir.path().join("alpha");
        for path in [&config_dir, &state_dir, &project] {
            fs::create_dir(path).unwrap();
        }
        fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let config_dir = fs::canonicalize(config_dir).unwrap();
        let config_path = config_dir.join("config.toml");
        fs::write(
            &config_path,
            format!("[projects.alpha]\npath = {:?}\n", project.to_string_lossy()),
        )
        .unwrap();
        let config_path = fs::canonicalize(config_path).unwrap();
        let request = rename_alpha_to_beta(config_path.clone(), state_dir);

        let outcome = execute_rename(&request, &mut FakeHerdr::empty()).unwrap();

        assert!(!outcome.dry_run);
        assert!(outcome.backup_dir.unwrap().is_dir());
        let config = load::load_config(&config_path).unwrap();
        assert!(config.projects.contains_key("beta"));
        assert!(!config.projects.contains_key("alpha"));
        assert_eq!(
            fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(config_dir.join("config.toml.lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    fn lane_fixture() -> (tempfile::TempDir, RenameRequest) {
        let tmp = mv_core::test_support::private_tempdir();
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        let repo = tmp.path().join("alpha");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let config_path = config_dir.join("config.toml");
        fs::write(
            &config_path,
            format!("[projects.alpha]\npath = {:?}\n", repo.to_string_lossy()),
        )
        .unwrap();
        let req = RenameRequest {
            config_path,
            state_dir,
            old_name: "alpha".into(),
            new_name: "beta".into(),
            new_path: None,
            dry_run: false,
            wait: None,
        };
        (tmp, req)
    }

    /// Run the real subprocess adapter in isolated child processes so no
    /// process-wide Herdr/environment override can race another unit test.
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn strict_listing_callers_reject_malformed_records() {
        const CHILD: &str = "MV_STRICT_LISTING_CALLER";
        if let Ok(caller) = std::env::var(CHILD) {
            let (_tmp, req) = lane_fixture();
            let expected = std::env::var("MV_STRICT_LISTING_DEFECT").unwrap();
            let valid = expected.is_empty();
            let mut herdr = crate::runner::ProcessHerdr;
            if caller == "rename" {
                let before = fs::read(&req.config_path).unwrap();
                let result = execute_rename(&req, &mut herdr);
                if valid {
                    assert!(result.is_ok(), "empty listing: {result:?}");
                } else {
                    let error = result.unwrap_err();
                    assert!(matches!(error, RenameError::Refused(_)), "{error}");
                    assert!(error.to_string().contains(&expected), "{error}");
                    assert_eq!(fs::read(&req.config_path).unwrap(), before);
                    assert!(!req.state_dir.join("backups").exists());
                }
            } else {
                let config = load::load_config_str("", &req.config_path).unwrap();
                let reply = herdr.call(&argv::agent_list(), LISTING_TIMEOUT).unwrap();
                assert!(reply.ok());
                let counts = crate::seatstate::cap_counts_from_payload(
                    &config,
                    reply.payload.as_ref().unwrap(),
                    time::OffsetDateTime::now_utc(),
                );
                if valid {
                    assert_eq!(counts, Some(std::collections::HashMap::new()));
                } else {
                    assert_eq!(
                        counts, None,
                        "malformed listing must leave capacity unknown"
                    );
                }
            }
            return;
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fake-herdr");
        fs::create_dir_all(&root).unwrap();
        let fake = root.join("herdr");
        crate::usage::test_scripts::write_script(
            &fake,
            r#"#!/bin/sh
case "$*" in
  *"agent list"*) printf '%s\n' "$MV_STRICT_LISTING_REPLY" ;;
  *"workspace list"*) printf '%s\n' '{"result":{"workspaces":[]}}' ;;
  *"pane list"*) printf '%s\n' '{"result":{"panes":[]}}' ;;
  *) exit 99 ;;
esac
"#,
            0o700,
        );
        let sandbox = tempfile::tempdir_in(&root).unwrap();
        let mut failures = Vec::new();
        for caller in ["rename", "capacity"] {
            for (shape, reply, reason) in [
                ("missing-array", r#"{"result":{}}"#, "no \"agents\" array"),
                (
                    "non-array",
                    r#"{"result":{"agents":{}}}"#,
                    "no \"agents\" array",
                ),
                (
                    "non-object",
                    r#"{"result":{"agents":[7]}}"#,
                    "agents[0] is not an object",
                ),
                (
                    "missing-pane",
                    r#"{"result":{"agents":[{"name":"worker","cwd":"/"}]}}"#,
                    "no string \"pane_id\"",
                ),
                (
                    "numeric-pane",
                    r#"{"result":{"agents":[{"pane_id":7,"name":"worker","cwd":"/"}]}}"#,
                    "no string \"pane_id\"",
                ),
                (
                    "missing-cwd",
                    r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"worker"}]}}"#,
                    "no string \"cwd\"",
                ),
                (
                    "numeric-cwd",
                    r#"{"result":{"agents":[{"pane_id":"w1:p1","name":"worker","cwd":7}]}}"#,
                    "no string \"cwd\"",
                ),
                ("empty", r#"{"result":{"agents":[]}}"#, ""),
            ] {
                // Capacity reads identity/status, never cwd. A named
                // agent without cwd is still a valid cap observation.
                if caller == "capacity" && shape.ends_with("cwd") {
                    continue;
                }
                let output = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "fleet_start::project_rename::tests::strict_listing_callers_reject_malformed_records", "--nocapture"])
                    .env(CHILD, caller)
                    .env("MV_STRICT_LISTING_REPLY", reply)
                    .env("MV_STRICT_LISTING_DEFECT", reason)
                    .env("HERDR_BIN_PATH", &fake)
                    .env("HOME", sandbox.path())
                    .env("HERDR_PLUGIN_CONFIG_DIR", sandbox.path().join("config"))
                    .env("HERDR_PLUGIN_STATE_DIR", sandbox.path().join("state"))
                    .output().unwrap();
                if !output.status.success() {
                    failures.push(format!(
                        "{caller}/{shape}: {}",
                        String::from_utf8_lossy(&output.stderr)
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn lane_discovery_fails_closed_when_herdr_listing_is_unavailable() {
        for mode in [
            AgentList::TransportError,
            AgentList::Nonzero,
            AgentList::Malformed,
        ] {
            for dry_run in [false, true] {
                let (_tmp, mut req) = lane_fixture();
                req.dry_run = dry_run;
                let config_before = fs::read(&req.config_path).unwrap();
                let mut herdr = FakeHerdr {
                    agent_list: mode,
                    ..FakeHerdr::empty()
                };
                let err = execute_rename(&req, &mut herdr).unwrap_err();
                assert!(
                    matches!(&err, RenameError::Refused(m) if m.contains("cannot verify")),
                    "{mode:?}: {err}"
                );
                assert_eq!(fs::read(&req.config_path).unwrap(), config_before);
            }
        }
        // Control: the same fixture renames when the listing works.
        let (_tmp, req) = lane_fixture();
        execute_rename(&req, &mut FakeHerdr::empty()).unwrap();
    }

    #[test]
    fn rename_refuses_unreadable_routing_history_without_mutation() {
        for dry_run in [false, true] {
            let (tmp, mut request) = lane_fixture();
            request.dry_run = dry_run;
            let log = tmp
                .path()
                .join("alpha")
                .join(".multiverse")
                .join("routing.log");
            fs::create_dir_all(&log).unwrap();
            let before = fs::read(&request.config_path).unwrap();
            let mut herdr = FakeHerdr::empty();
            let error = execute_rename(&request, &mut herdr).unwrap_err();
            assert!(
                matches!(&error, RenameError::RoutingHistoryUnreadable { project, error } if project == "alpha" && error.path == log)
            );
            assert!(error.to_string().contains("routing history unreadable"));
            assert_eq!(fs::read(&request.config_path).unwrap(), before);
            assert!(herdr.renamed.is_empty());
            assert!(herdr.agent_renamed.is_empty());
        }
    }

    #[test]
    fn lane_discovery_fails_closed_when_heavy_state_is_unreadable() {
        let (_tmp, req) = lane_fixture();
        // `heavy/` exists but is a file, so listing its pools fails.
        fs::write(heavy_store::heavy_dir(&req.state_dir), "not a directory").unwrap();
        let config_before = fs::read(&req.config_path).unwrap();
        let err = execute_rename(&req, &mut FakeHerdr::empty()).unwrap_err();
        assert!(
            err.to_string().contains("cannot read heavy-slot state"),
            "{err}"
        );
        assert_eq!(fs::read(&req.config_path).unwrap(), config_before);
    }

    /// Every rewritten store's own writer runs while the rename is paused
    /// right after planning. Each must either wait for the rename and then
    /// land on top of the renamed bytes, or (the sweep's non-blocking hub
    /// lock) skip — never write between plan and apply only to be
    /// overwritten by the rename's stale replacement bytes.
    #[test]
    fn concurrent_store_writers_are_serialized_not_lost() {
        use std::sync::mpsc;
        use std::sync::Mutex;

        let tmp = mv_core::test_support::private_tempdir();
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        let repo = tmp.path().join("alpha");
        let hub = tmp.path().join("hub");
        for dir in [&config_dir, &state_dir, &repo, &hub.join(".multiverse")] {
            fs::create_dir_all(dir).unwrap();
        }
        let config_path = config_dir.join("config.toml");
        fs::write(
            &config_path,
            format!(
                "[projects.multiverse]\npath = {:?}\n\n[projects.alpha]\npath = {:?}\n",
                hub.to_string_lossy(),
                repo.to_string_lossy()
            ),
        )
        .unwrap();
        let now = mv_core::time::now_utc();
        let new_grant = |id: &str, project: &str| grant_store::NewGrant {
            id: id.into(),
            project: project.into(),
            lanes: 1,
            expires_at: now.unix_timestamp() + 3600,
            seat: None,
            role: None,
            operator: "op".into(),
            reason: "test".into(),
            card: None,
            brief: None,
        };
        grant_store::with_locked(&state_dir, |g| {
            g.create(new_grant("g-alpha", "alpha"), now.unix_timestamp())
        })
        .unwrap();
        fs::write(
            state_dir.join("notify-state.json"),
            r#"{"fleet_sends": [], "projects": {"alpha": {"sends": [], "titles": {}}}}"#,
        )
        .unwrap();
        fs::write(
            state_dir.join("notify-outbox.jsonl"),
            "{\"message\": \"m\", \"priority\": \"default\", \"project\": \"alpha\", \"queued_at\": \"2026-12-06T10:00:00Z\", \"title\": \"t\"}\n",
        )
        .unwrap();
        breaker_store::with_locked(&state_dir, |map| {
            map.insert("codex:seed".into(), breaker_store::BreakerEntry::default());
        })
        .unwrap();
        let stamp = mv_core::time::format_seconds_utc(now);
        fs::write(
            notify_episodes::state_path(&hub),
            format!("{{\"picker_blocked|alpha|q\": {{\"first_seen\": \"{stamp}\", \"alerted\": false}}}}"),
        )
        .unwrap();

        let req = RenameRequest {
            config_path,
            state_dir: state_dir.clone(),
            old_name: "alpha".into(),
            new_name: "beta".into(),
            new_path: None,
            dry_run: false,
            wait: None,
        };

        type Writer = Box<dyn FnOnce() -> String + Send>;
        let writers: Vec<(&str, Writer)> = vec![
            ("grant", {
                let dir = state_dir.clone();
                Box::new(move || {
                    let now = mv_core::time::now_utc();
                    grant_store::with_locked(&dir, |g| {
                        g.create(
                            grant_store::NewGrant {
                                id: "g-gamma".into(),
                                project: "gamma".into(),
                                lanes: 1,
                                expires_at: now.unix_timestamp() + 3600,
                                seat: None,
                                role: None,
                                operator: "op".into(),
                                reason: "concurrent".into(),
                                card: None,
                                brief: None,
                            },
                            now.unix_timestamp(),
                        )
                    })
                    .map(|_| "wrote".to_string())
                    .unwrap_or_else(|e| e.to_string())
                })
            }),
            ("notify-state", {
                let dir = state_dir.clone();
                Box::new(move || {
                    let _guard = notify::lock_rate_state(&dir).unwrap();
                    let path = dir.join("notify-state.json");
                    let mut value: Value =
                        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    value["fleet_sends"] = serde_json::json!(["2026-12-06T11:00:00Z"]);
                    fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
                    "wrote".to_string()
                })
            }),
            ("outbox", {
                let outbox = state_dir.join("notify-outbox.jsonl");
                Box::new(move || {
                    let record = serde_json::from_value(serde_json::json!({
                        "project": "gamma",
                        "title": "concurrent",
                        "message": "queued during rename",
                        "priority": "default",
                        "queued_at": "2026-12-06T11:00:00Z"
                    }))
                    .unwrap();
                    notify::enqueue(&outbox, record)
                        .map(|_| "wrote".to_string())
                        .unwrap_or_else(|e| e.to_string())
                })
            }),
            ("breaker", {
                let dir = state_dir.clone();
                Box::new(move || {
                    breaker_store::with_locked(&dir, |map| {
                        map.insert(
                            "codex:concurrent".into(),
                            breaker_store::BreakerEntry::default(),
                        );
                    })
                    .map(|_| "wrote".to_string())
                    .unwrap_or_else(|e| e.to_string())
                })
            }),
            ("episodes", {
                let hub = hub.clone();
                Box::new(move || {
                    match notify_episodes::report_picker_episode(
                        &hub,
                        "gamma",
                        "q",
                        mv_core::time::now_utc(),
                    ) {
                        Some(_) => "wrote".to_string(),
                        None => "skipped".to_string(),
                    }
                })
            }),
            ("lifecycle", {
                let dir = state_dir.clone();
                Box::new(move || {
                    match lifecycle::acquire_lock_with_timeout(&dir, Duration::from_millis(200)) {
                        Ok(_) => "acquired".to_string(),
                        Err(_) => "busy".to_string(),
                    }
                })
            }),
        ];

        let pending = Mutex::new(Some(writers));
        let spawned = Mutex::new(Vec::new());
        let early = Mutex::new(Vec::new());
        let hook = || {
            let writers = pending.lock().unwrap().take().expect("hook runs once");
            let mut receivers = Vec::new();
            for (name, writer) in writers {
                let (tx, rx) = mpsc::channel();
                let handle = thread::spawn(move || {
                    let outcome = writer();
                    let _ = tx.send(outcome.clone());
                    outcome
                });
                spawned.lock().unwrap().push((name, handle));
                receivers.push((name, rx));
            }
            // Give every writer a chance to finish while the rename is
            // paused after planning. Under the rename's locks only the
            // non-blocking ones can.
            for (name, rx) in receivers {
                if let Ok(outcome) = rx.recv_timeout(Duration::from_millis(500)) {
                    early.lock().unwrap().push((name, outcome));
                }
            }
        };

        let outcome = execute_rename_inner(&req, &mut FakeHerdr::empty(), None, &hook, &|| {});
        let results: BTreeMap<&str, String> = spawned
            .into_inner()
            .unwrap()
            .into_iter()
            .map(|(name, handle)| (name, handle.join().unwrap()))
            .collect();
        outcome.unwrap();
        let early = early.into_inner().unwrap();

        // Blocking writers waited for the rename instead of slipping in.
        for name in ["grant", "notify-state", "outbox", "breaker"] {
            assert!(
                !early.iter().any(|(n, _)| *n == name),
                "{name} wrote between plan and apply: {early:?}"
            );
            assert_eq!(results[name], "wrote", "{name}: {results:?}");
        }
        assert_eq!(results["lifecycle"], "busy", "lifecycle lock must be held");

        // Both the rename and every writer's own change survive.
        let grants = grant_store::load(&state_dir).unwrap();
        assert_eq!(grants.active["g-alpha"].project, "beta");
        assert_eq!(grants.active["g-gamma"].project, "gamma");

        let state: Value =
            serde_json::from_slice(&fs::read(state_dir.join("notify-state.json")).unwrap())
                .unwrap();
        assert!(state["projects"].get("beta").is_some(), "{state}");
        assert_eq!(
            state["fleet_sends"],
            serde_json::json!(["2026-12-06T11:00:00Z"])
        );

        let outbox = fs::read_to_string(state_dir.join("notify-outbox.jsonl")).unwrap();
        assert!(outbox.contains("\"project\": \"beta\""), "{outbox}");
        assert!(outbox.contains("queued during rename"), "{outbox}");

        let breakers = breaker_store::load(&state_dir).unwrap();
        assert!(breakers.contains_key("codex:seed") && breakers.contains_key("codex:concurrent"));

        let episodes: Value =
            serde_json::from_slice(&fs::read(notify_episodes::state_path(&hub)).unwrap()).unwrap();
        assert!(
            episodes.get("picker_blocked|beta|q").is_some(),
            "{episodes}"
        );
        match results["episodes"].as_str() {
            "skipped" => {}
            _ => assert!(
                episodes.get("picker_blocked|gamma|q").is_some(),
                "episode writer reported a write that the rename overwrote: {episodes}"
            ),
        }
    }

    /// `--dry-run` with a corrupt hub episode table must not quarantine it.
    #[test]
    fn dry_run_never_quarantines_a_malformed_hub_episode_table() {
        let tmp = mv_core::test_support::private_tempdir();
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        let repo = tmp.path().join("alpha");
        let hub = tmp.path().join("hub");
        for dir in [&config_dir, &state_dir, &repo, &hub.join(".multiverse")] {
            fs::create_dir_all(dir).unwrap();
        }
        let config_path = config_dir.join("config.toml");
        fs::write(
            &config_path,
            format!(
                "[projects.multiverse]\npath = {:?}\n\n[projects.alpha]\npath = {:?}\n",
                hub.to_string_lossy(),
                repo.to_string_lossy()
            ),
        )
        .unwrap();
        let ep_path = notify_episodes::state_path(&hub);
        fs::write(&ep_path, "{\"picker_blocked|alpha|q\": corrupt").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&ep_path, fs::Permissions::from_mode(0o640)).unwrap();
        let listing = || {
            let mut names: Vec<_> = fs::read_dir(hub.join(".multiverse"))
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            names.sort();
            names
        };
        let names_before = listing();
        let meta_before = fs::metadata(&ep_path).unwrap();
        let bytes_before = fs::read(&ep_path).unwrap();

        let req = RenameRequest {
            config_path,
            state_dir,
            old_name: "alpha".into(),
            new_name: "beta".into(),
            new_path: None,
            dry_run: true,
            wait: None,
        };
        let outcome = execute_rename(&req, &mut FakeHerdr::empty()).unwrap();
        assert!(
            outcome
                .plan_lines
                .iter()
                .any(|l| l.starts_with("leave untouched:") && l.contains("notify-state.json")),
            "{:?}",
            outcome.plan_lines
        );
        assert_eq!(listing(), names_before);
        assert_eq!(fs::read(&ep_path).unwrap(), bytes_before);
        let meta_after = fs::metadata(&ep_path).unwrap();
        assert_eq!(meta_after.permissions(), meta_before.permissions());
        assert_eq!(
            meta_after.modified().unwrap(),
            meta_before.modified().unwrap()
        );
    }

    #[test]
    fn herdr_failure_after_file_changes_warns_without_rollback() {
        let tmp = mv_core::test_support::private_tempdir();
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        let repo = tmp.path().join("alpha");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let config_path = config_dir.join("config.toml");
        fs::write(
            &config_path,
            format!("[projects.alpha]\npath = {:?}\n", repo.to_string_lossy()),
        )
        .unwrap();

        let mut herdr = FakeHerdr {
            workspaces: vec![serde_json::json!({
                "workspace_id": "w99",
                "label": "alpha"
            })],
            fail_rename: true,
            ..FakeHerdr::empty()
        };
        let req = RenameRequest {
            config_path: config_path.clone(),
            state_dir,
            old_name: "alpha".into(),
            new_name: "beta".into(),
            new_path: None,
            dry_run: false,
            wait: None,
        };
        let outcome = execute_rename(&req, &mut herdr).unwrap();
        assert_eq!(outcome.warnings.len(), 1);
        assert!(outcome.warnings[0].contains("w99"));
        assert!(outcome.backup_dir.is_some());
        let reloaded = load::load_config(&config_path).unwrap();
        assert!(reloaded.projects.contains_key("beta"));
        assert_eq!(reloaded.renamed_to("alpha"), Some("beta"));
    }

    #[test]
    fn rename_plans_and_renames_live_agents_derived_from_the_old_slug() {
        let (_tmp, mut req) = lane_fixture();
        let nexus_old = crate::fleet_start::nexus_agent_name("alpha", "", "").unwrap();
        let nexus_new = crate::fleet_start::nexus_agent_name("beta", "", "").unwrap();
        let lane_old = naming::agent_name("alpha", "buil", None, "", "").unwrap();
        let lane_new = naming::agent_name("beta", "buil", None, "", "").unwrap();
        let other = crate::fleet_start::nexus_agent_name("gamma", "", "").unwrap();
        let mut herdr = FakeHerdr {
            agents: vec![
                live_agent(&nexus_old, "w1:p1"),
                live_agent(&lane_old, "w1:p2"),
                live_agent(&other, "w2:p1"),
            ],
            workspaces: vec![serde_json::json!({
                "workspace_id": "w1",
                "label": "alpha",
            })],
            ..FakeHerdr::empty()
        };

        req.dry_run = true;
        let preview = execute_rename(&req, &mut herdr).unwrap();
        assert!(
            preview.plan_lines.iter().any(|line| {
                line.contains("herdr agent rename: w1:p1")
                    && line.contains(&nexus_old)
                    && line.contains(&nexus_new)
            }),
            "{:?}",
            preview.plan_lines
        );
        assert!(
            preview.plan_lines.iter().any(|line| {
                line.contains("herdr agent rename: w1:p2")
                    && line.contains(&lane_old)
                    && line.contains(&lane_new)
            }),
            "{:?}",
            preview.plan_lines
        );
        assert!(
            preview.plan_lines.iter().all(|line| !line.contains(&other)),
            "{:?}",
            preview.plan_lines
        );
        assert!(herdr.agent_renamed.is_empty(), "{:?}", herdr.agent_renamed);

        req.dry_run = false;
        let outcome = execute_rename(&req, &mut herdr).unwrap();
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        assert_eq!(herdr.agent_renamed.len(), 2, "{:?}", herdr.agent_renamed);
        assert!(
            herdr
                .agent_renamed
                .contains(&("w1:p1".into(), nexus_new.clone())),
            "{:?}",
            herdr.agent_renamed
        );
        assert!(
            herdr
                .agent_renamed
                .contains(&("w1:p2".into(), lane_new.clone())),
            "{:?}",
            herdr.agent_renamed
        );
        assert!(
            herdr.agent_renamed.iter().all(|(_, name)| name != &other),
            "{:?}",
            herdr.agent_renamed
        );
        let reloaded = load::load_config(&req.config_path).unwrap();
        assert!(reloaded.projects.contains_key("beta"));
        assert_eq!(reloaded.renamed_to("alpha"), Some("beta"));
    }

    /// Finding B23. Revert: swallow the listing error and the rename says
    /// nothing about the live names it left behind.
    #[test]
    fn an_unlistable_fleet_warns_that_live_names_were_not_renamed() {
        let (_tmp, req) = lane_fixture();
        let nexus_old = crate::fleet_start::nexus_agent_name("alpha", "", "").unwrap();
        let mut herdr = FakeHerdr {
            agents: vec![live_agent(&nexus_old, "w1:p1")],
            fail_workspace_list: true,
            ..FakeHerdr::empty()
        };
        let outcome = execute_rename(&req, &mut herdr).unwrap();
        assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
        assert!(
            outcome.warnings[0].contains("could not be listed")
                && outcome.warnings[0].contains("alpha"),
            "{:?}",
            outcome.warnings
        );
        assert!(herdr.agent_renamed.is_empty(), "{:?}", herdr.agent_renamed);
        let reloaded = load::load_config(&req.config_path).unwrap();
        assert!(reloaded.projects.contains_key("beta"));
    }

    #[test]
    fn refused_agent_rename_warns_and_the_project_rename_still_completes() {
        let (_tmp, req) = lane_fixture();
        let nexus_old = crate::fleet_start::nexus_agent_name("alpha", "", "").unwrap();
        let nexus_new = crate::fleet_start::nexus_agent_name("beta", "", "").unwrap();
        let mut herdr = FakeHerdr {
            agents: vec![live_agent(&nexus_old, "w1:p1")],
            fail_agent_rename: true,
            ..FakeHerdr::empty()
        };
        let outcome = execute_rename(&req, &mut herdr).unwrap();
        assert_eq!(outcome.warnings.len(), 1, "{:?}", outcome.warnings);
        assert!(
            outcome.warnings[0].contains("w1:p1")
                && outcome.warnings[0].contains(&nexus_old)
                && outcome.warnings[0].contains(&nexus_new),
            "{:?}",
            outcome.warnings
        );
        assert!(herdr.agent_renamed.is_empty(), "{:?}", herdr.agent_renamed);
        assert!(outcome.backup_dir.is_some());
        let reloaded = load::load_config(&req.config_path).unwrap();
        assert!(reloaded.projects.contains_key("beta"));
        assert_eq!(reloaded.renamed_to("alpha"), Some("beta"));
    }

    /// Deterministic race for re-critic finding 1: pause right after `--path`
    /// moves the repository, attempt a stale `ProjectLog` append from another
    /// thread while the rename still holds its locks, then inject a later
    /// `DuringWorktreeRepair` failure. The stale writer must refuse without
    /// recreating the old root, and rollback must restore the repository and
    /// every backed-up file byte-identically.
    // Unix only: Windows refuses `--path`, see the test below.
    #[cfg(unix)]
    #[test]
    fn stale_mail_append_after_repo_move_does_not_recreate_old_root_or_block_rollback() {
        let tmp = mv_core::test_support::private_tempdir();
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        let repo = tmp.path().join("alpha");
        fs::create_dir_all(&config_dir).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        init_git_repo(&repo);

        let wt = repo.join(".multiverse").join("worktrees").join("lane1");
        add_worktree(&repo, "multiverse/lane1", &wt);
        let external = tmp.path().join("external-lane");
        add_worktree(&repo, "multiverse/external", &external);
        fs::set_permissions(external.join(".git"), fs::Permissions::from_mode(0o640)).unwrap();

        // Seed routing.log and open a stale handle BEFORE the rename moves `repo`.
        let stale = mv_state::activity::ProjectLog::open("alpha", &repo);
        mv_state::activity::send_message(
            &stale,
            "20000101-fixer-000001",
            "multiverse",
            "alpha",
            "before rename",
            false,
            None,
            true,
            &|s| s.to_string(),
        )
        .unwrap();

        let config_path = config_dir.join("config.toml");
        fs::write(
            &config_path,
            format!(
                "# keep comment\n[projects.alpha]\npath = {:?}\n",
                repo.to_string_lossy()
            ),
        )
        .unwrap();
        grant_store::with_locked(&state_dir, |g| {
            g.create(
                grant_store::NewGrant {
                    id: "g-race".into(),
                    project: "alpha".into(),
                    lanes: 1,
                    expires_at: mv_core::time::now_utc().unix_timestamp() + 3600,
                    seat: None,
                    role: None,
                    operator: "op".into(),
                    reason: "race".into(),
                    card: None,
                    brief: None,
                },
                mv_core::time::now_utc().unix_timestamp(),
            )
        })
        .unwrap();
        let dir_root = state_dir.join("directives");
        fs::create_dir_all(&dir_root).unwrap();
        let old_dir_file = dir_root.join("alpha.md");
        fs::write(&old_dir_file, "stand fast\n").unwrap();

        let config_before = fs::read(&config_path).unwrap();
        let grant_before = fs::read(grant_store::store_path(&state_dir)).unwrap();
        let dir_before = fs::read(&old_dir_file).unwrap();
        let routing_before = fs::read(repo.join(".multiverse").join("routing.log")).unwrap();
        let pointers_before = pointer_files(&repo, &[&wt, &external]);
        let repo_meta_before = fs::metadata(&repo).unwrap();
        let repo_id_before = (repo_meta_before.dev(), repo_meta_before.ino());

        let target_repo = tmp.path().join("beta");
        let req = RenameRequest {
            config_path: config_path.clone(),
            state_dir: state_dir.clone(),
            old_name: "alpha".into(),
            new_name: "beta".into(),
            new_path: Some(target_repo.clone()),
            dry_run: false,
            wait: None,
        };

        let stale_holder = std::sync::Mutex::new(Some(stale));
        let stale_outcome: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);
        let old_root_absent_after_stale = std::sync::atomic::AtomicBool::new(false);

        let after_repo_move = || {
            assert!(
                fs::symlink_metadata(&repo).is_err(),
                "old root must be gone right after repo move"
            );
            assert!(target_repo.is_dir(), "moved repo must exist at target path");

            let stale = stale_holder
                .lock()
                .unwrap()
                .take()
                .expect("after_repo_move runs once");
            // Run the stale writer on an independent thread (no shared
            // thread-local HELD_LOCKS with the rename thread).
            let err = thread::spawn(move || {
                mv_state::activity::send_message(
                    &stale,
                    "20000101-fixer-000002",
                    "multiverse",
                    "alpha",
                    "stale append after move",
                    false,
                    None,
                    true,
                    &|s| s.to_string(),
                )
            })
            .join()
            .unwrap()
            .expect_err("stale append must refuse after repo move");

            *stale_outcome.lock().unwrap() = Some(err.to_string());
            let absent = fs::symlink_metadata(&repo).is_err();
            old_root_absent_after_stale.store(absent, std::sync::atomic::Ordering::SeqCst);
            assert!(
                absent,
                "stale writer recreated old root {}; rollback would refuse",
                repo.display()
            );
            assert_eq!(
                fs::read(target_repo.join(".multiverse").join("routing.log")).unwrap(),
                routing_before,
                "stale writer must not append to moved routing.log either"
            );
        };

        let err = execute_rename_inner(
            &req,
            &mut FakeHerdr::empty(),
            Some(FailPoint::DuringWorktreeRepair),
            &|| {},
            &after_repo_move,
        )
        .unwrap_err();

        let stale_msg = stale_outcome
            .into_inner()
            .unwrap()
            .expect("after_repo_move hook must have run");
        assert!(
            stale_msg.contains("was moved or replaced"),
            "unexpected stale error: {stale_msg}"
        );
        assert!(old_root_absent_after_stale.load(std::sync::atomic::Ordering::SeqCst));

        assert!(
            err.to_string()
                .contains("all changes were rolled back from backup"),
            "rollback must succeed cleanly: {err}"
        );
        assert!(repo.is_dir());
        assert!(!target_repo.exists());
        let repo_meta_after = fs::metadata(&repo).unwrap();
        assert_eq!(
            (repo_meta_after.dev(), repo_meta_after.ino()),
            repo_id_before,
            "original repo inode must be restored at old path"
        );
        assert_eq!(fs::read(&config_path).unwrap(), config_before);
        assert_eq!(
            fs::read(grant_store::store_path(&state_dir)).unwrap(),
            grant_before
        );
        assert_eq!(fs::read(&old_dir_file).unwrap(), dir_before);
        assert!(!dir_root.join("beta.md").exists());
        assert_eq!(
            fs::read(repo.join(".multiverse").join("routing.log")).unwrap(),
            routing_before
        );
        assert_eq!(
            pointer_files(&repo, &[&wt, &external]),
            pointers_before,
            "worktree pointers must be restored byte- and mode-identically"
        );
    }

    fn dispatch_ticket(task_id: &str, project: &str) -> queue_store::Ticket {
        queue_store::Ticket {
            schema_version: queue_store::SCHEMA_VERSION,
            task_id: task_id.to_string(),
            project: project.to_string(),
            card: String::new(),
            role: "builder".to_string(),
            priority: 0,
            enqueued_at: "2026-12-09T10:00:00+00:00".to_string(),
            seat_chain: vec!["seat-a".to_string()],
            prefer: Vec::new(),
            pin: "unpinned".to_string(),
            pool: "fleet".to_string(),
            reviewing: Vec::new(),
            into: None,
            exclude_vendor: Vec::new(),
            commits: Vec::new(),
            scope: Vec::new(),
            input: Vec::new(),
            title: None,
            column: None,
            full: false,
            from_revise: None,
        }
    }

    fn enqueue_dispatch_ticket(state_dir: &Path, task_id: &str, project: &str, brief: &str) {
        queue_store::QueueStore::new(state_dir)
            .enqueue(
                &dispatch_ticket(task_id, project),
                brief,
                &serde_json::json!({ "task": task_id }),
            )
            .unwrap();
    }

    fn snapshot_entry(name: &str, path: &Path, close_order: u32) -> lifecycle::ProjectSnapshot {
        lifecycle::ProjectSnapshot {
            name: name.to_string(),
            previous_names: Vec::new(),
            path: path.to_string_lossy().into_owned(),
            hub: false,
            was_open: false,
            close_order,
            next_steps: Vec::new(),
            passdown: lifecycle::PassdownRef {
                state: lifecycle::PassdownState::None,
                path: ".multiverse/PASSDOWN.md".to_string(),
            },
            restart_notes: Vec::new(),
            pending_asks: Vec::new(),
            pending_mail: None,
            prod_stop: lifecycle::ProdStopState::default(),
            failure: None,
            rescue_reports: Vec::new(),
            rescue_conflicts: Vec::new(),
        }
    }

    fn dispatch_queue_rename_fixture(
        tmp: &tempfile::TempDir,
    ) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        let local = tmp.path().join("local");
        let shared = tmp.path().join("shared");
        for dir in [&config_dir, &state_dir, &local, &shared] {
            fs::create_dir_all(dir).unwrap();
        }
        let config_path = config_dir.join("config.toml");
        fs::write(
            &config_path,
            format!(
                "[projects.local]\npath = {:?}\n\n[projects.shared]\npath = {:?}\n",
                local.to_string_lossy(),
                shared.to_string_lossy()
            ),
        )
        .unwrap();
        (config_path, state_dir, local, shared)
    }

    #[cfg(unix)]
    fn queue_payload_bytes(state_dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![queue_store::queue_dir(state_dir)];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let skip_lock = path.extension().is_some_and(|ext| ext == "lock")
                    || path.file_name().is_some_and(|name| name == "queue.lock");
                if path.is_file() && !skip_lock {
                    out.insert(path.clone(), fs::read(&path).unwrap());
                }
            }
        }
        out
    }

    /// Name-only rename rewrites matching waiting tickets and leaves
    /// telemetry byte-identical. `--path` is refused when tickets exist.
    #[test]
    fn rename_rewrites_matching_dispatch_tickets_leaves_telemetry_and_shows_count() {
        let tmp = mv_core::test_support::private_tempdir();
        let (config_path, state_dir, local, shared) = dispatch_queue_rename_fixture(&tmp);
        enqueue_dispatch_ticket(
            &state_dir,
            "20261209-builder-local01",
            "local",
            "UNIQUE-BRIEF-MARKER-local\n",
        );
        enqueue_dispatch_ticket(
            &state_dir,
            "20261209-builder-shared01",
            "shared",
            "UNIQUE-BRIEF-MARKER-shared\n",
        );
        let telemetry = concat!(
            r#"{"at":"2026-12-09T10:05:00+00:00","task_id":"20261209-builder-local01","project":"local","event":"enqueue","wait_seconds":0,"reason":null}"#,
            "\n",
        );
        fs::write(queue_store::telemetry_path(&state_dir), telemetry).unwrap();
        let telemetry_before = fs::read(queue_store::telemetry_path(&state_dir)).unwrap();

        let mut manifest = lifecycle::LifecycleManifest::new_preparing(
            state_dir.to_string_lossy(),
            config_path.to_string_lossy(),
            "2026-12-09T10:00:00+00:00",
            lifecycle::FleetSnapshot {
                max_concurrent: 1,
                seat_caps: BTreeMap::new(),
                halt_reason: None,
                halt_owned_by_prep: false,
                halt_owner_token: None,
            },
        );
        manifest.state = lifecycle::ManifestState::Ready;
        manifest.projects = vec![
            snapshot_entry("local", &local, 10),
            snapshot_entry("shared", &shared, 20),
        ];
        manifest.dispatch_queue_supported = true;
        manifest.dispatch_queue = vec![
            lifecycle::DispatchQueueEntry {
                task_id: "20261209-builder-local01".into(),
                project: "local".into(),
                role: "builder".into(),
                seq: 1,
                enqueued_at: "2026-12-09T10:00:00+00:00".into(),
                seat_chain: vec!["seat-a".into()],
            },
            lifecycle::DispatchQueueEntry {
                task_id: "20261209-builder-shared01".into(),
                project: "shared".into(),
                role: "builder".into(),
                seq: 2,
                enqueued_at: "2026-12-09T10:00:00+00:00".into(),
                seat_chain: vec!["seat-a".into()],
            },
        ];
        lifecycle::save(&state_dir, &manifest).unwrap();

        let req = RenameRequest {
            config_path: config_path.clone(),
            state_dir: state_dir.clone(),
            old_name: "local".into(),
            new_name: "renamed".into(),
            new_path: None,
            dry_run: true,
            wait: None,
        };
        let preview = execute_rename(&req, &mut FakeHerdr::empty()).unwrap();
        assert!(
            preview
                .plan_lines
                .iter()
                .any(|line| line.contains("1 waiting ticket") && line.contains("local -> renamed")),
            "{:?}",
            preview.plan_lines
        );

        let req = RenameRequest {
            dry_run: false,
            ..req
        };
        execute_rename(&req, &mut FakeHerdr::empty()).unwrap();

        let snap = queue_store::QueueStore::new(&state_dir).snapshot().unwrap();
        let by_id: BTreeMap<_, _> = snap
            .waiting
            .iter()
            .map(|entry| (entry.ticket.task_id.as_str(), entry.ticket.project.as_str()))
            .collect();
        assert_eq!(by_id["20261209-builder-local01"], "renamed");
        assert_eq!(by_id["20261209-builder-shared01"], "shared");
        assert_eq!(
            fs::read(queue_store::telemetry_path(&state_dir)).unwrap(),
            telemetry_before
        );
        let loaded = lifecycle::load(&state_dir).unwrap().unwrap();
        let by_task: BTreeMap<_, _> = loaded
            .dispatch_queue
            .iter()
            .map(|entry| (entry.task_id.as_str(), entry.project.as_str()))
            .collect();
        assert_eq!(by_task["20261209-builder-local01"], "renamed");
        assert_eq!(by_task["20261209-builder-shared01"], "shared");
        assert_eq!(
            fs::read_to_string(queue_store::brief_path(
                &state_dir,
                "20261209-builder-local01"
            ))
            .unwrap(),
            "UNIQUE-BRIEF-MARKER-local\n"
        );
    }

    #[test]
    fn rename_with_no_dispatch_queue_dir_creates_nothing() {
        let tmp = mv_core::test_support::private_tempdir();
        let (config_path, state_dir, _, _) = dispatch_queue_rename_fixture(&tmp);
        assert!(!queue_store::queue_dir(&state_dir).exists());
        let req = RenameRequest {
            config_path,
            state_dir: state_dir.clone(),
            old_name: "local".into(),
            new_name: "renamed".into(),
            new_path: None,
            dry_run: false,
            wait: None,
        };
        execute_rename(&req, &mut FakeHerdr::empty()).unwrap();
        assert!(!queue_store::queue_dir(&state_dir).exists());
    }

    // Unix only: Windows refuses `--path`, see the test below.
    #[cfg(unix)]
    #[test]
    fn rename_with_path_refuses_when_project_has_queued_tickets() {
        let tmp = mv_core::test_support::private_tempdir();
        let (config_path, state_dir, local, _) = dispatch_queue_rename_fixture(&tmp);
        init_git_repo(&local);
        let routing = local.join(".multiverse").join("routing.log");
        fs::create_dir_all(routing.parent().unwrap()).unwrap();
        fs::write(&routing, b"UNIQUE-ROUTING-BYTES\n").unwrap();
        enqueue_dispatch_ticket(
            &state_dir,
            "20261209-builder-local01",
            "local",
            "UNIQUE-BRIEF-MARKER-local\n",
        );
        let telemetry = concat!(
            r#"{"at":"2026-12-09T10:05:00+00:00","task_id":"20261209-builder-local01","project":"local","event":"enqueue","wait_seconds":0,"reason":null}"#,
            "\n",
        );
        fs::write(queue_store::telemetry_path(&state_dir), telemetry).unwrap();

        let config_before = fs::read(&config_path).unwrap();
        let routing_before = fs::read(&routing).unwrap();
        let queue_before = queue_payload_bytes(&state_dir);
        let target = tmp.path().join("renamed-root");
        let req = RenameRequest {
            config_path: config_path.clone(),
            state_dir: state_dir.clone(),
            old_name: "local".into(),
            new_name: "renamed".into(),
            new_path: Some(target.clone()),
            dry_run: true,
            wait: None,
        };

        let preview = execute_rename(&req, &mut FakeHerdr::empty()).unwrap_err();
        assert!(
            matches!(preview, RenameError::Refused(_)),
            "dry-run must refuse: {preview}"
        );
        let preview_msg = preview.to_string();
        assert!(
            preview_msg.contains("with --path")
                && preview_msg.contains("frozen dispatch requests")
                && preview_msg.contains("20261209-builder-local01")
                && preview_msg.contains("`multiverse queue cancel <id>`")
                && preview_msg.contains("re-dispatch"),
            "{preview_msg}"
        );
        assert_eq!(fs::read(&config_path).unwrap(), config_before);
        assert_eq!(fs::read(&routing).unwrap(), routing_before);
        assert_eq!(queue_payload_bytes(&state_dir), queue_before);
        assert!(!state_dir.join("backups").exists(), "refused before backup");
        assert!(local.is_dir());
        assert!(!target.exists());

        let req = RenameRequest {
            dry_run: false,
            ..req
        };
        let err = execute_rename(&req, &mut FakeHerdr::empty()).unwrap_err();
        assert!(matches!(err, RenameError::Refused(_)), "{err}");
        assert_eq!(err.to_string(), preview_msg);
        assert_eq!(fs::read(&config_path).unwrap(), config_before);
        assert_eq!(fs::read(&routing).unwrap(), routing_before);
        assert_eq!(queue_payload_bytes(&state_dir), queue_before);
        assert!(!state_dir.join("backups").exists(), "refused before backup");
        assert!(local.is_dir());
        assert!(!target.exists());
    }

    // Unix only: Windows refuses `--path`, see the test below.
    #[cfg(unix)]
    #[test]
    fn rename_with_path_succeeds_when_project_has_no_queued_tickets() {
        let tmp = mv_core::test_support::private_tempdir();
        let (config_path, state_dir, local, _) = dispatch_queue_rename_fixture(&tmp);
        init_git_repo(&local);
        enqueue_dispatch_ticket(
            &state_dir,
            "20261209-builder-shared01",
            "shared",
            "UNIQUE-BRIEF-MARKER-shared\n",
        );
        let target = tmp.path().join("renamed-root");
        let req = RenameRequest {
            config_path: config_path.clone(),
            state_dir: state_dir.clone(),
            old_name: "local".into(),
            new_name: "renamed".into(),
            new_path: Some(target.clone()),
            dry_run: true,
            wait: None,
        };
        let preview = execute_rename(&req, &mut FakeHerdr::empty()).unwrap();
        assert!(
            preview
                .plan_lines
                .iter()
                .any(|line| line.contains("move repo:")),
            "{:?}",
            preview.plan_lines
        );
        assert!(
            preview
                .plan_lines
                .iter()
                .all(|line| !line.contains("waiting ticket")),
            "{:?}",
            preview.plan_lines
        );

        let req = RenameRequest {
            dry_run: false,
            ..req
        };
        execute_rename(&req, &mut FakeHerdr::empty()).unwrap();
        assert!(target.is_dir());
        assert!(!local.exists());
        let snap = queue_store::QueueStore::new(&state_dir).snapshot().unwrap();
        let by_id: BTreeMap<_, _> = snap
            .waiting
            .iter()
            .map(|entry| (entry.ticket.task_id.as_str(), entry.ticket.project.as_str()))
            .collect();
        assert_eq!(by_id["20261209-builder-shared01"], "shared");
        assert_eq!(by_id.len(), 1);
        let cfg = fs::read_to_string(&config_path).unwrap();
        assert!(cfg.contains("[projects.renamed]"), "{cfg}");
        assert!(!cfg.contains("[projects.local]"), "{cfg}");
    }

    // -- card 20261221-b-888ed4: exact bytes, line endings, symlinks ----

    /// A config dir, state dir, and the two project roots
    /// [`hand_kept_config`] names.
    struct HandKept {
        _tmp: tempfile::TempDir,
        config_dir: PathBuf,
        state_dir: PathBuf,
        alpha: String,
        gamma: String,
    }

    fn hand_kept_dirs() -> HandKept {
        let tmp = mv_core::test_support::private_tempdir();
        let config_dir = tmp.path().join("config");
        let state_dir = tmp.path().join("state");
        let alpha = tmp.path().join("alpha");
        let gamma = tmp.path().join("gamma");
        for dir in [&config_dir, &state_dir, &alpha, &gamma] {
            fs::create_dir_all(dir).unwrap();
        }
        HandKept {
            config_dir,
            state_dir,
            alpha: alpha.to_string_lossy().into_owned(),
            gamma: gamma.to_string_lossy().into_owned(),
            _tmp: tmp,
        }
    }

    /// Every hand-kept shape around the renamed project: a header block
    /// and blank-line run, an array of tables (an unknown key the loader
    /// only warns about), a dashboard array, a quoted project key with an
    /// inline comment, a padded trailing comment, an inline table, a
    /// quoted pairs sender with padded array spacing, and a trailing
    /// comment. `renamed` gives the text after `alpha -> beta`, written
    /// out by hand.
    fn hand_kept_config(dirs: &HandKept, renamed: bool) -> String {
        let (name, header, previous) = if renamed {
            ("beta", "beta", "previous_names = [\"alpha\"]\n")
        } else {
            ("alpha", "\"alpha\"", "")
        };
        format!(
            "# fleet header\n\n\n\
[[notes]] # array of tables\ntext = \"one\"\n\n[[notes]]\ntext = \"two\"\n\n\
[board]\ndashboard_tab = [\"{name}\", \"gamma\"] # inline comment\n\n\
[projects.{header}] # quoted key\n\
path = {alpha:?}   # path comment\n\
github = {{ remote = \"origin\", branch = \"main\" }} # inline table\n\
{previous}\n\
[projects.gamma]\npath = {gamma:?}\n\n\
[activity.pairs]\n{name} = [\"gamma\"]\n\"gamma\" = [ \"{name}\" ] # quoted sender\n\
# trailing comment\n",
            alpha = dirs.alpha,
            gamma = dirs.gamma,
        )
    }

    fn rename_alpha_to_beta(config_path: PathBuf, state_dir: PathBuf) -> RenameRequest {
        RenameRequest {
            config_path,
            state_dir,
            old_name: "alpha".into(),
            new_name: "beta".into(),
            new_path: None,
            dry_run: false,
            wait: None,
        }
    }

    /// A successful rename, in LF and in CRLF form, changes exactly the
    /// project's own key, its `previous_names`, and the targeted
    /// references — every other byte, line endings included, is the
    /// original's. Revert check: drop `restore_line_endings` and the CRLF
    /// pass comes back LF-only.
    #[test]
    fn a_rename_changes_only_the_project_name_and_its_references() {
        for eol in ["\n", "\r\n"] {
            let dirs = hand_kept_dirs();
            let config_path = dirs.config_dir.join("config.toml");
            fs::write(
                &config_path,
                hand_kept_config(&dirs, false).replace('\n', eol),
            )
            .unwrap();

            let req = rename_alpha_to_beta(config_path.clone(), dirs.state_dir.clone());
            execute_rename(&req, &mut FakeHerdr::empty()).unwrap();

            assert_eq!(
                fs::read_to_string(&config_path).unwrap(),
                hand_kept_config(&dirs, true).replace('\n', eol),
                "{eol:?}"
            );
        }
    }

    /// A config mixing CRLF and LF is refused before any write.
    #[test]
    fn a_rename_refuses_a_config_with_mixed_line_endings() {
        let dirs = hand_kept_dirs();
        let config_path = dirs.config_dir.join("config.toml");
        let mixed = hand_kept_config(&dirs, false).replacen('\n', "\r\n", 1);
        fs::write(&config_path, &mixed).unwrap();

        let req = rename_alpha_to_beta(config_path.clone(), dirs.state_dir.clone());
        let err = execute_rename(&req, &mut FakeHerdr::empty()).unwrap_err();

        assert!(
            matches!(&err, RenameError::Config(m) if m.contains("mixes CRLF and LF")),
            "{err}"
        );
        assert_eq!(fs::read_to_string(&config_path).unwrap(), mixed);
    }

    #[test]
    fn a_rename_refuses_a_non_utf8_config_untouched() {
        let dirs = hand_kept_dirs();
        let config_path = dirs.config_dir.join("config.toml");
        let mut bytes = hand_kept_config(&dirs, false).into_bytes();
        bytes.extend(b"# caf\xE9\n");
        fs::write(&config_path, &bytes).unwrap();

        let req = rename_alpha_to_beta(config_path.clone(), dirs.state_dir.clone());
        let err = execute_rename(&req, &mut FakeHerdr::empty()).unwrap_err();

        assert!(matches!(err, RenameError::Config(_)), "{err}");
        assert_eq!(fs::read(&config_path).unwrap(), bytes);
    }

    /// A symlinked config stays a symlink: the rename lands in the link's
    /// target. Revert check: write the request's `config_path` instead of
    /// the canonical path and the link becomes a regular file.
    // Unix only: a link to a file needs a right on Windows.
    #[cfg(unix)]
    #[test]
    fn a_rename_through_a_symlinked_config_keeps_the_link() {
        let dirs = hand_kept_dirs();
        let real_dir = dirs.config_dir.join("dotfiles");
        fs::create_dir(&real_dir).unwrap();
        let target = real_dir.join("config.toml");
        fs::write(&target, hand_kept_config(&dirs, false)).unwrap();
        let link = dirs.config_dir.join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let req = rename_alpha_to_beta(link.clone(), dirs.state_dir.clone());
        execute_rename(&req, &mut FakeHerdr::empty()).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            hand_kept_config(&dirs, true)
        );
    }

    /// What a rename without `--path` changes, on every system. Revert: skip
    /// the rollback, or leave the backup open to others.
    #[test]
    fn a_failed_rename_restores_config_and_directive_from_a_private_backup() {
        let (_tmp, req) = lane_fixture();
        let directives = req.state_dir.join("directives");
        fs::create_dir(&directives).unwrap();
        let directive = directives.join("alpha.md");
        fs::write(&directive, "stand fast\n").unwrap();
        let config = fs::read(&req.config_path).unwrap();

        for fail_point in [FailPoint::AfterConfigWrite, FailPoint::AfterDirectiveMove] {
            let error = execute_rename_with_hook(&req, &mut FakeHerdr::empty(), Some(fail_point))
                .unwrap_err()
                .to_string();
            assert!(error.contains("all changes were rolled back"), "{error}");
            assert_eq!(fs::read(&req.config_path).unwrap(), config);
            assert_eq!(fs::read_to_string(&directive).unwrap(), "stand fast\n");
            assert!(!directives.join("beta.md").exists());
        }

        let outcome = execute_rename(&req, &mut FakeHerdr::empty()).unwrap();
        assert!(!directive.exists());
        assert!(directives.join("beta.md").is_file());
        let backup = outcome.backup_dir.unwrap();
        for private in [backup.parent().unwrap(), backup.as_path()] {
            assert!(mv_core::test_support::is_private(private), "{private:?}");
        }
        for file in fs::read_dir(&backup).unwrap() {
            let file = file.unwrap().path();
            assert!(mv_core::test_support::is_private(&file), "{file:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_refuses_to_move_the_project_directory() {
        let (tmp, mut req) = lane_fixture();
        req.new_path = Some(tmp.path().join("beta"));
        let config = fs::read(&req.config_path).unwrap();
        for dry_run in [true, false] {
            req.dry_run = dry_run;
            let error = execute_rename(&req, &mut FakeHerdr::empty()).unwrap_err();
            assert!(matches!(error, RenameError::Refused(_)), "{error}");
            let error = error.to_string();
            assert!(error.contains("not supported on Windows yet"), "{error}");
            assert_eq!(fs::read(&req.config_path).unwrap(), config);
            assert!(tmp.path().join("alpha").is_dir());
            assert!(!req.state_dir.join("backups").exists());
        }
    }
}
