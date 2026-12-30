//! Git lane lifecycle. Callers supply fresh occupant observations and record
//! outcomes through [`LaneObserver`]; this module never infers completion from
//! an idle pane. Removal retains quarantined state, including open-file writes,
//! except the regenerable caches in it, which are dropped at once. A lane
//! whose `.multiverse/` holds a git repository with work of its own is never
//! removed.
//! A removed lane's branch is reclaimed with `-d` only after its outcome is
//! recorded and its tip is reachable from HEAD; forced unrecorded removal
//! retains the branch.
//!
//! An unmerged branch is archived (moved to `refs/multiverse/archive/<task>`,
//! never deleted) only with archive authority: its patches already landed on
//! HEAD (patch-id), a completed Scout/Seer `retire` sidecar names its exact
//! tip, or `refs/multiverse/archive/<task>` already holds exactly that tip —
//! nothing is lost by retiring a branch its archive ref already preserves. An
//! archive ref at any other commit refuses, naming both commits. The branch
//! passes through `refs/multiverse/archive-pending/<task>` on the way; one a
//! crash left there is finished or put back by the next `prune` or `restore`.
//!
//! A registered lane whose owner branch no longer exists is branchless:
//! `prune` checks it against the worktree's own last commit (its `HEAD`
//! reflog), rescues its state, removes the checkout, and reports the branch
//! as already retired. That last commit must still be on some ref.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mv_config::load::{resolve_home_dir, ProjectMerge, SecretsScan};
use mv_core::atomic::{fsync_dir, write_atomic, write_atomic_new, write_atomic_with_mode};
use mv_core::lock::{self, LockGuard};
use mv_core::proc::{self, Limits};
use mv_core::redact::redact_text;

use crate::breaker_store::BreakerMap;
use crate::tasks::is_failed_start;

/// This module's own error type: a deliberate refusal to act
/// (`Refused`, e.g. a dirty lane, a missing archive authority, an
/// invalid task id), a `git` subprocess that exited nonzero (`Git`,
/// carrying the exact args and stderr so a caller can show *which*
/// invocation failed), or an I/O failure neither of those cover.
/// Every public function in this module returns through this type so a
/// caller never has to guess which failure mode it is looking at.
#[derive(Debug, thiserror::Error)]
pub enum WorktreeError {
    #[error("{0}")]
    Refused(String),
    #[error("git {args:?}: {message}")]
    Git {
        args: Vec<String>,
        message: String,
        timed_out: bool,
    },
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl WorktreeError {
    /// Whether `git` was stopped at its deadline. Such a call says nothing
    /// about the repository, so a caller that reads any other failure as "no
    /// repository" or "no branch" must not read this one that way.
    pub fn timed_out(&self) -> bool {
        matches!(
            self,
            Self::Git {
                timed_out: true,
                ..
            }
        )
    }
}

type Result<T> = std::result::Result<T, WorktreeError>;

/// [`Worktrees::merge`]'s own error, carrying the one exit-code split its
/// caller needs: a missing *required* `gitleaks` is a configuration
/// problem (exit 3, with an install hint), never the same refusal as every
/// other reason the merge did not happen (exit 1) — an unready lane, a
/// scan tool that ran and failed, or a scan that actually found secrets.
#[derive(Debug, thiserror::Error)]
pub enum MergeError {
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    ScannerMissing(String),
}

impl From<WorktreeError> for MergeError {
    fn from(error: WorktreeError) -> Self {
        Self::Refused(error.to_string())
    }
}

/// What [`Worktrees::rescue`] copied, and what it skipped as a regenerable
/// cache inside `.multiverse/tasks/<task>/` (card `20261122-b-4961e4`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RescueReport {
    /// Destination paths actually written — or, under `dry_run`, that
    /// would be written. Directories themselves are never listed, matching
    /// `copy_without_overwrite`.
    pub copied: Vec<PathBuf>,
    /// Source paths skipped as regenerable cache (a `venv`, `__pycache__`,
    /// `*.egg-info`, …) rather than copied or followed.
    pub skipped: Vec<PathBuf>,
}

/// Per-lane outcome returned by [`rescue_project_lanes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneRescueOutcome {
    /// Lane task identifier.
    pub task: String,
    /// Canonical path to the lane worktree directory.
    pub lane_path: PathBuf,
    /// Per-lane [`Worktrees::rescue`] result (`Ok(report)` or formatted error).
    pub outcome: std::result::Result<RescueReport, String>,
}

/// Sweep every discovered lane under `project` with [`Worktrees::rescue`],
/// returning per-lane reports and errors without aborting on the first
/// failing lane.
///
/// Mirrors [`crate::tasks::lanes_holding_unrescued_output`]: if
/// `.multiverse/worktrees` does not exist under `project`, returns an empty
/// list without requiring `project` to be a git repository, while still
/// refusing a symlinked `.multiverse` or `.multiverse/worktrees` directory.
pub fn rescue_project_lanes(project: &Path, dry_run: bool) -> Result<Vec<LaneRescueOutcome>> {
    let lanes_root = guarded_path(project, Path::new(".multiverse/worktrees"), true)?;
    if !lanes_root.try_exists()? {
        return Ok(Vec::new());
    }
    let worktrees = Worktrees::new(project)?;
    let lanes = worktrees.lanes()?;
    let mut outcomes = Vec::with_capacity(lanes.len());
    for lane in lanes {
        let outcome = worktrees
            .rescue(&lane.task, dry_run)
            .map_err(|err| err.to_string());
        outcomes.push(LaneRescueOutcome {
            task: lane.task,
            lane_path: lane.path,
            outcome,
        });
    }
    Ok(outcomes)
}

/// [`Worktrees::merge`]'s success case: the new `HEAD` after the lane
/// landed, plus any warning lines a caller should print (`required =
/// false` proceeding unscanned past a missing `gitleaks`) even though
/// nothing was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeResult {
    /// The new `HEAD` sha after the lane landed — a no-ff merge commit, or
    /// the lane tip itself when `merge = "ff"` fast-forwarded.
    pub sha: String,
    /// The branch that landed — the worktree's own `multiverse/<lane>`,
    /// which for an adopted (`dispatch --into`) task id names the lane it
    /// adopted, not that id.
    pub branch: String,
    /// Lines a caller should print, including the allowlist source and
    /// policy-change warnings, or a non-required `gitleaks` that could not
    /// be run, so the merge went
    /// ahead unscanned (see [`Worktrees::merge`]'s own doc).
    pub warnings: Vec<String>,
}

/// A scanner subprocess outcome, narrowed to what [`Worktrees::merge`]
/// branches on: `Missing` only ever means "could not even run it"
/// (binary absent, or present but not executable) — never "ran and found
/// nothing", which is `Ok(None)` on the call site's own `Result`.
enum ScanError {
    Missing,
    Failed(String),
}

// Preserve this module's refusal diagnostic while sharing task-id validation.
pub(crate) fn validate_id(id: &str) -> Result<()> {
    mv_core::id::TaskId::new(id)
        .map(|_| ())
        .map_err(|_| WorktreeError::Refused(format!("invalid task id {id:?}")))
}

/// The canonical git branch name for `task`'s own lane — every lane this
/// module creates, adopts, or reclaims is identified by this one name, so
/// two different spellings of the same task id can never collide on, or
/// miss, the same branch.
pub fn branch_name(task: &str) -> Result<String> {
    validate_id(task)?;
    Ok(format!("multiverse/{task}"))
}

/// Mark `task_id`'s branch as reviewed, at `commit` if given, or at its
/// *current* tip otherwise — Python's `record_reviewed`
/// (`worktrees.py:1046-1072`). `commit` is an explicit `--commits sha...`
/// override's last entry (card `20261004-b-87b2ce`): a Critic handed a
/// commit list ending before the branch tip reviewed only that far, and
/// stamping the tip anyway would let the *next* round's "since last
/// review" window skip whatever landed after the list but before the next
/// real dispatch. Silently does nothing if `task_id` names no branch here
/// and no `commit` was given — the same "no evidence, no write" posture
/// this module's base-commit resolution already takes.
pub fn record_reviewed(project_root: &Path, task_id: &str, commit: Option<&str>) {
    let Ok(reviewed_ref) = reviewed_ref(task_id) else {
        return;
    };
    match commit {
        Some(sha) => {
            let _ = git(project_root, &["update-ref", &reviewed_ref, sha], None);
        }
        None => {
            let Ok(branch) = branch_name(task_id) else {
                return;
            };
            let Ok(resolved) = git(
                project_root,
                &["rev-parse", "--verify", "--quiet", &branch],
                None,
            ) else {
                return;
            };
            let resolved = resolved.trim();
            if resolved.is_empty() {
                return;
            }
            let _ = git(project_root, &["update-ref", &reviewed_ref, resolved], None);
        }
    }
}

/// `task_id`'s branch tip the last time it was reviewed, or `None` — a
/// first round, or a lane never reviewed under diff-scope policy. Python's
/// `last_reviewed_commit` (`worktrees.py:1077-1086`): the "since last
/// review" half of diff-scope re-review; [`record_reviewed`] is the other.
pub fn last_reviewed_commit(project_root: &Path, task_id: &str) -> Option<String> {
    let reviewed_ref = reviewed_ref(task_id).ok()?;
    let output = git(
        project_root,
        &["rev-parse", "--verify", "--quiet", &reviewed_ref],
        None,
    )
    .ok()?;
    let sha = output.trim();
    (!sha.is_empty()).then(|| sha.to_string())
}

fn reviewed_ref(task_id: &str) -> Result<String> {
    validate_id(task_id)?;
    Ok(format!("refs/multiverse/reviewed/{task_id}"))
}

/// Construct a new lane id. Historical role names remain valid only on reads.
pub fn lane_id(date: &str, role: &str, digest: &str) -> Result<String> {
    if date.len() != 8
        || !date.bytes().all(|b| b.is_ascii_digit())
        || !matches!(
            role,
            "nexus"
                | "scout"
                | "builder"
                | "archivist"
                | "critic"
                | "seer"
                | "council"
                | "artisan"
                | "watcher"
        )
        || digest.len() != 6
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(WorktreeError::Refused("invalid new lane identity".into()));
    }
    Ok(format!("{date}-{role}-{digest}"))
}

/// The lane (worktree) `task` works in, by the lane's own task id: `task`
/// itself when `.multiverse/worktrees/<task>` exists, else the lane its
/// newest `event=dispatch` record adopted — a `dispatch --into <owner>`
/// round records `branch=multiverse/<owner>` under its own new task id, so
/// that branch is how an adopted id finds the worktree it ran in. `None`
/// when neither names an existing worktree (a reader dispatched to `main`,
/// or a lane already pruned).
pub fn lane_task_for(project_root: &Path, task: &str) -> Result<Option<String>> {
    validate_id(task)?;
    let lane_exists = |id: &str| -> Result<bool> {
        Ok(guarded_path(
            project_root,
            &Path::new(".multiverse/worktrees").join(id),
            true,
        )?
        .is_dir())
    };
    if lane_exists(task)? {
        return Ok(Some(task.to_string()));
    }
    let log_path = crate::log::routing_log_path_for_root(project_root)?;
    let records =
        crate::index::records(&log_path, crate::index::Selector::Tasks).unwrap_or_default();
    let adopted = records.iter().rev().find_map(|record| {
        let parsed = record.parse().ok()?;
        (parsed.event() == "dispatch"
            && parsed.fields.get("task").map(String::as_str) == Some(task))
        .then(|| parsed.fields.get("branch").cloned().unwrap_or_default())
    });
    let Some(owner) = adopted
        .as_deref()
        .and_then(|branch| branch.strip_prefix("multiverse/"))
        .filter(|owner| validate_id(owner).is_ok())
    else {
        return Ok(None);
    };
    Ok(lane_exists(owner)?.then(|| owner.to_string()))
}

/// Rewrites `task`'s status file inside the worktree it ran in
/// ([`lane_task_for`]) to `status`, so the lane's own copy agrees with a
/// `tasks --supersede` correction the routing log just recorded. Only
/// when that worktree still exists *and* already holds
/// `.multiverse/tasks/<task>/` (the directory the dispatched agent wrote
/// its status into) — returns the rewritten path, or `None` when there
/// was nothing to rewrite. Refuses a symlinked leaf rather than writing
/// through it.
pub fn rewrite_lane_status(
    project_root: &Path,
    task: &str,
    status: &str,
) -> Result<Option<PathBuf>> {
    let Some(owner) = lane_task_for(project_root, task)? else {
        return Ok(None);
    };
    let lane = guarded_path(
        project_root,
        &Path::new(".multiverse/worktrees").join(&owner),
        false,
    )?;
    let task_dir = guarded_path(&lane, &Path::new(".multiverse/tasks").join(task), true)?;
    if !task_dir.is_dir() {
        return Ok(None);
    }
    let path = task_dir.join("status");
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(WorktreeError::Refused(format!(
            "symlink at {}",
            path.display()
        )));
    }
    mv_core::atomic::write_atomic(&path, format!("{status}\n").as_bytes())?;
    Ok(Some(path))
}

/// Whether a RECORDED task's lane is clean enough for `multiverse sweep`
/// to reclaim its still-open pane (`reclaimable_panes` condition 3):
/// dispatched straight to `main`, with no worktree of its own ever
/// created, is trivially clean — a role that never gets a lane cannot
/// leave one dirty. A task with an actual owned lane needs this module's
/// own prune-style ancestry/dirty check ([`Worktrees::prune`]); this
/// helper does not attempt that and reports "not clean" rather than
/// guess at it, the same fail-closed posture the rest of a sweep takes
/// for anything it cannot yet verify.
pub fn dispatched_lane_is_clean(project_root: &Path, task: &str, branch: &str) -> bool {
    branch == "main"
        && !project_root
            .join(".multiverse/worktrees")
            .join(task)
            .is_dir()
}

/// Every file `task`'s own lane has touched since its cut point —
/// `review-policy --lane`'s risk classification needs exactly this file
/// list to match against `[review_policy.review_risk_paths]` globs
/// (finding 5, critic-sweep-board.md). Mirrors the live-branch half of
/// Python's `worktrees.lane_diff`: the base is the lane's own recorded
/// cut point (`refs/multiverse/base/<task>`, the same ref
/// `tasks::branch_disposition` already reads) when one was recorded,
/// else a plain merge-base with `HEAD`.
///
/// Scoped to a branch still on disk. A merged or reclaimed lane's tip
/// recovery (Python's `_merged_lane_tip`: finding the merge commit or
/// `Task: <id>` trailer that subsumed it) is a materially larger, mostly
/// unrelated port and is refused here with a clear message rather than
/// silently guessed at — see this task's result.md. A `git` that failed or
/// did not finish is its own error, never "no branch" or "no base".
pub fn lane_touched_files(project_root: &Path, task: &str) -> Result<Vec<String>> {
    let branch = branch_name(task)?;
    if !ref_exists(project_root, &format!("refs/heads/{branch}"))? {
        return Err(WorktreeError::Refused(format!(
            "no branch {branch:?} exists in this repository — a merged or \
             reclaimed lane's diff cannot be recovered yet"
        )));
    }

    let base_ref = format!("refs/multiverse/base/{task}");
    // Not [`lane_base`]: its quick deadline is for callers that hold a lock,
    // and this walk grows with the history.
    let base = if ref_exists(project_root, &base_ref)? {
        base_ref
    } else {
        checked_git(project_root, &["merge-base", "HEAD", &branch])?
            .trim()
            .to_string()
    };
    changed_paths(project_root, &format!("{base}..{branch}"))
}

/// Whether `name`, a full ref name, exists. Only exit 1 means it does not:
/// any other failure, or no answer within [`quick_git_timeout`], is an error.
fn ref_exists(root: &Path, name: &str) -> Result<bool> {
    let args = ["rev-parse", "--verify", "--quiet", name];
    let output = quick_git_output(root, &args)?;
    if output.status.code() == Some(1) {
        return Ok(false);
    }
    successful_stdout(&args, output).map(|_| true)
}

/// Every path that differs across `range`, unquoted. `--no-renames` lists a
/// renamed file under its old name as well as its new one, and `-z` keeps
/// git from quoting a name with special or non-ASCII characters, so neither
/// can slip past a path match. A git failure is an error, never "no paths".
fn changed_paths(root: &Path, range: &str) -> Result<Vec<String>> {
    let args = ["diff", "--name-only", "--no-renames", "-z", range];
    let output = git_output_with("git", root, &args, None, lane_read_timeout())?;
    if !output.status.success() {
        return Err(WorktreeError::Git {
            args: args.iter().map(|s| (*s).into()).collect(),
            message: String::from_utf8_lossy(&output.stderr).trim().into(),
            timed_out: false,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect())
}

/// `paths` joined for one line of terminal text. [`changed_paths`] is
/// unquoted, so a name holding a control character is escaped here.
fn display_paths(paths: &[&str]) -> String {
    paths
        .iter()
        .map(|path| {
            if path.contains(char::is_control) {
                path.escape_debug().to_string()
            } else {
                (*path).to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// This lane's own recorded cut point (`refs/multiverse/base/<task>`), or
/// a `merge-base HEAD branch` fallback for a lane whose cut point predates
/// `_record_base` — the same two sources [`lane_touched_files`] reads, in
/// the same order, for [`has_commits`]/[`merge_readiness`]'s narrower need
/// (one commit, not a diff).
fn lane_base(project_root: &Path, task: &str, branch: &str) -> Result<String> {
    let base_ref = format!("refs/multiverse/base/{task}");
    // A git that gave no answer is an error, not "no recorded base": the
    // fallback puts a merged lane's base at its tip, which reads as no commits.
    let base = if ref_exists(project_root, &base_ref)? {
        quick_git(project_root, &["rev-parse", "--verify", &base_ref])?
    } else {
        quick_git(project_root, &["merge-base", "HEAD", branch])?
    };
    Ok(base.trim().to_string())
}

/// Porcelain status of `lane_root`'s own working tree, trimmed — tells a
/// human what an agent left behind in its lane (`--wait`'s own handback
/// report). Python's `uncommitted_changes` (`worktrees.py:2073-2109`)
/// raises rather than letting "could not tell" read as "clean", and so does
/// this: a missing lane, a failed `git` and one stopped at `timeout`
/// ([`WorktreeError::timed_out`]) are each an error. A caller that holds
/// `dispatch.lock` passes [`quick_git_timeout`], any other
/// [`proc::LONG_GIT_TIMEOUT`].
pub fn uncommitted_changes(lane_root: &Path, timeout: Duration) -> Result<String> {
    if !lane_root.is_dir() {
        return Err(WorktreeError::Refused(format!(
            "no lane directory at {}",
            lane_root.display()
        )));
    }
    let args = ["status", "--porcelain"];
    let output = git_output_with("git", lane_root, &args, None, timeout)?;
    if !output.status.success() {
        return Err(WorktreeError::Git {
            args: args.map(String::from).to_vec(),
            message: String::from_utf8_lossy(&output.stderr).trim().into(),
            timed_out: false,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string())
}

/// Whether the agent committed anything on this lane — Python's
/// `has_commits` (`worktrees.py:2005-2019`): measured from the lane's own
/// recorded cut point, never from the shared checkout's current `HEAD`,
/// so a human moving `HEAD` after dispatch cannot make a lane with real
/// work read as empty.
pub fn has_commits(project_root: &Path, task: &str) -> Result<bool> {
    let branch = branch_name(task)?;
    let base = lane_base(project_root, task, &branch)?;
    let tip = quick_git(project_root, &["rev-parse", "--verify", &branch])?
        .trim()
        .to_string();
    Ok(tip != base)
}

/// Advisory warning for [`handback`]: whether the project's main checkout
/// (`HEAD` there, whatever the trunk is named) moved since this lane's
/// own cut point and touched any file the lane itself also changed —
/// Python's `merge_readiness` (`worktrees.py:2152-2182`). `None` when the
/// comparison cannot be made (no recorded base, no resolvable `HEAD`) or
/// there is simply nothing to warn about; a failed listing of either side's
/// changes is itself a warning. Never acted on, only shown.
pub fn merge_readiness(project_root: &Path, task: &str) -> Option<String> {
    let branch = branch_name(task).ok()?;
    let base = lane_base(project_root, task, &branch).ok()?;
    let trunk_tip = git(
        project_root,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
        None,
    )
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())?;
    if trunk_tip == base {
        return None;
    }
    let (Ok(trunk_paths), Ok(lane_paths)) = (
        changed_paths(project_root, &format!("{base}..{trunk_tip}")),
        changed_paths(project_root, &format!("{base}..{branch}")),
    ) else {
        return Some(
            "the trunk moved since this lane's branch point, but the files each side \
             changed could not be listed; check for overlap before merging"
                .into(),
        );
    };
    let trunk_set: HashSet<&str> = trunk_paths.iter().map(String::as_str).collect();
    let mut overlap: Vec<&str> = lane_paths
        .iter()
        .map(String::as_str)
        .filter(|path| trunk_set.contains(path))
        .collect();
    overlap.sort_unstable();
    overlap.dedup();
    if overlap.is_empty() {
        return None;
    }
    Some(format!(
        "main moved since this lane's branch point and both changed: {}",
        display_paths(&overlap)
    ))
}

/// Whether this lane's own commits (since its recorded cut point) touch
/// `.multiverse/` at all, aside from the one file a project genuinely
/// commits there (`roster.toml`) — Python's `multiverse_commit_refusal`
/// (`worktrees.py:3403-3447`). Card `20261015-b-fa41b8`: a lane that
/// `git add -f`s its own `result.md`/`status` defeats the `.gitignore`
/// exclusion those files rely on the moment it merges — [`handback`]'s own
/// "how to land it" must not recommend a merge that repeats this. `Ok(None)`
/// means the commits were read and are clean; when they could not be read,
/// that is the error, never "no refusal" (card `20261229-b-14a13e`).
pub fn multiverse_commit_refusal(project_root: &Path, task: &str) -> Result<Option<String>> {
    let touched = lane_touched_files(project_root, task)?;
    let mut offending: Vec<&str> = touched
        .iter()
        .map(String::as_str)
        .filter(|path| *path == ".multiverse" || path.starts_with(".multiverse/"))
        .filter(|path| *path != ".multiverse/roster.toml")
        .collect();
    offending.sort_unstable();
    if offending.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "refused: lane commits .multiverse/ files: {}",
        display_paths(&offending)
    )))
}

/// The commands a human needs to review, land, or discard this lane —
/// Python's `handback` (`worktrees.py:2022-2070`). §8 leaves merging to a
/// human deliberately, but "deliberately not automated" is not the same as
/// "undocumented": a writer's output nobody knows how to land is, in
/// practice, output nobody uses. `lane_root` is the lane's own worktree
/// checkout; `project_root` is the shared checkout `branch` merges into.
/// `status` is the caller's own [`uncommitted_changes`] answer for that
/// checkout. When it, or whether the lane holds commits, could not be read,
/// these lines say so and never offer to discard the lane. When only
/// [`multiverse_commit_refusal`] could not be answered, they say that and
/// name the check to make instead of offering the merge.
pub fn handback(
    project_root: &Path,
    task: &str,
    branch: &str,
    lane_root: &Path,
    status: &Result<String>,
) -> Vec<String> {
    let dirty = status.as_ref().is_ok_and(|status| !status.is_empty());
    let commits = has_commits(project_root, task);
    let committed = matches!(commits, Ok(true));
    if dirty && !committed {
        return vec![
            "The agent left changes it never committed, so they exist in exactly".into(),
            "one place. Look before anything else removes them:".into(),
            format!("    git -C {} status", lane_root.display()),
            format!("    git -C {} diff", lane_root.display()),
            "To keep them:".into(),
            format!(
                "    git -C {} add -A && git -C {} commit -m 'agent work'",
                lane_root.display(),
                lane_root.display()
            ),
        ];
    }
    let why = |error: &WorktreeError| {
        if error.timed_out() {
            ": git timed out"
        } else {
            ""
        }
    };
    let mut lines = Vec::new();
    let unreadable = status.as_ref().err().or(commits.as_ref().err());
    if let Some(error) = unreadable {
        lines.push(format!(
            "The lane's state could not be read{}. It may hold work that",
            why(error)
        ));
        lines.push("exists in exactly one place. Look before anything removes it:".into());
        lines.push(format!("    git -C {} status", lane_root.display()));
        if !committed {
            return lines;
        }
    }
    lines.push("To review what the agent did:".into());
    lines.push(format!(
        "    git -C {} diff HEAD...{branch}",
        project_root.display()
    ));
    match multiverse_commit_refusal(project_root, task) {
        Ok(Some(refusal)) => {
            lines.push("To land it: refused: .multiverse commit".into());
            lines.push(format!("    {refusal}"));
        }
        Ok(None) => {
            lines.push("To land it:".into());
            lines.push(format!(
                "    git -C {} merge {branch}",
                project_root.display()
            ));
        }
        Err(error) => {
            lines.push(format!(
                "To land it: the check for committed .multiverse files could not be made{}.",
                why(&error)
            ));
            lines.push("Land it only once this lists nothing but .multiverse/roster.toml:".into());
            lines.push(format!(
                "    git -C {} diff --name-only HEAD...{branch} -- .multiverse",
                project_root.display()
            ));
        }
    }
    if let Some(warning) = merge_readiness(project_root, task) {
        lines.push(format!("Warning: {warning}"));
    }
    if unreadable.is_some() {
        return lines;
    }
    lines.push("To discard it entirely:".into());
    lines.push(format!(
        "    git -C {} worktree remove {} && git -C {} branch -D {branch}",
        project_root.display(),
        lane_root.display(),
        project_root.display()
    ));
    if dirty {
        lines.push("Note: the lane also has uncommitted changes on top of those commits —".into());
        lines.push(format!("    git -C {} status", lane_root.display()));
    }
    lines
}

/// Walk without following symlinks, including the final component. Missing
/// components are allowed only when requested, for an ensuing create operation.
pub(crate) fn guarded_path(root: &Path, relative: &Path, missing: bool) -> Result<PathBuf> {
    if relative.as_os_str().is_empty() {
        return Err(WorktreeError::Refused("empty relative path".into()));
    }
    let mut path = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(WorktreeError::Refused(
                "path must stay below its root".into(),
            ));
        };
        path.push(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(WorktreeError::Refused(format!(
                    "symlink at {}",
                    path.display()
                )))
            }
            Ok(_) => (),
            Err(e) if missing && e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(io_at(&path, e)),
        }
    }
    Ok(path)
}

/// `error`, with `path` named in its message and its `kind` kept — a bare
/// "No such file or directory (os error 2)" never says which file a caller
/// should go and look for (card `20261124-b-458d3f`).
fn io_at(path: &Path, error: io::Error) -> WorktreeError {
    WorktreeError::Io(io::Error::new(
        error.kind(),
        format!("{}: {error}", path.display()),
    ))
}

pub(crate) fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

/// Restrict the overlay directory before creating any config contents.
fn write_gitleaks_overlay(dir: &Path, contents: &[u8]) -> io::Result<()> {
    private_dir(dir)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join("config.toml"))?;
    // Creation modes are masked by umask; restore owner access explicitly.
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(contents)
}

/// Marker written into a fresh `.multiverse/.gitignore`: everything under
/// the directory is Multiverse's own scaffolding except `roster.toml`, the
/// one file a human is meant to commit (a project's own role chains).
const STATE_DIR_GITIGNORE: &str = "\
# Multiverse's own artifacts. Not the project's.
*

# ...except the one file a human writes: this project's own role
# chains (OPEN-QUESTIONS.md Q18). A routing decision that cannot be
# committed is one that vanishes with the checkout.
!roster.toml
";

/// Creates `root`'s own `.multiverse/` and makes git ignore it, before
/// anything writes there — a lane whose scaffolding shows in its own `git
/// status` can never be judged disposable, and an agent asked to commit its
/// work would reasonably commit ours too. Appends the `roster.toml`
/// exemption to a marker that predates it rather than overwriting, since a
/// human may have added rules of their own.
pub(crate) fn ensure_state_dir(root: &Path) -> io::Result<()> {
    let state = root.join(".multiverse");
    private_dir(&state)?;
    let marker = state.join(".gitignore");
    match fs::read_to_string(&marker) {
        Ok(body) if !body.contains("roster.toml") => {
            let mut body = body;
            if !body.ends_with('\n') {
                body.push('\n');
            }
            body.push_str(
                "\n# ...except the one file a human writes: this project's own role\n\
                 # chains (OPEN-QUESTIONS.md Q18). Added to an existing marker,\n\
                 # because a routing decision that cannot be committed vanishes\n\
                 # with the checkout.\n\
                 !roster.toml\n",
            );
            write_atomic_keeping_mode(&marker, body.as_bytes())
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            write_atomic_keeping_mode(&marker, STATE_DIR_GITIGNORE.as_bytes())
        }
        Err(e) => Err(e),
    }
}

/// [`write_atomic_with_mode`], preserving the permission bits a regular
/// file already at `path` had so the mode is part of the atomic commit:
/// a concurrent reader sees either the old bytes or the new ones — never
/// a truncated file and never a transient `0600` mode — and a crash
/// cannot leave `path` with the wrong permissions. A missing file, or a
/// symlink (replaced, never followed), uses `0600`.
fn write_atomic_keeping_mode(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mode = fs::symlink_metadata(path)
        .ok()
        .filter(|meta| meta.file_type().is_file())
        .map(|meta| meta.permissions().mode() & 0o7777)
        .unwrap_or(0o600);
    write_atomic_with_mode(path, contents, mode)
}

/// Deadline for one secrets scan: a lane's whole history, plus TruffleHog's
/// own network checks. No lock is held while it runs.
const SCANNER_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn git_output(root: &Path, args: &[&str], input: Option<&str>) -> Result<Output> {
    git_output_with("git", root, args, input, proc::git_timeout(args))
}

/// [`git_output`] with the `git` program and its deadline named, so a test
/// can hang one without touching `PATH`. Many callers hold the worktree
/// lock, so a `git` that never ends must become an error, not a wait.
pub(crate) fn git_output_with(
    program: &str,
    root: &Path,
    args: &[&str],
    input: Option<&str>,
    timeout: Duration,
) -> Result<Output> {
    let mut command = proc::git_command_at(program);
    command.current_dir(root).args(args);
    finish_git(command, args, input, timeout)
}

/// Runs `command`, a `git` already given `args`, to its end or to `timeout`.
fn finish_git(
    mut command: Command,
    args: &[&str],
    input: Option<&str>,
    timeout: Duration,
) -> Result<Output> {
    #[cfg(test)]
    GIT_DEADLINES.with(|calls| {
        let subcommand = args.first().copied().unwrap_or_default().to_string();
        calls.borrow_mut().push((subcommand, timeout));
    });
    proc::run_bounded(
        &mut command,
        input.map(|input| input.as_bytes().to_vec()),
        Limits::git(timeout),
    )?
    .finished()
    .ok_or_else(|| WorktreeError::Git {
        args: args.iter().map(|s| (*s).into()).collect(),
        message: unfinished(timeout),
        timed_out: true,
    })
}

// Each [`git_output_with`] call's subcommand and deadline, thread-local
// because parallel tests run git too.
#[cfg(test)]
thread_local! {
    pub(crate) static GIT_DEADLINES: std::cell::RefCell<Vec<(String, Duration)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn unfinished(timeout: Duration) -> String {
    format!(
        "did not finish within {}s and was stopped",
        timeout.as_secs()
    )
}

/// Deadline for a `git` query that only looks up a ref, a commit or the tree
/// state. Dispatch makes these while it holds `dispatch.lock`, where
/// [`proc::git_timeout`] would keep every other dispatch waiting too long.
const QUICK_GIT_TIMEOUT: Duration = Duration::from_secs(30);

// Shortens [`QUICK_GIT_TIMEOUT`], [`lane_read_timeout`] and
// [`checked_git_output`]'s deadline on the calling test's own thread; see
// `test_support::while_git_hangs`.
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_QUICK_GIT_TIMEOUT: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

/// The deadline for one quick `git` query, shared with the ones `mv-cli`
/// runs itself.
pub fn quick_git_timeout() -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(timeout) = TEST_QUICK_GIT_TIMEOUT.with(std::cell::Cell::get) {
        return timeout;
    }
    QUICK_GIT_TIMEOUT
}

/// [`proc::LONG_GIT_TIMEOUT`] for a read of one lane's whole tree, or the
/// calling test's own shorter deadline.
fn lane_read_timeout() -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(timeout) = TEST_QUICK_GIT_TIMEOUT.with(std::cell::Cell::get) {
        return timeout;
    }
    proc::LONG_GIT_TIMEOUT
}

/// [`git_output`] for a read that may walk the project's history: the same
/// [`proc::git_timeout`], or the calling test's own shorter deadline.
pub(crate) fn checked_git_output(root: &Path, args: &[&str]) -> Result<Output> {
    let timeout = proc::git_timeout(args);
    #[cfg(any(test, feature = "test-support"))]
    let timeout = TEST_QUICK_GIT_TIMEOUT
        .with(std::cell::Cell::get)
        .unwrap_or(timeout);
    git_output_with("git", root, args, None, timeout)
}

/// [`git`] through [`checked_git_output`].
pub(crate) fn checked_git(root: &Path, args: &[&str]) -> Result<String> {
    successful_stdout(args, checked_git_output(root, args)?)
}

/// [`git_output`] within [`quick_git_timeout`].
fn quick_git_output(root: &Path, args: &[&str]) -> Result<Output> {
    git_output_with("git", root, args, None, quick_git_timeout())
}

/// [`git`] within [`quick_git_timeout`].
fn quick_git(root: &Path, args: &[&str]) -> Result<String> {
    successful_stdout(args, quick_git_output(root, args)?)
}

fn git(root: &Path, args: &[&str], input: Option<&str>) -> Result<String> {
    successful_stdout(args, git_output(root, args, input)?)
}

fn successful_stdout(args: &[&str], output: Output) -> Result<String> {
    if !output.status.success() {
        return Err(WorktreeError::Git {
            args: args.iter().map(|s| (*s).into()).collect(),
            message: String::from_utf8_lossy(&output.stderr).trim().into(),
            timed_out: false,
        });
    }
    String::from_utf8(output.stdout)
        .map_err(|_| WorktreeError::Refused("non-UTF-8 git output".into()))
}

/// `git merge-base --is-ancestor A B`: true when `A` is an ancestor of `B`
/// (so `B` is a descendant of `A`, including when they name the same
/// commit). A spawn or git failure is treated as "not an ancestor".
fn is_ancestor(root: &Path, ancestor: &str, rev: &str) -> bool {
    git_output(root, &["merge-base", "--is-ancestor", ancestor, rev], None)
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// Records the landed lane tip at `refs/multiverse/merged/<owner>` and,
/// when `task` names a different (adopted) id, at
/// `refs/multiverse/merged/<task>` as well.
fn record_merged_tips(root: &Path, task: &str, owner: &str, tip: &str) -> Result<()> {
    git(
        root,
        &[
            "update-ref",
            &format!("refs/multiverse/merged/{owner}"),
            tip,
        ],
        None,
    )?;
    if task != owner {
        git(
            root,
            &["update-ref", &format!("refs/multiverse/merged/{task}"), tip],
            None,
        )?;
    }
    Ok(())
}

/// Paths `git` currently reports as unmerged — conflicted stage `U` in
/// `git status --porcelain` — via `git diff --name-only --diff-filter=U`.
/// [`Worktrees::merge`] uses this both to refuse before starting when the
/// trunk checkout already has some left over from an earlier operation,
/// and to name them after aborting a merge its own `git merge` just
/// conflicted into.
fn conflicting_paths(root: &Path) -> Result<Vec<String>> {
    let output = git(root, &["diff", "--name-only", "--diff-filter=U"], None)?;
    Ok(output
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Runs a secrets-scanner subprocess (`gitleaks`/`trufflehog`), synchronously,
/// never through a shell. `program` may be a bare command (resolved against
/// `PATH`) or an explicit path, matching how `[secrets_scan]` documents both
/// fields. `Ok(None)`: ran, found nothing. `Ok(Some(output))`: ran, found
/// something — `output` is stdout+stderr, exactly as the scanner printed it.
/// `gitleaks`' own `--redact` flag (passed by [`Worktrees::run_gitleaks`])
/// makes that safe to write as-is; TruffleHog has no equivalent flag this
/// module could verify offline, so [`Worktrees::run_trufflehog`] instead
/// masks this function's raw return value itself, after the fact, before
/// any caller sees it. [`ScanError::Missing`] covers only "could not even
/// run it" (absent or not executable); any other nonzero exit is
/// [`ScanError::Failed`], since this module cannot tell a real tool error
/// from a findings exit code it was not told to expect. `fallback_config`
/// pins Gitleaks' environment fallback to built-in rules; TruffleHog uses None.
/// A scan still running at `timeout` is killed and [`ScanError::Failed`].
fn run_scanner(
    cwd: &Path,
    program: &str,
    args: &[String],
    findings_code: i32,
    fallback_config: Option<&str>,
    timeout: Duration,
) -> std::result::Result<Option<Vec<u8>>, ScanError> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    // Both scanners read the history through their own `git`.
    proc::clear_git_location(&mut command);
    if let Some(config) = fallback_config {
        // Gitleaks otherwise auto-loads environment or checkout configs even
        // without --config, which could replace the built-in rules.
        command
            .env_remove("GITLEAKS_CONFIG")
            .env("GITLEAKS_CONFIG_TOML", config);
    }
    let output = match proc::run_bounded(&mut command, None, Limits::within(timeout)) {
        Ok(output) => output.finished().ok_or_else(|| {
            ScanError::Failed(format!(
                "{program} {}: {}",
                args.join(" "),
                unfinished(timeout)
            ))
        })?,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            return Err(ScanError::Missing)
        }
        Err(e) => return Err(ScanError::Failed(e.to_string())),
    };
    match output.status.code() {
        Some(0) => Ok(None),
        Some(code) if code == findings_code => {
            let mut combined = output.stdout;
            combined.extend_from_slice(&output.stderr);
            Ok(Some(combined))
        }
        _ => {
            let code = output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "by signal".to_string());
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(ScanError::Failed(format!(
                "{program} {}: exited {code}: {}",
                args.join(" "),
                stderr.trim()
            )))
        }
    }
}

/// TruffleHog's own `--json` field names that hold the raw secret value,
/// or close enough to it that leaving them be defeats the point —
/// `Redacted` is TruffleHog's own partial preview of the raw value, not a
/// safe replacement, so it is masked the same as `Raw`/`RawV2`.
const TRUFFLEHOG_SECRET_FIELDS: [&str; 3] = ["Raw", "RawV2", "Redacted"];

/// Masks TruffleHog's `--json` output (one finding object per line) before
/// any caller of [`Worktrees::run_trufflehog`] can see it: strips the
/// fields [`TRUFFLEHOG_SECRET_FIELDS`] names from every line that parses
/// as a JSON object, then runs the whole result through [`redact_text`] as
/// a second, pattern-based pass — belt-and-suspenders for a line that
/// fails to parse (stray stderr text, a TruffleHog version with different
/// field names) and for secret-shaped text JSON stripping alone would
/// miss.
fn redact_trufflehog_output(raw: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let mut lines = Vec::new();
    for line in text.lines() {
        let masked = match serde_json::from_str::<serde_json::Value>(line) {
            Ok(serde_json::Value::Object(mut fields)) => {
                for field in TRUFFLEHOG_SECRET_FIELDS {
                    if let Some(value) = fields.get_mut(field) {
                        if !value.is_null() {
                            *value = serde_json::Value::String("[redacted]".into());
                        }
                    }
                }
                serde_json::to_string(&serde_json::Value::Object(fields))
                    .unwrap_or_else(|_| line.to_string())
            }
            _ => line.to_string(),
        };
        lines.push(masked);
    }
    let mut joined = lines.join("\n");
    if raw.ends_with(b"\n") {
        joined.push('\n');
    }
    redact_text(&joined).into_bytes()
}

fn ancestor(root: &Path, tip: &str) -> Result<bool> {
    let output = git_output(root, &["merge-base", "--is-ancestor", tip, "HEAD"], None)?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(WorktreeError::Refused(
            "cannot determine branch ancestry".into(),
        )),
    }
}

/// Whether a branchless lane (see [`Worktrees::clean_lane`]) differs from
/// `last`, its own last commit: its index against `last`, then its working
/// tree against that index and any untracked file. With an unborn `HEAD`,
/// `git status` lists every tracked file as a staged addition (`A `), so
/// only a second column or an untracked/ignored marker counts there.
/// `skip_state` passes over `.multiverse` itself, the same exemption
/// `remove_lane`'s late-write check gives its quarantine redirect.
fn branchless_changes(lane: &Path, last: &str, skip_state: bool) -> Result<bool> {
    let staged = git_output(lane, &["diff", "--cached", "--quiet", last, "--"], None)?;
    match staged.status.code() {
        Some(0) => {}
        Some(1) => return Ok(true),
        _ => {
            return Err(WorktreeError::Refused(
                "cannot compare the branchless lane with its last commit".into(),
            ))
        }
    }
    let status = git(
        lane,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        None,
    )?;
    Ok(status.split('\0').filter(|v| !v.is_empty()).any(|record| {
        let path = record.get(3..).unwrap_or("");
        let state = skip_state && (path == ".multiverse" || path.starts_with(".multiverse/"));
        !state && (record.as_bytes().get(1) != Some(&b' ') || record.starts_with('?'))
    }))
}

fn utf8_path(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| WorktreeError::Refused("non-UTF-8 lane path".into()))
}

/// The built-in regenerable list: ignored paths every lane may hold
/// without them counting as unrescued work — build output and caches a
/// fresh checkout (or the project's `lane_setup`) recreates. A project
/// adds its own entries with `[lane_setup] regenerable` in its
/// `.multiverse/roster.toml`, which merge and prune both read
/// ([`regenerable_ignored`]).
fn disposable_ignored(path: &str) -> bool {
    let components: Vec<&str> = path.split('/').collect();
    // Only directory components count for the `*.egg-info` and
    // `prisma/generated` defaults, never a final file name.
    let directories = &components[..components.len().saturating_sub(1)];
    path.starts_with(".multiverse/")
        || path.ends_with(".pyc")
        || components.iter().any(|component| {
            *component == "target" || *component == "__pycache__" || *component == "node_modules"
        })
        || directories
            .iter()
            .any(|component| component.ends_with(".egg-info"))
        || directories
            .windows(2)
            .any(|pair| pair == ["prisma", "generated"])
        || ["bin/", ".venv/", ".pytest_cache/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
}

/// Whether `path` (a repository-relative ignored path, `/`-separated) is
/// one [`disposable_ignored`] already accepts or one `extra` declares —
/// `extra` being a project's own `[lane_setup] regenerable` list
/// ([`mv_config::roster::RosterOverride::lane_setup_regenerable`]).
fn regenerable_ignored(path: &str, extra: &[String]) -> bool {
    disposable_ignored(path)
        || extra
            .iter()
            .any(|pattern| regenerable_pattern_matches(pattern, path))
}

/// Gitignore-shaped matching for one `[lane_setup] regenerable` entry: a
/// trailing `/` makes the pattern match only a directory (some component
/// of `path` other than its last, plus everything under it); a leading or
/// inner `/` anchors it at the repository root, while a single-component
/// pattern matches at any depth; `*` and `?` glob within one component.
/// A pattern without a trailing `/` matches a file of that name or a
/// directory of that name and everything under it.
fn regenerable_pattern_matches(pattern: &str, path: &str) -> bool {
    let (body, directory_only) = match pattern.strip_suffix('/') {
        Some(body) => (body, true),
        None => (pattern, false),
    };
    let anchored = body.contains('/');
    let wanted: Vec<&str> = body.trim_start_matches('/').split('/').collect();
    let components: Vec<&str> = path.split('/').collect();
    if wanted.is_empty() || wanted.len() > components.len() {
        return false;
    }
    let last_start = if anchored {
        0
    } else {
        components.len() - wanted.len()
    };
    (0..=last_start).any(|start| {
        let end = start + wanted.len();
        (!directory_only || end < components.len())
            && wanted
                .iter()
                .zip(&components[start..end])
                .all(|(glob, name)| glob_component(glob.as_bytes(), name.as_bytes()))
    })
}

/// `*` (any run, possibly empty) and `?` (exactly one byte) within one
/// path component; every other byte matches itself.
fn glob_component(glob: &[u8], name: &[u8]) -> bool {
    match glob.split_first() {
        None => name.is_empty(),
        Some((b'*', rest)) => (0..=name.len()).any(|skip| glob_component(rest, &name[skip..])),
        Some((&first, rest)) => name.split_first().is_some_and(|(&byte, name_rest)| {
            (first == b'?' || first == byte) && glob_component(rest, name_rest)
        }),
    }
}

thread_local! {
    static HELD_WORKTREE_LOCKS: std::cell::RefCell<HashSet<PathBuf>> =
        std::cell::RefCell::new(HashSet::new());
}

/// RAII guard for `.multiverse/worktrees.lock`.
///
/// Clears the diagnostic PID on clean release while the underlying OS `flock`
/// is still held, leaving the lock file's inode in place. Truncating instead
/// of unlinking avoids the POSIX `flock`+`unlink` race (where a waiter holding
/// an open descriptor to the unlinked inode and a new acquirer recreating the
/// path can lock two different inodes concurrently) and keeps `.multiverse/worktrees.lock`
/// consistent with `mv_core::lock` and sibling lock files (`dispatch.lock`,
/// `routing.log.lock`).
///
/// `clear` is populated only for the outermost acquisition on this thread so
/// dropping a reentrant inner guard does not wipe the live PID while the outer
/// guard still holds the lock.
struct WorktreeLock {
    clear: Option<(File, PathBuf)>,
    // Dropped after `Drop::drop` clears the PID and closes `clear`'s file
    // handle, keeping the OS `flock` held until truncation completes.
    _guard: LockGuard,
}

impl Drop for WorktreeLock {
    fn drop(&mut self) {
        if let Some((file, path)) = self.clear.take() {
            // Best-effort: `Drop` cannot propagate I/O errors.
            let _ = file.set_len(0);
            let _ = HELD_WORKTREE_LOCKS.try_with(|held| {
                held.borrow_mut().remove(&path);
            });
            drop(file);
        }
    }
}

fn lock(root: &Path) -> Result<WorktreeLock> {
    let path = guarded_path(root, Path::new(".multiverse/worktrees.lock"), true)?;
    private_dir(path.parent().expect("lock parent"))?;
    // Open (never truncate yet) before acquiring: truncating ahead of the
    // lock would let a second, lock-losing process race the content a
    // first process is about to write, and creating here ensures mode 0600.
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)?;
    let guard = lock::acquire_default(&path, "worktree").map_err(|error| match error {
        lock::LockError::Io(error) => WorktreeError::Io(error),
        error => WorktreeError::Refused(format!("worktree lock unavailable: {error}")),
    })?;
    let outermost = HELD_WORKTREE_LOCKS.with(|held| held.borrow_mut().insert(path.clone()));
    if !outermost {
        return Ok(WorktreeLock {
            clear: None,
            _guard: guard,
        });
    }
    // Construct the guard before writing so even a partial-write error clears
    // the file and removes `path` from `HELD_WORKTREE_LOCKS` before unlocking.
    let mut worktree_lock = WorktreeLock {
        clear: Some((file, path)),
        _guard: guard,
    };
    // Only now, holding the lock, overwrite any stale pid a crashed holder
    // left behind — this is diagnostic only (so a human can tell who holds
    // it), never itself part of the locking protocol.
    let pid_file = &mut worktree_lock.clear.as_mut().expect("outermost lock").0;
    pid_file.set_len(0)?;
    writeln!(pid_file, "{}", std::process::id())?;
    Ok(worktree_lock)
}

/// One dispatched task's own git-worktree checkout: a branch, a directory
/// on disk, and the task id that owns both. This is the unit every
/// lifecycle operation in this module (`adopt`, `prune`, `archive`, …)
/// acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lane {
    /// The task id that owns this lane — also the lane directory's own
    /// name under `.multiverse/worktrees/`.
    pub task: String,
    /// This lane's own git branch, always [`branch_name`]`(task)`.
    pub branch: String,
    /// The lane's checkout directory on disk.
    pub path: PathBuf,
}

/// Must inspect every task occupying an adopted lane, refuse live/unknown panes,
/// and append durable outcomes before removal. `force` may bypass missing
/// statuses only; never liveness. Called again immediately before mutation.
pub trait LaneObserver {
    fn check(&mut self, lane: &Lane, force: bool) -> Result<()>;
    /// What `Worktrees::prune_with_ignored` actually calls: the same check
    /// as [`Self::check`], handed the pass's whole [`TaskLedger`] so an
    /// observer can read the routing log through the ledger's one memo
    /// instead of keeping and re-decoding a second one of its own (card
    /// `20261219-b-6daca5`). The default ignores the ledger and calls
    /// [`Self::check`], so an observer that does not override this behaves
    /// exactly as before.
    fn check_in(&mut self, lane: &Lane, force: bool, ledger: &TaskLedger) -> Result<()> {
        let _ = ledger;
        self.check(lane, force)
    }
    /// `task_records` is `Worktrees::task_records`'s output, passed in
    /// rather than fetched here so a caller pruning many lanes in one pass
    /// (`Worktrees::prune_with_ignored`) shares one scan of the routing log
    /// across every lane's own outcome recording, instead of each lane
    /// re-scanning it on its own.
    fn record_prune(
        &mut self,
        lane: &Lane,
        task_records: &[crate::index::IndexedRecord],
    ) -> Result<()>;
    /// What `Worktrees::prune_with_ignored` actually calls: the same
    /// recording as [`Self::record_prune`], handed the pass's whole
    /// [`TaskLedger`] so an observer can reuse its once-per-pass decode
    /// instead of re-parsing every record for every occupant of every
    /// removed lane (card `20261219-b-98a734`). The default passes the
    /// ledger's records to [`Self::record_prune`], so an observer that does
    /// not override this behaves exactly as before.
    fn record_prune_in(&mut self, lane: &Lane, ledger: &TaskLedger) -> Result<()> {
        self.record_prune(lane, &ledger.records)
    }
}

/// [`PruneOutcome::Removed`]/[`PruneOutcome::WouldRemove`]'s
/// `branch_refusal` for a branchless lane (card `20261122-b-5815c2`): its
/// owner branch was already gone, so there was nothing to reclaim.
pub const BRANCH_ALREADY_RETIRED: &str = "branch already retired";

/// What `Worktrees::prune`/`prune_with_ignored` did with one lane. `Kept`
/// covers every refusal reason (dirty, unmerged with no archive
/// authority, a live occupant, …); `WouldRemove`/`WouldArchive` are
/// `dry_run`'s own preview of what a real pass would do next; `Removed`/
/// `Archived` are what an actual pass did. A lane whose branch was merged
/// into `HEAD` is reclaimed (`Removed`); one that is not is archived
/// instead of deleted outright, so its history is never lost to a prune.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PruneOutcome {
    Kept {
        task: String,
        reason: String,
        /// Bytes this lane's own lane-root `target/` freed — or, under
        /// `dry_run`, would free — because every occupant already has a
        /// real terminal status file and nothing is still live in the
        /// lane. `None` when none of that holds, there is no such
        /// directory, or it is a symlink: see `Worktrees::kept_target_bytes`.
        target_freed: Option<u64>,
        /// Bytes this lane's own per-worktree cargo build-dir freed — or,
        /// under `dry_run`, would free — under the same eligibility as
        /// `target_freed`: see `Worktrees::kept_build_dir_bytes`.
        build_dir_freed: Option<u64>,
        /// Why that same build-dir was left in place even though this lane
        /// qualified for its reclaim — see `BuildDirReclaim::kept`.
        build_dir_kept: Option<String>,
        /// The hash dir `build_dir_freed`/`build_dir_kept` describes, when
        /// one was resolved — see `BuildDirReclaim::path`.
        build_dir: Option<PathBuf>,
        /// Card `20261122-b-78bcf9`: this lane's own agent is gone — the
        /// one Herdr check this pass made found no live pane for any
        /// occupant, and either some occupant has a recorded pane (so it
        /// was dispatched and that pane is now closed) or every occupant
        /// has a terminal outcome. A process whose cwd is still inside a
        /// dead lane is a leftover `--prune` reports for the operator to end,
        /// whatever this lane's `reason` for being kept. Never set under
        /// `force`, which can bypass that pane check.
        lane_dead: bool,
    },
    WouldRemove {
        task: String,
        branch_refusal: Option<String>,
        /// Bytes `lane_path`'s own cargo build-dir would free — see
        /// `scoped_lane_build_dir`. `None` when this workspace has no
        /// per-lane build-dir namespacing configured, or the lane's
        /// build-dir cannot be resolved or proven safe to delete.
        build_dir_freed: Option<u64>,
        /// Why `build_dir_freed` is `None` although this workspace does
        /// namespace build-dirs per lane — see `BuildDirReclaim::kept`.
        build_dir_kept: Option<String>,
        /// The hash dir those two fields describe — see `Kept`'s own.
        build_dir: Option<PathBuf>,
    },
    WouldArchive {
        task: String,
        build_dir_freed: Option<u64>,
        build_dir_kept: Option<String>,
        build_dir: Option<PathBuf>,
    },
    Removed {
        task: String,
        branch_refusal: Option<String>,
        retained_state: Option<PathBuf>,
        rescued: Vec<PathBuf>,
        /// Project-declared ignored output discarded without rescue.
        skipped_regenerable: Vec<PathBuf>,
        /// Bytes this lane's own cargo build-dir actually freed. `None`
        /// under the same conditions as `WouldRemove`'s own field.
        build_dir_freed: Option<u64>,
        build_dir_kept: Option<String>,
        /// The hash dir those two fields describe. Under a measure-only
        /// pass it is still on disk with its workspace root now gone, so
        /// `prune_orphaned_build_dirs_skipping` must be told to pass it
        /// over (card `20261119-b-c3f9f5`).
        build_dir: Option<PathBuf>,
    },
    Archived {
        task: String,
        tip: String,
        retained_state: Option<PathBuf>,
        rescued: Vec<PathBuf>,
        /// Project-declared ignored output discarded without rescue.
        skipped_regenerable: Vec<PathBuf>,
        build_dir_freed: Option<u64>,
        build_dir_kept: Option<String>,
        build_dir: Option<PathBuf>,
    },
}

/// A branch with no registered checkout. Preview uses these same outcomes
/// without writing refs or creating the worktree lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchOutcome {
    Kept { task: String, reason: String },
    Reclaimed { task: String },
    Archived { task: String, tip: String },
}

/// Why `Worktrees::prune_quarantine` considers a `.multiverse/worktree-state/`
/// copy safe to remove. `Redundant` holds regardless of age; `RetentionExpired`
/// only once `WORKTREE_STATE_RETENTION` has passed since the copy's own
/// newest write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuarantineReason {
    Redundant,
    RetentionExpired,
}

/// One `.multiverse/worktree-state/<task>-<nonce>/` quarantine copy's own
/// outcome under `Worktrees::prune_quarantine`. `name` is the copy's own
/// directory name, `bytes` the size `deep_prune_size` measured before any
/// removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuarantineOutcome {
    Removed {
        name: String,
        reason: QuarantineReason,
        bytes: u64,
    },
    WouldRemove {
        name: String,
        reason: QuarantineReason,
        bytes: u64,
    },
    Kept {
        name: String,
        bytes: u64,
        /// What a copy past its retention still holds that is saved nowhere
        /// else, `None` for a copy kept by the other rules.
        holds: Option<String>,
    },
}

/// A full workspace hash dir under the shared build root (see
/// `hash_dir_candidates`) that `prune_orphaned_build_dirs` reclaimed — or,
/// under `dry_run`, would reclaim — because every workspace root its own
/// build evidence names (see `OrphanVerdict::orphaned`) no longer exists on
/// disk. Distinct from a lane's own `build_dir_freed` (see `PruneOutcome`):
/// this hash dir need not belong to any lane this project's own state ever
/// tracked — a worktree removed outside `--prune` entirely, or one this
/// project never owned, counts the same so long as the evidence proves it
/// gone (card `20261115-b-673528`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanedBuildDir {
    /// The full workspace hash directory under the shared build root that
    /// was reclaimed (or, under `dry_run`, would be).
    pub path: PathBuf,
    /// Bytes `deep_prune_size` measured under `path` before removal; `0`
    /// for a dir the sweep's scan budget ran out on (see `kept`), which
    /// was never measured.
    pub bytes: u64,
    /// Why `path` is still on disk: its removal failed (card
    /// `20261119-b-a9f95f`), or the sweep's whole-scan deadline ran out
    /// before its evidence was read in full, so it was neither proven
    /// orphaned nor measured (card `20261122-b-a5e62d`). `None` when it
    /// was freed, or under `dry_run`, would be.
    pub kept: Option<String>,
}

/// The entry point for every lane-lifecycle operation this module offers
/// (`create`, `adopt`, `prune`, `archive`, `restore`, `merge`, …), scoped
/// to one project's shared git checkout. `project` is always the
/// canonicalized repository root — see [`Self::new`].
#[derive(Debug, Clone)]
pub struct Worktrees {
    project: PathBuf,
}

fn deep_prune_size(path: &Path) -> u64 {
    let Ok(info) = fs::symlink_metadata(path) else {
        return 0;
    };
    let mut size = info.len();
    if info.is_dir() {
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                size += deep_prune_size(&entry.path());
            }
        }
    }
    size
}

const DEEP_PRUNE_CACHE_NAMES: &[&str] = &[
    ".cache",
    ".lane-gocache",
    ".node-gyp",
    ".npm",
    ".pnpm-store",
    ".pytest_cache",
    ".yarn",
    "node_modules",
];

fn deep_prune_cache_candidate(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    DEEP_PRUNE_CACHE_NAMES.contains(&name.as_ref())
        || name.starts_with("pytest-of-")
        || name.starts_with("pytest-tmp")
}

fn deep_prune_entries(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut entries = fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort();
    Ok(entries)
}

fn deep_prune_directories(path: &Path) -> Vec<PathBuf> {
    deep_prune_entries(path)
        .unwrap_or_default()
        .into_iter()
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|info| info.is_dir()))
        .collect()
}

fn deep_prune_newest_mtime(path: &Path) -> Option<SystemTime> {
    let info = fs::symlink_metadata(path).ok()?;
    let mut newest = info.modified().ok()?;
    if info.is_dir() {
        for entry in deep_prune_entries(path).ok()? {
            newest = newest.max(deep_prune_newest_mtime(&entry)?);
        }
    }
    Some(newest)
}

fn deep_prune_keep_reason(path: &Path) -> Option<&'static str> {
    let info = fs::symlink_metadata(path).ok()?;
    if info.is_symlink() || info.is_dir() {
        return None;
    }
    let name = path.file_name()?.to_string_lossy();
    if name == "status" || name.ends_with(".md") {
        Some("task audit record")
    } else if name.ends_with(".log") {
        Some("log file")
    } else if info.is_file() && info.len() <= 8192 && fs::read_to_string(path).is_ok() {
        Some("small text file")
    } else {
        None
    }
}

#[derive(Default)]
struct DeepPruneRecord {
    status: String,
    dispatch: u64,
    outcome: u64,
    failed_start: bool,
    lane: String,
}

fn deep_prune_terminal(status: &str) -> bool {
    matches!(status, "done" | "blocked" | "failed")
}

fn deep_prune_records(project: &Path) -> BTreeMap<String, DeepPruneRecord> {
    let mut tasks = BTreeMap::<String, DeepPruneRecord>::new();
    let Ok(log_path) = crate::log::routing_log_path_for_root(project) else {
        return tasks;
    };
    let Ok(records) = crate::index::records(&log_path, crate::index::Selector::Tasks) else {
        return tasks;
    };
    for record in records {
        let Ok(parsed) = record.parse() else { continue };
        let Some(task) = parsed.fields.get("task") else {
            continue;
        };
        let entry = tasks.entry(task.clone()).or_default();
        match parsed.event() {
            "dispatch" => {
                *entry = DeepPruneRecord {
                    dispatch: record.entry.ordinal + 1,
                    lane: parsed
                        .fields
                        .get("branch")
                        .and_then(|branch| branch.strip_prefix("multiverse/"))
                        .unwrap_or(task)
                        .to_string(),
                    ..Default::default()
                };
            }
            "result" | "supersede" => {
                let status = parsed
                    .fields
                    .get("status")
                    .map(String::as_str)
                    .unwrap_or("");
                if parsed.event() == "result" && status == "none" {
                    continue;
                }
                entry.status = status.to_string();
                entry.outcome = record.entry.ordinal + 1;
                entry.failed_start = is_failed_start(&parsed);
            }
            // The lane was adopted: it is running, not failed.
            "started" if entry.failed_start => {
                entry.status.clear();
                entry.outcome = 0;
                entry.failed_start = false;
            }
            _ => {}
        }
    }
    tasks
}

/// Whether the routing log records a terminal outcome for `task`'s latest
/// dispatch.
fn deep_prune_recorded(task: &str, records: &BTreeMap<String, DeepPruneRecord>) -> bool {
    records.get(task).is_some_and(|record| {
        deep_prune_terminal(&record.status) && record.outcome >= record.dispatch
    })
}

fn deep_prune_finished(task: &Path, records: &BTreeMap<String, DeepPruneRecord>) -> bool {
    let name = task.file_name().unwrap_or_default().to_string_lossy();
    if deep_prune_recorded(&name, records) {
        return true;
    }
    fs::read_to_string(task.join("status")).is_ok_and(|text| {
        text.lines().any(|line| {
            let line = line.trim();
            deep_prune_terminal(line)
                || line
                    .strip_prefix("status=")
                    .is_some_and(deep_prune_terminal)
        })
    })
}

/// Open every ancestor relative to a pinned directory, refusing symlinks.
/// Recursion also uses directory handles, so renaming/replacing an ancestor
/// cannot redirect an unlink into a symlink target outside the owner.
fn deep_prune_remove(path: &Path, root: &Path) -> Result<()> {
    use rustix::fs::{open, openat, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let relative = path
        .strip_prefix(root)
        .map_err(|_| WorktreeError::Refused("cleanup path escapes root".into()))?;
    let mut directory = open(root, flags, Mode::empty()).map_err(io::Error::from)?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(WorktreeError::Refused("cleanup path escapes root".into()));
        };
        if components.peek().is_none() {
            deep_prune_remove_at(&directory, name)?;
        } else {
            directory = openat(&directory, name, flags, Mode::empty()).map_err(io::Error::from)?;
        }
    }
    Ok(())
}

fn deep_prune_remove_at(parent: &std::os::fd::OwnedFd, name: &std::ffi::OsStr) -> io::Result<()> {
    use rustix::fs::{openat, statat, unlinkat, AtFlags, FileType, Mode, OFlags};
    let info = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
        let child = openat(
            parent,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        deep_prune_remove_opened(parent, name, &child)?;
    } else {
        unlinkat(parent, name, AtFlags::empty())?;
    }
    Ok(())
}

/// Empties the directory already open as `child`, then removes its `name`
/// from `parent` with `rmdir` only: a file or symlink that has taken the
/// name since the open is an error, never deleted.
fn deep_prune_remove_opened(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::OsStr,
    child: &std::os::fd::OwnedFd,
) -> io::Result<()> {
    use rustix::fs::{unlinkat, AtFlags, Dir};
    use std::os::unix::ffi::OsStrExt;
    for entry in Dir::read_from(child)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            deep_prune_remove_at(child, std::ffi::OsStr::from_bytes(name))?;
        }
    }
    unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(())
}

/// [`deep_prune_newest_mtime`] of a directory already open, read through its
/// handle so a swapped path cannot point the walk anywhere else.
fn deep_prune_newest_mtime_at(directory: &std::os::fd::OwnedFd) -> io::Result<SystemTime> {
    use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags};
    let mut newest = File::from(directory.try_clone()?).metadata()?.modified()?;
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_bytes() == b"." || name.to_bytes() == b".." {
            continue;
        }
        let info = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let modified = if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
            let child = openat(
                directory,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?;
            deep_prune_newest_mtime_at(&child)?
        } else {
            // The integer types of these fields differ between platforms.
            let seconds = u64::try_from(i128::from(info.st_mtime)).unwrap_or(0);
            let nanos = u32::try_from(i128::from(info.st_mtime_nsec)).unwrap_or(0);
            UNIX_EPOCH + Duration::new(seconds, nanos)
        };
        newest = newest.max(modified);
    }
    Ok(newest)
}

/// Which side of an open [`race_window`] stands on.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RaceWindow {
    /// After the entry's lstat, before it is opened.
    BeforeOpen,
    /// After the entry is opened, before its handle is used.
    AfterOpen,
}

/// What a test swaps in at one path, once, in one [`RaceWindow`].
#[cfg(test)]
struct RaceSwap {
    window: RaceWindow,
    path: PathBuf,
    swap: Box<dyn FnOnce()>,
}

// A thread-local, as `LANE_CWD_PIDS` is, so parallel `#[test]` functions
// never run each other's swap.
#[cfg(test)]
thread_local! {
    static RACE_SWAP: std::cell::RefCell<Option<RaceSwap>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs this thread's [`RaceSwap`] if it is armed for `window` and `path`.
#[cfg(test)]
fn race_window(window: RaceWindow, path: &Path) {
    let due = RACE_SWAP.with(|armed| {
        armed
            .borrow_mut()
            .take_if(|swap| swap.window == window && swap.path == path)
    });
    if let Some(due) = due {
        (due.swap)();
    }
}

/// Removes every regenerable cache tree from the quarantine copy at `copy`,
/// and nothing else: the directories that [`rescue_skip`] calls
/// `Regenerable`, the same ones rescue skips. A regular file or symlink with
/// a cache's name is not a cache tree, so it stays. Every step is relative
/// to a directory handle opened without following symlinks, as in
/// [`deep_prune_remove`], and a cache is emptied through the same handle that
/// proved it is a directory: an entry swapped for a file or symlink after its
/// lstat is left alone. One cache that cannot be removed does not stop the
/// rest; the first error is returned.
///
/// Nothing inside a git repository is touched: a `target` there can be tracked
/// source, or a part of a ref's name. A cache with a repository somewhere in
/// it stays whole.
fn drop_quarantined_caches(copy: &Path) -> io::Result<()> {
    use rustix::fs::{open, Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let root = open(copy, flags, Mode::empty())?;
    drop_quarantined_caches_at(&root, copy, Path::new(""))
}

fn drop_quarantined_caches_at(
    directory: &std::os::fd::OwnedFd,
    path: &Path,
    relative: &Path,
) -> io::Result<()> {
    use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags};
    use rustix::io::Errno;
    use std::os::unix::ffi::OsStrExt;
    let mut names = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(std::ffi::OsStr::from_bytes(name).to_os_string());
        }
    }
    if repository_kind(&names).is_some() {
        return Ok(());
    }
    let held = File::from(directory.try_clone()?);
    // `prune_quarantine` ages a copy by its newest mtime, directories and
    // caches included. Carry the newest one dropped here onto this
    // directory, so the files left keep the retention they already had.
    let mut newest = Some(held.metadata()?.modified()?);
    let mut dropped = false;
    let mut failed = None;
    for name in names {
        let kind = match statat(directory, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => FileType::from_raw_mode(info.st_mode),
            Err(error) => {
                failed = failed.or(Some(io::Error::from(error)));
                continue;
            }
        };
        if kind != FileType::Directory {
            continue;
        }
        let child = join_relative(relative, &name);
        let regenerable = match rescue_skip(&name, &child, true) {
            RescueSkip::Excluded => continue,
            RescueSkip::Regenerable => true,
            RescueSkip::None => false,
        };
        #[cfg(test)]
        race_window(RaceWindow::BeforeOpen, &path.join(&name));
        let opened = match openat(
            directory,
            name.as_os_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(opened) => opened,
            // No longer a directory, so no longer a cache: leave it.
            Err(Errno::NOTDIR | Errno::LOOP) => continue,
            Err(error) => {
                failed = failed.or(Some(io::Error::from(error)));
                continue;
            }
        };
        #[cfg(test)]
        race_window(RaceWindow::AfterOpen, &path.join(&name));
        let result = if regenerable {
            match holds_repository_at(&opened) {
                Ok(false) => {}
                Ok(true) => continue,
                Err(error) => {
                    failed = failed.or(Some(error));
                    continue;
                }
            }
            newest = newest
                .zip(deep_prune_newest_mtime_at(&opened).ok())
                .map(|(a, b)| a.max(b));
            dropped = true;
            deep_prune_remove_opened(directory, &name, &opened)
        } else {
            drop_quarantined_caches_at(&opened, &path.join(&name), &child)
        };
        if let Err(error) = result {
            failed = failed.or(Some(error));
        }
    }
    if let (true, Some(newest)) = (dropped, newest) {
        held.set_modified(newest)?;
    }
    failed.map_or(Ok(()), Err)
}

/// Whether the directory already open as `directory` is a git repository or
/// has one anywhere below it, read through handles as in
/// [`deep_prune_newest_mtime_at`].
fn holds_repository_at(directory: &std::os::fd::OwnedFd) -> io::Result<bool> {
    use rustix::fs::{openat, statat, AtFlags, Dir, FileType, Mode, OFlags};
    use std::os::unix::ffi::OsStrExt;
    let mut names = Vec::new();
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_bytes();
        if name != b"." && name != b".." {
            names.push(std::ffi::OsStr::from_bytes(name).to_os_string());
        }
    }
    if repository_kind(&names).is_some() {
        return Ok(true);
    }
    for name in &names {
        let info = statat(directory, name.as_os_str(), AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(info.st_mode) != FileType::Directory {
            continue;
        }
        let child = openat(
            directory,
            name.as_os_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        if holds_repository_at(&child)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The two shapes a git repository has on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RepositoryKind {
    /// A folder with a `.git` folder or a `.git` file in it.
    Checkout,
    /// A git directory of its own: a bare repository, or the one a submodule
    /// has under its parent's `.git/modules/`.
    GitDir,
}

/// What a folder holding exactly `names` is, going by the names alone. A
/// folder that only looks like a repository is one git then cannot read, and
/// that keeps it.
fn repository_kind(names: &[std::ffi::OsString]) -> Option<RepositoryKind> {
    let has = |wanted: &str| names.iter().any(|name| name == wanted);
    if has(".git") {
        Some(RepositoryKind::Checkout)
    } else if has("HEAD") && has("objects") && has("refs") {
        Some(RepositoryKind::GitDir)
    } else {
        None
    }
}

/// Every git repository at or below the folder `root`, checkouts first. One
/// pass over the folders, with no `git` process, and no symlink is followed.
/// Of a git directory only `modules/` is entered. A folder that cannot be read
/// is an error, since a repository may be in it.
fn nested_repositories(root: &Path) -> Result<Vec<(RepositoryKind, PathBuf)>> {
    let mut found = Vec::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io_at(&folder, e)),
        };
        let mut names = Vec::new();
        let mut children = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|e| io_at(&folder, e))?;
            let kind = entry.file_type().map_err(|e| io_at(&folder, e))?;
            if kind.is_dir() {
                children.push(entry.path());
            }
            names.push(entry.file_name());
        }
        let git_dir = match repository_kind(&names) {
            None => {
                folders.append(&mut children);
                continue;
            }
            Some(RepositoryKind::GitDir) => {
                found.push((RepositoryKind::GitDir, folder.clone()));
                folder
            }
            Some(RepositoryKind::Checkout) => {
                found.push((RepositoryKind::Checkout, folder.clone()));
                let git_dir = folder.join(".git");
                let is_dir = children.contains(&git_dir);
                children.retain(|child| *child != git_dir);
                folders.append(&mut children);
                if !is_dir {
                    continue;
                }
                git_dir
            }
        };
        let modules = git_dir.join("modules");
        if fs::symlink_metadata(&modules).is_ok_and(|meta| meta.is_dir()) {
            folders.push(modules);
        }
    }
    found.sort();
    Ok(found)
}

/// Read-only `git` calls in one repository found under a lane's
/// `.multiverse/`. Somebody else may have written its config, so nothing that
/// config names is run: hooks, the fsmonitor and every filter driver are
/// overridden, a missing object is not fetched, and no index is refreshed on
/// disk. The output is a pipe, so git starts no pager.
struct NestedGit {
    root: PathBuf,
    kind: RepositoryKind,
    config: Vec<(String, String)>,
}

impl NestedGit {
    fn open(root: &Path, kind: RepositoryKind) -> Result<Self> {
        let mut git = Self {
            root: root.to_path_buf(),
            kind,
            config: [
                ("core.fsmonitor", "false"),
                ("core.hooksPath", "/dev/null"),
                ("core.quotePath", "true"),
            ]
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .to_vec(),
        };
        // Listing the config runs nothing. A driver has any name, so each one
        // it lists is turned off by that name.
        let listed = git.read(&["config", "--list", "--name-only", "-z"])?;
        let drivers: BTreeSet<&str> = listed
            .split('\0')
            .filter_map(|key| key.strip_prefix("filter.")?.rsplit_once('.'))
            .map(|(driver, _)| driver)
            .collect();
        for driver in drivers {
            for (name, value) in [
                ("clean", ""),
                ("smudge", ""),
                ("process", ""),
                ("required", "false"),
            ] {
                git.config
                    .push((format!("filter.{driver}.{name}"), value.to_string()));
            }
        }
        Ok(git)
    }

    fn output(&self, args: &[&str], input: Option<&str>) -> Result<Output> {
        let mut command = proc::git_command_at("git");
        command
            .current_dir(&self.root)
            .args(args)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            // For a git too old to know the variable above.
            .env("GIT_ALLOW_PROTOCOL", "")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env("GIT_CONFIG_COUNT", self.config.len().to_string());
        for (index, (key, value)) in self.config.iter().enumerate() {
            command
                .env(format!("GIT_CONFIG_KEY_{index}"), key)
                .env(format!("GIT_CONFIG_VALUE_{index}"), value);
        }
        // A damaged repository must not be answered for by the lane or the
        // project around it.
        if let Some(parent) = self.root.parent() {
            command.env("GIT_CEILING_DIRECTORIES", parent);
        }
        // A submodule's git directory names a checkout that may be gone.
        if self.kind == RepositoryKind::GitDir {
            command.env("GIT_WORK_TREE", &self.root);
        }
        finish_git(command, args, input, lane_read_timeout())
    }

    fn read(&self, args: &[&str]) -> Result<String> {
        successful_stdout(args, self.output(args, None)?)
    }

    /// The path `git rev-parse <option>` prints, resolved.
    fn path(&self, option: &str) -> Result<PathBuf> {
        let printed = self.read(&["rev-parse", option])?;
        let path = Path::new(printed.strip_suffix('\n').unwrap_or(&printed));
        fs::canonicalize(path).map_err(|e| io_at(path, e))
    }
}

/// Refuses `path` when it is a symlink or does not belong to `uid`. Git has
/// its own ownership check, which the operator's `safe.directory` can turn off.
fn refuse_foreign(path: &Path, uid: u32) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| io_at(path, e))?;
    let problem = if meta.file_type().is_symlink() {
        "is a symlink"
    } else if meta.uid() != uid {
        "belongs to another user"
    } else {
        return Ok(());
    };
    Err(WorktreeError::Refused(format!(
        "{} {problem}",
        path.display()
    )))
}

/// What the repository at `path` holds that is nowhere else, one entry per
/// kind of work; empty when it can go. Every `Err` means it could not be
/// judged. `judged` collects the git directory of each repository read, so
/// a submodule with a checkout is not read a second time under `modules/`.
fn repository_work(
    project: &Path,
    kind: RepositoryKind,
    path: &Path,
    judged: &mut BTreeSet<PathBuf>,
) -> Result<Vec<String>> {
    let real = fs::canonicalize(path).map_err(|e| io_at(path, e))?;
    if judged.contains(&real) {
        return Ok(Vec::new());
    }
    let uid = rustix::process::geteuid().as_raw();
    refuse_foreign(path, uid)?;
    if kind == RepositoryKind::Checkout {
        refuse_foreign(&path.join(".git"), uid)?;
    }
    let git = NestedGit::open(path, kind)?;
    let git_dir = git.path("--absolute-git-dir")?;
    refuse_foreign(&git_dir, uid)?;
    let answered = match kind {
        RepositoryKind::Checkout => git.path("--show-toplevel")?,
        RepositoryKind::GitDir => git_dir.clone(),
    };
    if answered != real {
        return Err(WorktreeError::Refused(format!(
            "git reads {} instead",
            answered.display()
        )));
    }
    judged.insert(git_dir);

    let mut work = Vec::new();
    if kind == RepositoryKind::Checkout {
        // `dirty` starts no git in a submodule, whose own config is not
        // overridden here; its checkout is found and judged by itself.
        let status = git.read(&[
            "status",
            "--porcelain",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ])?;
        if !status.is_empty() {
            let paths = status.lines().count();
            work.push(format!("{paths} uncommitted or untracked path(s)"));
        }
    }
    let stash = git.read(&["for-each-ref", "--format=%(refname)", "refs/stash"])?;
    if !stash.is_empty() {
        work.push("a stash".into());
    }
    // `--all` is every ref and the `HEAD` of every worktree.
    let mut unsaved = vec!["rev-list", "--count", "--exclude=refs/stash", "--all"];
    let has_remote = !git.read(&["remote"])?.trim().is_empty();
    if has_remote {
        unsaved.extend(["--not", "--remotes"]);
    }
    let commits = git.read(&unsaved)?;
    let commits = commits.trim();
    if commits != "0" {
        if has_remote {
            work.push(format!("{commits} commit(s) on no remote-tracking branch"));
        } else if !project_holds_commits(project, &git)? {
            work.push(format!("{commits} commit(s) and no remote"));
        }
    }
    Ok(work)
}

/// Whether a ref of the project reaches every commit `nested` has. A commit
/// the project only has as a loose object does not count: git deletes those.
fn project_holds_commits(project: &Path, nested: &NestedGit) -> Result<bool> {
    let tips = nested.read(&["rev-list", "--no-walk", "--exclude=refs/stash", "--all"])?;
    // Fails on a commit the project does not have at all.
    let missing = NestedGit::open(project, RepositoryKind::Checkout)?.output(
        &[
            "rev-list",
            "--max-count=1",
            "--stdin",
            "--not",
            "--glob=refs/*",
        ],
        Some(&tips),
    )?;
    Ok(missing.status.success() && missing.stdout.is_empty())
}

/// Why deleting the folder `root` could lose work in a git repository inside
/// it, or `None` when it cannot. Rescue is no substitute: it leaves out
/// folders such as `target` and `input`, also inside a repository. A
/// repository that cannot be read counts as holding work.
fn nested_work(project: &Path, root: &Path) -> Option<String> {
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return None,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => return Some(format!("cannot read {}: {e}", root.display())),
    }
    let repositories = match nested_repositories(root) {
        Ok(repositories) => repositories,
        Err(error) => return Some(format!("cannot look for git repositories: {error}")),
    };
    let mut judged = BTreeSet::new();
    let mut held = Vec::new();
    for (kind, path) in repositories {
        let path = path.as_path();
        match repository_work(project, kind, path, &mut judged) {
            Ok(work) if work.is_empty() => {}
            Ok(work) => held.push(format!(
                "git repository {} holds {}",
                path.display(),
                work.join(", ")
            )),
            // Git adds advice on further lines, such as how to turn its
            // ownership check off.
            Err(error) => held.push(format!(
                "git repository {} could not be checked: {}",
                path.display(),
                error.to_string().lines().next().unwrap_or_default()
            )),
        }
    }
    (!held.is_empty()).then(|| format!("{}; push or move it first", held.join("; ")))
}

struct DeepPrune<'a, W> {
    project: &'a Path,
    dry_run: bool,
    out: &'a mut W,
    bytes: u64,
    removed: u64,
}

impl<W: Write> DeepPrune<'_, W> {
    fn remove(&mut self, entry: &Path, root: &Path, suffix: &str) -> io::Result<()> {
        if let Some(reason) = nested_work(self.project, entry) {
            return writeln!(self.out, "  deep kept {} — {reason}", entry.display());
        }
        let size = deep_prune_size(entry);
        let action = if self.dry_run {
            "would remove"
        } else {
            if let Err(error) = deep_prune_remove(entry, root) {
                writeln!(
                    self.out,
                    "  deep kept {} — could not remove: {error}",
                    entry.display()
                )?;
                return Ok(());
            }
            "removed"
        };
        writeln!(
            self.out,
            "  deep {action} {} ({size} bytes){suffix}",
            entry.display()
        )?;
        self.bytes += size;
        self.removed += 1;
        Ok(())
    }
}

/// The `[build] build-dir` value out of a `.cargo/config.toml`'s text
/// directly, rather than pulling in a TOML parser this crate has no other
/// use for: the one value this ever needs is a plain quoted string with no
/// escapes, which this repo's own config satisfies. Ignores every `#`
/// comment line, including ones that merely mention `build-dir` in prose.
fn build_dir_template(config_text: &str) -> Option<String> {
    for line in config_text.lines() {
        let Some(rest) = line.trim().strip_prefix("build-dir") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        if let Some(value) = rest.split('"').next() {
            return Some(value.to_string());
        }
    }
    None
}

/// `{cargo-cache-home}` resolved the same way cargo itself resolves a
/// `build-dir` template's one placeholder for it — `$CARGO_HOME` if set to
/// a non-empty value, else the user's home directory's own `.cargo` —
/// without ever invoking cargo to ask (card `20261115-b-47f043`, second
/// attempt: the first attempt asked via `cargo metadata`, which ran rustup
/// inside every lane during `--prune --dry-run` and was reverted in
/// `bb794a6`). `None` only when neither `$CARGO_HOME` nor a resolvable
/// home directory exists — propagated as a refusal by `shared_build_root`,
/// never silently defaulted, since this ultimately gates a delete
/// boundary (see `resolve_home_dir`'s own doc on that distinction).
fn cargo_cache_home() -> Option<PathBuf> {
    match std::env::var_os("CARGO_HOME") {
        Some(home) if !home.is_empty() => Some(PathBuf::from(home)),
        _ => resolve_home_dir().map(|home| home.join(".cargo")),
    }
}

/// `CARGO_BUILD_BUILD_DIR`, verbatim — cargo's own env override for the
/// `[build] build-dir` config key, which cargo gives higher precedence than
/// the config file (card `20261115-b-98b977`). Empty is treated the same
/// as unset, matching `cargo_cache_home`'s own `CARGO_HOME` handling just
/// above.
fn build_dir_env_override() -> Option<String> {
    match std::env::var_os("CARGO_BUILD_BUILD_DIR") {
        Some(value) if !value.is_empty() => value.into_string().ok(),
        _ => None,
    }
}

/// A `build-dir` template's prefix (everything before its
/// `{workspace-path-hash}` placeholder) resolved to a path: `{cargo-cache-home}`
/// expands the same way regardless of where the template came from, but a
/// plain relative prefix only joins onto `relative_to` when one is given —
/// `CARGO_BUILD_BUILD_DIR` resolves a relative path against the current
/// working directory the way cargo itself does (card `20261115-b-98b977`),
/// while a `.cargo/config.toml` prefix keeps its prior, unjoined behavior.
fn resolve_build_dir_prefix(prefix: &str, relative_to: Option<&Path>) -> Option<PathBuf> {
    let prefix = prefix.trim_end_matches('/');
    let resolved = match prefix.strip_prefix("{cargo-cache-home}") {
        Some(rest) => cargo_cache_home()?.join(rest.trim_start_matches('/')),
        None => {
            let path = PathBuf::from(prefix);
            match relative_to {
                Some(base) if path.is_relative() => base.join(path),
                _ => path,
            }
        }
    };
    if resolved.as_os_str().is_empty() {
        return None;
    }
    Some(resolved)
}

/// The shared root a `build-dir` template configures — resolved from the
/// template text alone, never by asking `cargo` to resolve some workspace's
/// build-dir and working backward from it the way the first attempt did
/// (see `cargo_cache_home`'s own doc for why that was reverted). Checks
/// `CARGO_BUILD_BUILD_DIR` first, cargo's own higher-precedence override of
/// `.cargo/config.toml`'s `[build] build-dir` (card `20261115-b-98b977`),
/// resolving a relative value against the current working directory the
/// way cargo does; falls back to the config file's own template, whose
/// relative prefixes (never seen in practice — this repo's template always
/// uses `{cargo-cache-home}`) resolve exactly as before. Either way, `None`
/// when neither source has a `build-dir` entry, it doesn't parse, or the
/// template has no `{workspace-path-hash}` placeholder — build-dirs here
/// are not namespaced per workspace, so nothing under such a root is a
/// disposable per-lane cache, and `scoped_lane_build_dir` must never be
/// reached for it.
pub fn shared_build_root(project_root: &Path) -> Option<PathBuf> {
    if let Some(value) = build_dir_env_override() {
        let (prefix, _hash_suffix) = value.split_once("{workspace-path-hash}")?;
        let cwd = std::env::current_dir().ok()?;
        return resolve_build_dir_prefix(prefix, Some(&cwd));
    }
    let config_text = fs::read_to_string(project_root.join(".cargo/config.toml")).ok()?;
    let template = build_dir_template(&config_text)?;
    let (prefix, _hash_suffix) = template.split_once("{workspace-path-hash}")?;
    resolve_build_dir_prefix(prefix, None)
}

#[cfg(test)]
thread_local! {
    static BUILD_DIR_SCAN_CLOCK: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Bounds a whole scan over every candidate hash dir under a shared build
/// root by wall-clock time alone — a whole-run safety net, never what
/// decides any one hash dir (see `PerDirFileBudget` for that). Scaled by
/// `for_candidates` to the number of hash dirs the scan must get through:
/// a normal shared root (about a dozen hash dirs, 0.4-4 GB each) is fully
/// decided well inside this, since `PerDirFileBudget` already bounds each
/// dir's own cost to `PerDirFileBudget::FILE_BUDGET` files; this deadline
/// exists only to bound a pathological case (a huge number of hash dirs,
/// or a slow filesystem), not a normal one.
///
/// Card `20261116-b-891676`: the single budget this replaces also carried
/// a hard file-count cap shared across the *whole* scan, so two big live
/// hash dirs sorted first (the main checkout, another live lane) could
/// exhaust it before three small vanished-lane dirs after them were ever
/// read — and a dir this scan never finished reading is always kept (see
/// `OrphanVerdict::cut_short`), never reclaimed. Splitting the file cap
/// out to `PerDirFileBudget`, reset fresh for every candidate, means one
/// big dir can only ever exhaust its own cap, never borrow against the
/// dirs sorted after it.
///
/// Card `20261122-b-40b12b`: the remaining whole-scan *deadline* had the
/// same starvation under host load — two junk-laden live dirs sorted
/// first could burn the shared 2.5 s slice, and `exhausted` then skipped
/// every vanished dir after them. `ensure_dir_slice` gives each candidate
/// its own floor from the moment that dir is started, so a slow earlier
/// dir can only cut *itself* short.
struct BuildDirScanBudget {
    deadline: Instant,
}

impl BuildDirScanBudget {
    // Tests can advance scan time on a counted event instead of sleeping.
    fn now() -> Instant {
        #[cfg(test)]
        if let Some(now) = BUILD_DIR_SCAN_CLOCK.with(std::cell::Cell::get) {
            return now;
        }
        Instant::now()
    }

    /// Per hash dir the scan must get through, on top of the floor below.
    /// Generous relative to how long reading at most
    /// `PerDirFileBudget::FILE_BUDGET` (500) small text files actually
    /// takes, so a normal dozen-dir sweep sits nowhere near this ceiling;
    /// it only matters once a sweep spans far more hash dirs than a real
    /// shared build root ever holds.
    const TIME_PER_HASH_DIR: Duration = Duration::from_millis(500);
    /// Floor for a small scan (one hash dir, as every per-lane/main-
    /// checkout lookup is) — the original single-dir budget this replaces.
    const MIN_TIME_BUDGET: Duration = Duration::from_secs(2);

    /// Per computed hash dir a complete read (see `for_complete_reads`)
    /// must get through. Reading a real lane's full dep-info set (866 `.d`
    /// files after this repo's whole check suite) takes a fraction of a
    /// second; this leaves room for a host under load 20-30 and a slow
    /// filesystem, and still bounds a pathological dir.
    const COMPLETE_READ_TIME_PER_DIR: Duration = Duration::from_secs(30);

    fn for_candidates(candidate_count: usize) -> Self {
        let scaled = Self::TIME_PER_HASH_DIR.saturating_mul(candidate_count.max(1) as u32);
        Self {
            deadline: Self::now() + scaled.max(Self::MIN_TIME_BUDGET),
        }
    }

    /// The deadline for reading `dir_count` computed hash dirs (see
    /// `computed_hash_dir`) in full — paired with
    /// `PerDirFileBudget::unbounded`, never with the per-dir file cap (card
    /// `20261119-b-a9f95f`). Each of those is one known dir, not a sweep
    /// over every dir under the shared root, so it gets a complete read:
    /// `COMPLETE_READ_TIME_PER_DIR` (30 s) per dir, shared across all of
    /// them.
    fn for_complete_reads(dir_count: usize) -> Self {
        Self {
            deadline: Self::now()
                + Self::COMPLETE_READ_TIME_PER_DIR.saturating_mul(dir_count.max(1) as u32),
        }
    }

    fn exhausted(&self) -> bool {
        Self::now() >= self.deadline
    }

    /// Runs `work` without charging its time to this budget: the deadline
    /// moves out by however long `work` took. Card `20261122-b-a5e62d`:
    /// on 0.1.16 the orphan sweep measured and deleted each proven-orphan
    /// hash dir on the scan's own clock, so one multi-GB delete used up a
    /// deadline sized for *reading* evidence, and every candidate after it
    /// was dropped without a line — the dry run, which deletes nothing,
    /// had listed them all. This deadline bounds the scan, not the
    /// reclaim.
    fn paused<T>(&mut self, work: impl FnOnce() -> T) -> T {
        let started = Self::now();
        let result = work();
        self.deadline += Self::now().duration_since(started);
        result
    }

    /// Guarantee this candidate at least `for_candidates(1)` of wall-clock
    /// time from *now*, even when an earlier dir already spent the
    /// whole-scan deadline (card `20261122-b-40b12b`). Does not shrink a
    /// still-generous remainder. A dir whose own walk then overruns this
    /// floor is still cut short (`OrphanVerdict::cut_short`); the next
    /// candidate gets its own floor in turn.
    fn ensure_dir_slice(&mut self) {
        let floor = Self::now() + Self::TIME_PER_HASH_DIR.max(Self::MIN_TIME_BUDGET);
        if self.deadline < floor {
            self.deadline = floor;
        }
    }
}

/// Bounds a single hash dir's own evidence scan: at most this many
/// build-evidence files opened before giving up on deciding *that* dir
/// alone (see `OrphanVerdict::cut_short`/`dir_names_marker`'s own
/// not-found-on-exhaustion rule). Reset fresh for every candidate a scan
/// visits — see `BuildDirScanBudget`'s own doc comment for why this is
/// the actual fix for card `20261116-b-891676`, not just a companion to
/// it. 500 is comfortably above a real workspace's own dep-info/
/// fingerprint count (dozens to a few hundred files for a multi-crate
/// workspace, almost always naming the workspace itself in the first few
/// read) and far below the "thousands" a pathological or long-lived hash
/// dir can accumulate. That count holds only because `is_build_evidence`
/// skips `.fingerprint/`: with it, a real lane's hash dir held 1703
/// candidate files, not a few hundred (card `20261116-b-891676`, 0.1.9
/// observation). That is enough for a live dir to prove itself live (one
/// matching line ends that dir's scan immediately) without reading
/// anywhere near its full evidence set, and small enough that a dir with
/// no usable evidence at all can never consume more than a sliver of a
/// whole run's time.
struct PerDirFileBudget {
    files_remaining: usize,
}

impl PerDirFileBudget {
    const FILE_BUDGET: usize = 500;

    fn new() -> Self {
        Self {
            files_remaining: Self::FILE_BUDGET,
        }
    }

    /// No file cap at all, for a computed hash dir's complete read (see
    /// `BuildDirScanBudget::for_complete_reads`): a lane that ran this
    /// repo's full check suite left 866 `.d` files outside `.fingerprint/`
    /// in its one hash dir, so `FILE_BUDGET` cut that read short and kept
    /// the dir forever (card `20261119-b-a9f95f`). Only the deadline
    /// bounds it.
    fn unbounded() -> Self {
        Self {
            files_remaining: usize::MAX,
        }
    }

    fn exhausted(&self) -> bool {
        self.files_remaining == 0
    }

    fn charge(&mut self) {
        self.files_remaining = self.files_remaining.saturating_sub(1);
    }
}

/// A file this scan treats as evidence of which workspace a cargo
/// build-dir hash belongs to: a dep-info (`.d`) file outside
/// `.fingerprint/` — the one place cargo's own build output names
/// absolute source paths. Never a compiled artifact (`.rlib`, `.o`, a
/// linked binary): those carry no path text worth reading, only cost to
/// open.
///
/// Never anything under `.fingerprint/` either (card `20261116-b-891676`,
/// 0.1.9 observation): cargo's fingerprint files hold hashes, JSON with
/// relative paths, and its own re-encoded copy of the `.d` files it
/// already keeps in `deps/` — on a real lane build-dir, none of them name
/// an absolute workspace path. They are also most of the hash dir by count
/// (1375 of 1703 candidate files on the lane that 0.1.9 left behind), and
/// `.fingerprint` sorts ahead of `build/` and `deps/`. Counting them used
/// up `PerDirFileBudget` before the scan reached the one `deps/*.d` file
/// that named the lane, so the lane's build-dir was never found and never
/// freed.
fn is_build_evidence(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "d")
        && !path.components().any(|c| c.as_os_str() == ".fingerprint")
}

/// Every path a cargo dep-info (`.d`) file's `content` names, in order:
/// each whitespace-separated token on each non-comment line, with
/// rustc's own `\ ` space escape undone and a rule's trailing `:`
/// dropped. `#` lines (`# env-dep:…`, `# checksum:…`) carry values, not
/// paths, and are skipped whole (card `20261119-b-087c6c`): read as
/// tokens, an env-dep value that merely mentions a path could be mistaken
/// for that path's own build evidence.
fn dep_info_paths(content: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in content.lines() {
        if line.starts_with('#') {
            continue;
        }
        let mut token = String::new();
        let mut chars = line.chars();
        loop {
            let next = chars.next();
            match next {
                Some('\\') if chars.as_str().starts_with(' ') => {
                    token.push(' ');
                    chars.next();
                    continue;
                }
                Some(ch) if !ch.is_ascii_whitespace() => {
                    token.push(ch);
                    continue;
                }
                _ => {}
            }
            let path = token.trim_end_matches(':');
            if !path.is_empty() {
                paths.push(path.to_owned());
            }
            token.clear();
            if next.is_none() {
                break;
            }
        }
    }
    paths
}

/// `content`'s own workspace evidence (see `dep_info_paths`): every
/// absolute path it names that is neither a cargo registry/git-checkout
/// source (see `is_cargo_cache_source`) nor under the shared build root
/// itself (see `is_shared_build_root_path`), then every relative one —
/// cargo hands rustc a workspace member's own sources relative to the
/// workspace root (`crates/mv-core/src/lib.rs`), so a relative path is a
/// source of whichever workspace this hash dir belongs to. The one filter
/// both the per-lane lookup (`dir_names_marker`) and the orphan sweep
/// (`scan_orphan_evidence`) read through, so neither can match evidence
/// the other would have discarded (card `20261119-b-087c6c`).
fn workspace_evidence(
    content: &str,
    cargo_home: Option<&Path>,
    shared_root: Option<&Path>,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut absolute = Vec::new();
    let mut relative = Vec::new();
    for token in dep_info_paths(content) {
        let path = PathBuf::from(token);
        if !path.is_absolute() {
            relative.push(path);
        } else if !is_cargo_cache_source(&path, cargo_home)
            && !is_shared_build_root_path(&path, shared_root)
        {
            absolute.push(path);
        }
    }
    (absolute, relative)
}

/// Walks `dir` read-only, depth-first, for a build-evidence file (see
/// `is_build_evidence`) whose own workspace evidence (see
/// `workspace_evidence`, read with `cargo_home` and `shared_root`) names a
/// whole path under `marker` — never one also under `exclude`, when given
/// (used only so a search for the main checkout's own hash dir never
/// matches a lane nested under it: see `find_main_checkout_build_dir`).
/// Matched path by path, component-wise, never as a raw substring of a
/// line (card `20261119-b-087c6c`): another hash dir's `.d` file that
/// merely mentions this lane's path — an env-dep value, a path that only
/// embeds it — must never read as this lane's own build-dir. Bounded by
/// the whole-scan `budget`'s own deadline and by `per_dir`'s own file
/// cap, scoped to this one `dir` alone (see `PerDirFileBudget`); either
/// exhausting first reads as `MarkerScan::CutShort`, never as `Found` —
/// a scan that ran out of budget must never be read as "nothing here to
/// protect" — and never as `NotFound` either: a scan that ran out of
/// budget must never be reported as "does not name this lane" (card
/// `20261119-b-a9f95f`).
fn dir_names_marker(
    dir: &Path,
    marker: &Path,
    exclude: Option<&Path>,
    cargo_home: Option<&Path>,
    shared_root: &Path,
    budget: &mut BuildDirScanBudget,
    per_dir: &mut PerDirFileBudget,
) -> MarkerScan {
    if budget.exhausted() || per_dir.exhausted() {
        return MarkerScan::CutShort;
    }
    let Ok(entries) = deep_prune_entries(dir) else {
        return MarkerScan::NotFound;
    };
    for entry in entries {
        if budget.exhausted() || per_dir.exhausted() {
            return MarkerScan::CutShort;
        }
        let Ok(file_type) = fs::symlink_metadata(&entry).map(|info| info.file_type()) else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            match dir_names_marker(
                &entry,
                marker,
                exclude,
                cargo_home,
                shared_root,
                budget,
                per_dir,
            ) {
                MarkerScan::NotFound => continue,
                found_or_cut_short => return found_or_cut_short,
            }
        }
        if !file_type.is_file() || !is_build_evidence(&entry) {
            continue;
        }
        per_dir.charge();
        let Ok(content) = fs::read_to_string(&entry) else {
            continue;
        };
        let (absolute, _) = workspace_evidence(&content, cargo_home, Some(shared_root));
        let matched = absolute.iter().any(|path| {
            path.starts_with(marker) && !exclude.is_some_and(|excl| path.starts_with(excl))
        });
        if matched {
            return MarkerScan::Found;
        }
    }
    MarkerScan::NotFound
}

/// What one `dir_names_marker` walk of a single hash dir concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkerScan {
    /// Some evidence file names the marker.
    Found,
    /// Every evidence file was read and none names the marker.
    NotFound,
    /// A budget ran out first, so an unread file may still name it.
    CutShort,
}

/// cargo's own two-component shape for a `{workspace-path-hash}`
/// expansion — observed directly off a real shared build root
/// (`~/.cargo/shared-build/2a/45625e58230a70/…`), never assumed: a first
/// path component of exactly 2 lowercase hex digits (a bucket shared by
/// every hash with that prefix), then a second of exactly 14 (the
/// workspace's own hash) — 16 hex digits in all. Anything else at either
/// depth — `debug`, `release`, `tmp`, `CACHEDIR.TAG`, a target-triple
/// dir — is a legacy, un-namespaced tree or a bucket, never a full
/// workspace hash dir, and must never be treated as, or descended into
/// as, one. Fix round for card `20261115-b-47f043`: the prior scan
/// returned a *bucket* — `shared_root`'s own immediate child — as the
/// candidate, which is neither a full hash dir nor safe to delete: two
/// lanes whose hashes share a bucket would lose each other's build, and a
/// lane named only in legacy `debug/` evidence could resolve there and
/// delete it for every project.
const HASH_COMPONENT_LENS: [usize; 2] = [2, 14];

/// `name` is exactly `len` lowercase hex digits — the shape a single
/// `{workspace-path-hash}` path component takes (see
/// `HASH_COMPONENT_LENS`); never upper-case, never any other length.
fn is_hash_component(name: &str, len: usize) -> bool {
    name.len() == len
        && name
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Every full workspace hash directory under `shared_root` —
/// `HASH_COMPONENT_LENS.len()` path components down, each one matching
/// `is_hash_component` at its own depth — never a bucket one level up,
/// and never a legacy tree: a name that fails the shape at the very first
/// depth (`debug`, `release`, `tmp`, a target-triple dir) is excluded
/// before this ever descends into it, so its contents are never scanned
/// as hash-dir candidates at all.
fn hash_dir_candidates(shared_root: &Path) -> Vec<PathBuf> {
    let mut frontier = vec![shared_root.to_path_buf()];
    for len in HASH_COMPONENT_LENS {
        let mut next = Vec::new();
        for dir in frontier {
            for child in deep_prune_directories(&dir) {
                let matches = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| is_hash_component(name, len));
                if matches {
                    next.push(child);
                }
            }
        }
        frontier = next;
    }
    frontier
}

/// cargo's own `{workspace-path-hash}` expansion for the workspace whose
/// root manifest is `manifest` (card `20261119-b-4ec912`), as the relative
/// `HASH_COMPONENT_LENS` path it names under a shared build root
/// (`02/7179bbe4c308d8`). Mirrors cargo's `GlobalContext::build_dir`:
/// `short_hash` of the canonical manifest path — the path's own `Hash`
/// fed to `rustc_stable_hash::StableSipHasher128`, `Hasher::finish`'s u64
/// written as little-endian hex — split after its first two digits.
/// `manifest` must already be canonical (see
/// `canonical_workspace_manifest`); this never touches the filesystem.
fn workspace_path_hash(manifest: &Path) -> PathBuf {
    let mut hasher = rustc_stable_hash::StableSipHasher128::new();
    manifest.hash(&mut hasher);
    let hex: String = Hasher::finish(&hasher)
        .to_le_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let (bucket, leaf) = hex.split_at(HASH_COMPONENT_LENS[0]);
    Path::new(bucket).join(leaf)
}

/// `workspace_root`'s own `Cargo.toml`, canonicalized the way cargo
/// canonicalizes it before hashing — or, once that workspace is gone (a
/// lane an earlier `--prune` removed), its nearest still-existing
/// ancestor canonicalized with the vanished remainder joined back on: the
/// same path cargo saw while the workspace still existed, provided
/// nothing under that ancestor was itself a symlink.
fn canonical_workspace_manifest(workspace_root: &Path) -> PathBuf {
    let manifest = workspace_root.join("Cargo.toml");
    for ancestor in manifest.ancestors() {
        let Ok(real) = fs::canonicalize(ancestor) else {
            continue;
        };
        if let Ok(rest) = manifest.strip_prefix(ancestor) {
            return if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
        }
    }
    manifest
}

/// The one hash dir under `shared_root` cargo would build `workspace_root`
/// into (see `workspace_path_hash`) — computed, never scanned for, so it
/// costs nothing however many hash dirs the shared root holds. Says
/// nothing about whether that dir exists or what it holds; every caller
/// still proves it from the dir's own dep-info before freeing it.
fn computed_hash_dir(shared_root: &Path, workspace_root: &Path) -> PathBuf {
    shared_root.join(workspace_path_hash(&canonical_workspace_manifest(
        workspace_root,
    )))
}

/// Whether `dir` (a lane's `computed_hash_dir`, the lane at `lane_path`
/// already gone) holds a vanished lane's build and nothing else's: its own
/// workspace evidence, read in full, names at least one path under
/// `lane_path` and no absolute path outside it — so neither a live
/// workspace nor any other vanished one (card `20261119-b-4ec912`).
/// Relative sources do not count against it: the hash itself already
/// names the one workspace those belong to. Read through
/// `scan_orphan_evidence`, so a scan cut short is never a proof — and
/// read without the per-dir file cap (`PerDirFileBudget::unbounded`), so
/// a lane that left more `.d` files than `PerDirFileBudget::FILE_BUDGET`
/// is still read in full before `budget`'s deadline (card
/// `20261119-b-a9f95f`).
fn hash_dir_names_only_lane(
    dir: &Path,
    lane_path: &Path,
    cargo_home: Option<&Path>,
    shared_root: &Path,
    budget: &mut BuildDirScanBudget,
) -> bool {
    let mut verdict = OrphanVerdict::default();
    let mut per_dir = PerDirFileBudget::unbounded();
    scan_orphan_evidence(
        dir,
        cargo_home,
        Some(shared_root),
        budget,
        &mut per_dir,
        &mut verdict,
    );
    verdict.saw_dead
        && !verdict.saw_live
        && !verdict.cut_short
        && verdict.dead.iter().all(|path| path.starts_with(lane_path))
}

/// Sizes its own whole-scan `BuildDirScanBudget` off the full candidate
/// list up front (`BuildDirScanBudget::for_candidates`), then decides each
/// one off a fresh `PerDirFileBudget` — so a big hash dir sorted early
/// (the main checkout, another live lane) can only ever exhaust its own
/// per-dir cap, never the whole scan's, and the candidates after it are
/// still reached (card `20261116-b-891676`).
fn find_build_dir_evidence(
    shared_root: &Path,
    marker: &Path,
    exclude: Option<&Path>,
) -> BuildDirLookup {
    find_build_dir_evidence_within(
        shared_root,
        marker,
        exclude,
        BuildDirScanBudget::for_candidates,
    )
}

/// `find_build_dir_evidence` with its whole-scan budget sized by
/// `scan_budget` rather than always `BuildDirScanBudget::for_candidates`,
/// so a test can starve the scan outright.
fn find_build_dir_evidence_within(
    shared_root: &Path,
    marker: &Path,
    exclude: Option<&Path>,
    scan_budget: fn(usize) -> BuildDirScanBudget,
) -> BuildDirLookup {
    let cargo_home = cargo_cache_home();
    let candidates = hash_dir_candidates(shared_root);
    let total = candidates.len();
    let mut budget = scan_budget(total);
    let mut unread = 0;
    for (index, candidate) in candidates.into_iter().enumerate() {
        if budget.exhausted() {
            return BuildDirLookup::Inconclusive {
                unread: unread + total - index,
            };
        }
        let mut per_dir = PerDirFileBudget::new();
        match dir_names_marker(
            &candidate,
            marker,
            exclude,
            cargo_home.as_deref(),
            shared_root,
            &mut budget,
            &mut per_dir,
        ) {
            MarkerScan::Found => return BuildDirLookup::Found(candidate),
            MarkerScan::CutShort => unread += 1,
            MarkerScan::NotFound => {}
        }
    }
    if unread > 0 {
        BuildDirLookup::Inconclusive { unread }
    } else {
        BuildDirLookup::NotFound
    }
}

/// What one `find_build_dir_evidence` scan concluded. A miss is split in
/// two so `scoped_lane_build_dir` can say which one kept a lane's
/// build-dir (card `20261116-b-891676`): on 0.1.9, a budget-starved scan
/// looked exactly like "no build-dir here" and `--prune` said nothing.
enum BuildDirLookup {
    Found(PathBuf),
    /// Every candidate was read in full and none names the workspace.
    NotFound,
    /// None matched, but `unread` candidates ran out of scan budget before
    /// being read in full, so one of them may still be the workspace's.
    Inconclusive {
        unread: usize,
    },
}

impl BuildDirLookup {
    fn found(self) -> Option<PathBuf> {
        match self {
            Self::Found(dir) => Some(dir),
            Self::NotFound | Self::Inconclusive { .. } => None,
        }
    }
}

/// The one full workspace hash directory under `shared_root` (see
/// `hash_dir_candidates` — never a bucket, never a legacy tree) whose own
/// build evidence names `workspace_root` (see `dir_names_marker`) —
/// `None` if no candidate matches, or the scan's own bounded budget runs
/// out first. A caller deciding what to delete still checks the result
/// explicitly against the shared root and the main checkout rather than
/// rely on any invariant of this resolution alone — see
/// `guard_build_dir_candidate`. Exposed for `mv_engine::hostdisk`'s own
/// orphaned-bytes notice, which needs this same per-workspace
/// resolution; `scoped_lane_build_dir` is the version `prune` itself
/// calls, which also applies the delete-safety guards this bare
/// resolution does not.
pub fn find_build_dir(shared_root: &Path, workspace_root: &Path) -> Option<PathBuf> {
    find_build_dir_evidence(shared_root, workspace_root, None).found()
}

/// `project_root`'s own build-dir hash, excluding any match that is also
/// under `project_root/.multiverse/worktrees/`: without that exclusion,
/// every lane path (itself nested under the project root) would also
/// satisfy a bare search for `project_root`, and the main checkout's own
/// hash dir could never be told apart from any one lane's. Exposed for
/// `mv_engine::hostdisk`'s own orphaned-bytes notice, which needs the same
/// project-vs-lane distinction `prune` itself relies on.
pub fn find_main_checkout_build_dir(shared_root: &Path, project_root: &Path) -> Option<PathBuf> {
    let worktrees = project_root.join(".multiverse/worktrees");
    find_build_dir_evidence(shared_root, project_root, Some(&worktrees)).found()
}

/// `find_build_dir`'s own two safety properties, checked explicitly here
/// rather than only relied upon as an invariant of that scan: a build-dir
/// this sure about deleting must prove, on the actual computed paths, that
/// it is neither the shared root itself nor the main checkout's own — the
/// same guard shape the first attempt's `scoped_lane_build_dir` had
/// (`bb794a6` reverted only that attempt's `cargo metadata` call, not
/// these checks).
fn guard_build_dir_candidate(
    candidate: PathBuf,
    shared_root: &Path,
    main_checkout_dir: Option<&Path>,
) -> Option<PathBuf> {
    let relative = candidate.strip_prefix(shared_root).ok()?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    if main_checkout_dir == Some(candidate.as_path()) {
        return None;
    }
    Some(candidate)
}

/// `lane_path`'s own cargo build-dir, when it is provably safe to delete —
/// found read-only under `shared_root` (see `find_build_dir`) and checked
/// against `guard_build_dir_candidate`. `Err` is a `BuildDirReclaim::kept`
/// carrying the one-line reason for anything this cannot prove: no
/// matching hash dir, the scan's own budget running out first, or either
/// guard. `--prune` prints it as the reason it kept the lane's build-dir
/// (card `20261116-b-891676`). A guard refusal keeps the hash dir it
/// refused on `path`, so this same run's orphan sweep passes it over too;
/// a miss resolved none. No reason names the shared root or a hash dir
/// under it (card `20261119-b-087c6c`): that is a machine path under the
/// operator's home, and the `--prune` output it lands in is shared.
///
/// Card `20261119-b-4ec912`: the lane's own `computed_hash_dir` is the
/// first candidate, proven by its own dep-info naming the lane — one dir,
/// read in full under its own fresh budgets (no file cap — see
/// `BuildDirScanBudget::for_complete_reads`), so a shared root too big or
/// a host too loaded for the full scan below no longer leaves the lane's
/// build-dir behind. The scan runs only when that computed dir does not
/// exist (a lane built under another `build-dir`, or reached through
/// another spelling of its path); one that exists but cannot be proven is
/// kept, never traded for some other dir the scan might match. A read of
/// it that ran out of time first says so and resolves no dir (card
/// `20261119-b-a9f95f`), so this run's sweep is not told to skip a dir
/// nobody read in full.
fn scoped_lane_build_dir(
    shared_root: &Path,
    main_checkout_dir: Option<&Path>,
    lane_path: &Path,
) -> std::result::Result<PathBuf, BuildDirReclaim> {
    scoped_lane_build_dir_within(
        shared_root,
        main_checkout_dir,
        lane_path,
        BuildDirScanBudget::for_candidates,
        BuildDirScanBudget::for_complete_reads,
    )
}

/// `scoped_lane_build_dir` with the fallback scan's whole-scan budget
/// sized by `scan_budget` (see `find_build_dir_evidence_within`) and the
/// computed dir's complete read bounded by `complete_read`, so a test can
/// starve either one.
fn scoped_lane_build_dir_within(
    shared_root: &Path,
    main_checkout_dir: Option<&Path>,
    lane_path: &Path,
    scan_budget: fn(usize) -> BuildDirScanBudget,
    complete_read: fn(usize) -> BuildDirScanBudget,
) -> std::result::Result<PathBuf, BuildDirReclaim> {
    let computed = computed_hash_dir(shared_root, lane_path);
    let lookup = match fs::symlink_metadata(&computed) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            find_build_dir_evidence_within(shared_root, lane_path, None, scan_budget)
        }
        Ok(info) if info.is_dir() => {
            let cargo_home = cargo_cache_home();
            match dir_names_marker(
                &computed,
                lane_path,
                None,
                cargo_home.as_deref(),
                shared_root,
                &mut complete_read(1),
                &mut PerDirFileBudget::unbounded(),
            ) {
                MarkerScan::Found => BuildDirLookup::Found(computed),
                MarkerScan::NotFound => {
                    return Err(BuildDirReclaim::kept(
                        "its computed shared-build hash dir does not name this lane in its \
                         dep-info"
                            .into(),
                        Some(computed),
                    ))
                }
                MarkerScan::CutShort => {
                    return Err(BuildDirReclaim::kept(
                        "scan budget ran out before its computed shared-build hash dir was \
                         read in full"
                            .into(),
                        None,
                    ))
                }
            }
        }
        _ => {
            return Err(BuildDirReclaim::kept(
                "its computed shared-build hash dir is not a plain directory".into(),
                Some(computed),
            ))
        }
    };
    let candidate = match lookup {
        BuildDirLookup::Found(candidate) => candidate,
        BuildDirLookup::NotFound => {
            return Err(BuildDirReclaim::kept(
                "no shared-build hash dir names this lane in its dep-info".into(),
                None,
            ))
        }
        BuildDirLookup::Inconclusive { unread } => {
            return Err(BuildDirReclaim::kept(
                format!(
                    "scan budget ran out before {unread} shared-build hash dir(s) were read in full"
                ),
                None,
            ))
        }
    };
    guard_build_dir_candidate(candidate.clone(), shared_root, main_checkout_dir).ok_or_else(|| {
        BuildDirReclaim::kept(
            "its hash dir is the shared root itself or the main checkout's own build-dir".into(),
            Some(candidate),
        )
    })
}

/// The bytes freed, or the reason a lane's build-dir stayed: at most one
/// of the two is set, and neither when there was nothing to reclaim (no
/// per-lane namespacing, a lane not yet eligible, or an empty dir).
#[derive(Debug, Default)]
struct BuildDirReclaim {
    freed: Option<u64>,
    /// See `scoped_lane_build_dir`'s own `Err`, plus a failed delete.
    kept: Option<String>,
    /// The resolved hash dir `freed` or `kept` describes; `None` when none
    /// was resolved or it measured empty.
    path: Option<PathBuf>,
}

impl BuildDirReclaim {
    fn kept(reason: String, path: Option<PathBuf>) -> Self {
        Self {
            freed: None,
            kept: Some(reason),
            path,
        }
    }

    /// Measures `dir` and, unless `dry_run`, deletes it — confined to
    /// `root` (see `deep_prune_remove`). A failed delete is reported as
    /// kept rather than as freed bytes that are still on disk.
    fn free(root: &Path, dir: &Path, dry_run: bool) -> Self {
        let size = deep_prune_size(dir);
        if size == 0 {
            return Self::default();
        }
        if !dry_run {
            if let Err(error) = deep_prune_remove(dir, root) {
                return Self::kept(
                    format!("removing its hash dir failed: {error}"),
                    Some(dir.to_path_buf()),
                );
            }
        }
        Self {
            freed: Some(size),
            kept: None,
            path: Some(dir.to_path_buf()),
        }
    }

    /// `lane_path`'s own build-dir under `build_scope` (see
    /// `Worktrees::prune_with_ignored`), resolved and freed in one step.
    fn resolve_and_free(
        build_scope: Option<&(PathBuf, Option<PathBuf>)>,
        lane_path: &Path,
        dry_run: bool,
    ) -> Self {
        let Some((root, main_dir)) = build_scope else {
            return Self::default();
        };
        match scoped_lane_build_dir(root, main_dir.as_deref(), lane_path) {
            Ok(dir) => Self::free(root, &dir, dry_run),
            Err(kept) => kept,
        }
    }
}

/// `path` sits under `cargo_home`'s own registry or git-checkout trees —
/// where cargo extracts a downloaded dependency's source, never a
/// workspace a project builds from itself (card `20261115-b-673528`). A
/// build-evidence line naming one of these must never count as either live
/// or dead workspace evidence: unlike a workspace, a registry/git-checkout
/// source persists long after the workspace that depended on it is gone,
/// so treating it as proof of a still-existing workspace would read almost
/// every hash dir as permanently in use.
fn is_cargo_cache_source(path: &Path, cargo_home: Option<&Path>) -> bool {
    let Some(home) = cargo_home else {
        return false;
    };
    path.starts_with(home.join("registry")) || path.starts_with(home.join("git"))
}

/// `path` sits under the shared build root itself — cargo's own generated
/// output (an `OUT_DIR` a build script wrote into, say) rather than a
/// workspace source file. A build-evidence line naming one of these must
/// never count as workspace evidence either way: the shared root's own
/// hash dirs are exactly what this scan is walking, so a path under it is
/// always there for as long as that hash dir itself survives the scan —
/// treating it as proof of a "still-existing workspace" would make every
/// hash dir read as permanently live, including ones with no live
/// workspace evidence at all (card `20261115-b-673528`, fix round).
fn is_shared_build_root_path(path: &Path, shared_root: Option<&Path>) -> bool {
    shared_root.is_some_and(|root| path.starts_with(root))
}

/// Whether `path` is already in `listed` as the same existing directory,
/// including through a symlink alias (`/var` vs `/private/var` on macOS).
/// Exact `PathBuf` equality is tried first so a matching spelling never
/// pays for canonicalize. The orphan sweep's skip list is each lane this
/// same run already reported (`PruneOutcome::build_dir`); `hash_dir_candidates`
/// re-lists those dirs from `read_dir`, whose spelling follows `shared_root`
/// rather than the computed join, so a lexical `contains` can miss the dir
/// this run must pass over.
fn listed_existing_path(listed: &[PathBuf], path: &Path) -> bool {
    if listed.iter().any(|candidate| candidate == path) {
        return true;
    }
    let Ok(real) = fs::canonicalize(path) else {
        return false;
    };
    listed.iter().any(|candidate| {
        candidate == &real || fs::canonicalize(candidate).is_ok_and(|canonical| canonical == real)
    })
}

/// Whether `file_path` — a source file a build-evidence line names — still
/// exists on disk (card `20261115-b-673528`, fix round). The prior rule
/// instead asked whether any *ancestor* of `file_path` currently held a
/// `Cargo.toml`, which is useless for this fleet's real layout: a lane
/// lives at `<project>/.multiverse/worktrees/<task>/`, nested inside the
/// main checkout whose own root holds `Cargo.toml` — so a deleted lane's
/// paths always had that same ancestor to find, and its hash dir was never
/// reclaimed. Checking the named path itself tells the two cases apart: a
/// deleted lane's own file is gone along with the rest of the lane, while
/// the main checkout's files remain. It also keeps a live workspace live
/// when just one of its source files is later renamed or deleted — that
/// one line reads as dead, but `scan_orphan_evidence` stops at the first
/// *other* line still naming a file that exists, so the hash dir as a
/// whole is only read as orphaned once every line it has evidence for
/// points at a vanished path.
fn names_an_existing_workspace(file_path: &Path) -> bool {
    file_path.exists()
}

/// Accumulates `hash_dir_orphan_verdict`'s own verdict across a hash dir's
/// evidence files: `saw_live` once any line proves a still-existing
/// workspace root (at which point the scan stops — nothing further can
/// change the outcome), `saw_dead` once any line names one that no longer
/// exists, and `cut_short` if the scan's own bounded budget ran out before
/// every evidence file was read. `cut_short` must gate the final verdict
/// separately from `saw_dead`: a dead line seen before the budget ran out
/// says nothing about the evidence this scan never reached. `dead` and
/// `relative` keep every vanished absolute path and every relative source
/// seen, for `workspace_root_may_survive`'s own final check.
#[derive(Default)]
struct OrphanVerdict {
    saw_live: bool,
    saw_dead: bool,
    cut_short: bool,
    dead: BTreeSet<PathBuf>,
    relative: BTreeSet<PathBuf>,
}

/// Whether `dir` could still be the root of the workspace a hash dir's
/// relative sources belong to: it is a directory holding a `Cargo.toml`,
/// or one of `relative` resolves under it. Anything this cannot read
/// counts as "could be" — the caller deletes on `false` alone.
fn may_be_workspace_root(dir: &Path, relative: &BTreeSet<PathBuf>) -> bool {
    match fs::metadata(dir) {
        Ok(info) if info.is_dir() => {}
        Ok(_) => return false,
        Err(error) => {
            return !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            )
        }
    }
    std::iter::once(Path::new("Cargo.toml"))
        .chain(relative.iter().map(PathBuf::as_path))
        .any(|entry| match dir.join(entry).try_exists() {
            Ok(found) => found,
            Err(error) => error.kind() != io::ErrorKind::NotADirectory,
        })
}

/// Whether a hash dir whose every absolute workspace path has vanished
/// (`verdict.dead`) may still belong to a live workspace through its
/// relative sources (`verdict.relative`) — card `20261119-b-087c6c`. One
/// hash dir is one workspace (`{workspace-path-hash}`), and cargo names
/// that workspace's own member sources relative to its root
/// (`crates/mv-core/src/lib.rs`), keeping absolute paths only for inputs
/// like an `include_str!` file. A vanished absolute path therefore says
/// only that *that file* is gone, not the workspace: the root is some
/// ancestor of it, and which one the evidence never says. So every
/// still-existing ancestor of every vanished path is a candidate root, and
/// the workspace counts as gone only when no candidate holds a
/// `Cargo.toml` or any of the relative sources (see
/// `may_be_workspace_root`). A hash dir with no relative sources at all
/// keeps the prior rule unchanged: its absolute paths are its sources.
fn workspace_root_may_survive(verdict: &OrphanVerdict) -> bool {
    if verdict.relative.is_empty() {
        return false;
    }
    let mut checked: HashSet<&Path> = HashSet::new();
    for path in &verdict.dead {
        for ancestor in path.ancestors().skip(1) {
            if !checked.insert(ancestor) {
                break;
            }
            if may_be_workspace_root(ancestor, &verdict.relative) {
                return true;
            }
        }
    }
    false
}

/// Walks `dir` read-only, depth-first, for every build-evidence file (see
/// `is_build_evidence`), classifying each absolute path its own workspace
/// evidence names (see `workspace_evidence`) against
/// `names_an_existing_workspace`, and keeping every relative one for
/// `workspace_root_may_survive`. Stops
/// the instant `verdict.saw_live` is set — no further evidence can change a
/// hash dir this proves still live — and marks `verdict.cut_short` rather
/// than guessing once either the whole-scan `budget`'s deadline or `dir`'s
/// own `per_dir` file cap runs out, the same "exhaustion is never found"
/// rule `dir_names_marker` already follows for its own budgets.
fn scan_orphan_evidence(
    dir: &Path,
    cargo_home: Option<&Path>,
    shared_root: Option<&Path>,
    budget: &mut BuildDirScanBudget,
    per_dir: &mut PerDirFileBudget,
    verdict: &mut OrphanVerdict,
) {
    if verdict.saw_live {
        return;
    }
    if budget.exhausted() || per_dir.exhausted() {
        verdict.cut_short = true;
        return;
    }
    let Ok(entries) = deep_prune_entries(dir) else {
        return;
    };
    for entry in entries {
        if verdict.saw_live {
            return;
        }
        if budget.exhausted() || per_dir.exhausted() {
            verdict.cut_short = true;
            return;
        }
        let Ok(file_type) = fs::symlink_metadata(&entry).map(|info| info.file_type()) else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            scan_orphan_evidence(&entry, cargo_home, shared_root, budget, per_dir, verdict);
            continue;
        }
        if !file_type.is_file() || !is_build_evidence(&entry) {
            continue;
        }
        per_dir.charge();
        let Ok(content) = fs::read_to_string(&entry) else {
            continue;
        };
        let (absolute, relative) = workspace_evidence(&content, cargo_home, shared_root);
        verdict.relative.extend(relative);
        for candidate in absolute {
            if names_an_existing_workspace(&candidate) {
                verdict.saw_live = true;
                return;
            }
            verdict.saw_dead = true;
            verdict.dead.insert(candidate);
        }
    }
}

/// Scans `dir` (a full workspace hash dir — see `hash_dir_candidates`)
/// for `OrphanVerdict::orphaned` to decide. `per_dir` bounds this one
/// dir's own evidence read, independent of every other candidate
/// `budget`'s whole-scan deadline also spans (card `20261116-b-891676`).
/// The whole verdict, not just its answer, lets the sweep tell a dir the
/// whole-scan deadline cut short (see `OrphanVerdict::cut_short`) from
/// one it decided (card `20261122-b-a5e62d`).
fn hash_dir_orphan_verdict(
    dir: &Path,
    cargo_home: Option<&Path>,
    shared_root: Option<&Path>,
    budget: &mut BuildDirScanBudget,
    per_dir: &mut PerDirFileBudget,
) -> OrphanVerdict {
    let mut verdict = OrphanVerdict::default();
    scan_orphan_evidence(dir, cargo_home, shared_root, budget, per_dir, &mut verdict);
    verdict
}

impl OrphanVerdict {
    /// Whether the hash dir this verdict scanned is safe to reclaim: its
    /// own build evidence names at least one workspace root, and every one
    /// it names has vanished (card `20261115-b-673528`). `false` the moment
    /// any line names a still-existing workspace root, there is no
    /// readable (non-registry) evidence at all, the scan was cut short
    /// before finishing, or its relative sources leave a still-existing
    /// directory that could be the workspace's root (see
    /// `workspace_root_may_survive`) — a scan this inconclusive must never
    /// license a delete.
    fn orphaned(&self) -> bool {
        self.saw_dead && !self.saw_live && !self.cut_short && !workspace_root_may_survive(self)
    }
}

/// Why the orphan sweep kept a candidate its whole-scan deadline cut off
/// before its evidence was read in full (card `20261122-b-a5e62d`).
const ORPHAN_SCAN_OUT_OF_TIME: &str =
    "scan budget ran out before its build evidence was read in full; a later --prune decides it";

/// Measures `dir`, a hash dir the orphan sweep already proved orphaned,
/// and, unless `dry_run`, deletes it — confined to `shared_root` (see
/// `deep_prune_remove`). `None` when it measured empty. A failed delete
/// is reported as kept with its reason, never as freed bytes that are
/// still on disk (card `20261119-b-a9f95f`) — the same rule
/// `BuildDirReclaim::free` follows for a lane's own build-dir.
fn free_orphaned_build_dir(
    shared_root: &Path,
    dir: PathBuf,
    dry_run: bool,
) -> Option<OrphanedBuildDir> {
    let bytes = deep_prune_size(&dir);
    if bytes == 0 {
        return None;
    }
    let kept = if dry_run {
        None
    } else {
        deep_prune_remove(&dir, shared_root)
            .err()
            .map(|error| format!("removing its hash dir failed: {error}"))
    };
    Some(OrphanedBuildDir {
        path: dir,
        bytes,
        kept,
    })
}

impl Worktrees {
    /// Sweep finished tasks older than two days, preserving audit records
    /// (`status` and every `*.md` file, of any size), `*.log` files and other
    /// UTF-8 text files of at most 8192 bytes. A task's and
    /// project scratch's age is its newest descendant's, since editing a file
    /// in place leaves its directory's time alone; finished, clean lanes'
    /// named scratch caches are eligible immediately. Preview only reports.
    /// `lanes` must be the snapshot taken before ordinary lane pruning.
    pub fn deep_prune(&self, lanes: &[Lane], dry_run: bool, out: &mut impl Write) -> Result<()> {
        // Read-only preview does not even create a lock file.
        let _lock = if dry_run {
            None
        } else {
            Some(lock(&self.project)?)
        };
        let cutoff = SystemTime::now() - std::time::Duration::from_secs(2 * 86400);
        let records = deep_prune_records(&self.project);
        let dirty_lanes: std::collections::BTreeSet<_> = lanes
            .iter()
            .filter(|lane| lane.path.exists())
            .filter(|lane| {
                git(
                    &lane.path,
                    &["status", "--porcelain=v1", "--untracked-files=all"],
                    None,
                )
                .map(|status| !status.trim().is_empty())
                .unwrap_or(true)
            })
            .map(|lane| lane.task.clone())
            .collect();
        let mut dirty_tasks = dirty_lanes.clone();
        for (task, record) in &records {
            if dirty_lanes.contains(&record.lane) {
                dirty_tasks.insert(task.clone());
            }
        }
        let mut owners = vec![self.project.clone()];
        owners.extend(
            lanes
                .iter()
                .filter(|lane| lane.path.exists())
                .map(|lane| lane.path.clone()),
        );
        let mut seen = std::collections::BTreeSet::new();
        let mut cleanup = DeepPrune {
            project: &self.project,
            dry_run,
            out,
            bytes: 0,
            removed: 0,
        };
        for owner in &owners {
            let Ok(tasks_root) = guarded_path(owner, Path::new(".multiverse/tasks"), false) else {
                continue;
            };
            let Ok(resolved) = fs::canonicalize(&tasks_root) else {
                continue;
            };
            if !seen.insert(resolved) {
                continue;
            }
            for task in deep_prune_directories(&tasks_root) {
                let name = task.file_name().unwrap().to_string_lossy();
                if !deep_prune_finished(&task, &records) {
                    writeln!(
                        cleanup.out,
                        "  deep kept {name} — task is in progress or has no terminal outcome"
                    )?;
                    continue;
                }
                if dirty_tasks.contains(name.as_ref()) {
                    writeln!(
                        cleanup.out,
                        "  deep kept {name} — worktree has uncommitted changes"
                    )?;
                    continue;
                }
                if deep_prune_newest_mtime(&task).is_none_or(|mtime| mtime >= cutoff) {
                    continue;
                }
                for entry in deep_prune_entries(&task).unwrap_or_default() {
                    let size = deep_prune_size(&entry);
                    if let Some(reason) = deep_prune_keep_reason(&entry) {
                        writeln!(
                            cleanup.out,
                            "  deep kept {} ({size} bytes) — {reason}",
                            entry.display()
                        )?;
                    } else {
                        cleanup.remove(&entry, owner, "")?;
                    }
                }
            }
        }
        for lane in lanes {
            if !lane.path.exists() || dirty_lanes.contains(&lane.task) {
                continue;
            }
            let tasks = deep_prune_directories(&lane.path.join(".multiverse/tasks"));
            if tasks.is_empty() || !tasks.iter().all(|task| deep_prune_finished(task, &records)) {
                continue;
            }
            let Ok(scratch) = guarded_path(&lane.path, Path::new(".multiverse/scratch/tmp"), false)
            else {
                continue;
            };
            for entry in deep_prune_entries(&scratch).unwrap_or_default() {
                if deep_prune_cache_candidate(&entry) {
                    cleanup.remove(&entry, &lane.path, " — finished lane's scratch")?;
                }
            }
        }
        if let Ok(scratch) =
            guarded_path(&self.project, Path::new(".multiverse/scratch/tmp"), false)
        {
            for entry in deep_prune_entries(&scratch).unwrap_or_default() {
                if deep_prune_newest_mtime(&entry).is_some_and(|mtime| mtime < cutoff) {
                    cleanup.remove(&entry, &self.project, "")?;
                }
            }
        }
        let action = if dry_run { "would free" } else { "freed" };
        let suffix = if dry_run {
            " — nothing was changed"
        } else {
            ""
        };
        writeln!(
            cleanup.out,
            "\ndeep cleanup: {action} {} bytes in {} path(s){suffix}",
            cleanup.bytes, cleanup.removed
        )?;
        Ok(())
    }

    /// Builds a [`Worktrees`] scoped to `project`, refusing anything that
    /// is not itself a git repository root — a lane's own checkout, say,
    /// or an arbitrary subdirectory — since every path this module
    /// resolves (`.multiverse/worktrees/<task>`, refs, the worktree lock)
    /// is anchored at the top level, never at whatever directory a caller
    /// happened to pass in.
    pub fn new(project: impl AsRef<Path>) -> Result<Self> {
        let project = fs::canonicalize(project)?;
        let top = quick_git(&project, &["rev-parse", "--show-toplevel"])?;
        if fs::canonicalize(top.trim())? != project {
            return Err(WorktreeError::Refused(
                "expected the project repository root".into(),
            ));
        }
        Ok(Self { project })
    }

    fn lane(&self, task: &str, missing: bool) -> Result<Lane> {
        let branch = branch_name(task)?;
        let path = guarded_path(
            &self.project,
            &Path::new(".multiverse/worktrees").join(task),
            missing,
        )?;
        Ok(Lane {
            task: task.into(),
            branch,
            path,
        })
    }

    /// Foreign files, symlinks and dot-prefixed helpers are silent non-lanes.
    pub fn lanes(&self) -> Result<Vec<Lane>> {
        let root = guarded_path(&self.project, Path::new(".multiverse/worktrees"), true)?;
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut lanes = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(task) = name.to_str() else { continue };
            if validate_id(task).is_ok() && entry.file_type()?.is_dir() {
                lanes.push(self.lane(task, false)?);
            }
        }
        lanes.sort_by(|a, b| a.task.cmp(&b.task));
        Ok(lanes)
    }

    /// The lanes in [`Self::lanes`] that `names` asks for, each once. One
    /// error names every entry with no worktree here, so a caller that asks
    /// before it changes anything never acts on part of a wrong list.
    pub fn named_lanes(&self, names: &[String]) -> Result<Vec<Lane>> {
        let mut lanes = self.lanes()?;
        let unknown: Vec<String> = names
            .iter()
            .filter(|name| !lanes.iter().any(|lane| lane.task == **name))
            .map(|name| format!("{name:?}"))
            .collect();
        if !unknown.is_empty() {
            return Err(WorktreeError::Refused(format!(
                "no worktree here for {}; nothing was removed",
                unknown.join(", ")
            )));
        }
        lanes.retain(|lane| names.contains(&lane.task));
        Ok(lanes)
    }

    fn registrations(&self) -> Result<BTreeMap<PathBuf, String>> {
        self.registrations_within(proc::LONG_GIT_TIMEOUT)
    }

    /// [`Self::registrations`], with `git worktree list` stopped at `timeout`.
    fn registrations_within(&self, timeout: Duration) -> Result<BTreeMap<PathBuf, String>> {
        let args = ["worktree", "list", "--porcelain", "-z"];
        let output = git_output_with("git", &self.project, &args, None, timeout)?;
        let output = successful_stdout(&args, output)?;
        let mut result = BTreeMap::new();
        let mut path = None;
        for field in output.split('\0') {
            if let Some(value) = field.strip_prefix("worktree ") {
                path = Some(PathBuf::from(value));
            }
            if let Some(value) = field.strip_prefix("branch ") {
                if let Some(path) = path.take() {
                    result.insert(path, value.trim_start_matches("refs/heads/").into());
                }
            }
        }
        Ok(result)
    }

    fn registered(&self, lane: &Lane) -> Result<()> {
        self.registered_within(lane, proc::LONG_GIT_TIMEOUT)
    }

    fn registered_within(&self, lane: &Lane, timeout: Duration) -> Result<()> {
        if self.registrations_within(timeout)?.get(&lane.path) != Some(&lane.branch) {
            return Err(WorktreeError::Refused(
                "lane is not registered on its owner branch".into(),
            ));
        }
        Ok(())
    }

    /// Creates a brand-new lane for `task`, branching from `base` — `git
    /// worktree add -b <branch> <path> <base>` — and records the branch
    /// point at `refs/multiverse/base/<task>` so later diffing/ancestry
    /// checks ([`lane_touched_files`], `has_commits`, …) always know this
    /// lane's own cut point even if `base`'s own tip moves afterward.
    /// Refuses outright if the owner branch already exists (use `adopt` or
    /// `restore` instead) or if a case-folded collision would make this
    /// lane's path ambiguous on a case-insensitive filesystem.
    pub fn create(&self, task: &str, base: &str) -> Result<Lane> {
        let _lock = lock(&self.project)?;
        let lane = self.lane(task, true)?;
        let parent = lane.path.parent().expect("lane parent");
        private_dir(parent)?;
        for entry in fs::read_dir(parent)? {
            if entry?
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(task)
            {
                return Err(WorktreeError::Refused(
                    "lane path already exists (case folded)".into(),
                ));
            }
        }
        let base_sha = git(
            &self.project,
            &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
            None,
        )?;
        if self.owner_branch_exists(&lane.branch)? {
            return Err(WorktreeError::Refused(
                "owner branch already exists; adopt or restore it explicitly".into(),
            ));
        }
        git(
            &self.project,
            &[
                "worktree",
                "add",
                "-b",
                &lane.branch,
                lane.path
                    .to_str()
                    .ok_or_else(|| WorktreeError::Refused("non-UTF-8 lane path".into()))?,
                base_sha.trim(),
            ],
            None,
        )?;
        git(
            &self.project,
            &[
                "update-ref",
                &format!("refs/multiverse/base/{task}"),
                base_sha.trim(),
            ],
            None,
        )?;
        // The lane's own copy, so no caller has to remember. A lane whose
        // scaffolding shows in its `git status` is a lane that can never be
        // judged disposable, and an agent asked to commit its work will
        // reasonably commit ours too.
        ensure_state_dir(&lane.path)?;
        Ok(lane)
    }

    fn owner_branch_exists(&self, branch: &str) -> Result<bool> {
        let full_ref = format!("refs/heads/{branch}");
        let existing = quick_git_output(
            &self.project,
            &["show-ref", "--verify", "--quiet", &full_ref],
        )?;
        if existing.status.success() {
            return Ok(true);
        }
        if existing.status.code() != Some(1) {
            return Err(WorktreeError::Refused("cannot inspect owner branch".into()));
        }
        Ok(false)
    }

    /// Whether `task`'s owner branch already exists — the same collision
    /// [`create`](Self::create) itself refuses on, exposed so a caller
    /// minting a fresh task id (critic finding 5 /
    /// `crates/mv-cli/src/commands/dispatch.rs`'s `RealDispatchStore::
    /// prepare`) can detect a same-day collision and rebind to a free id
    /// instead of only ever finding out from a failed `create`.
    pub fn branch_exists(&self, task: &str) -> Result<bool> {
        let branch = branch_name(task)?;
        self.owner_branch_exists(&branch)
    }

    /// Re-dispatches into `task`'s existing, already-registered lane
    /// rather than creating a fresh one — the owner branch and its
    /// checkout must already both exist (see `registered`). Refuses on a
    /// live or unknown occupant (`observer.check`), on an occupant that
    /// was actually dispatched into but never settled
    /// (`terminal_statuses`), and on a lane some other live process still
    /// has as its cwd; a pristine lane fresh out of `create` — never
    /// dispatched into at all — is freely adoptable. Dispatch calls this
    /// under `dispatch.lock`, so its `git` gets [`quick_git_timeout`], and
    /// one that runs out of time refuses.
    pub fn adopt(&self, task: &str, observer: &mut impl LaneObserver) -> Result<Lane> {
        let _lock = lock(&self.project)?;
        let lane = self.lane(task, false)?;
        self.registered_within(&lane, quick_git_timeout())?;
        observer.check(&lane, false)?;
        // `observer.check` alone "steps aside" on an occupant with no
        // recorded pane at all (same gap
        // `prune_keeps_a_lane_with_no_recorded_pane_on_missing_status_alone`
        // documents for `HerdrLaneObserver`); `terminal_statuses` is
        // `prune`'s own backstop for that, and adoption needs the same one
        // — skipping only an occupant this lane never actually dispatched
        // (no task directory ever written for it), so a pristine,
        // never-used lane from a bare `create` stays freely adoptable.
        self.terminal_statuses(&lane, false, true, false, &self.task_ledger())?;
        // The cwd probe stays here: `create` (dispatch's fresh-id path)
        // never runs it, because a lane this process just made cannot yet
        // hold another process. `adopt` is `--into` (and any later reuse)
        // of an existing checkout, which may still have leftovers.
        if has_process_cwd(&lane.path)? {
            return Err(WorktreeError::Refused(LIVE_CWD_REFUSAL.into()));
        }
        Ok(lane)
    }

    fn tip(&self, task: &str) -> Result<String> {
        let branch = branch_name(task)?;
        Ok(quick_git(
            &self.project,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        )?
        .trim()
        .into())
    }

    /// A branchless lane's own last commit: the newest entry in its
    /// per-worktree `HEAD` reflog, which still records the commit the
    /// checkout was last on after its branch is deleted. Refuses when that
    /// reflog is unreadable, or when no ref still contains that commit —
    /// removing the checkout would drop its last reference.
    fn branchless_last_commit(&self, lane: &Lane) -> Result<String> {
        let unreadable = || {
            WorktreeError::Refused(format!(
                "{} is gone and the lane's last commit cannot be read from its HEAD reflog",
                lane.branch
            ))
        };
        let log = git(&lane.path, &["rev-parse", "--git-path", "logs/HEAD"], None)?;
        let log = lane.path.join(log.trim());
        let history = fs::read_to_string(&log).map_err(|_| unreadable())?;
        let last = history
            .lines()
            .rev()
            .find_map(|line| line.split_whitespace().nth(1))
            .filter(|sha| {
                sha.bytes().all(|b| b.is_ascii_hexdigit()) && sha.bytes().any(|b| b != b'0')
            })
            .ok_or_else(unreadable)?
            .to_owned();
        let contained = git_output(
            &self.project,
            &[
                "for-each-ref",
                "--count=1",
                "--format=%(refname)",
                "--contains",
                &last,
            ],
            None,
        )?;
        if !contained.status.success() || contained.stdout.trim_ascii().is_empty() {
            return Err(WorktreeError::Refused(format!(
                "{} is gone and its last commit {} is on no other ref; restore it with \
                 `git branch {} {last}` first",
                lane.branch,
                &last[..12.min(last.len())],
                lane.branch
            )));
        }
        Ok(last)
    }

    fn clean(
        &self,
        lane: &Lane,
        allow_state_commits: bool,
        allow_ignored: bool,
        regenerable: &[String],
    ) -> Result<()> {
        self.clean_lane(lane, allow_state_commits, allow_ignored, false, regenerable)
    }

    /// [`Self::clean`], or with `branchless` the same bar for a lane whose
    /// owner branch is already gone: its changes are measured against its
    /// own last commit ([`Self::branchless_last_commit`]) rather than an
    /// unborn `HEAD` every tracked file would read as added to.
    fn clean_lane(
        &self,
        lane: &Lane,
        allow_state_commits: bool,
        allow_ignored: bool,
        branchless: bool,
        regenerable: &[String],
    ) -> Result<()> {
        self.registered(lane)?;
        // Card `20261130-b-6666c6`: without its own `.git` file every
        // lane-side `git` call below walks up and judges the project
        // repository instead, and `git worktree remove` then fails.
        let git_file = lane.path.join(".git");
        if !fs::symlink_metadata(&git_file).is_ok_and(|m| m.is_file()) {
            return Err(WorktreeError::Refused(format!(
                "lane has no .git file of its own at {}; refusing to judge it by the \
                 parent repository",
                git_file.display()
            )));
        }
        let dirty = if branchless {
            let last = self.branchless_last_commit(lane)?;
            branchless_changes(&lane.path, &last, false)?
        } else {
            !git(
                &lane.path,
                &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
                None,
            )?
            .is_empty()
        };
        if dirty {
            return Err(WorktreeError::Refused(
                "lane has uncommitted changes".into(),
            ));
        }
        let committed = git(&lane.path, &["ls-files", "-z", "--", ".multiverse"], None)?;
        if !allow_state_commits
            && committed
                .split('\0')
                .any(|p| !p.is_empty() && p != ".multiverse/roster.toml")
        {
            return Err(WorktreeError::Refused(
                "lane contains committed task state".into(),
            ));
        }
        let ignored = git(
            &lane.path,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "-z",
            ],
            None,
        )?;
        for path in ignored.split('\0').filter(|p| !p.is_empty()) {
            if !allow_ignored && !regenerable_ignored(path, regenerable) {
                return Err(WorktreeError::Refused(format!(
                    "unrescued ignored file: {path}"
                )));
            }
        }
        if has_process_cwd(&lane.path)? {
            return Err(WorktreeError::Refused(LIVE_CWD_REFUSAL.into()));
        }
        Ok(())
    }

    /// Refuses a lane whose `.multiverse/` holds a git repository with work of
    /// its own ([`nested_work`]). No confirmation bypasses it.
    fn refuse_nested_work(&self, lane: &Lane) -> Result<()> {
        match nested_work(&self.project, &lane.path.join(".multiverse")) {
            Some(reason) => Err(WorktreeError::Refused(reason)),
            None => Ok(()),
        }
    }

    /// Every task-lifecycle record in this project's routing log, decoded
    /// once. [`Self::terminal_statuses`] and [`Self::retirement_authorized`]
    /// (via [`has_terminal_outcome_in`]/[`recorded_task_outcomes_in`]) both
    /// read this same ledger; a caller that walks every lane in one pass
    /// (`prune_with_ignored`) fetches and validates it here exactly once for
    /// the whole call, not once per lane — see `prune_with_ignored`'s own
    /// `build_scope`, computed the same way for the same reason.
    fn task_records(&self) -> Vec<crate::index::IndexedRecord> {
        let Ok(log_path) = crate::log::routing_log_path_for_root(&self.project) else {
            return Vec::new();
        };
        crate::index::records(&log_path, crate::index::Selector::Tasks).unwrap_or_default()
    }

    /// [`Self::task_records`], wrapped in the [`TaskLedger`] every per-lane
    /// check below reads instead of re-scanning those records — or the raw
    /// routing log — once per lane.
    fn task_ledger(&self) -> TaskLedger {
        TaskLedger::new(self.task_records())
    }

    /// `skip_never_dispatched`: when true, an occupant whose
    /// `.multiverse/tasks/<task>` directory was never written in either the
    /// project or the lane — [`Self::task_directory_exists`], i.e. no
    /// `write_brief` ever ran for it here — is skipped outright rather than
    /// treated as a missing status. `prune` always passes `false`: a
    /// pristine, never-dispatched lane still needs `force` (or a recorded
    /// terminal outcome) before it is destroyed. `adopt` passes `true`: a
    /// pristine lane is freely reusable, but one that was actually
    /// dispatched into and never settled is not.
    ///
    /// `lane_task_abandoned`: when true, *only* the lane's own task
    /// (`lane.task`, never another occupant `occupant_tasks` turns up) is
    /// also skipped regardless of directory existence — [`Self::
    /// abandoned_before_dispatch`]'s own conclusion, already proven for
    /// `lane.task` specifically (age, no commits, and either no directory
    /// or, Scout 67a619 finding 2, a directory with no `event=dispatch`
    /// record for it at all — a brief written just before the host died,
    /// with the dispatch append that follows it in `runner.rs` never
    /// landing). `prune_with_ignored` is the only caller that ever passes
    /// `true` here, with the exact value `abandoned_before_dispatch`
    /// already computed for this lane; `adopt` always passes `false` — it
    /// has no age guard of its own, so a brief that exists at all, dispatch
    /// record or not, still means "touched", not "reusable".
    ///
    /// `ledger` is [`Self::task_ledger`]'s output, passed in rather than
    /// fetched here so a caller checking many lanes (or this same lane more
    /// than once) shares one scan of the ledger — and one decode of the raw
    /// routing log [`occupant_tasks`] reads — instead of paying for one per
    /// call. It is also `lane_task_abandoned`'s own evidence, via
    /// [`TaskLedger::has_dispatch_record`].
    fn terminal_statuses(
        &self,
        lane: &Lane,
        force: bool,
        skip_never_dispatched: bool,
        lane_task_abandoned: bool,
        ledger: &TaskLedger,
    ) -> Result<()> {
        for task in occupant_tasks_in(&self.project, lane, &ledger.routing)? {
            if skip_never_dispatched && !self.task_directory_exists(lane, &task)? {
                continue;
            }
            if lane_task_abandoned && task == lane.task {
                continue;
            }
            let relative = Path::new(".multiverse/tasks").join(&task).join("status");
            let root_path = guarded_path(&self.project, &relative, true)?;
            let root = if root_path.try_exists()? {
                &self.project
            } else {
                &lane.path
            };
            let path = guarded_path(root, &relative, true)?;
            if !path.try_exists()? {
                // Python's `record_prune_outcome`/`would_record_prune_outcome`
                // (`worktrees.py:3279-3401`) never gate on the status *file*;
                // they gate on `tasks.has_terminal_outcome`, which also
                // accepts a terminal `event=result` the routing log already
                // recorded for this task's latest dispatch — a status file
                // missing because `close_stranded` recovered the outcome
                // after a crash, never a reason to keep the lane.
                if force || ledger.has_terminal_outcome(&task) {
                    continue;
                }
                return Err(WorktreeError::Refused(format!(
                    "missing terminal status for {task}"
                )));
            }
            let status = read_regular(root, &relative)?;
            if !matches!(status.trim(), "done" | "blocked" | "failed") {
                return Err(WorktreeError::Refused(format!(
                    "invalid terminal status for {task}"
                )));
            }
            if status.trim() == "done" {
                // Card `20261124-b-458d3f`: a missing `result.md` is an
                // absent optional file, not an I/O failure — a failed-to-
                // start lane whose `done` status outlived its result used to
                // be kept on a bare "No such file or directory", even with
                // `force`. Absence gets the same pass a missing status file
                // does (`force`, or a terminal outcome the routing log
                // already recorded); otherwise the refusal names the path.
                let result_relative = relative.with_file_name("result.md");
                let result_path = guarded_path(root, &result_relative, true)?;
                if !result_path.try_exists()? {
                    if force || ledger.has_terminal_outcome(&task) {
                        continue;
                    }
                    return Err(WorktreeError::Refused(format!(
                        "{task}'s status is done but {} is missing",
                        result_path.display()
                    )));
                }
                let result = read_regular(root, &result_relative)?;
                if result.trim().is_empty() {
                    return Err(WorktreeError::Refused(format!("empty result for {task}")));
                }
            }
        }
        Ok(())
    }

    /// Whether `task`'s `.multiverse/tasks/<task>` directory exists in the
    /// project's shared checkout or in `lane`'s own checkout — the evidence
    /// `write_brief` (`mv-engine::runner`) leaves behind for any task a
    /// dispatch actually attempted, independent of whether a status or a
    /// pane ever followed it.
    fn task_directory_exists(&self, lane: &Lane, task: &str) -> Result<bool> {
        let relative = Path::new(".multiverse/tasks").join(task);
        Ok(guarded_path(&self.project, &relative, true)?.try_exists()?
            || guarded_path(&lane.path, &relative, true)?.try_exists()?)
    }

    /// Whether `task`'s lane is exactly the shape rank-7 (card
    /// 20261117-b-437eeb) names: `create` returned a checkout and a branch,
    /// but no brief was ever written for it (`task`'s own copy of
    /// `.multiverse/tasks/<task>` — the project's, or `lane_path`'s when the
    /// checkout still exists, matching [`Self::task_directory_exists`]) —
    /// **or** the brief *was* written but the host died before the
    /// routing-log `event=dispatch` append that follows it in
    /// `runner.rs::start_dispatch` (Scout 67a619 finding 2): a task
    /// directory with no matching `event=dispatch` record anywhere in
    /// `ledger` reads the same as no directory at all, since that is
    /// the one window where the directory exists but the dispatch itself
    /// never happened — and no commit was ever made past its recorded cut
    /// point ([`has_commits`]). `lane_path` is `None` once the checkout is
    /// already gone (`prune_orphans`'s own use, on a branch `prune` already
    /// removed the lane directory for) — only the project's copy can still
    /// be checked then, which is exactly what a never-dispatched task
    /// leaves nothing in either way. `ledger` is the caller's own
    /// routing-log fetch ([`Worktrees::task_ledger`]), shared across every
    /// lane/orphan one call checks rather than re-scanned per task.
    ///
    /// Age comes from `task`'s own branch reflog — the one timestamp
    /// `create`'s `git worktree add -b` always leaves, readable whether or
    /// not the checkout is still on disk — compared against
    /// [`WORKTREE_STATE_RETENTION`], the same age this module already
    /// waits out before treating other abandoned state as safe to reclaim
    /// (`prune_quarantine`'s `RetentionExpired`): this is the same
    /// question — "has enough time passed that this can no longer be the
    /// in-flight window between `create` returning and `write_brief`/
    /// `record_dispatch` finishing" — not a new kind of guard needing its
    /// own number. A branch with no reflog entry at all (expired, or
    /// `core.logAllRefUpdates` off) answers `false`: age can't be proven,
    /// so every existing guard — `terminal_statuses`, `has_terminal_outcome`
    /// — stays in force.
    fn abandoned_before_dispatch(
        &self,
        task: &str,
        lane_path: Option<&Path>,
        ledger: &TaskLedger,
    ) -> Result<bool> {
        let relative = Path::new(".multiverse/tasks").join(task);
        let directory_exists = guarded_path(&self.project, &relative, true)?.try_exists()?
            || match lane_path {
                Some(lane_path) => guarded_path(lane_path, &relative, true)?.try_exists()?,
                None => false,
            };
        if directory_exists && ledger.has_dispatch_record(task) {
            return Ok(false);
        }
        if has_commits(&self.project, task)? {
            return Ok(false);
        }
        let branch_ref = format!("refs/heads/{}", branch_name(task)?);
        // `%gd`, not `%cd`: the reflog's own date (`--date=unix` applies to
        // the `@{...}` it prints), independent of the commit's own
        // committer date — `tip == base` means that commit's date is
        // whenever `base` was originally made, which can predate this
        // branch by months and says nothing about this lane's own age.
        let logged = git(
            &self.project,
            &[
                "log",
                "-g",
                "--format=%gd",
                "--date=unix",
                "-1",
                &branch_ref,
            ],
            None,
        )?;
        let Some(created) = logged
            .trim()
            .rsplit_once("@{")
            .and_then(|(_, rest)| rest.strip_suffix('}'))
            .and_then(|epoch| epoch.parse::<u64>().ok())
        else {
            return Ok(false);
        };
        let created = UNIX_EPOCH + Duration::from_secs(created);
        Ok(created < SystemTime::now() - WORKTREE_STATE_RETENTION)
    }

    /// Rescue never overwrites: different bytes, remaining symlinks, and
    /// special files refuse the copy, naming the path and the rule.
    /// Regenerable caches inside `.multiverse/tasks/<task>/` (a `venv`,
    /// `__pycache__`, `*.egg-info`, …) are skipped rather than copied or
    /// followed, so a pip venv's `python -> python3.15` symlink cannot
    /// refuse the whole lane (card `20261122-b-4961e4`). The source remains
    /// available after rescue. `dry_run` returns the same copied/skipped
    /// lists this would produce, without copying a byte, creating a
    /// directory, or taking the worktree lock — the lock file is itself a
    /// write, so acquiring it here would make `--rescue --dry-run` mutate
    /// the very state it claims only to preview.
    pub fn rescue(&self, task: &str, dry_run: bool) -> Result<RescueReport> {
        let lane = self.lane(task, false)?;
        self.registered(&lane)?;
        if dry_run {
            return self.rescue_state_preview(&lane.path.join(".multiverse"));
        }
        let _lock = lock(&self.project)?;
        self.rescue_state(&lane.path.join(".multiverse"))
    }

    /// Returns every artifact path actually copied and every regenerable
    /// cache skipped — see `copy_without_overwrite`, whose result this
    /// passes through unchanged.
    fn rescue_state(&self, state: &Path) -> Result<RescueReport> {
        match fs::symlink_metadata(state) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                copy_without_overwrite(state, &self.project.join(".multiverse"))
            }
            Ok(_) => Err(WorktreeError::Refused(format!(
                "unsafe lane state: {} is a symlink or not a directory",
                state.display()
            ))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(RescueReport::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// [`rescue_state`]'s own preview: the same copied/skipped lists and
    /// the same conflict refusals, via [`would_copy_without_overwrite`],
    /// but no directory is created and no byte of `destination` is written.
    fn rescue_state_preview(&self, state: &Path) -> Result<RescueReport> {
        match fs::symlink_metadata(state) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                would_copy_without_overwrite(state, &self.project.join(".multiverse"))
            }
            Ok(_) => Err(WorktreeError::Refused(format!(
                "unsafe lane state: {} is a symlink or not a directory",
                state.display()
            ))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(RescueReport::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// A prune without the ignored-file confirmation the command's `--yes`
    /// gives: sweeps every lane under this project, reclaiming or archiving each one
    /// that is settled and clean, keeping the rest. Equivalent to
    /// [`Self::prune_with_ignored`] with `allow_ignored: false` — a
    /// non-disposable ignored file still blocks removal unless a caller
    /// explicitly opts into discarding it via that method instead — and
    /// with `free_caches: true`, so a qualifying lane's own `target/` and
    /// build-dir are still freed exactly as before card
    /// `20261119-b-73759c` gave the CLI a way to withhold that.
    pub fn prune(
        &self,
        observer: &mut impl LaneObserver,
        force: bool,
        dry_run: bool,
        regenerable: &[String],
    ) -> Result<Vec<PruneOutcome>> {
        self.prune_with_ignored(observer, force, dry_run, false, true, regenerable)
    }

    /// Explicit confirmation permits discarding ignored data. It never bypasses
    /// ancestry/archive authority, tracked changes, occupant or process guards,
    /// or a git repository with work in the lane's `.multiverse/`.
    /// The confirmation is carried through the final removal recheck too.
    /// A lane this keeps still loses its own lane-root `target/` when the
    /// lane qualifies — see `Self::kept_target_bytes`.
    ///
    /// `free_caches` false (card `20261119-b-73759c`; the command always
    /// passes true) still removes or archives each eligible lane, but only
    /// measures — never deletes — that lane-root `target/` and every
    /// lane's own shared-cache build-dir, reporting the same bytes a
    /// `dry_run` would. `dry_run` true never deletes either, regardless.
    pub fn prune_with_ignored(
        &self,
        observer: &mut impl LaneObserver,
        force: bool,
        dry_run: bool,
        allow_ignored: bool,
        free_caches: bool,
        regenerable: &[String],
    ) -> Result<Vec<PruneOutcome>> {
        self.prune_only(
            None,
            observer,
            force,
            dry_run,
            allow_ignored,
            free_caches,
            regenerable,
        )
    }

    /// [`Self::prune_with_ignored`] over the lanes `only` names, or over
    /// every lane for `None`. A name is no authorization: a named lane passes
    /// the same guards as in a full pass. A name with no worktree here is
    /// [`Self::named_lanes`]' error, before anything is changed.
    #[allow(clippy::too_many_arguments)]
    pub fn prune_only(
        &self,
        only: Option<&[String]>,
        observer: &mut impl LaneObserver,
        force: bool,
        dry_run: bool,
        allow_ignored: bool,
        free_caches: bool,
        regenerable: &[String],
    ) -> Result<Vec<PruneOutcome>> {
        // The one switch every cache free below reads: a real removal
        // never implies permission to delete a build cache on its own.
        let measure_only = dry_run || !free_caches;
        // Read-only preview does not even create a lock file.
        let _lock = if dry_run {
            None
        } else {
            Some(lock(&self.project)?)
        };
        let named = only.map(|names| self.named_lanes(names)).transpose()?;
        if !dry_run {
            self.restore_unfinishable_pending_archives(only)?;
        }
        // Resolved once per call, not once per lane: every lane this pass
        // touches shares the same shared build root and the same main
        // checkout's own hash dir, each a read-only scan with its own
        // bounded budget. `None` means this workspace has no per-lane
        // build-dir namespacing (or none resolvable), so no lane below
        // gets one either — see `scoped_lane_build_dir`.
        let build_scope = shared_build_root(&self.project).map(|root| {
            let main_dir = find_main_checkout_build_dir(&root, &self.project);
            (root, main_dir)
        });
        // Likewise resolved once per call, not once per lane: every lane
        // below that needs a terminal-status or archive-authority decision
        // shares this one ledger scan (`ledger`, which also decodes the raw
        // routing log `occupant_tasks`/`dispatch_pane` read at most once
        // per unchanged log) and this one candidate listing
        // (`retirement_candidates`) instead of each lane re-scanning the
        // whole routing log and re-walking every task directory on its own.
        let ledger = self.task_ledger();
        let mut recorded_outcomes = recorded_task_outcomes_in(&ledger.records);
        let mut retirement_candidates = self.retirement_candidates()?;
        let mut outcomes = Vec::new();
        let kept = |lane: Lane, pane_clear: bool, error: WorktreeError| {
            let target_freed = self.kept_target_bytes(&lane, pane_clear, measure_only, &ledger);
            let build_dir = self.kept_build_dir_bytes(
                &lane,
                pane_clear,
                measure_only,
                build_scope.as_ref(),
                &ledger,
            );
            let lane_dead = !force && self.lane_dead(&lane, pane_clear, &ledger);
            PruneOutcome::Kept {
                task: lane.task,
                lane_dead,
                reason: error.to_string(),
                target_freed,
                build_dir_freed: build_dir.freed,
                build_dir_kept: build_dir.kept,
                build_dir: build_dir.path,
            }
        };
        let lanes = match named {
            Some(named) => named,
            None => self.lanes()?,
        };
        for lane in lanes {
            // Card `20261219-b-5f2825`: an earlier lane's removal may have
            // recorded a result (`record_prune_in`) after
            // `recorded_outcomes` was read, and an assessment's recorded
            // `done` is what lets its `retire` sidecar authorize this
            // lane's archive. Fold those in, as a fresh read would see
            // them; a no-op until something is recorded.
            ledger.fold_appended_results(&mut recorded_outcomes);
            // Set the instant `observer.check` itself passes, before any
            // later step in this same closure can fail — recording that the
            // one Herdr probe `check` is allowed to make already found no
            // blocking pane, so a lane kept for some later reason (dirty,
            // unmerged, …) never needs a second `agent list` call just to
            // ask the same question `kept_target_bytes` cares about.
            let mut pane_clear = false;
            // "Created but never dispatched into" (rank-7, card
            // 20261117-b-437eeb): `occupant_tasks` always includes the
            // lane's own task name, so a lane `create` made but no brief
            // ever followed would otherwise need `force` forever — see
            // `abandoned_before_dispatch`'s own doc comment. Computed inside
            // the closure, after `observer.check`, not before it: a lane
            // whose branch does not even exist yet (an unregistered
            // directory `adopt` already refuses) must still fail through
            // this same closure's own error-to-`Kept` handling, not abort
            // `prune` outright on `?`.
            let mut skip_never_dispatched = false;
            // Card `20261122-b-5815c2`: a registered lane whose owner branch
            // is already gone (retired by hand) has no tip to reclaim or
            // archive. It is checked against its own last commit instead
            // (`clean_lane`), removed, and reported as already retired.
            let mut branchless = false;
            let check = (|| {
                observer.check_in(&lane, force, &ledger)?;
                pane_clear = true;
                // Fail safe: if abandonment cannot be proven (a git error,
                // e.g. no HEAD yet), keep every existing guard in force.
                skip_never_dispatched = self
                    .abandoned_before_dispatch(&lane.task, Some(&lane.path), &ledger)
                    .unwrap_or(false);
                self.terminal_statuses(
                    &lane,
                    force,
                    skip_never_dispatched,
                    skip_never_dispatched,
                    &ledger,
                )?;
                if self.registered(&lane).is_ok() && !self.owner_branch_exists(&lane.branch)? {
                    branchless = true;
                    self.clean_lane(&lane, true, allow_ignored, true, regenerable)?;
                    self.refuse_nested_work(&lane)?;
                    check_copy(
                        &lane.path.join(".multiverse"),
                        &self.project.join(".multiverse"),
                    )?;
                    return Ok(false);
                }
                let tip = self.tip(&lane.task)?;
                let archiving = !ancestor(&self.project, &tip)?;
                if archiving
                    && self.existing_archive(&lane.task, &tip)?.is_none()
                    && !self.patch_landed(&tip)?
                    && !self.retirement_authorized_with(
                        &lane.task,
                        &tip,
                        &recorded_outcomes,
                        &retirement_candidates,
                    )?
                {
                    return Err(WorktreeError::Refused(
                        "branch is not merged into HEAD and has no archive authority".into(),
                    ));
                }
                self.clean(&lane, archiving, allow_ignored, regenerable)?;
                self.refuse_nested_work(&lane)?;
                check_copy(
                    &lane.path.join(".multiverse"),
                    &self.project.join(".multiverse"),
                )?;
                Ok(archiving)
            })();
            let archiving = match check {
                Err(error) => {
                    outcomes.push(kept(lane, pane_clear, error));
                    continue;
                }
                Ok(archiving) => archiving,
            };
            if dry_run {
                let build_dir =
                    BuildDirReclaim::resolve_and_free(build_scope.as_ref(), &lane.path, true);
                outcomes.push(if archiving {
                    PruneOutcome::WouldArchive {
                        task: lane.task,
                        build_dir_freed: build_dir.freed,
                        build_dir_kept: build_dir.kept,
                        build_dir: build_dir.path,
                    }
                } else {
                    let branch_refusal = if branchless {
                        Some(BRANCH_ALREADY_RETIRED.into())
                    } else {
                        self.terminal_statuses(
                            &lane,
                            false,
                            skip_never_dispatched,
                            skip_never_dispatched,
                            &ledger,
                        )
                        .err()
                        .map(|_| format!("no recorded outcome for {}", lane.task))
                    };
                    PruneOutcome::WouldRemove {
                        task: lane.task,
                        branch_refusal,
                        build_dir_freed: build_dir.freed,
                        build_dir_kept: build_dir.kept,
                        build_dir: build_dir.path,
                    }
                });
            } else {
                // Card `20261130-b-6666c6`: a lane that fails anywhere up to
                // and including its own removal is kept with that reason,
                // exactly like a refusal above; it never aborts the pass
                // for every lane still to come.
                let removal = (|| {
                    observer.check_in(&lane, force, &ledger)?;
                    self.terminal_statuses(
                        &lane,
                        force,
                        skip_never_dispatched,
                        skip_never_dispatched,
                        &ledger,
                    )?;
                    observer.record_prune_in(&lane, &ledger)?;
                    // Rescue *before* removing, never after — see
                    // `remove_lane`'s own doc comment. This is the one call
                    // whose copied-path list a caller can report;
                    // `remove_lane`'s own internal `rescue_state` (on the
                    // already-quarantined copy) exists only to catch a late
                    // write in the swap race, and is never itself surfaced
                    // as "rescued" — Python's own CLI reports only its
                    // single `rescue()` call the same way.
                    //
                    // An unreadable listing keeps the lane: removing it
                    // would drop files this report never named.
                    let skipped_regenerable =
                        lane_ignored_files(&lane.path, &[], lane_read_timeout())?
                            .into_iter()
                            .filter(|path| regenerable_ignored(path, regenerable))
                            .map(PathBuf::from)
                            .collect();
                    let mut report = self.rescue_state(&lane.path.join(".multiverse"))?;
                    report.copied.sort();
                    let build_dir = build_scope.as_ref().map(|(root, main_dir)| {
                        (
                            root.clone(),
                            scoped_lane_build_dir(root, main_dir.as_deref(), &lane.path),
                        )
                    });
                    let retained_state =
                        self.remove_lane(&lane, archiving, allow_ignored, branchless, regenerable)?;
                    Ok((
                        report.copied,
                        skipped_regenerable,
                        build_dir,
                        retained_state,
                    ))
                })();
                let (rescued, skipped_regenerable, build_dir, retained_state) = match removal {
                    Err(error) => {
                        outcomes.push(kept(lane, pane_clear, error));
                        continue;
                    }
                    Ok(removed) => removed,
                };
                // That lane's task dirs now live in the main checkout (the
                // rescue above), not in the lane just removed, so the
                // shared listing would point a later lane's authority check
                // at a path that is gone. Re-resolve only that lane's own
                // names, and only after a real removal.
                self.retirement_candidates_after_removal(&mut retirement_candidates, &lane)?;
                let build_dir = match build_dir {
                    None => BuildDirReclaim::default(),
                    Some((root, Ok(dir))) => BuildDirReclaim::free(&root, &dir, measure_only),
                    Some((_, Err(kept))) => kept,
                };
                outcomes.push(if archiving {
                    // A fresh authority read, not this pass's shared
                    // `recorded_outcomes`/`retirement_candidates` the way
                    // `prune_orphans` shares its own (card
                    // `20261219-b-6daca5` checked and declined that): those
                    // were read before `record_prune_in` appended a
                    // `result` for this and every earlier removed lane, and
                    // an appended result can move an assessment's recorded
                    // status either way (a re-dispatched Scout whose stale
                    // `done` this pass records as `failed`, or an
                    // unrecorded one it records as `done`), and the shared
                    // listing never sees a task directory written after
                    // the pass listed it. Sharing them could change which
                    // lanes archive.
                    PruneOutcome::Archived {
                        tip: self.archive_locked(&lane.task)?,
                        task: lane.task,
                        retained_state,
                        rescued,
                        skipped_regenerable,
                        build_dir_freed: build_dir.freed,
                        build_dir_kept: build_dir.kept,
                        build_dir: build_dir.path,
                    }
                } else {
                    // `ledger` includes every result `record_prune_in` just
                    // appended for this lane (card `20261219-b-5f2825`), so
                    // a lane whose only outcome was its terminal status
                    // file, recorded above, has its branch reclaimed too.
                    let branch_refusal = if branchless {
                        Some(BRANCH_ALREADY_RETIRED.into())
                    } else if ledger.has_terminal_outcome(&lane.task) || skip_never_dispatched {
                        self.reclaim_locked(&lane.task).err().map(|e| e.to_string())
                    } else {
                        Some(format!("no recorded outcome for {}", lane.task))
                    };
                    PruneOutcome::Removed {
                        task: lane.task,
                        branch_refusal,
                        retained_state,
                        rescued,
                        skipped_regenerable,
                        build_dir_freed: build_dir.freed,
                        build_dir_kept: build_dir.kept,
                        build_dir: build_dir.path,
                    }
                });
            }
        }
        Ok(outcomes)
    }

    /// [`PruneOutcome::Kept::lane_dead`]'s own test. `pane_clear` is the
    /// same flag `kept_target_bytes` takes — the result of the one
    /// `observer.check` this pass already made — so this never adds a
    /// second Herdr call. A lane with no recorded pane and an unsettled
    /// occupant (a bare `create`, or a lane a human works in by hand) is
    /// never dead: nothing says its owner is gone.
    fn lane_dead(&self, lane: &Lane, pane_clear: bool, ledger: &TaskLedger) -> bool {
        if !pane_clear {
            return false;
        }
        if self
            .terminal_statuses(lane, false, false, false, ledger)
            .is_ok()
        {
            return true;
        }
        occupant_tasks_in(&self.project, lane, &ledger.routing)
            .map(|tasks| {
                tasks.iter().any(|task| {
                    dispatch_pane_in(&self.project, task, &ledger.routing)
                        .ok()
                        .flatten()
                        .is_some_and(|pane| !pane.is_empty())
                })
            })
            .unwrap_or(false)
    }

    /// For a lane this `prune` is keeping, the lane-root `target/` it no
    /// longer needs — freed outright, or under `dry_run` only measured —
    /// once every occupant has a real terminal status file and nothing is
    /// still live in the lane. `None` leaves `target/` untouched.
    ///
    /// `pane_clear` is whatever the one `observer.check` call
    /// `prune_with_ignored` already made for this lane found: `false` means
    /// that call never even ran (`lanes()` for a different lane, or this
    /// lane's own pane is still genuinely live) or refused under the
    /// caller's actual `force`, either of which already says "running
    /// lane" on its own. A second `agent list` probe here would answer the
    /// same question at the cost of doubling every Herdr call `--prune`
    /// makes, which the fake-Herdr conformance fixtures count exactly.
    ///
    /// `has_process_cwd` is checked again regardless: `clean`'s own call to
    /// it never runs once an earlier check in that function (uncommitted
    /// changes, most often) has already returned, so a reason string of
    /// "uncommitted changes" says nothing about whether a process still has
    /// its cwd here. A task dispatched `--into` this lane and still
    /// unfinished is exactly the case `terminal_statuses` already refuses
    /// on, since `occupant_tasks` includes every task the project's routing
    /// log ever dispatched onto this lane's branch, not just the lane's
    /// own.
    ///
    /// Deliberately checks `terminal_statuses` with `force: false`
    /// regardless of `prune`'s own `force` argument: that argument confirms
    /// *removing* an otherwise-removable lane, not relaxing the evidence a
    /// kept lane's build cache gets judged by.
    fn kept_target_bytes(
        &self,
        lane: &Lane,
        pane_clear: bool,
        dry_run: bool,
        ledger: &TaskLedger,
    ) -> Option<u64> {
        if !pane_clear {
            return None;
        }
        if self
            .terminal_statuses(lane, false, false, false, ledger)
            .is_err()
        {
            return None;
        }
        if has_process_cwd(&lane.path).unwrap_or(true) {
            return None;
        }
        let target = lane.path.join("target");
        let info = fs::symlink_metadata(&target).ok()?;
        if !info.is_dir() {
            return None;
        }
        let size = deep_prune_size(&target);
        if !dry_run {
            let _ = deep_prune_remove(&target, &lane.path);
        }
        Some(size)
    }

    /// `kept_target_bytes`'s own twin for `lane`'s per-worktree cargo
    /// build-dir (card `20261115-b-47f043`): the same `pane_clear`/
    /// terminal-status/no-live-process eligibility, but the disk this
    /// frees sits under the shared build cache, not inside the lane
    /// itself — see `scoped_lane_build_dir` for why it is safe to delete
    /// and `deep_prune_remove`'s own `root` parameter for why `build_scope`
    /// must name the shared root, not `lane.path`, as the confinement
    /// boundary. A lane not yet eligible gets neither bytes nor a kept
    /// reason: the lane itself is kept, and its own reason already says why.
    fn kept_build_dir_bytes(
        &self,
        lane: &Lane,
        pane_clear: bool,
        dry_run: bool,
        build_scope: Option<&(PathBuf, Option<PathBuf>)>,
        ledger: &TaskLedger,
    ) -> BuildDirReclaim {
        if !pane_clear {
            return BuildDirReclaim::default();
        }
        if self
            .terminal_statuses(lane, false, false, false, ledger)
            .is_err()
        {
            return BuildDirReclaim::default();
        }
        if has_process_cwd(&lane.path).unwrap_or(true) {
            return BuildDirReclaim::default();
        }
        BuildDirReclaim::resolve_and_free(build_scope, &lane.path, dry_run)
    }

    fn remove_lane(
        &self,
        lane: &Lane,
        allow_state_commits: bool,
        allow_ignored: bool,
        branchless: bool,
        regenerable: &[String],
    ) -> Result<Option<PathBuf>> {
        self.clean_lane(
            lane,
            allow_state_commits,
            allow_ignored,
            branchless,
            regenerable,
        )?;
        self.refuse_nested_work(lane)?;
        let last = if branchless {
            Some(self.branchless_last_commit(lane)?)
        } else {
            None
        };
        let state = lane.path.join(".multiverse");
        // Even a previously empty lane needs a redirect for a first late write.
        if !state.try_exists()? {
            private_dir(&state)?;
        }
        let snapshot = snapshot_state(&state)?;
        let retained = if state.exists() {
            let root = guarded_path(&self.project, Path::new(".multiverse/worktree-state"), true)?;
            private_dir(&root)?;
            let path = root.join(format!("{}-{}", lane.task, nonce()));
            fs::rename(&state, &path)?;
            // Redirect writers holding the old pathname while Git removes the
            // checkout. Git unlinks this symlink; it cannot traverse its target.
            if let Err(error) = std::os::unix::fs::symlink(&path, &state) {
                fs::rename(&path, &state)?;
                return Err(error.into());
            }
            // Rescue and quarantine are separate operations. A write between
            // them must refuse removal while the checkout still exists.
            if let Err(error) = check_copy(&path, &self.project.join(".multiverse")) {
                fs::remove_file(&state)?;
                fs::rename(&path, &state)?;
                return Err(error);
            }
            Some(path)
        } else {
            None
        };
        let removed = (|| {
            let late = match &last {
                Some(last) => branchless_changes(&lane.path, last, true)?,
                None => {
                    let status = git(
                        &lane.path,
                        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
                        None,
                    )?;
                    status.split('\0').filter(|v| !v.is_empty()).any(|record| {
                        let path = record.get(3..).unwrap_or("");
                        path != ".multiverse" && !path.starts_with(".multiverse/")
                    })
                }
            };
            if late {
                return Err(WorktreeError::Refused(
                    "late checkout write; removal refused".into(),
                ));
            }
            let ignored = git(
                &lane.path,
                &[
                    "ls-files",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "-z",
                ],
                None,
            )?;
            if !allow_ignored
                && ignored
                    .split('\0')
                    .any(|p| !p.is_empty() && !regenerable_ignored(p, regenerable))
            {
                return Err(WorktreeError::Refused(
                    "late ignored write; removal refused".into(),
                ));
            }
            // The redirect itself is untracked even with a .multiverse/ ignore
            // rule, which matches directories only. All other changes refuse.
            git(
                &self.project,
                &["worktree", "remove", "--force", utf8_path(&lane.path)?],
                None,
            )
        })();
        if removed.is_err() {
            if let Some(path) = &retained {
                if fs::symlink_metadata(&state).is_ok_and(|m| m.file_type().is_symlink()) {
                    fs::remove_file(&state)?;
                    fs::rename(path, &state)?;
                }
            }
            removed?;
        }
        // Never delete quarantine here: an already open descriptor can still
        // write here after Git returns. Callers can surface this path for
        // later rescue; `prune_quarantine` is what eventually drops it, once
        // it is provably redundant or old enough that no such descriptor
        // could still be live. The one exception is a regenerable cache,
        // which no rescue ever saves: those go now, only once nothing can
        // put this copy back as the lane's state, and whether or not the
        // rescue succeeded. A cache that will not go is left for
        // `prune_quarantine`; the lane itself is already removed.
        if let Some(path) = &retained {
            self.restore_if_changed(lane, path, &snapshot)?;
            let rescued = self.rescue_state(path);
            if let Err(error) = drop_quarantined_caches(path) {
                eprintln!(
                    "warning: could not drop every regenerable cache from {}: {error}; \
                     kept until quarantine retention ends",
                    path.display()
                );
            }
            rescued?;
        }
        Ok(retained)
    }

    fn restore_if_changed(
        &self,
        lane: &Lane,
        retained: &Path,
        before: &StateSnapshot,
    ) -> Result<()> {
        if snapshot_state(retained)? == *before {
            return Ok(());
        }
        let restored = git(
            &self.project,
            &["worktree", "add", utf8_path(&lane.path)?, &lane.branch],
            None,
        );
        if let Err(error) = restored {
            return Err(WorktreeError::Refused(format!(
                "late state write retained at {}; checkout restoration failed: {error}",
                retained.display()
            )));
        }
        let state = lane.path.join(".multiverse");
        if state.try_exists()? {
            // A checkout may recreate committed roster/task files. Keep those
            // separately rather than overwriting either version of the state.
            fs::rename(&state, retained.with_extension("checkout-state"))?;
        }
        fs::rename(retained, state)?;
        Err(WorktreeError::Refused(
            "late state write detected; lane and state restored".into(),
        ))
    }

    /// Ancestry is the only authority for deleting a branch with `-d`.
    pub fn reclaim(&self, task: &str) -> Result<()> {
        let _lock = lock(&self.project)?;
        self.reclaim_locked(task)
    }

    fn check_reclaim(&self, task: &str) -> Result<()> {
        let branch = branch_name(task)?;
        let tip = self.tip(task)?;
        if self.registrations()?.values().any(|value| value == &branch) {
            return Err(WorktreeError::Refused("branch is checked out".into()));
        }
        if !ancestor(&self.project, &tip)? {
            return Err(WorktreeError::Refused(
                "branch is not merged into HEAD".into(),
            ));
        }
        Ok(())
    }

    fn reclaim_locked(&self, task: &str) -> Result<()> {
        self.check_reclaim(task)?;
        let branch = branch_name(task)?;
        // -d can consult branch upstream. Explicit ancestry above still gates it.
        git(&self.project, &["branch", "-d", "--", &branch], None)?;
        Ok(())
    }

    /// Reclaim recorded ancestors; archive authorized non-ancestors; keep
    /// everything else. A status file alone never authorizes an orphan sweep.
    /// An archive a crash left pending is settled first, and reported as
    /// archived when that finishes it.
    pub fn prune_orphans(&self, dry_run: bool) -> Result<Vec<BranchOutcome>> {
        let _lock = if dry_run {
            None
        } else {
            Some(lock(&self.project)?)
        };
        // Fetched once for the whole call, not once per task (card
        // `20261219-b-98a734`): every orphan's terminal-outcome check, its
        // `abandoned_before_dispatch` check, and any archive check's
        // retirement authority read this one ledger — nothing this loop
        // does appends to the routing log — and the candidate listing,
        // built the first time an archive check needs it, since reclaiming
        // or archiving a branch never touches a task directory.
        let ledger = self.task_ledger();
        let recorded = std::cell::OnceCell::new();
        let mut candidates = None;
        let mut authorized = |task: &str, tip: &str| -> Result<bool> {
            // `retirement_authorized`'s own first step, kept for its error.
            crate::log::routing_log_path_for_root(&self.project)?;
            let candidates = match &mut candidates {
                Some(candidates) => candidates,
                slot @ None => slot.insert(self.retirement_candidates()?),
            };
            let recorded = recorded.get_or_init(|| recorded_task_outcomes_in(&ledger.records));
            self.retirement_authorized_with(task, tip, recorded, candidates)
        };
        let mut outcomes = self.settle_pending_archives(dry_run)?;
        for task in self.orphan_branches()? {
            if !ledger.has_terminal_outcome(&task)
                && !self
                    .abandoned_before_dispatch(&task, None, &ledger)
                    .unwrap_or(false)
            {
                outcomes.push(BranchOutcome::Kept {
                    reason: format!("no recorded outcome for {task}"),
                    task,
                });
                continue;
            }
            let reclaim = if dry_run {
                self.check_reclaim(&task)
            } else {
                self.reclaim_locked(&task)
            };
            if reclaim.is_ok() {
                outcomes.push(BranchOutcome::Reclaimed { task });
                continue;
            }
            let archive = if dry_run {
                self.tip(&task).and_then(|tip| {
                    self.check_archive(&task, &tip, || authorized(&task, &tip))?;
                    Ok(tip)
                })
            } else {
                self.archive_locked_with(&task, |tip| authorized(&task, tip))
            };
            outcomes.push(match archive {
                Ok(tip) => BranchOutcome::Archived { task, tip },
                Err(error) => BranchOutcome::Kept {
                    task,
                    reason: format!("{error} (no archive ref was written)"),
                },
            });
        }
        Ok(outcomes)
    }

    /// Sweeps `.multiverse/worktree-state/`'s own quarantine copies — each
    /// one `remove_lane` left behind as the one case it never deletes
    /// outright (card `20261106-b-3d2774`; see `remove_lane`'s own "never
    /// delete quarantine" comment). A copy is dropped once
    /// `quarantine_is_redundant` proves every file it holds is already
    /// saved, byte-identical, under this project's own live `.multiverse/`
    /// — regardless of the copy's age — or, failing that proof, once
    /// `WORKTREE_STATE_RETENTION` has passed since its own newest write
    /// *and* a rescue of it — the same `check_copy`/`copy_without_overwrite`
    /// a direct `rescue()` call would run — does not conflict with anything
    /// already there. That second clause is what keeps a crash inside
    /// `remove_lane`, between its own rename into quarantine and the
    /// redirect symlink right after it, from ever losing the copy: nothing
    /// had rescued it before the crash, so it is not yet redundant, but it
    /// is still rescued here, before retention age could otherwise excuse
    /// deleting the only copy of it. A copy whose rescue would conflict — a
    /// genuine byte mismatch against something already rescued under the
    /// same name — is kept rather than destroyed; task state with no
    /// rescued copy is never deleted. Neither guard fires early: a copy
    /// that is neither provably redundant nor past retention is always
    /// kept. Nor is a copy past retention while it holds a git repository
    /// with work, or a file no rescue ever copies (one named `input` or
    /// `worktrees`, or below such a folder) that the project's own
    /// `.multiverse/` does not hold; [`QuarantineOutcome::Kept`] names it.
    /// `dry_run` reports what each copy would become without removing,
    /// rescuing, or writing anything, or taking the worktree lock, matching
    /// `prune_orphans`'s own preview behavior; a real run takes the lock once
    /// for the whole sweep. `remove_lane` has already
    /// dropped a copy's regenerable caches (`drop_quarantined_caches`), so
    /// both rules here are about everything else.
    pub fn prune_quarantine(&self, dry_run: bool) -> Result<Vec<QuarantineOutcome>> {
        self.prune_quarantine_only(None, dry_run)
    }

    /// [`Self::prune_quarantine`] over the copies of the lanes `only` names,
    /// or over every copy for `None`. A copy of any other lane is neither
    /// read nor returned.
    pub fn prune_quarantine_only(
        &self,
        only: Option<&[String]>,
        dry_run: bool,
    ) -> Result<Vec<QuarantineOutcome>> {
        let _lock = if dry_run {
            None
        } else {
            Some(lock(&self.project)?)
        };
        let root = guarded_path(&self.project, Path::new(".multiverse/worktree-state"), true)?;
        let entries = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut copies = entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<Vec<_>>>()?;
        copies.sort();
        let project_state = self.project.join(".multiverse");
        let cutoff = SystemTime::now() - WORKTREE_STATE_RETENTION;
        let mut outcomes = Vec::new();
        for path in copies {
            let is_copy = fs::symlink_metadata(&path)
                .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
            if !is_copy {
                continue;
            }
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if only.is_some_and(|tasks| !tasks.iter().any(|task| is_quarantine_of(&name, task))) {
                continue;
            }
            let bytes = deep_prune_size(&path);
            let mut holds = None;
            let reason = if quarantine_is_redundant(&path, &project_state)? {
                Some(QuarantineReason::Redundant)
            } else if deep_prune_newest_mtime(&path).is_some_and(|mtime| mtime < cutoff) {
                // Not provably redundant, but old enough to otherwise drop:
                // rescue it first, so what this copy alone holds — whether
                // from a late write or from a `remove_lane` crash that never
                // reached its own `rescue_state` call — lands in the
                // project's own live state before the copy itself goes. A
                // genuine conflict there (`check_copy`/`copy_without_overwrite`
                // both refuse one the same way `rescue()` does) keeps this
                // copy instead of deleting task state no rescue ever saved.
                holds = nested_work(&self.project, &path)
                    .or_else(|| unsaved_excluded_reason(&path, &project_state));
                let rescued = holds.is_none()
                    && if dry_run {
                        check_copy(&path, &project_state).is_ok()
                    } else {
                        copy_without_overwrite(&path, &project_state).is_ok()
                    };
                rescued.then_some(QuarantineReason::RetentionExpired)
            } else {
                None
            };
            outcomes.push(match reason {
                None => QuarantineOutcome::Kept { name, bytes, holds },
                Some(reason) if dry_run => QuarantineOutcome::WouldRemove {
                    name,
                    reason,
                    bytes,
                },
                Some(reason) => {
                    deep_prune_remove(&path, &root)?;
                    QuarantineOutcome::Removed {
                        name,
                        reason,
                        bytes,
                    }
                }
            });
        }
        Ok(outcomes)
    }

    /// Removes `.multiverse/evidence/<task>-failed-to-start.txt` captures
    /// older than `FAILED_START_EVIDENCE_RETENTION`. A capture stays at any
    /// age while an entry in `breakers` names it, or while the routing log
    /// has no outcome for its task: `sweep` still reads that one to
    /// re-deliver a brief. Breaker entries are matched by file name alone, so
    /// a project reached through another path cannot hide a match. Every
    /// other file in the directory is left alone, `<task>-secrets.txt`
    /// included. Run it after [`Self::prune_quarantine`], which compares
    /// quarantined copies with these files. `dry_run` only reports.
    pub fn prune_failed_start_evidence(
        &self,
        breakers: &BreakerMap,
        dry_run: bool,
        out: &mut impl Write,
    ) -> Result<()> {
        let Ok(root) = guarded_path(&self.project, Path::new(".multiverse/evidence"), false) else {
            return Ok(());
        };
        let _lock = if dry_run {
            None
        } else {
            Some(lock(&self.project)?)
        };
        let cutoff = SystemTime::now() - FAILED_START_EVIDENCE_RETENTION;
        let named: BTreeSet<_> = breakers
            .values()
            .filter_map(|entry| Path::new(entry.evidence_path.as_deref()?).file_name())
            .collect();
        let records = deep_prune_records(&self.project);
        let mut cleanup = DeepPrune {
            project: &self.project,
            dry_run,
            out,
            bytes: 0,
            removed: 0,
        };
        for path in deep_prune_entries(&root)? {
            let name = path.file_name().unwrap_or_default();
            let Some(task) = name
                .to_str()
                .and_then(|name| name.strip_suffix(FAILED_START_EVIDENCE_SUFFIX))
            else {
                continue;
            };
            let expired = fs::symlink_metadata(&path).is_ok_and(|meta| {
                meta.is_file() && meta.modified().is_ok_and(|modified| modified < cutoff)
            });
            if !expired {
                continue;
            }
            let kept = if named.contains(name) {
                "named by a breaker entry"
            } else if !deep_prune_recorded(task, &records) {
                "task has no recorded outcome"
            } else {
                cleanup.remove(&path, &self.project, "")?;
                continue;
            };
            writeln!(cleanup.out, "  deep kept {} — {kept}", path.display())?;
        }
        let (action, suffix) = if dry_run {
            ("would free", " — nothing was changed")
        } else {
            ("freed", "")
        };
        writeln!(
            cleanup.out,
            "\nevidence cleanup: {action} {} bytes in {} path(s){suffix}",
            cleanup.bytes, cleanup.removed
        )?;
        Ok(())
    }

    /// Every full workspace hash dir under the shared build root whose own
    /// build evidence names only workspace roots that no longer exist on
    /// disk (see `OrphanVerdict::orphaned`) — card `20261115-b-673528`'s own
    /// global sweep, run independently of `prune_with_ignored`'s per-lane
    /// one: a hash dir here need not belong to any lane this project's own
    /// `lanes()` still lists, so it also reclaims a worktree removed
    /// outside `--prune` entirely, or one this project never tracked at
    /// all. A lane `prune_with_ignored` already removed earlier in this
    /// same `--prune` invocation counts too: its workspace root is gone
    /// from disk by the time this sweep's own fresh `fs::exists` check
    /// runs (see `names_an_existing_workspace`), the same as any other
    /// vanished workspace, so one real `--prune --yes` call frees the
    /// build dirs of the lanes it just finished removing rather than
    /// needing a second run. `[]` when this workspace has no shared
    /// build-dir namespacing configured (see `shared_build_root`).
    /// `dry_run` measures bytes without deleting anything, sizing one
    /// whole-sweep `BuildDirScanBudget` off the full candidate count and
    /// deciding each candidate off its own fresh `PerDirFileBudget` plus a
    /// per-dir time floor (`BuildDirScanBudget::ensure_dir_slice`) — see
    /// both types' own doc comments for why a single shared budget across
    /// every hash dir (card `20261116-b-891676` for files,
    /// `20261122-b-40b12b` for wall-clock) let big dirs sorted first
    /// starve the small vanished ones after them.
    pub fn prune_orphaned_build_dirs(&self, dry_run: bool) -> Result<Vec<OrphanedBuildDir>> {
        self.prune_orphaned_build_dirs_skipping(dry_run, &[])
    }

    /// [`Self::prune_orphaned_build_dirs`], passing over every hash dir in
    /// `skip` untouched and unreported: the `PruneOutcome::build_dir` of
    /// each lane this same run already reported (card
    /// `20261119-b-c3f9f5`). A measure-only pass removes a lane but leaves
    /// its build-dir in place, now naming only a vanished workspace root,
    /// so without this the sweep reported those same bytes a second time.
    pub fn prune_orphaned_build_dirs_skipping(
        &self,
        dry_run: bool,
        skip: &[PathBuf],
    ) -> Result<Vec<OrphanedBuildDir>> {
        self.prune_orphaned_build_dirs_within(
            dry_run,
            skip,
            BuildDirScanBudget::for_candidates,
            &mut free_orphaned_build_dir,
            &mut |_| {},
        )
    }

    /// [`Self::prune_orphaned_build_dirs_skipping`] with the generic
    /// sweep's whole-scan budget sized by `scan_budget`, each proven
    /// orphan measured and freed by `free`, and `after_candidate` run on
    /// the budget after each generic candidate's per-dir slice is granted
    /// — seams for tests to stand in a slow multi-GB delete, a deadline
    /// that runs out partway (card `20261122-b-a5e62d`), or a whole-scan
    /// budget that is already spent (card `20261122-b-40b12b`).
    ///
    /// Every generic candidate this returns no line for was decided not
    /// orphaned. `free` runs off the scan's clock (see
    /// `BuildDirScanBudget::paused`), so a real run reaches the same
    /// candidates its dry run did. Each candidate gets its own time floor
    /// (`BuildDirScanBudget::ensure_dir_slice`) before it is scanned, so
    /// an earlier dir can only cut itself short. A candidate the deadline
    /// still cuts off is returned as kept with `ORPHAN_SCAN_OUT_OF_TIME`,
    /// never dropped without a line.
    fn prune_orphaned_build_dirs_within(
        &self,
        dry_run: bool,
        skip: &[PathBuf],
        scan_budget: fn(usize) -> BuildDirScanBudget,
        free: &mut dyn FnMut(&Path, PathBuf, bool) -> Option<OrphanedBuildDir>,
        after_candidate: &mut dyn FnMut(&mut BuildDirScanBudget),
    ) -> Result<Vec<OrphanedBuildDir>> {
        let Some(shared_root) = shared_build_root(&self.project) else {
            return Ok(Vec::new());
        };
        let _lock = if dry_run {
            None
        } else {
            Some(lock(&self.project)?)
        };
        let cargo_home = cargo_cache_home();
        let mut outcomes = Vec::new();
        let mut handled = skip.to_vec();
        for dir in self.vanished_lane_build_dirs(&shared_root, cargo_home.as_deref(), skip) {
            handled.push(dir.clone());
            if let Some(outcome) = free(&shared_root, dir, dry_run) {
                outcomes.push(outcome);
            }
        }
        let mut candidates = hash_dir_candidates(&shared_root);
        candidates.retain(|candidate| !listed_existing_path(&handled, candidate));
        let mut budget = scan_budget(candidates.len());
        for candidate in candidates {
            budget.ensure_dir_slice();
            after_candidate(&mut budget);
            if budget.exhausted() {
                outcomes.push(OrphanedBuildDir {
                    path: candidate,
                    bytes: 0,
                    kept: Some(ORPHAN_SCAN_OUT_OF_TIME.into()),
                });
                continue;
            }
            let mut per_dir = PerDirFileBudget::new();
            let verdict = hash_dir_orphan_verdict(
                &candidate,
                cargo_home.as_deref(),
                Some(&shared_root),
                &mut budget,
                &mut per_dir,
            );
            if verdict.orphaned() {
                if let Some(outcome) = budget.paused(|| free(&shared_root, candidate, dry_run)) {
                    outcomes.push(outcome);
                }
            } else if verdict.cut_short && budget.exhausted() {
                outcomes.push(OrphanedBuildDir {
                    path: candidate,
                    bytes: 0,
                    kept: Some(ORPHAN_SCAN_OUT_OF_TIME.into()),
                });
            }
        }
        Ok(outcomes)
    }

    /// Card `20261119-b-4ec912`: the `computed_hash_dir` of every lane this
    /// project's routing log records a task for whose worktree path no
    /// longer exists — a lane an earlier run removed, or one removed
    /// outside `--prune` — that `hash_dir_names_only_lane` proves held that
    /// vanished lane's build and nothing else's. The generic sweep below
    /// can never free these: a lane is nested inside the main checkout,
    /// whose own `Cargo.toml` and member sources keep the lane's relative
    /// sources reading as possibly live (`workspace_root_may_survive`).
    /// Identity here comes from the hash instead, so that rule is not
    /// loosened for any dir this does not compute. Never `skip`, never the
    /// main checkout's own computed dir, never a task id `validate_id`
    /// refuses (it becomes a path component).
    fn vanished_lane_build_dirs(
        &self,
        shared_root: &Path,
        cargo_home: Option<&Path>,
        skip: &[PathBuf],
    ) -> Vec<PathBuf> {
        let tasks: BTreeSet<String> = self
            .task_records()
            .iter()
            .filter_map(|record| record.parse().ok()?.fields.get("task").cloned())
            .filter(|task| validate_id(task).is_ok())
            .collect();
        let main_dir = computed_hash_dir(shared_root, &self.project);
        let worktrees = self.project.join(".multiverse/worktrees");
        let mut candidates = Vec::new();
        for task in tasks {
            let lane_path = worktrees.join(&task);
            match fs::symlink_metadata(&lane_path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => continue,
            }
            let dir = computed_hash_dir(shared_root, &lane_path);
            if dir == main_dir || listed_existing_path(skip, &dir) {
                continue;
            }
            if fs::symlink_metadata(&dir).is_ok_and(|info| info.is_dir()) {
                candidates.push((lane_path, dir));
            }
        }
        let mut budget = BuildDirScanBudget::for_complete_reads(candidates.len());
        candidates
            .into_iter()
            .filter(|(lane_path, dir)| {
                hash_dir_names_only_lane(dir, lane_path, cargo_home, shared_root, &mut budget)
            })
            .map(|(_, dir)| dir)
            .collect()
    }

    /// Every `multiverse/<task>` branch this project's git has, that is
    /// not currently checked out in any registered worktree — a lane
    /// whose directory on disk was removed (or never recreated) while its
    /// branch was left behind. [`Self::prune_orphans`] is what decides
    /// whether each one gets reclaimed or archived; this only lists the
    /// candidates.
    pub fn orphan_branches(&self) -> Result<Vec<String>> {
        let checked = self.registrations()?;
        let output = git(
            &self.project,
            &[
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/multiverse/",
            ],
            None,
        )?;
        Ok(output
            .lines()
            .filter(|branch| !checked.values().any(|b| b == branch))
            .filter_map(|branch| branch.strip_prefix("multiverse/"))
            .filter(|task| validate_id(task).is_ok())
            .map(str::to_owned)
            .collect())
    }

    /// Archive, never delete, a patch-equivalent or explicitly retired orphan.
    /// Move the branch to a pending ref before checking for a racing checkout;
    /// finalize only while the branch name is still absent. Every ref move is
    /// compare-and-swap, and a failed finalization retains the pending tip.
    pub fn archive(&self, task: &str) -> Result<String> {
        let _lock = lock(&self.project)?;
        self.archive_locked(task)
    }

    /// `authorized` answers [`Self::retirement_authorized`]'s question for
    /// `task` at `tip` — asked only once neither an existing archive ref nor
    /// patch-id already authorizes the archive. `prune_orphans` answers it
    /// from one ledger and candidate listing shared across every orphan
    /// (card `20261219-b-98a734`) instead of one fetch per orphan.
    fn check_archive(
        &self,
        task: &str,
        tip: &str,
        authorized: impl FnOnce() -> Result<bool>,
    ) -> Result<()> {
        let branch = branch_name(task)?;
        if self.registrations()?.values().any(|value| value == &branch)
            || self.lane(task, true)?.path.exists()
        {
            return Err(WorktreeError::Refused(
                "remove the lane before archiving its branch".into(),
            ));
        }
        if self.existing_archive(task, tip)?.is_none() && !self.patch_landed(tip)? && !authorized()?
        {
            return Err(WorktreeError::Refused(
                "no patch-id or completed assessment retirement authority".into(),
            ));
        }
        Ok(())
    }

    /// `refs/multiverse/archive/<task>`'s current commit when it already
    /// holds exactly `tip` — itself archive authority (card
    /// `20261122-b-5815c2`): retiring a branch whose tip that ref already
    /// preserves loses nothing — or `None` when there is no such ref. A ref
    /// at any other commit refuses, naming both: `task` was reused for a
    /// second lane, and the first archive must not be overwritten.
    fn existing_archive(&self, task: &str, tip: &str) -> Result<Option<String>> {
        let branch = branch_name(task)?;
        let reference = format!("refs/multiverse/archive/{task}");
        let existing = git_output(
            &self.project,
            &["rev-parse", "--verify", "--quiet", &reference],
            None,
        )?;
        if !existing.status.success() {
            return Ok(None);
        }
        let sha = String::from_utf8_lossy(&existing.stdout).trim().to_owned();
        if sha != tip {
            return Err(WorktreeError::Refused(format!(
                "{reference} already holds {}, a different commit than {branch}'s tip {}: \
                 {task} was reused for a second lane. Refusing to overwrite the first archive.",
                &sha[..12],
                &tip[..12]
            )));
        }
        Ok(Some(sha))
    }

    fn archive_locked(&self, task: &str) -> Result<String> {
        self.archive_locked_with(task, |tip| self.retirement_authorized(task, tip))
    }

    /// [`Self::archive_locked`], with `authorized` answering
    /// [`Self::check_archive`]'s retirement-authority question for this
    /// branch's tip.
    fn archive_locked_with(
        &self,
        task: &str,
        authorized: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<String> {
        let branch = branch_name(task)?;
        let tip = self.tip(task)?;
        self.check_archive(task, &tip, || authorized(&tip))?;
        let pending = format!("refs/multiverse/archive-pending/{task}");
        let zero = "0".repeat(tip.len());
        let old = self
            .existing_archive(task, &tip)?
            .unwrap_or_else(|| zero.clone());
        let transaction = format!(
            "start\ncreate {pending} {tip}\ndelete refs/heads/{branch} {tip}\nprepare\ncommit\n"
        );
        git(
            &self.project,
            &["update-ref", "--stdin"],
            Some(&transaction),
        )?;
        // If inspection fails, restore rather than guessing that no checkout
        // raced with the move. CAS preserves a concurrently recreated branch.
        if !self
            .registrations()
            .is_ok_and(|checked| !checked.values().any(|b| b == &branch))
        {
            self.restore_pending_branch(task, &tip)?;
            return Err(WorktreeError::Refused(
                "checkout raced with archive; branch restored".into(),
            ));
        }
        self.finish_archive(task, &tip, &old)?;
        Ok(tip)
    }

    fn finish_archive(&self, task: &str, tip: &str, old: &str) -> Result<()> {
        let branch = branch_name(task)?;
        let reference = format!("refs/multiverse/archive/{task}");
        let pending = format!("refs/multiverse/archive-pending/{task}");
        let zero = "0".repeat(tip.len());
        // One atomic `update-ref` transaction, each line itself a
        // compare-and-swap against the old value it names: `verify`
        // refuses the whole transaction if the branch name has been
        // recreated since `archive_locked` last checked; `update` only
        // moves the archive ref if it still holds what this call read
        // before (`old`), so a concurrent archive of the same task cannot
        // be silently overwritten; `delete` only removes the pending ref
        // if it still points at `tip`, the exact value this call itself
        // wrote it to.
        let transaction = format!(
            "start\nverify refs/heads/{branch} {zero}\nupdate {reference} {tip} {old}\n\
             delete {pending} {tip}\nprepare\ncommit\n"
        );
        git(
            &self.project,
            &["update-ref", "--stdin"],
            Some(&transaction),
        )?;
        Ok(())
    }

    /// Moves `task`'s pending ref back to its branch, compare-and-swap on
    /// both: an existing branch, or a pending ref no longer at `tip`,
    /// refuses the whole transaction.
    fn restore_pending_branch(&self, task: &str, tip: &str) -> Result<()> {
        let branch = branch_name(task)?;
        let pending = format!("refs/multiverse/archive-pending/{task}");
        let transaction = format!(
            "start\ncreate refs/heads/{branch} {tip}\ndelete {pending} {tip}\nprepare\ncommit\n"
        );
        git(
            &self.project,
            &["update-ref", "--stdin"],
            Some(&transaction),
        )?;
        Ok(())
    }

    /// Every `refs/multiverse/archive-pending/<task>` and its commit. Read
    /// under the worktree lock, each is one a dead process, or a failed
    /// [`Self::finish_archive`], left behind.
    fn pending_archives(&self) -> Result<Vec<(String, String)>> {
        let mut pending = self.task_refs("refs/multiverse/archive-pending/")?;
        pending.retain(|(task, _)| validate_id(task).is_ok());
        Ok(pending)
    }

    /// What settles `task`'s pending ref at `tip`. The archive's authority
    /// was already checked before that ref was written
    /// ([`Self::archive_locked_with`]), so it is not asked again here.
    fn pending_archive_step(&self, task: &str, tip: &str) -> Result<PendingArchiveStep> {
        let branch = branch_name(task)?;
        if self.owner_branch_exists(&branch)? {
            let current = self.tip(task)?;
            let contains = git_output(
                &self.project,
                &["merge-base", "--is-ancestor", tip, &current],
                None,
            )?;
            return Ok(if contains.status.success() {
                PendingArchiveStep::Drop { current }
            } else {
                PendingArchiveStep::Keep
            });
        }
        if self.registrations()?.values().any(|value| value == &branch) {
            return Ok(PendingArchiveStep::RestoreBranch);
        }
        match self.existing_archive(task, tip) {
            Ok(old) => Ok(PendingArchiveStep::Finish {
                old: old.unwrap_or_else(|| "0".repeat(tip.len())),
            }),
            // The archive ref holds another commit, which is never
            // overwritten.
            Err(WorktreeError::Refused(_)) => Ok(PendingArchiveStep::RestoreBranch),
            Err(error) => Err(error),
        }
    }

    /// Finishes or undoes the archive `task`'s pending ref at `tip` was
    /// part of. True when the archive ref now holds `tip`. The caller holds
    /// the worktree lock.
    fn settle_pending_archive(&self, task: &str, tip: &str) -> Result<bool> {
        match self.pending_archive_step(task, tip)? {
            PendingArchiveStep::Finish { old } => {
                self.finish_archive(task, tip, &old)?;
                Ok(true)
            }
            PendingArchiveStep::RestoreBranch => {
                self.restore_pending_branch(task, tip)?;
                Ok(false)
            }
            PendingArchiveStep::Drop { current } => {
                let branch = branch_name(task)?;
                let transaction = format!(
                    "start\nverify refs/heads/{branch} {current}\n\
                     delete refs/multiverse/archive-pending/{task} {tip}\nprepare\ncommit\n"
                );
                git(
                    &self.project,
                    &["update-ref", "--stdin"],
                    Some(&transaction),
                )?;
                Ok(false)
            }
            PendingArchiveStep::Keep => Ok(false),
        }
    }

    /// [`Self::prune_orphans`]'s first step: settles every pending archive
    /// and reports each one finished. One that fails is reported as kept,
    /// and never stops the others. `dry_run` reports what would be finished
    /// and writes nothing.
    fn settle_pending_archives(&self, dry_run: bool) -> Result<Vec<BranchOutcome>> {
        let mut outcomes = Vec::new();
        for (task, tip) in self.pending_archives()? {
            let finished = if dry_run {
                self.pending_archive_step(&task, &tip)
                    .map(|step| matches!(step, PendingArchiveStep::Finish { .. }))
            } else {
                self.settle_pending_archive(&task, &tip)
            };
            match finished {
                Ok(true) => outcomes.push(BranchOutcome::Archived { task, tip }),
                Ok(false) => {}
                Err(error) => outcomes.push(BranchOutcome::Kept {
                    reason: format!(
                        "{error} (its commits are safe at refs/multiverse/archive-pending/{task})"
                    ),
                    task,
                }),
            }
        }
        Ok(outcomes)
    }

    /// The lane pass's share of the same recovery: a lane whose branch a
    /// crash left pending gets it back before that lane is judged, rather
    /// than reading as branchless. Archives that can be finished, and any
    /// failure here, are left to [`Self::prune_orphans`], which reports
    /// them. `only` leaves every lane it does not name alone.
    fn restore_unfinishable_pending_archives(&self, only: Option<&[String]>) -> Result<()> {
        for (task, tip) in self.pending_archives()? {
            if only.is_some_and(|names| !names.contains(&task)) {
                continue;
            }
            if matches!(
                self.pending_archive_step(&task, &tip),
                Ok(PendingArchiveStep::RestoreBranch)
            ) {
                let _ = self.restore_pending_branch(&task, &tip);
            }
        }
        Ok(())
    }

    /// Whether `tip`'s own change already landed on `HEAD` by content, not
    /// just by history — the check that lets a branch get archived (never
    /// deleted outright) even after its commits were rebased, squashed, or
    /// cherry-picked onto `HEAD` under a different sha, where a plain
    /// ancestry check (`ancestor`) would wrongly say "not merged" and
    /// refuse. `git cherry HEAD tip` compares each of `tip`'s own commits'
    /// patch-ids against `HEAD`'s history: a `+` line means at least one
    /// commit's patch has no equivalent anywhere on `HEAD`, so this is
    /// genuinely unlanded; a `-` line (and no `+`) means every commit found
    /// a patch-equivalent already on `HEAD`.
    fn patch_landed(&self, tip: &str) -> Result<bool> {
        let output = git(&self.project, &["cherry", "HEAD", tip], None)?;
        if output.lines().any(|line| line.starts_with('+')) {
            return Ok(false);
        }
        if output.lines().any(|line| line.starts_with('-')) {
            return Ok(true);
        }
        // `cherry` prints nothing when `tip` has no commits unique to it at
        // all (e.g. `tip` IS an ancestor of `HEAD`, or it is a no-op/empty
        // commit with nothing to compare) — fall back to a plain ancestry
        // check, then to a content-equal-tree check, rather than reading
        // silence as "not landed".
        if ancestor(&self.project, tip)? {
            return Ok(true);
        }
        Ok(git(&self.project, &["diff", "--name-only", "HEAD", tip], None)?.is_empty())
    }

    /// Every candidate authorizing task name this project currently knows
    /// about, paired with the `.multiverse/tasks` directory to read it
    /// from — the project's own copy when it has one, else the one lane
    /// (if any) still holding that task's own, not-yet-rescued
    /// `.multiverse/tasks/<name>` directory. Mirrors the project-then-lane
    /// fallback [`terminal_statuses`](Self::terminal_statuses)/
    /// [`occupant_status_text`] already use: an assessment's own `retire`
    /// sidecar lives in *its own* lane's task directory until that lane is
    /// pruned, same as its `result.md`/`status` — never copied to the
    /// project until rescue runs. Without this fallback, a dry-run preview
    /// (which never actually rescues anything) can never see an
    /// authorizing task's retirement artifacts that a same-batch real run
    /// would find, because that run rescues the authorizing task's own
    /// lane first — exactly the "model the rescue step in the preview"
    /// gap card `20261110-b-d3ba4f` names.
    ///
    /// Unfiltered: every lane's own task may itself be a candidate here, so
    /// a caller excludes its own task by name at use time
    /// ([`Self::retirement_authorized_with`]) rather than this listing
    /// recomputing itself once per excluded task — `prune_with_ignored`'s
    /// per-lane loop shares one listing across every lane this way instead
    /// of re-walking the project's and every lane's `.multiverse/tasks`
    /// directory for each one.
    fn retirement_candidates(&self) -> Result<RetirementCandidates> {
        let mut candidates: BTreeMap<String, PathBuf> = BTreeMap::new();
        let project_tasks = guarded_path(&self.project, Path::new(".multiverse/tasks"), true)?;
        if let Ok(entries) = fs::read_dir(&project_tasks) {
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if validate_id(&name).is_err() || !entry.file_type()?.is_dir() {
                    continue;
                }
                candidates.insert(name, project_tasks.clone());
            }
        }
        let mut lanes = Vec::new();
        for lane in self.lanes()? {
            let lane_tasks = guarded_path(&lane.path, Path::new(".multiverse/tasks"), true)?;
            let Ok(entries) = fs::read_dir(&lane_tasks) else {
                continue;
            };
            let mut names = BTreeSet::new();
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if validate_id(&name).is_err() || !entry.file_type()?.is_dir() {
                    continue;
                }
                candidates
                    .entry(name.clone())
                    .or_insert_with(|| lane_tasks.clone());
                names.insert(name);
            }
            lanes.push((lane.path, lane_tasks, names));
        }
        Ok(RetirementCandidates { candidates, lanes })
    }

    /// Brings `listing` up to date after `lane` was removed — its state
    /// already rescued into the project's own `.multiverse/` — giving what
    /// a fresh [`Self::retirement_candidates`] would now list without
    /// re-walking the project's and every remaining lane's task directory
    /// (card `20261219-b-98a734`: that re-walk after every real removal made
    /// `prune` O(removed lanes × tasks)). Only the removed lane's own task
    /// names can change source: each now resolves to the project's copy
    /// when the rescue left one, else to the first remaining lane (in
    /// `lanes()` order) still holding it, else drops out. A task directory
    /// written into the lane after this pass first listed it is not picked
    /// up — the pass's one listing already could not see it.
    fn retirement_candidates_after_removal(
        &self,
        listing: &mut RetirementCandidates,
        lane: &Lane,
    ) -> Result<()> {
        let Some(at) = listing
            .lanes
            .iter()
            .position(|(path, ..)| path == &lane.path)
        else {
            return Ok(());
        };
        let (_, _, names) = listing.lanes.remove(at);
        let project_tasks = guarded_path(&self.project, Path::new(".multiverse/tasks"), true)?;
        for name in names {
            if listing.candidates.get(&name) == Some(&project_tasks) {
                continue;
            }
            let rescued = match fs::symlink_metadata(project_tasks.join(&name)) {
                Ok(meta) => meta.is_dir(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            let source = if rescued {
                Some(project_tasks.clone())
            } else {
                listing
                    .lanes
                    .iter()
                    .find(|(_, _, held)| held.contains(&name))
                    .map(|(_, lane_tasks, _)| lane_tasks.clone())
            };
            match source {
                Some(source) => {
                    listing.candidates.insert(name, source);
                }
                None => {
                    listing.candidates.remove(&name);
                }
            }
        }
        Ok(())
    }

    /// Single-task convenience wrapper: fetches its own ledger scan and
    /// candidate listing, for callers outside `prune_with_ignored`'s
    /// per-lane loop (`check_archive`, and this module's own tests) where
    /// there is only ever one task to check and sharing a cache across
    /// calls would not save anything.
    fn retirement_authorized(&self, task: &str, tip: &str) -> Result<bool> {
        let log_path = crate::log::routing_log_path_for_root(&self.project)?;
        let recorded = recorded_task_outcomes(&log_path);
        let candidates = self.retirement_candidates()?;
        self.retirement_authorized_with(task, tip, &recorded, &candidates)
    }

    /// [`Self::retirement_authorized`]'s own logic, run against a ledger
    /// scan and candidate listing the caller already fetched — see
    /// `prune_with_ignored`'s `recorded_outcomes`/`retirement_candidates`,
    /// shared across every lane in one pass instead of one fetch per lane.
    fn retirement_authorized_with(
        &self,
        task: &str,
        tip: &str,
        recorded: &BTreeMap<String, TaskOutcome>,
        candidates: &RetirementCandidates,
    ) -> Result<bool> {
        let target_time = git(&self.project, &["show", "-s", "--format=%ct", tip], None)?
            .trim()
            .parse::<u64>()
            .map_err(|_| WorktreeError::Refused("invalid commit time".into()))?;
        for (name, tasks_root) in &candidates.candidates {
            if name == task {
                continue;
            }
            // Python requires `role`/`status` from `routing.log`'s own
            // dispatch/result records, never the task-id spelling or the
            // task directory's own (unrecorded) status file — an
            // authorizing task's `done` must have actually been logged
            // (`critic-history-compat.md` finding 8).
            let Some(outcome) = recorded.get(name) else {
                continue;
            };
            if !matches!(
                outcome.role.as_str(),
                "explorer" | "oracle" | "scout" | "seer"
            ) {
                continue;
            }
            if outcome.result_status.as_deref() != Some("done") {
                continue;
            }
            let result = match read_regular(tasks_root, &Path::new(name).join("result.md")) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if result.trim().is_empty() {
                continue;
            }
            let retire = match read_regular(tasks_root, &Path::new(name).join("retire")) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if fs::metadata(tasks_root.join(name).join("retire"))?
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                <= target_time
            {
                continue;
            }
            for line in retire.lines() {
                let parts: Vec<_> = line.split_whitespace().collect();
                if parts.len() == 2
                    && parts[0].trim_start_matches("multiverse/") == task
                    && parts[1] == tip
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Every task currently archived under `refs/multiverse/archive/` —
    /// each one's task id paired with the commit sha its branch pointed
    /// at when [`Self::archive`] moved it there. [`Self::restore`] is
    /// what turns one of these back into a live branch.
    pub fn archived(&self) -> Result<Vec<(String, String)>> {
        self.task_refs("refs/multiverse/archive/")
    }

    /// Every ref directly under `prefix`, as its task id and commit.
    fn task_refs(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let output = git(
            &self.project,
            &["for-each-ref", "--format=%(refname) %(objectname)", prefix],
            None,
        )?;
        Ok(output
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter_map(|(r, sha)| {
                r.strip_prefix(prefix)
                    .map(|id| (id.to_owned(), sha.to_owned()))
            })
            .collect())
    }

    /// The commit `reference` names, or `None` when there is no such ref.
    fn ref_commit(&self, reference: &str) -> Result<Option<String>> {
        let output = git_output(
            &self.project,
            &["rev-parse", "--verify", "--quiet", reference],
            None,
        )?;
        Ok(output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
    }

    /// Restore only the branch. The archive remains, and no checkout is made.
    /// An existing branch is never overwritten; if it does not contain the
    /// archived tip, explain the checkout/archive race and name the saved ref.
    /// An archive a crash left pending is settled first, so its branch
    /// comes back the same way.
    pub fn restore(&self, task: &str) -> Result<String> {
        let branch = branch_name(task)?;
        let head = format!("refs/heads/{branch}");
        let pending = format!("refs/multiverse/archive-pending/{task}");
        let mut reference = format!("refs/multiverse/archive/{task}");
        let existing = self.ref_commit(&head)?;
        let mut archived = self.ref_commit(&reference)?;
        if let Some(saved) = self.ref_commit(&pending)? {
            if existing.is_none() {
                let _lock = lock(&self.project)?;
                // Read again now that no live archive can be between its
                // two steps.
                if let Some(tip) = self.ref_commit(&pending)? {
                    self.settle_pending_archive(task, &tip)?;
                }
                if let Some(tip) = self.ref_commit(&head)? {
                    return Ok(tip);
                }
                archived = self.ref_commit(&reference)?;
            } else if archived.is_none() {
                reference = pending;
                archived = Some(saved);
            }
        }
        if existing.is_some() {
            if let Some(sha) = archived {
                let contains = git_output(
                    &self.project,
                    &["merge-base", "--is-ancestor", &sha, &branch],
                    None,
                )?;
                if !contains.status.success() {
                    return Err(WorktreeError::Refused(format!(
                        "{branch} already exists but does NOT contain the archived \
                         commit {} — it was recreated at an unrelated root, \
                         which is what happens when a worktree still had the branch \
                         checked out at archive time and someone committed after. \
                         Nothing is lost: the archived tip is reachable at {reference}. \
                         Inspect it with `git log {reference}`, or check it out under a \
                         name of your choosing with `git branch <new-name> {reference}`. \
                         Refusing rather than overwriting {branch}, whose commits \
                         are someone's real work.",
                        &sha[..12]
                    )));
                }
            }
            return Err(WorktreeError::Refused(format!("{branch} already exists")));
        }
        let Some(tip) = archived else {
            return Err(WorktreeError::Refused(format!(
                "no archive ref for {task} ({reference})"
            )));
        };
        let _lock = lock(&self.project)?;
        git(
            &self.project,
            &["update-ref", &head, &tip, &"0".repeat(tip.len())],
            None,
        )?;
        Ok(tip)
    }

    /// The canonicalized project root a caller needs to build its own
    /// [`LaneObserver`] against (e.g. [`HerdrLaneObserver::new`]).
    pub fn project(&self) -> &Path {
        &self.project
    }

    /// Entries directly under `.multiverse/worktrees/` that `lanes()` does
    /// not count as a lane — a plain file, a foreign directory whose name
    /// doesn't validate as a task id, a symlink. `lanes()` stays silent
    /// about these (its own doc comment); this exists only so a human
    /// running `--prune`/inspect can see what was skipped and why.
    pub fn ignored_entries(&self) -> Result<Vec<PathBuf>> {
        let root = guarded_path(&self.project, Path::new(".multiverse/worktrees"), true)?;
        let entries = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut ignored = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let is_lane = name.to_str().is_some_and(|n| validate_id(n).is_ok())
                && entry.file_type()?.is_dir();
            if !is_lane {
                ignored.push(root.join(&name));
            }
        }
        ignored.sort();
        Ok(ignored)
    }

    /// A one-line "\[state\]  holds ..." label built from this lane's own git
    /// status, its non-disposable ignored files, and whatever artifacts
    /// under its `.multiverse/` the project does not already hold a copy
    /// of — Python's own per-lane summary line in `cmd_worktrees`
    /// (`cli.py:4388-4403`), built from `uncommitted_changes`,
    /// `ignored_changes`, `unrescued_artifacts`, and `prunable`
    /// (`worktrees.py:2073-3576`). `allow_ignored` is the same confirmation
    /// `prune_with_ignored`'s own caller passes through (`--yes`, or its plan).
    /// Purely descriptive — unlike `clean()`/`terminal_statuses()` this
    /// never gates prune, so a git failure never aborts the caller's
    /// listing. It never reads as "holds nothing" either: when the lane's
    /// own `git status` or its ignored files cannot be read, the line says
    /// so and the lane holds work, `allow_ignored` or not, and a lane whose
    /// commits cannot be read (`branch_holds_nothing`) holds work too.
    /// Artifacts alone are no such work: a lane is only ever removed after
    /// they are copied to the project, so the line says that instead.
    pub fn lane_summary(&self, lane: &Lane, allow_ignored: bool, regenerable: &[String]) -> String {
        self.lane_summary_within(lane, allow_ignored, regenerable, proc::LONG_GIT_TIMEOUT)
    }

    /// [`Self::lane_summary`] with the deadline of its `git status` and
    /// `git ls-files` named, so a test can hang either.
    fn lane_summary_within(
        &self,
        lane: &Lane,
        allow_ignored: bool,
        regenerable: &[String],
        timeout: Duration,
    ) -> String {
        let status = uncommitted_changes(&lane.path, timeout);
        let clean = matches!(&status, Ok(status) if status.is_empty());
        let mut state = match &status {
            Ok(_) if clean => "clean".to_string(),
            Ok(status) => format!("{} uncommitted", status.lines().count()),
            Err(error) if error.timed_out() => {
                "state could not be read: git status timed out".to_string()
            }
            Err(_) => "state could not be read".to_string(),
        };
        let ignored = lane_ignored_files(&lane.path, regenerable, timeout);
        match &ignored {
            Ok(ignored) if ignored.is_empty() => {}
            Ok(ignored) => state += &format!(", {} ignored file(s)", ignored.len()),
            Err(error) if error.timed_out() => {
                state += ", ignored files could not be read: git ls-files timed out";
            }
            Err(_) => state += ", ignored files could not be read",
        }
        let pending = lane_pending_artifacts(&self.project, lane);
        if pending > 0 {
            state += &format!(", {pending} artifact(s) are saved to .multiverse first");
        }
        let holds = if clean
            && ignored.is_ok_and(|ignored| allow_ignored || ignored.is_empty())
            && self.branch_holds_nothing(lane)
        {
            if pending == 0 {
                "nothing"
            } else {
                "nothing else"
            }
        } else {
            "work"
        };
        format!("[{state}]  holds {holds}")
    }

    /// The ignored files and folders that go for good when `lane` is removed,
    /// for a plan to name. A folder ignored as a whole is one entry with a
    /// trailing `/`. First come those neither the built-in list nor
    /// `regenerable` covers, since they may exist nowhere else. The lane's
    /// `.multiverse/` is left out: a removal keeps that.
    pub fn ignored_paths(&self, lane: &Lane, regenerable: &[String]) -> Result<Vec<String>> {
        let args = [
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
            "-z",
        ];
        let output = git_output_with("git", &lane.path, &args, None, lane_read_timeout())?;
        let mut paths: Vec<String> = successful_stdout(&args, output)?
            .split('\0')
            .filter(|path| !path.is_empty() && !path.starts_with(".multiverse/"))
            .map(str::to_owned)
            .collect();
        paths.sort_by_key(|path| regenerable_ignored(path, regenerable));
        Ok(paths)
    }

    /// Whether `lane`'s branch has landed with no committed `.multiverse/`
    /// file, or never existed at all (`Lane.branch` is always the canonical
    /// `multiverse/<task>` name here, unlike Python's own per-lane
    /// `symbolic-ref` read). A `git` that failed or did not finish is
    /// neither: a human may delete the lane on this answer's word.
    fn branch_holds_nothing(&self, lane: &Lane) -> bool {
        match ref_exists(&self.project, &format!("refs/heads/{}", lane.branch)) {
            Ok(false) => true,
            Ok(true) => {
                let merged = self
                    .tip(&lane.task)
                    .and_then(|tip| ancestor(&self.project, &tip));
                matches!(merged, Ok(true))
                    && matches!(
                        multiverse_commit_refusal(&self.project, &lane.task),
                        Ok(None)
                    )
            }
            Err(_) => false,
        }
    }

    /// `task`'s own terminal status is `done`, with a non-empty `result.md`
    /// — read from the project's copy if rescued there already, else the
    /// lane's own, the same project-then-lane fallback
    /// [`terminal_statuses`](Self::terminal_statuses) uses for every
    /// occupant of a lane. Unlike that method, this checks exactly one
    /// named task (the one `--merge <task>` was asked to land), not every
    /// task a lane has ever been dispatched into.
    fn task_terminal_done(&self, lane: &Lane, task: &str) -> Result<()> {
        let relative = Path::new(".multiverse/tasks").join(task).join("status");
        let root_path = guarded_path(&self.project, &relative, true)?;
        let root = if root_path.try_exists()? {
            &self.project
        } else {
            &lane.path
        };
        let path = guarded_path(root, &relative, true)?;
        if !path.try_exists()? {
            return Err(WorktreeError::Refused(format!(
                "{task} has no recorded terminal status: neither {} nor {} exists; refusing to \
                 merge",
                root_path.display(),
                path.display()
            )));
        }
        let status = read_regular(root, &relative)?;
        if status.trim() != "done" {
            return Err(WorktreeError::Refused(format!(
                "{task}'s status is {:?}, not done; refusing to merge",
                status.trim()
            )));
        }
        let result_relative = relative.with_file_name("result.md");
        let result_path = guarded_path(root, &result_relative, true)?;
        if !result_path.try_exists()? {
            return Err(WorktreeError::Refused(format!(
                "{task}'s status is done but {} is missing; refusing to merge",
                result_path.display()
            )));
        }
        let result = read_regular(root, &result_relative)?;
        if result.trim().is_empty() {
            return Err(WorktreeError::Refused(format!(
                "{task}'s result.md is empty ({}); refusing to merge",
                result_path.display()
            )));
        }
        Ok(())
    }

    /// Writes `output` (already redacted by the caller — `gitleaks` via its
    /// own `--redact` flag, TruffleHog via [`redact_trufflehog_output`]) to
    /// `.multiverse/evidence/<task>-secrets.txt`, overwriting any evidence
    /// a previous attempt left — this merge's own run is what the file
    /// should reflect, not a stale failure — replaced atomically, so a
    /// concurrent reader never sees it empty or half-written. `0o600`, matching this
    /// module's other sensitive, project-root writes (e.g. the worktree
    /// lock file). The leaf path itself is checked for a symlink
    /// immediately before opening: `guarded_path` below only walks
    /// `.multiverse/evidence`'s own directory components, not the
    /// `<task>-secrets.txt` name joined on after it.
    fn write_secrets_evidence(&self, task: &str, tool: &str, output: &[u8]) -> Result<PathBuf> {
        let dir = guarded_path(&self.project, Path::new(".multiverse/evidence"), true)?;
        private_dir(&dir)?;
        let path = dir.join(format!("{task}-secrets.txt"));
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(WorktreeError::Refused(format!(
                    "symlink at {}",
                    path.display()
                )))
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        let mut body = format!("{tool} findings for {task} (redacted):\n").into_bytes();
        body.extend_from_slice(output);
        if !output.ends_with(b"\n") {
            body.push(b'\n');
        }
        write_atomic(&path, &body)?;
        Ok(path)
    }

    /// Read a tracked file without consulting a lane's mutable checkout.
    /// Listing first distinguishes an absent path from a failed git command.
    fn allowlist_at(&self, revision: &str, path: &str) -> Result<Option<String>> {
        let literal = format!(":(literal){path}");
        let entry = git(
            &self.project,
            &["ls-tree", "--full-tree", revision, "--", &literal],
            None,
        )?;
        if entry.is_empty() {
            return Ok(None);
        }
        git(
            &self.project,
            &["show", &format!("{revision}:{path}")],
            None,
        )
        .map(Some)
    }

    /// Build an allowlist-only overlay in an owner-only temporary directory.
    /// The repository's extend settings and rules can never replace defaults.
    /// Always read from the `trunk` commit: a lane must not supply the
    /// allowlist for its own scan, so its edits are only reported here and
    /// take effect once they have been merged.
    fn gitleaks_config(
        &self,
        secrets: &SecretsScan,
        trunk: &str,
        tip: &str,
        messages: &mut Vec<String>,
    ) -> Result<Option<tempfile::TempDir>> {
        let path = Path::new(&secrets.allowlist);
        if path.as_os_str().is_empty()
            || path
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(WorktreeError::Refused(
                "gitleaks allowlist must be a project-relative file path".into(),
            ));
        }
        let lane = self.allowlist_at(tip, &secrets.allowlist)?;
        let base = git(&self.project, &["merge-base", trunk, tip], None)?;
        let changed = lane != self.allowlist_at(base.trim(), &secrets.allowlist)?;
        let content = self.allowlist_at(trunk, &secrets.allowlist)?;
        let source = if content.is_some() { "trunk" } else { "none" };
        messages.push(format!(
            "{}gitleaks allowlist source: {source} ({:?}); lane changed: {}{}",
            if changed { "WARNING: " } else { "" },
            secrets.allowlist,
            if changed { "yes" } else { "no" },
            if changed {
                "; review this scan policy change"
            } else {
                ""
            }
        ));
        let Some(content) = content else {
            return Ok(None);
        };
        let malformed = |message: &str| {
            WorktreeError::Refused(format!(
                "malformed gitleaks allowlist {:?} from {source}: {message}; merge refused",
                secrets.allowlist
            ))
        };
        let original: toml::Table = toml::from_str(&content)
            .map_err(|error: toml::de::Error| malformed(error.message()))?;
        let mut config = toml::Table::new();
        let mut extend = toml::Table::new();
        extend.insert("useDefault".into(), toml::Value::Boolean(true));
        config.insert("extend".into(), toml::Value::Table(extend));
        if let Some(allowlist) = original.get("allowlist") {
            if !allowlist.is_table() {
                return Err(malformed("[allowlist] must be a table"));
            }
            config.insert("allowlist".into(), allowlist.clone());
        }
        if let Some(allowlists) = original.get("allowlists") {
            let entries = allowlists
                .as_array()
                .filter(|entries| entries.iter().all(toml::Value::is_table))
                .ok_or_else(|| malformed("[[allowlists]] must be an array of tables"))?;
            let mut entries = entries.clone();
            // Gitleaks 8.30.1 refuses both spellings together. Preserve each
            // table's values while combining them in the modern spelling.
            if let Some(legacy) = config.remove("allowlist") {
                entries.insert(0, legacy);
            }
            config.insert("allowlists".into(), toml::Value::Array(entries));
        }
        if let Some(rules) = original.get("rules") {
            let rules = rules
                .as_array()
                .filter(|rules| rules.iter().all(toml::Value::is_table))
                .ok_or_else(|| malformed("[[rules]] must be an array of tables"))?;
            for (index, rule) in rules.iter().enumerate() {
                let id = rule.get("id").and_then(toml::Value::as_str);
                messages.push(format!(
                    "WARNING: dropped repository gitleaks rule {:?} (entry {}) from {:?}; \
                     only global allowlists are imported",
                    id.unwrap_or("<unnamed>"),
                    index + 1,
                    secrets.allowlist
                ));
            }
        }
        let serialized = toml::to_string(&config)
            .map_err(|error| malformed(&format!("cannot serialize overlay: {error}")))?;
        let dir = tempfile::Builder::new()
            .prefix("mv-gitleaks-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        write_gitleaks_overlay(dir.path(), serialized.as_bytes())?;
        Ok(Some(dir))
    }

    /// Scan every lane commit with `<trunk>..<tip>`, including secrets
    /// removed by a later commit: merging preserves that earlier history,
    /// so scanning only a squashed diff would miss secrets still pushed.
    /// A temporary config imports only global allowlists and always extends
    /// the scanner's built-in rules. Its directory is removed on every return.
    /// Inline `gitleaks:allow` comments are ignored: the lane wrote them.
    fn run_gitleaks(
        &self,
        secrets: &SecretsScan,
        trunk: &str,
        tip: &str,
        messages: &mut Vec<String>,
    ) -> std::result::Result<Option<Vec<u8>>, ScanError> {
        let config = self
            .gitleaks_config(secrets, trunk, tip, messages)
            .map_err(|error| ScanError::Failed(error.to_string()))?;
        let mut args = vec![
            "git".to_string(),
            format!("--log-opts={trunk}..{tip}"),
            "--redact".to_string(),
            "--ignore-gitleaks-allow".to_string(),
            "--exit-code".to_string(),
            "1".to_string(),
        ];
        if let Some(dir) = &config {
            args.push("--config".to_string());
            args.push(dir.path().join("config.toml").display().to_string());
        }
        run_scanner(
            &self.project,
            &secrets.gitleaks,
            &args,
            1,
            Some("[extend]\nuseDefault = true\n"),
            SCANNER_TIMEOUT,
        )
    }

    /// `trufflehog git file://<root> --since-commit <trunk> --branch <tip>
    /// --only-verified --fail --json`. Invoked only when `[secrets_scan]
    /// trufflehog` is explicitly configured; if it cannot be run
    /// (`ScanError::Missing`), [`Self::merge`] enforces `[secrets_scan]
    /// required` the same way it does for `gitleaks` (refuse with
    /// [`MergeError::ScannerMissing`] / exit 3 when `required = true`, warn
    /// and proceed when `required = false`). `--fail` exits TruffleHog with
    /// code 183 on a verified finding (verified against its own `--help`;
    /// it does not reuse exit code 1). `--json` switches output to one
    /// finding object per line so [`redact_trufflehog_output`] can reliably
    /// strip the raw-secret fields before anything downstream (an evidence
    /// file, routing.log, stdout) sees them — TruffleHog offers no
    /// equivalent to `gitleaks`' own `--redact` flag that this module could
    /// verify offline, so this masks the output after the fact instead of
    /// relying on a scanner flag.
    fn run_trufflehog(
        &self,
        trufflehog: &str,
        trunk: &str,
        tip: &str,
    ) -> std::result::Result<Option<Vec<u8>>, ScanError> {
        let args = vec![
            "git".to_string(),
            format!("file://{}", self.project.display()),
            "--since-commit".to_string(),
            trunk.to_string(),
            "--branch".to_string(),
            tip.to_string(),
            "--only-verified".to_string(),
            "--fail".to_string(),
            "--json".to_string(),
        ];
        run_scanner(&self.project, trufflehog, &args, 183, None, SCANNER_TIMEOUT)
            .map(|found| found.map(|raw| redact_trufflehog_output(&raw)))
    }

    /// `multiverse worktrees <path> --merge <task>`: the one enforced choke
    /// point card `20261114-b-069836` recommends (option (a)) — gate a
    /// lane's own commits through a secrets scan before landing them with
    /// `git merge --no-ff -m "Merge lane <task-id>"` (or `--ff-only` when
    /// [`mv_config::load::ProjectMerge::Ff`] and the lane is a descendant
    /// of HEAD), so an agent-authored lane cannot reach `main` carrying a
    /// planted key the way raw `git merge` always could. The subject uses
    /// the lane's own task id only, never the `multiverse/` branch name.
    /// Does not set or override `user.name` / `user.email`, so git uses
    /// the repo's own identity.
    ///
    /// `task` may name the worktree's own id or any `dispatch --into` round
    /// that adopted it ([`lane_task_for`]); either way the worktree's own
    /// branch is what lands ([`MergeResult::branch`]). Refuses (never
    /// merges) unless the worktree's newest recorded outcome is `done`
    /// with no empty `result.md` — the routing log, `supersede`
    /// corrections included, is the authority and the status file (then
    /// with a non-empty `result.md`) only a fallback
    /// (`newest_outcome_done`) — and the lane itself is
    /// clean — the same bar `clean` already holds a lane to before
    /// `prune` will touch it, reused here rather than invented fresh: no
    /// uncommitted changes, no committed `.multiverse/` state, no live
    /// process still using the lane as its cwd — and holds no ignored file
    /// that is neither on the built-in regenerable list nor declared in
    /// `regenerable` (the project's `[lane_setup] regenerable`,
    /// `refuse_unrescued_ignored`).
    ///
    /// A finding from either scanner refuses the merge outright (exit 1 at
    /// the `mv-cli` boundary) with its own redacted evidence file named in
    /// the error text; [`MergeError::ScannerMissing`] is the one case that
    /// maps to exit 3 instead, for a *required* `gitleaks` (or an explicitly
    /// configured `trufflehog` when `required` is true) this could not even
    /// run.
    ///
    /// Also refuses outright, before anything else runs, when this
    /// checkout is already mid-merge (`MERGE_HEAD` present, or unmerged
    /// paths left over from an earlier crashed or conflicted merge); and
    /// if this call's own `git merge` conflicts, it runs
    /// `git merge --abort` before returning, so a conflicting lane never
    /// leaves the checkout mid-merge for the next caller to trip over.
    ///
    /// The lane tip is resolved once, and that commit is what gets scanned
    /// and merged. A scan can run for a long time, so every check above is
    /// repeated under the worktree lock after it, and the merge is refused
    /// if HEAD or the lane branch has moved since.
    ///
    /// Every successful merge (ff or no-ff) records the landed lane tip at
    /// `refs/multiverse/merged/<lane-task-id>` so a later lane-diff
    /// recovery can find it after the branch is deleted. When `task` names
    /// an adopted round, the same tip is also recorded under that id.
    pub fn merge(
        &self,
        task: &str,
        secrets: &SecretsScan,
        regenerable: &[String],
    ) -> std::result::Result<MergeResult, MergeError> {
        self.merge_with_mode(task, secrets, regenerable, ProjectMerge::NoFf)
    }

    /// [`Self::merge`] with an explicit [`mv_config::load::ProjectMerge`]
    /// mode from `[projects.<name>] merge`.
    pub fn merge_with_mode(
        &self,
        task: &str,
        secrets: &SecretsScan,
        regenerable: &[String],
        mode: ProjectMerge,
    ) -> std::result::Result<MergeResult, MergeError> {
        self.refuse_if_trunk_mid_merge()?;
        let owner = lane_task_for(&self.project, task)?.ok_or_else(|| {
            WorktreeError::Refused(format!(
                "{task} has no worktree: neither .multiverse/worktrees/{task} exists nor does \
                 its dispatch record adopt another lane; refusing to merge"
            ))
        })?;
        let lane = self.lane(&owner, false)?;
        self.registered(&lane)?;
        self.refuse_unready_lane(&lane, regenerable)?;

        let branch = lane.branch.clone();
        let branch_ref = format!("refs/heads/{branch}");
        let trunk = self.commit_at("HEAD")?;
        let tip = self.commit_at(&branch_ref)?;

        let mut warnings = Vec::new();
        let scan = self.run_gitleaks(secrets, &trunk, &tip, &mut warnings);
        let scan_context = warnings.join("\n");
        match scan {
            Ok(Some(findings)) => {
                let evidence = self.write_secrets_evidence(task, "gitleaks", &findings)?;
                return Err(MergeError::Refused(format!(
                    "secrets scan (gitleaks) found a match in {task}'s commits; evidence \
                     written to {}; merge refused\n{scan_context}",
                    evidence.display()
                )));
            }
            Ok(None) => {}
            Err(ScanError::Missing) => {
                if secrets.required {
                    return Err(MergeError::ScannerMissing(format!(
                        "gitleaks ({}) was not found or could not be run; install it \
                         (https://github.com/gitleaks/gitleaks#installing) and retry, or set \
                         [secrets_scan] required = false to merge unscanned.\n{scan_context}",
                        secrets.gitleaks
                    )));
                }
                warnings.push(format!(
                    "WARNING: gitleaks ({}) was not found or could not be run; \
                     [secrets_scan] required = false, merging {task} unscanned.",
                    secrets.gitleaks
                ));
            }
            Err(ScanError::Failed(message)) => {
                return Err(MergeError::Refused(format!(
                    "gitleaks failed: {message}\n{scan_context}"
                )));
            }
        }

        if let Some(trufflehog) = &secrets.trufflehog {
            match self.run_trufflehog(trufflehog, &trunk, &tip) {
                Ok(Some(findings)) => {
                    let evidence = self.write_secrets_evidence(task, "trufflehog", &findings)?;
                    return Err(MergeError::Refused(format!(
                        "secrets scan (trufflehog) found a verified match in {task}'s commits; \
                         evidence written to {}; merge refused\n{scan_context}",
                        evidence.display()
                    )));
                }
                Ok(None) => {}
                Err(ScanError::Missing) => {
                    if secrets.required {
                        return Err(MergeError::ScannerMissing(format!(
                            "trufflehog ({trufflehog}) was not found or could not be run; install \
                             it (https://github.com/trufflesecurity/trufflehog#installation) and \
                             retry, unset [secrets_scan] trufflehog, or set [secrets_scan] \
                             required = false to merge without it.\n{scan_context}"
                        )));
                    }
                    warnings.push(format!(
                        "WARNING: trufflehog ({trufflehog}) was not found or could not be run; \
                         [secrets_scan] required = false, skipping trufflehog pass for {task}."
                    ));
                }
                Err(ScanError::Failed(message)) => {
                    return Err(MergeError::Refused(format!(
                        "trufflehog failed: {message}\n{scan_context}"
                    )));
                }
            }
        }

        let _lock = lock(&self.project)?;
        self.refuse_if_trunk_mid_merge()?;
        for (name, revision, scanned) in [
            ("HEAD", "HEAD", &trunk),
            (branch.as_str(), branch_ref.as_str(), &tip),
        ] {
            let now = self.commit_at(revision)?;
            if now != *scanned {
                return Err(MergeError::Refused(format!(
                    "{name} moved from {scanned} to {now} while {task} was being scanned; \
                     nothing was merged, retry to scan the current commits"
                )));
            }
        }
        self.refuse_unready_lane(&lane, regenerable)?;

        let message = format!("Merge lane {owner}");
        let can_ff = mode == ProjectMerge::Ff && is_ancestor(&self.project, "HEAD", &tip);
        let merge_result = if can_ff {
            git(&self.project, &["merge", "--ff-only", &tip], None)
        } else {
            git(
                &self.project,
                &["merge", "--no-ff", "--no-edit", "-m", &message, &tip],
                None,
            )
        };
        if let Err(error) = merge_result {
            return Err(self.abort_lane_merge(task, &tip, &error));
        }
        record_merged_tips(&self.project, task, &owner, &tip)?;
        let sha = git(&self.project, &["rev-parse", "--verify", "HEAD"], None)?
            .trim()
            .to_string();
        Ok(MergeResult {
            sha,
            branch,
            warnings,
        })
    }

    /// The full sha of the commit `revision` names in the project checkout.
    fn commit_at(&self, revision: &str) -> Result<String> {
        let sha = git(&self.project, &["rev-parse", "--verify", revision], None)?;
        Ok(sha.trim().to_string())
    }

    /// The lane's own half of [`Self::merge`]'s gate: recorded `done`,
    /// clean, and holding no unrescued ignored file.
    fn refuse_unready_lane(&self, lane: &Lane, regenerable: &[String]) -> Result<()> {
        self.newest_outcome_done(lane)?;
        self.clean(lane, false, true, &[])
            .map_err(|error| name_cwd_holders(&self.project, &lane.path, error))?;
        self.refuse_unrescued_ignored(lane, regenerable)
    }

    /// Cleans up after [`Self::merge`]'s own `git merge` of `tip` failed
    /// with `error`, and says what happened. Aborts only a merge of `tip`:
    /// any other `MERGE_HEAD` belongs to someone who started a merge in
    /// this checkout meanwhile, and aborting it would discard their
    /// conflict resolution.
    fn abort_lane_merge(&self, task: &str, tip: &str, error: &WorktreeError) -> MergeError {
        let merging = self.merge_head().unwrap_or_default();
        if let Some(other) = merging.as_deref().filter(|head| *head != tip) {
            return MergeError::Refused(format!(
                "merge of {task} failed: {error}; {} is in the middle of another merge \
                 (MERGE_HEAD is {other}), which was left alone",
                self.project.display()
            ));
        }
        let mut conflicts = Vec::new();
        if merging.is_some() {
            conflicts = conflicting_paths(&self.project).unwrap_or_default();
            let _ = git(&self.project, &["merge", "--abort"], None);
        }
        MergeError::Refused(if conflicts.is_empty() {
            format!("merge of {task} failed and was aborted: {error}")
        } else {
            format!(
                "merge of {task} conflicted on {} and was aborted; resolve the \
                 conflict in the lane and retry",
                conflicts.join(", ")
            )
        })
    }

    /// [`Self::merge`]'s outcome gate, judged per worktree rather than per
    /// status file: every task that has owned `lane` ([`occupant_tasks`] —
    /// the lane's own id plus every `dispatch --into` round recorded onto
    /// its branch) is folded through the routing log in append order, and
    /// the newest round decides. A `dispatch` opens a round with no outcome
    /// yet; a `result` (other than the never-real `status=none`) records
    /// one; a `supersede` replaces it only when it targets that round's
    /// current outcome line (`supersedes=<line>`), so correcting an older
    /// round's record never overrides a newer round's *own* recorded
    /// outcome. A newer round that never recorded one (a `dispatch --into`
    /// resume that was abandoned or never reconciled) is no such outcome:
    /// a `supersede` of the lane's newest recorded outcome line, appended
    /// after that round opened, decides instead (card `20261123-b-970200`
    /// — otherwise the correction `tasks --supersede` exists for could
    /// never reach the gate, since an outcome-less round has no line of its
    /// own to supersede). A recorded `done` needs no `result.md` — the
    /// routing log is the authority — but one that exists must be
    /// non-empty. Only when the newest round has no recorded outcome yet
    /// (an agent that wrote its status file before any reconcile ran), or
    /// the log names no owner at all, does the status file decide —
    /// [`Self::task_terminal_done`], for that round's task or the lane's
    /// own. Every refusal over a missing or empty file names its path.
    fn newest_outcome_done(&self, lane: &Lane) -> Result<()> {
        struct Round {
            task: String,
            outcome: Option<(String, u64)>,
        }
        let owners: BTreeSet<String> = occupant_tasks(&self.project, lane)?.into_iter().collect();
        let mut newest: Option<Round> = None;
        // The lane's newest recorded outcome line and its task, across
        // every round — what a supersede must target to decide for an
        // outcome-less newer round.
        let mut latest_outcome: Option<(String, u64)> = None;
        // The line of the newest failed-to-start outcome, which a later
        // `event=started` for the same task clears.
        let mut failed_start: Option<u64> = None;
        for record in &self.task_records() {
            let Ok(parsed) = record.parse() else {
                continue;
            };
            let Some(task) = parsed.fields.get("task").filter(|t| owners.contains(*t)) else {
                continue;
            };
            let line = record.entry.ordinal + 1;
            let status = parsed.fields.get("status").cloned().unwrap_or_default();
            match parsed.event() {
                "dispatch" => {
                    newest = Some(Round {
                        task: task.clone(),
                        outcome: None,
                    })
                }
                "started" => {
                    if let Some(round) = newest.as_mut().filter(|round| {
                        round.task == *task
                            && failed_start.is_some()
                            && round.outcome.as_ref().map(|(_, l)| *l) == failed_start
                    }) {
                        round.outcome = None;
                    }
                }
                "result" if status != "none" => {
                    if is_failed_start(&parsed) {
                        failed_start = Some(line);
                    }
                    latest_outcome = Some((task.clone(), line));
                    newest = Some(Round {
                        task: task.clone(),
                        outcome: Some((status, line)),
                    })
                }
                "supersede" => {
                    let target = parsed
                        .fields
                        .get("supersedes")
                        .and_then(|v| v.parse::<u64>().ok());
                    if let Some(round) = newest.as_mut().filter(|round| {
                        round.task == *task && round.outcome.as_ref().map(|(_, l)| *l) == target
                    }) {
                        round.outcome = Some((status, line));
                        latest_outcome = Some((task.clone(), line));
                    } else if newest.as_ref().is_some_and(|round| round.outcome.is_none())
                        && latest_outcome
                            .as_ref()
                            .is_some_and(|(t, l)| t == task && Some(*l) == target)
                    {
                        latest_outcome = Some((task.clone(), line));
                        newest = Some(Round {
                            task: task.clone(),
                            outcome: Some((status, line)),
                        });
                    }
                }
                _ => {}
            }
        }
        match newest {
            Some(Round {
                task,
                outcome: Some((status, _)),
            }) => {
                if status != "done" {
                    return Err(WorktreeError::Refused(format!(
                        "{task}'s newest recorded outcome is {status:?}, not done; refusing to \
                         merge (correct a wrong record with `multiverse tasks --supersede`)"
                    )));
                }
                self.task_result_not_empty(lane, &task)
            }
            Some(Round {
                task,
                outcome: None,
            }) => self.task_terminal_done(lane, &task),
            None => self.task_terminal_done(lane, &lane.task),
        }
    }

    /// For a task whose `done` is recorded in the routing log: its
    /// `result.md` — the project's copy or, failing that, the lane's own,
    /// the same two places [`Self::task_terminal_done`] reads — is either
    /// absent from both (tolerated: the recorded outcome is the authority,
    /// and an abandoned round corrected by `tasks --supersede` never wrote
    /// one) or non-empty in at least one. Only a copy that exists and is
    /// empty everywhere it exists refuses, naming that path.
    fn task_result_not_empty(&self, lane: &Lane, task: &str) -> Result<()> {
        let relative = Path::new(".multiverse/tasks").join(task).join("result.md");
        let mut empty = None;
        for root in [&self.project, &lane.path] {
            let path = guarded_path(root, &relative, true)?;
            if path.try_exists()? {
                if !read_regular(root, &relative)?.trim().is_empty() {
                    return Ok(());
                }
                empty.get_or_insert(path);
            }
        }
        match empty {
            Some(path) => Err(WorktreeError::Refused(format!(
                "{task}'s result.md is empty ({}); refusing to merge",
                path.display()
            ))),
            None => Ok(()),
        }
    }

    /// [`Self::merge`]'s ignored-file gate: the first gitignored file in
    /// `lane` that is neither on the built-in regenerable list
    /// ([`disposable_ignored`]) nor declared by the project's own
    /// `[lane_setup] regenerable` (`regenerable`) refuses the merge, naming
    /// the path and how to declare it when it is a `lane_setup` output.
    fn refuse_unrescued_ignored(&self, lane: &Lane, regenerable: &[String]) -> Result<()> {
        let ignored = git(
            &lane.path,
            &[
                "ls-files",
                "--others",
                "--ignored",
                "--exclude-standard",
                "-z",
            ],
            None,
        )?;
        let Some(path) = ignored
            .split('\0')
            .find(|path| !path.is_empty() && !regenerable_ignored(path, regenerable))
        else {
            return Ok(());
        };
        let declare = match path.rsplit_once('/') {
            Some((directory, _)) => format!("{directory}/"),
            None => path.to_string(),
        };
        Err(WorktreeError::Refused(format!(
            "unrescued ignored file: {path}; if {declare} is regenerated by lane_setup, \
             declare it in {project}/.multiverse/roster.toml as [lane_setup] regenerable = \
             [\"{declare}\"], otherwise rescue or remove it before merging",
            project = self.project.display(),
        )))
    }

    /// What `MERGE_HEAD` holds in the project checkout, `None` when no
    /// merge is in progress.
    fn merge_head(&self) -> Result<Option<String>> {
        let path = git(
            &self.project,
            &["rev-parse", "--git-path", "MERGE_HEAD"],
            None,
        )?;
        match fs::read_to_string(self.project.join(path.trim())) {
            Ok(head) => Ok(Some(head.trim().to_string())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Refuses before touching anything when this checkout is already
    /// mid-merge: `MERGE_HEAD` present from an earlier `git merge` that
    /// crashed or still needs resolving, or `git` reporting unmerged
    /// (conflicted) paths left over from it either way. Without this,
    /// [`Worktrees::merge`]'s own `git merge --no-ff --no-edit` would run
    /// straight into that state and fail with an opaque passthrough error
    /// ("you have not concluded your merge") that names no path and
    /// leaves the stuck state exactly as unresolved as it found it.
    fn refuse_if_trunk_mid_merge(&self) -> Result<()> {
        if self.merge_head()?.is_some() {
            return Err(WorktreeError::Refused(format!(
                "{proj} already has a merge in progress (MERGE_HEAD is present); \
                 run `git -C {proj} status` to inspect it, then resolve and commit \
                 it or run `git -C {proj} merge --abort` before retrying",
                proj = self.project.display(),
            )));
        }
        let conflicts = conflicting_paths(&self.project)?;
        if !conflicts.is_empty() {
            return Err(WorktreeError::Refused(format!(
                "{proj} has unmerged paths left over from an earlier operation: \
                 {paths}; run `git -C {proj} status` to inspect it, then resolve \
                 or discard them before retrying",
                proj = self.project.display(),
                paths = conflicts.join(", "),
            )));
        }
        Ok(())
    }
}

/// Ignored paths in `lane_path` that are not known regenerable scaffolding
/// — Python's `ignored_changes` (`worktrees.py:2137-2149`), narrowed to
/// the same built-in and project list prune uses ([`regenerable_ignored`])
/// rather than porting `_ignored_path_is_safe`'s own-`.gitignore` probe.
/// A `git` that fails, or is stopped at `timeout`, is an error, never "no
/// ignored files": those files may exist nowhere but this lane.
fn lane_ignored_files(
    lane_path: &Path,
    regenerable: &[String],
    timeout: Duration,
) -> Result<Vec<String>> {
    let args = [
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "-z",
    ];
    let output = git_output_with("git", lane_path, &args, None, timeout)?;
    Ok(successful_stdout(&args, output)?
        .split('\0')
        .filter(|path| !path.is_empty() && !regenerable_ignored(path, regenerable))
        .map(str::to_owned)
        .collect())
}

/// How many files under `lane`'s `.multiverse/` the project's own
/// `.multiverse/` does not already hold an identical copy of — Python's
/// `unrescued_artifacts` (`worktrees.py:2898-2945`), minus its
/// `_committed_and_clean` exemption for a tracked `roster.toml`: this
/// module has no equivalent tracked-and-clean lookup at this call site, so
/// a committed, byte-identical roster would be double-counted here if its
/// lane copy ever diverged from the project's. Walks the same exclusions
/// as [`copy_without_overwrite`]/`check_copy` ([`is_rescue_excluded`] and
/// [`is_task_regenerable_cache`]), at every depth, so a conflict this
/// flags is the same one `--prune` itself would refuse on.
fn lane_pending_artifacts(project: &Path, lane: &Lane) -> usize {
    fn count(source: &Path, destination: &Path, relative: &Path) -> usize {
        let Ok(entries) = fs::read_dir(source) else {
            return 0;
        };
        let mut pending = 0;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let child = join_relative(relative, &name);
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            match rescue_skip(&name, &child, file_type.is_dir()) {
                RescueSkip::Excluded | RescueSkip::Regenerable => continue,
                RescueSkip::None => {}
            }
            let src = entry.path();
            let dst = destination.join(&name);
            if file_type.is_dir() {
                pending += count(&src, &dst, &child);
            } else if file_type.is_file() {
                let identical = fs::read(&src)
                    .ok()
                    .zip(fs::read(&dst).ok())
                    .is_some_and(|(a, b)| a == b);
                if !identical {
                    pending += 1;
                }
            }
        }
        pending
    }
    count(
        &lane.path.join(".multiverse"),
        &project.join(".multiverse"),
        Path::new(""),
    )
}

/// Every task considered to occupy `lane`: the lane directory's own name
/// (`lane_occupants` "always includes the lane directory's own name"),
/// any task directories nested inside the lane's own `.multiverse/tasks/`,
/// and any task this project's routing log records dispatching onto the
/// lane's branch (an adopted occupant need not have written a local task
/// directory yet).
fn occupant_tasks(project: &Path, lane: &Lane) -> Result<Vec<String>> {
    occupant_tasks_in(project, lane, &RoutingLogMemo::default())
}

/// [`occupant_tasks`], reading the routing log through `routing` — a
/// caller asking this for many lanes (`prune_with_ignored`'s
/// [`TaskLedger`], [`HerdrLaneObserver`]) decodes an unchanged log once,
/// not once per lane and call.
fn occupant_tasks_in(project: &Path, lane: &Lane, routing: &RoutingLogMemo) -> Result<Vec<String>> {
    let mut tasks = vec![lane.task.clone()];
    let local = guarded_path(&lane.path, Path::new(".multiverse/tasks"), true)?;
    if local.is_dir() {
        for entry in fs::read_dir(&local)? {
            let entry = entry?;
            let task = entry.file_name().to_string_lossy().into_owned();
            if validate_id(&task).is_ok() {
                tasks.push(task);
            }
        }
    }
    let dispatched = routing.read(project, |facts| {
        facts
            .dispatched_onto
            .get(&lane.branch)
            .cloned()
            .unwrap_or_default()
    })?;
    for task in dispatched.unwrap_or_default() {
        validate_id(&task)?;
        tasks.push(task);
    }
    tasks.sort();
    tasks.dedup();
    Ok(tasks)
}

/// `task`'s own recorded status text, preferring the project's copy of
/// `.multiverse/tasks/<task>/status` over the lane's own (`terminal_statuses`'
/// "project status wins"), or `None` when neither exists. Unlike
/// `terminal_statuses`, this never validates the value against
/// done/blocked/failed — callers that need that contract still go through
/// that method.
fn occupant_status_text(project: &Path, lane: &Lane, task: &str) -> Result<Option<String>> {
    let relative = Path::new(".multiverse/tasks").join(task).join("status");
    let root_path = guarded_path(project, &relative, true)?;
    let root: &Path = if root_path.try_exists()? {
        project
    } else {
        &lane.path
    };
    let path = guarded_path(root, &relative, true)?;
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(read_regular(root, &relative)?.trim().to_string()))
}

/// The pane Herdr was told about at dispatch time for `task`
/// (`routing.log`'s `event=started ... pane=`), or `None` when the task
/// was never started or the log doesn't exist. The log's *last* matching
/// line wins, same as every other routing-log reader in this crate. Reads
/// the routing log through `routing` — see [`occupant_tasks_in`]; every
/// caller now shares one (card `20261219-b-98a734`).
fn dispatch_pane_in(
    project: &Path,
    task: &str,
    routing: &RoutingLogMemo,
) -> Result<Option<String>> {
    Ok(routing
        .read(project, |facts| {
            facts.started_pane.get(task).cloned().flatten()
        })?
        .flatten())
}

/// What [`occupant_tasks`] and [`dispatch_pane_in`] read from the raw routing
/// log, decoded in one pass over every line instead of one pass per lane or
/// task asked about. Each line is split exactly as both functions always
/// split it (tab-separated `key=value` fields, a repeated key's last value
/// winning), so every answer is the one a fresh scan of the same bytes
/// would give.
#[derive(Debug, Default, PartialEq)]
struct RoutingLogFacts {
    /// Every `event=dispatch` line's `task`, keyed by its `branch`, in log
    /// order and not yet validated — [`occupant_tasks_in`] validates each
    /// at use, so a malformed id still refuses only the lane whose branch
    /// it names, at the same point a per-lane scan would have.
    dispatched_onto: BTreeMap<String, Vec<String>>,
    /// The last `event=started` line's `pane` per `task`: `None` when that
    /// line carried no `pane=` field (a later line without one still
    /// overrides an earlier line's pane, as before).
    started_pane: BTreeMap<String, Option<String>>,
}

impl RoutingLogFacts {
    fn decode(history: &str) -> Self {
        let mut facts = Self::default();
        facts.absorb(history);
        facts
    }

    /// Folds `history`'s lines into these facts, in order. Every fact is a
    /// left fold over lines (appended in log order, or overwritten by a
    /// later line), so a newline-terminated prefix's facts with its
    /// appended remainder absorbed equal one [`Self::decode`] of both —
    /// what [`RoutingLogMemo::read`]'s tail decode relies on.
    fn absorb(&mut self, history: &str) {
        let facts = self;
        for line in history.lines() {
            let fields: BTreeMap<_, _> =
                line.split('\t').filter_map(|v| v.split_once('=')).collect();
            match fields.get("event") {
                Some(&"dispatch") => {
                    if let (Some(branch), Some(task)) = (fields.get("branch"), fields.get("task")) {
                        facts
                            .dispatched_onto
                            .entry((*branch).to_string())
                            .or_default()
                            .push((*task).to_string());
                    }
                }
                Some(&"started") => {
                    if let Some(task) = fields.get("task") {
                        facts.started_pane.insert(
                            (*task).to_string(),
                            fields.get("pane").map(|p| (*p).to_string()),
                        );
                    }
                }
                _ => {}
            }
        }
    }
}

/// The opened routing log's own `fstat` identity: device, inode, size, and
/// modification/change times. The ledger is append-only, so any append
/// changes the size; a rotation or replacement changes the inode.
type RoutingLogKey = (u64, u64, u64, i64, i64, i64, i64);

/// How many bytes at each end of a decoded prefix [`RoutingLogMemo`]
/// keeps, and compares against the file again, before it trusts that
/// prefix as unchanged — the same 4 KiB head and tail sample the routing
/// log's own fingerprint file samples before extending itself from an
/// old boundary (`index::append`). A rolled-back batch
/// (`log::rollback_failed_batch`) or a recovered torn tail
/// (`log::recover_unterminated_tail`) rewrites only the bytes at the end,
/// so a rewrite that started inside this window is caught exactly.
const ROUTING_LOG_SAMPLE: usize = 4096;

/// What one [`RoutingLogMemo::read`] decoded: the facts, the `fstat`
/// identity the log had when they were read, how many bytes they cover
/// (more than that `fstat`'s size when an append landed mid-read), and the
/// [`ROUTING_LOG_SAMPLE`] bytes at each end of those bytes.
#[derive(Debug)]
struct RoutingLogDecoded {
    key: RoutingLogKey,
    len: u64,
    head: Vec<u8>,
    tail: Vec<u8>,
    facts: RoutingLogFacts,
}

impl RoutingLogDecoded {
    /// Facts decoded from the whole of `history`.
    fn full(key: RoutingLogKey, history: &str) -> Self {
        let bytes = history.as_bytes();
        Self {
            key,
            len: bytes.len() as u64,
            head: bytes[..bytes.len().min(ROUTING_LOG_SAMPLE)].to_vec(),
            tail: bytes[bytes.len().saturating_sub(ROUTING_LOG_SAMPLE)..].to_vec(),
            facts: RoutingLogFacts::decode(history),
        }
    }

    /// Whether `file` (whose `fstat` identity is `key`) is still these
    /// decoded bytes with only more appended: the same file (device and
    /// inode), now longer, the decoded bytes ending on a complete line,
    /// and both samples still byte-identical where they were. Any doubt —
    /// including an I/O error re-reading a sample — answers `false`, and
    /// the caller decodes the whole log instead.
    fn extended_by(&self, file: &File, key: RoutingLogKey) -> bool {
        use std::os::unix::fs::FileExt;
        let (dev, ino, size, ..) = key;
        if (dev, ino) != (self.key.0, self.key.1)
            || size <= self.len
            || self.tail.last() != Some(&b'\n')
        {
            return false;
        }
        let mut head = vec![0; self.head.len()];
        let mut tail = vec![0; self.tail.len()];
        file.read_exact_at(&mut head, 0).is_ok()
            && head == self.head
            && file
                .read_exact_at(&mut tail, self.len - self.tail.len() as u64)
                .is_ok()
            && tail == self.tail
    }

    /// Folds `appended` — the bytes that followed [`Self::len`] — into
    /// these facts and samples, now under `key`.
    fn extend(&mut self, key: RoutingLogKey, appended: &str) {
        let bytes = appended.as_bytes();
        let head_room = ROUTING_LOG_SAMPLE - self.head.len();
        self.head
            .extend_from_slice(&bytes[..bytes.len().min(head_room)]);
        self.tail.extend_from_slice(bytes);
        let excess = self.tail.len().saturating_sub(ROUTING_LOG_SAMPLE);
        self.tail.drain(..excess);
        self.facts.absorb(appended);
        self.len += bytes.len() as u64;
        self.key = key;
    }
}

/// One decoded [`RoutingLogFacts`], reused for as long as the routing log
/// still has the identity ([`RoutingLogKey`]) it had when it was decoded.
/// Card `20261219-b-70848d`: `prune` asked [`occupant_tasks`]/
/// `dispatch_pane` several times per lane, each re-reading and
/// re-splitting the whole log, which made `worktrees --prune --dry-run`
/// O(lanes × log lines).
///
/// When the identity has changed only by appends (card
/// `20261219-b-6daca5`: a real prune appends an `event=result` per
/// removed lane, and each append used to cost the next lane a decode of
/// the whole log), only the appended bytes are read and decoded — see
/// [`RoutingLogDecoded::extended_by`] for exactly what has to hold. A
/// truncation, a rotation or replacement (a different device or inode),
/// a decoded prefix that ended mid-line (a torn tail, which the next
/// append's own recovery truncates away), a same-size rewrite, a changed
/// sample, or appended bytes that are not UTF-8 all decode the whole log
/// afresh instead, exactly as before.
///
/// Every read still repeats [`read_regular`]'s guarded open (and so every
/// refusal it raises) and only skips the read and decode, so a log that
/// grew between two calls — an append landing mid-prune, from this process
/// or another — is seen exactly as a fresh read would see it.
#[derive(Debug, Default)]
struct RoutingLogMemo {
    decoded: std::sync::Mutex<Option<RoutingLogDecoded>>,
    /// How many whole-log decodes this memo has made, so tests can tell a
    /// tail decode from a full one.
    #[cfg(test)]
    full_decodes: std::sync::atomic::AtomicUsize,
}

impl RoutingLogMemo {
    /// `answer` applied to the project's current routing-log facts, or
    /// `None` when the log does not exist — the same "no log, no records"
    /// both per-call scans always answered.
    fn read<T>(
        &self,
        project: &Path,
        answer: impl FnOnce(&RoutingLogFacts) -> T,
    ) -> Result<Option<T>> {
        let log = crate::log::routing_log_path_for_root(project)?;
        if !log.try_exists()? {
            return Ok(None);
        }
        let relative = log
            .strip_prefix(project)
            .unwrap_or(Path::new(".multiverse/routing.log"));
        let (mut file, opened, limit) = open_regular(project, relative)?;
        let key = (
            opened.dev(),
            opened.ino(),
            opened.len(),
            opened.mtime(),
            opened.mtime_nsec(),
            opened.ctime(),
            opened.ctime_nsec(),
        );
        let mut memo = self
            .decoded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let decoded = match memo.take() {
            Some(cached) if cached.key == key && cached.len == key.2 => cached,
            Some(mut cached) if cached.extended_by(&file, key) => {
                match read_appended(&mut file, cached.len, limit) {
                    Some(appended) => {
                        cached.extend(key, &appended);
                        cached
                    }
                    None => self.decode_full(file, key, limit)?,
                }
            }
            _ => self.decode_full(file, key, limit)?,
        };
        let answer = answer(&decoded.facts);
        *memo = Some(decoded);
        Ok(Some(answer))
    }

    /// The whole log, read from its first byte and decoded — what every
    /// read did before tail decoding, errors included.
    fn decode_full(
        &self,
        mut file: File,
        key: RoutingLogKey,
        limit: u64,
    ) -> Result<RoutingLogDecoded> {
        #[cfg(test)]
        self.full_decodes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::io::Seek::rewind(&mut file)?;
        Ok(RoutingLogDecoded::full(key, &read_opened(file, limit)?))
    }
}

/// The bytes of `file` from `start` to its end, within the same `limit`
/// [`read_opened`] applies to the whole file, or `None` when they cannot be
/// read or are not UTF-8 — the caller then reads the whole file, which
/// raises exactly the error a full read always did.
fn read_appended(file: &mut File, start: u64, limit: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(limit.saturating_sub(start))
        .read_to_end(&mut bytes)
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// A snapshot of Herdr's own `agent list` reply, or `None` when Herdr
/// could not answer at all (missing binary, timeout, malformed envelope).
/// `None` is deliberately indistinguishable from "Herdr has nothing to
/// say" at this layer — [`HerdrLaneObserver::check`] is the one that
/// decides whether that silence is safe to proceed past.
///
/// `herdr_binary`, when given, replaces `argv::agent_list()`'s own
/// `HERDR_BIN_PATH` resolution (`argv::herdr_binary`'s doc comment: "read
/// from the environment on every call") with the exact path the caller
/// pins — [`HerdrLaneObserver::with_herdr_binary`] uses this so its own
/// tests never touch that process-wide variable at all, rather than
/// serializing against every other test file's own, unrelated lock on it.
fn agent_list_snapshot(herdr_binary: Option<&str>) -> Option<serde_json::Value> {
    let mut command = mv_herdr::argv::agent_list();
    if let Some(binary) = herdr_binary {
        command.argv[0] = binary.to_string();
    }
    let result = mv_herdr::run::run(&command, None).ok()?;
    if !result.ok() {
        return None;
    }
    result.payload
}

/// The `agent_status` of whichever agent-list entry names `pane`, or
/// `None` when no entry matches. Pulled apart from `agent_list_snapshot`
/// so the parsing is testable without a subprocess.
fn pane_agent_status(payload: &serde_json::Value, pane: &str) -> Option<String> {
    let agents = payload.get("result")?.get("agents")?.as_array()?;
    agents.iter().find_map(|agent| {
        if agent.get("pane_id")?.as_str()? != pane {
            return None;
        }
        Some(
            agent
                .get("agent_status")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string(),
        )
    })
}

/// Backs [`LaneObserver`] with Herdr's own `agent list` reply — the only
/// source of truth this crate has for whether an occupant's dispatch pane
/// is still alive. An occupant with no terminal status anywhere and a
/// still-live pane is refused outright (`live_unsettled_occupant`): we
/// don't know it finished and something is still holding the pane. An
/// occupant whose status *is* terminal but whose pane Herdr still reports
/// live is also kept (`live_guard_reason`/`live_occupant_pane_state`) —
/// the pane just hasn't closed yet — but unlike the unsettled case this
/// one names `--force` as the way past it, since the only thing blocking
/// removal is the lingering pane, not missing evidence. A `agent list`
/// call Herdr cannot answer at all is treated the same as "still live"
/// for an unsettled occupant: refuse rather than guess, same rationale as
/// the placeholder this replaces.
pub struct HerdrLaneObserver {
    project: PathBuf,
    /// An explicit Herdr binary this observer's own `agent list` probe
    /// always uses, bypassing `HERDR_BIN_PATH` — `None` (what [`Self::new`]
    /// sets) keeps the ordinary every-call environment resolution.
    herdr_binary: Option<String>,
    /// The routing log [`LaneObserver::check`] reads every occupant and
    /// pane from, decoded once per unchanged log rather than once per lane
    /// a `prune` asks about (card `20261219-b-70848d`). A prune pass reads
    /// through its [`TaskLedger`]'s memo instead ([`LaneObserver::check_in`]).
    routing: RoutingLogMemo,
}

impl HerdrLaneObserver {
    /// Builds an observer for `project` that resolves the Herdr binary to
    /// probe the ordinary way, from `HERDR_BIN_PATH` on every call — see
    /// [`Self::with_herdr_binary`] for the pinned alternative.
    pub fn new(project: impl Into<PathBuf>) -> Self {
        Self {
            project: project.into(),
            herdr_binary: None,
            routing: RoutingLogMemo::default(),
        }
    }

    /// Same as [`Self::new`], but pins the exact Herdr binary this
    /// observer's `agent list` probe invokes, rather than reading
    /// `HERDR_BIN_PATH` — that variable is process-wide and `cargo test`
    /// runs every file's tests as threads of one process, so a test
    /// mutating it is only ever safe against other tests sharing its own
    /// lock, never against another file's own, separate one. Pinning the
    /// binary here removes this observer's tests from that shared global
    /// entirely instead of adding a bigger lock.
    pub fn with_herdr_binary(project: impl Into<PathBuf>, herdr_binary: impl Into<String>) -> Self {
        Self {
            project: project.into(),
            herdr_binary: Some(herdr_binary.into()),
            routing: RoutingLogMemo::default(),
        }
    }
}

/// The refusal [`HerdrLaneObserver::check`] would raise for one occupant,
/// or `None` to let it pass. Pulled apart from `check` for the same reason
/// [`pane_agent_status`] is — testable without a subprocess.
///
/// `force` matters only for a *settled* occupant whose pane Herdr still
/// lists as live: it may bypass that one case, and only when the pane's
/// own parsed state is ready for input (idle/done,
/// `mv_herdr::envelope::AgentState::is_ready_for_input`) — a working,
/// blocked, unknown, or unparseable state is refused regardless of
/// `force`, the same as an unsettled occupant's live pane or an
/// unconfirmable snapshot (`critic-engine-state.md` finding 5: `force`
/// previously did nothing here at all; `cli.py`'s own `reason_for`
/// decision table, `cli.py:4134-4186`).
fn occupant_refusal(
    task: &str,
    settled: bool,
    live_agent_status: Option<&str>,
    snapshot_is_none: bool,
    force: bool,
) -> Option<String> {
    match (settled, live_agent_status) {
        (true, Some(agent_status)) => {
            let ready_for_input = agent_status
                .parse::<mv_herdr::envelope::AgentState>()
                .is_ok_and(mv_herdr::envelope::AgentState::is_ready_for_input);
            if ready_for_input && force {
                return None;
            }
            Some(format!(
                "{task} still has a live agent pane ({agent_status}); rerun with \
                 --force --yes to remove it anyway."
            ))
        }
        (false, Some(_)) => Some(format!(
            "{task} has no terminal status and still has a live agent pane"
        )),
        (false, None) if snapshot_is_none => Some(format!(
            "{task} has no terminal status and Herdr could not confirm its pane is closed"
        )),
        _ => None,
    }
}

impl HerdrLaneObserver {
    /// [`LaneObserver::check`], reading the routing log through `routing`:
    /// this observer's own memo, or a prune pass's [`TaskLedger`]'s.
    fn check_with(&self, lane: &Lane, force: bool, routing: &RoutingLogMemo) -> Result<()> {
        let snapshot = agent_list_snapshot(self.herdr_binary.as_deref());
        for task in occupant_tasks_in(&self.project, lane, routing)? {
            let status = occupant_status_text(&self.project, lane, &task)?;
            let settled = status
                .as_deref()
                .is_some_and(|s| matches!(s, "done" | "blocked" | "failed"));
            let Some(pane) = dispatch_pane_in(&self.project, &task, routing)? else {
                continue;
            };
            let live = snapshot.as_ref().and_then(|p| pane_agent_status(p, &pane));
            if let Some(reason) =
                occupant_refusal(&task, settled, live.as_deref(), snapshot.is_none(), force)
            {
                return Err(WorktreeError::Refused(reason));
            }
        }
        Ok(())
    }
}

impl LaneObserver for HerdrLaneObserver {
    fn check(&mut self, lane: &Lane, force: bool) -> Result<()> {
        self.check_with(lane, force, &self.routing)
    }

    /// Every memo answers exactly what a fresh read of the log would, so
    /// reading through the ledger's instead of this observer's own changes
    /// no answer — it only stops a prune pass decoding the log twice.
    fn check_in(&mut self, lane: &Lane, force: bool, ledger: &TaskLedger) -> Result<()> {
        self.check_with(lane, force, &ledger.routing)
    }

    fn record_prune(
        &mut self,
        lane: &Lane,
        task_records: &[crate::index::IndexedRecord],
    ) -> Result<()> {
        record_prune_outcomes(&self.project, lane, task_records)
    }

    fn record_prune_in(&mut self, lane: &Lane, ledger: &TaskLedger) -> Result<()> {
        record_prune_outcomes_in(&self.project, lane, ledger)
    }
}

/// `record_prune_outcome`/`would_record_prune_outcome` (`worktrees.py:3279-
/// 3401`): before a lane is removed, every occupant must have a terminal
/// `event=result` in the project's routing log, not merely a terminal
/// status *file* — [`Worktrees::rescue_state`] preserves the file, but a
/// log reader never learns the dispatch ended unless the log itself says
/// so (`critic-engine-state.md` finding 3: this was previously a no-op, so
/// `prune` removed lanes with no such record ever appended).
///
/// Idempotent per occupant via [`has_terminal_outcome_in`]: a task whose
/// latest dispatch already has a recorded `result` is left alone. A task
/// with neither a recorded outcome nor a valid terminal status file
/// refuses the whole prune rather than removing a lane no reader can later
/// account for — [`Worktrees::terminal_statuses`] already ran immediately
/// before this and should have refused first, so this is a backstop, not
/// the primary gate.
///
/// `task_records` is [`Worktrees::task_records`]'s output, passed in rather
/// than fetched here — [`Worktrees::prune_with_ignored`] already scans the
/// routing log once for the whole call and shares it across every lane's
/// `terminal_statuses` check; this used to re-scan it again per occupant on
/// every real (non-dry-run) removal, undoing that sharing on the one path
/// that matters most.
fn record_prune_outcomes(
    project: &Path,
    lane: &Lane,
    task_records: &[crate::index::IndexedRecord],
) -> Result<()> {
    record_prune_outcomes_with(
        project,
        lane,
        &RoutingLogMemo::default(),
        |task| has_terminal_outcome_in(task_records, task),
        |_, _| {},
    )
}

/// [`record_prune_outcomes`], answered from `prune_with_ignored`'s own
/// [`TaskLedger`] (card `20261219-b-98a734`): its once-per-pass terminal
/// set instead of a full parse of every record per occupant, and its
/// [`RoutingLogMemo`] instead of a fresh decode of the raw log for this
/// lane's occupants and every pane recorded.
///
/// Every result it appends is noted on `ledger` too (card
/// `20261219-b-5f2825`), so the rest of the pass — this lane's own branch
/// reclaim first — sees the outcome it just recorded, as a fresh read of
/// the log would, without reading the log again.
fn record_prune_outcomes_in(project: &Path, lane: &Lane, ledger: &TaskLedger) -> Result<()> {
    record_prune_outcomes_with(
        project,
        lane,
        &ledger.routing,
        |task| ledger.has_terminal_outcome(task),
        |task, status| ledger.note_appended_result(task, status),
    )
}

/// [`record_prune_outcomes`]'s own logic, with `terminal` answering
/// [`has_terminal_outcome_in`]'s question and `routing` the raw-log reads.
/// `appended` is called once per `event=result` line, with its task and
/// status, only after that line's append succeeded.
fn record_prune_outcomes_with(
    project: &Path,
    lane: &Lane,
    routing: &RoutingLogMemo,
    terminal: impl Fn(&str) -> bool,
    mut appended: impl FnMut(&str, &str),
) -> Result<()> {
    // Every occupant is checked before anything is appended — mirroring
    // `record_prune_outcome`'s own two passes (`worktrees.py:3346-3360`) —
    // so a lane that fails the check is not left half-logged
    // (`rereview-engine.md` "prune outcome recording can partially mutate
    // the ledger before refusing").
    let mut to_record = Vec::new();
    for task in occupant_tasks_in(project, lane, routing)? {
        if terminal(&task) {
            continue;
        }
        let status = occupant_status_text(project, lane, &task)?;
        let Some(status) = status.filter(|s| matches!(s.as_str(), "done" | "blocked" | "failed"))
        else {
            return Err(WorktreeError::Refused(format!(
                "cannot record a prune outcome for {task}: no terminal status available"
            )));
        };
        to_record.push((task, status));
    }
    // Every pane is read before the first append, not between appends: an
    // appended `event=result` line never changes a `started` pane, but it
    // does change the log's identity, which would make `routing` read the
    // log again (only the appended tail, since card `20261219-b-6daca5`)
    // for every further occupant recorded here.
    let mut panes = Vec::with_capacity(to_record.len());
    for (task, _) in &to_record {
        panes.push(dispatch_pane_in(project, task, routing)?.unwrap_or_default());
    }
    for ((task, status), pane) in to_record.into_iter().zip(panes) {
        let when = mv_core::time::now_stamp();
        let line = format!(
            "{when}\tevent=result\ttask={task}\tstatus={status}\tstate=reconciled\t\
             revisions=0\tpane={pane}"
        );
        crate::log::ProjectLog::new(project)
            .append(&line)
            .map_err(|error| {
                WorktreeError::Refused(format!(
                    "could not record a prune outcome for {task}: {error}"
                ))
            })?;
        appended(&task, &status);
    }
    Ok(())
}

/// Whether `task` reached a terminal outcome in its *latest* dispatch —
/// mirrors Python's `tasks.has_terminal_outcome` (`tasks.py:564-619`).
/// Fetches and validates the project's own routing log itself; a caller
/// checking more than one task against the same project (`prune_with_
/// ignored`'s per-lane loop) should fetch once via [`Worktrees::
/// task_records`] and call [`has_terminal_outcome_in`] directly instead, so
/// the ledger is scanned once for the whole call rather than once per task.
/// Test-only since card `20261219-b-98a734`: every production caller now
/// reads a shared [`TaskLedger`] instead.
#[cfg(test)]
fn has_terminal_outcome(project: &Path, task: &str) -> bool {
    let Ok(log) = crate::log::routing_log_path_for_root(project) else {
        return false;
    };
    let Ok(records) = crate::index::records(&log, crate::index::Selector::Tasks) else {
        return false;
    };
    has_terminal_outcome_in(&records, task)
}

/// [`has_terminal_outcome`]'s own scan, run against records the caller
/// already fetched. Scanned from the log's end: a `dispatch` record for
/// `task` reached before any matching `result` means the run now occupying
/// this task id has not finished yet, even if an earlier run's result for
/// the same id sits further back in the log. A `started` record reached
/// before a failed-to-start `result` says the same: that lane was adopted
/// ([`is_failed_start`]). Deliberately looser than
/// [`recorded_task_outcomes`]'s own per-task bookkeeping, which does not
/// reset `result_status` on a later `dispatch` and so cannot answer this
/// question on its own.
fn has_terminal_outcome_in(records: &[crate::index::IndexedRecord], task: &str) -> bool {
    let mut started_since = false;
    for record in records.iter().rev() {
        let Ok(parsed) = record.parse() else {
            continue;
        };
        if parsed.fields.get("task").map(String::as_str) != Some(task) {
            continue;
        }
        match parsed.event() {
            "dispatch" => return false,
            "started" => started_since = true,
            "result" => {
                if started_since && is_failed_start(&parsed) {
                    return false;
                }
                if matches!(
                    parsed.fields.get("status").map(String::as_str),
                    Some("done" | "blocked" | "failed")
                ) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// One prune pass's shared view of the project's task-lifecycle ledger:
/// the routing log's task records, the per-task answers decoded from them
/// in one pass the first time each is asked (whether a task's latest
/// dispatch reached a terminal outcome, whether it was ever dispatched),
/// and a memo of the raw log's dispatch and pane lines. Card
/// `20261219-b-70848d`: per-lane passes made `prune` O(lanes × log lines).
///
/// Opaque outside this module: [`Worktrees::prune_with_ignored`] builds one
/// per call and hands it to [`LaneObserver::record_prune_in`] (card
/// `20261219-b-98a734`), whose default reads only its records.
pub struct TaskLedger {
    records: Vec<crate::index::IndexedRecord>,
    terminal: std::cell::OnceCell<BTreeSet<String>>,
    dispatched: std::cell::OnceCell<BTreeSet<String>>,
    routing: RoutingLogMemo,
    /// Every `event=result` this pass itself appended after [`Self::records`]
    /// was read, task → status (a later append for the same task
    /// overwrites). Card `20261219-b-5f2825`: `records` is read once at the
    /// start of the pass, before [`record_prune_outcomes_in`] appends a
    /// result for a removed lane's unrecorded occupants, so without this a
    /// question asked after that append — the removed lane's own branch
    /// reclaim above all — got the pre-append answer a fresh read of the
    /// log (the behaviour before commit `c86dc9b`) never gave.
    appended: std::cell::RefCell<BTreeMap<String, String>>,
}

impl TaskLedger {
    fn new(records: Vec<crate::index::IndexedRecord>) -> Self {
        Self {
            records,
            terminal: std::cell::OnceCell::new(),
            dispatched: std::cell::OnceCell::new(),
            routing: RoutingLogMemo::default(),
            appended: std::cell::RefCell::new(BTreeMap::new()),
        }
    }

    /// Notes that this pass just appended `event=result task=<task>
    /// status=<status>` to the routing log — exactly the line
    /// [`record_prune_outcomes_with`] wrote, called only once that append
    /// succeeded — so every later answer this ledger gives is the one a
    /// fresh read of the grown log would.
    fn note_appended_result(&self, task: &str, status: &str) {
        self.appended
            .borrow_mut()
            .insert(task.to_owned(), status.to_owned());
    }

    /// [`Self::note_appended_result`]'s results so far, to fold into a
    /// [`recorded_task_outcomes_in`] map read from [`Self::records`] at
    /// the start of the same pass. A later `result` record sets
    /// [`TaskOutcome::result_status`] and leaves `role` alone, and every
    /// appended line is later than every record, so the fold matches a
    /// fresh read. Idempotent: folding the same results twice changes
    /// nothing.
    fn fold_appended_results(&self, recorded: &mut BTreeMap<String, TaskOutcome>) {
        for (task, status) in self.appended.borrow().iter() {
            recorded.entry(task.clone()).or_default().result_status = Some(status.clone());
        }
    }

    /// [`has_terminal_outcome_in`] over [`Self::records`] plus every result
    /// [`Self::note_appended_result`] saw this pass append. Decided by each
    /// task's *last* `dispatch` or terminal `result` record — the first of
    /// either that function's end-to-start scan reaches — so walking the
    /// records forward and letting the later one overwrite gives the same
    /// answer for every task at once. A `started` after a failed-to-start
    /// result clears it, as there. An appended result is later than
    /// every record, and a pass appends no `dispatch`, so a terminal one
    /// decides its task outright.
    fn has_terminal_outcome(&self, task: &str) -> bool {
        if self
            .appended
            .borrow()
            .get(task)
            .is_some_and(|status| matches!(status.as_str(), "done" | "blocked" | "failed"))
        {
            return true;
        }
        self.terminal
            .get_or_init(|| {
                let mut latest: BTreeMap<String, bool> = BTreeMap::new();
                let mut failed_starts: BTreeSet<String> = BTreeSet::new();
                for record in &self.records {
                    let Ok(parsed) = record.parse() else {
                        continue;
                    };
                    let Some(task) = parsed.fields.get("task") else {
                        continue;
                    };
                    match parsed.event() {
                        "dispatch" => {
                            latest.insert(task.clone(), false);
                            failed_starts.remove(task);
                        }
                        "started" => {
                            if failed_starts.remove(task) {
                                latest.insert(task.clone(), false);
                            }
                        }
                        "result"
                            if matches!(
                                parsed.fields.get("status").map(String::as_str),
                                Some("done" | "blocked" | "failed")
                            ) =>
                        {
                            latest.insert(task.clone(), true);
                            if is_failed_start(&parsed) {
                                failed_starts.insert(task.clone());
                            } else {
                                failed_starts.remove(task);
                            }
                        }
                        _ => {}
                    }
                }
                latest
                    .into_iter()
                    .filter_map(|(task, terminal)| terminal.then_some(task))
                    .collect()
            })
            .contains(task)
    }

    /// Whether [`Self::records`] holds any `event=dispatch` line for `task`,
    /// at all — [`abandoned_before_dispatch`](Worktrees::abandoned_before_dispatch)'s
    /// own "was this ever genuinely dispatched" question. Unlike
    /// [`Self::has_terminal_outcome`] this does not need the log's
    /// end-to-start ordering: one `dispatch` record anywhere for `task` is
    /// enough, since a task directory existing with zero dispatch record is
    /// exactly the crash window (brief written, host died before the
    /// append) this answers `false` for.
    fn has_dispatch_record(&self, task: &str) -> bool {
        self.dispatched
            .get_or_init(|| {
                self.records
                    .iter()
                    .filter_map(|record| record.parse().ok())
                    .filter(|parsed| parsed.event() == "dispatch")
                    .filter_map(|parsed| parsed.fields.get("task").cloned())
                    .collect()
            })
            .contains(task)
    }
}

/// [`Worktrees::retirement_candidates`]'s listing: every candidate task
/// name with the `.multiverse/tasks` directory to read it from, in name
/// order, plus each lane's own task names (in `lanes()` order) it was
/// composed from — what [`Worktrees::retirement_candidates_after_removal`]
/// needs to re-resolve a removed lane's names without re-walking anything.
#[derive(Debug)]
struct RetirementCandidates {
    candidates: BTreeMap<String, PathBuf>,
    /// Each lane's checkout path, its `.multiverse/tasks` path, and the
    /// candidate task names that directory held when listed.
    lanes: Vec<(PathBuf, PathBuf, BTreeSet<String>)>,
}

/// How [`Worktrees::settle_pending_archive`] settles one
/// `refs/multiverse/archive-pending/<task>` ref.
enum PendingArchiveStep {
    /// Nothing holds the branch: complete the archive. `old` is the archive
    /// ref's own current value, all zeros when there is none.
    Finish { old: String },
    /// A checkout still has the branch, or the archive ref holds another
    /// commit: put the branch back.
    RestoreBranch,
    /// The branch is back at `current` and already contains the pending
    /// commit, so the pending ref protects nothing.
    Drop { current: String },
    /// The branch was recreated without the pending commit: leave both.
    Keep,
}

/// What [`recorded_task_outcomes`] keeps per task: the role its most recent
/// `event=dispatch` record named, and the status its `event=result` record
/// (if any) recorded — mirrors `multiverse/worktrees.py:1747-1758`'s
/// `read_log`-based authorization, which [`Store::retirement_authorized`]
/// must use instead of the task-id spelling or an unrecorded on-disk status
/// file (`critic-history-compat.md` finding 8).
#[derive(Debug, Clone, Default)]
struct TaskOutcome {
    role: String,
    result_status: Option<String>,
    /// Whether [`Self::result_status`] is a failed-to-start outcome, which
    /// a later `event=started` clears.
    failed_start: bool,
}

/// Fetches and validates `log_path` itself, then runs
/// [`recorded_task_outcomes_in`] over the result. A missing or unreadable
/// log yields no recorded outcomes, which correctly authorizes nothing. A
/// caller that already has a records fetch to share (`prune_with_ignored`'s
/// per-lane loop, via [`Worktrees::task_records`]) should call
/// [`recorded_task_outcomes_in`] directly instead, so the ledger is scanned
/// once for the whole call rather than once per lane.
fn recorded_task_outcomes(log_path: &Path) -> BTreeMap<String, TaskOutcome> {
    let Ok(records) = crate::index::records(log_path, crate::index::Selector::Tasks) else {
        return BTreeMap::new();
    };
    recorded_task_outcomes_in(&records)
}

/// One pass over already-fetched task-lifecycle records, keyed by task id —
/// the same shape `mv-cli`'s `tasks.rs::gather_task_events` already reads
/// the log with.
fn recorded_task_outcomes_in(
    records: &[crate::index::IndexedRecord],
) -> BTreeMap<String, TaskOutcome> {
    let mut by_task: BTreeMap<String, TaskOutcome> = BTreeMap::new();
    for record in records {
        let Ok(parsed) = record.parse() else {
            continue;
        };
        let Some(task_id) = parsed.fields.get("task").cloned() else {
            continue;
        };
        let entry = by_task.entry(task_id).or_default();
        match parsed.event() {
            "dispatch" => {
                entry.role = parsed.fields.get("role").cloned().unwrap_or_default();
            }
            "result" => {
                entry.result_status = parsed.fields.get("status").cloned();
                entry.failed_start = is_failed_start(&parsed);
            }
            "started" if entry.failed_start => {
                entry.result_status = None;
                entry.failed_start = false;
            }
            _ => {}
        }
    }
    by_task
}

/// Reads `relative` under `root` only if it is, start to finish, an
/// ordinary single-hardlink file never swapped for something else —
/// guards every status/result/log read in this module against a
/// stat-then-open race (a symlink dropped in between, or the path
/// replaced out from under this call) rather than trusting the first
/// `symlink_metadata` call alone.
pub(crate) fn read_regular(root: &Path, relative: &Path) -> Result<String> {
    let (file, _, limit) = open_regular(root, relative)?;
    read_opened(file, limit)
}

/// [`read_regular`]'s guarded open, without the read: the opened file, its
/// own `fstat` (the identity [`RoutingLogMemo`] keys on), and the byte limit
/// [`read_opened`] must apply. Every refusal `read_regular` can raise before
/// reading a byte is raised here, identically.
fn open_regular(root: &Path, relative: &Path) -> Result<(File, fs::Metadata, u64)> {
    let path = guarded_path(root, relative, false)?;
    let before = fs::symlink_metadata(&path).map_err(|e| io_at(&path, e))?;
    // Task artifacts are bounded; the append-only ledger grows with history.
    let limit = if relative == Path::new(".multiverse/routing.log")
        || relative == Path::new(".multiverse/mail/routing.log")
    {
        u64::MAX
    } else {
        4 * 1024 * 1024
    };
    if !before.is_file() || before.nlink() != 1 || before.len() > limit {
        return Err(WorktreeError::Refused(
            "expected a regular, unlinked file".into(),
        ));
    }
    let file = File::open(&path).map_err(|e| io_at(&path, e))?;
    let opened = file.metadata()?;
    let after = fs::symlink_metadata(&path).map_err(|e| io_at(&path, e))?;
    // Re-check identity after opening: the first stat and the open are two
    // separate syscalls, so the path could have been unlinked and
    // recreated (same name, different file) in between. Comparing the
    // opened fd's own (dev, ino) against the pre-open stat, and re-reading
    // the path's current (ino, file type) afterward, catches a swap on
    // either side of the open rather than trusting either stat alone.
    if opened.dev() != before.dev()
        || opened.ino() != before.ino()
        || after.ino() != before.ino()
        || after.file_type().is_symlink()
    {
        return Err(WorktreeError::Refused("file changed during open".into()));
    }
    Ok((file, opened, limit))
}

/// [`read_regular`]'s read, of a file [`open_regular`] already opened.
fn read_opened(file: File, limit: u64) -> Result<String> {
    use std::io::Read;
    let mut text = String::new();
    file.take(limit).read_to_string(&mut text)?;
    Ok(text)
}

fn nonce() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{nanos}-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// Whether the quarantine copy `name` is one `remove_lane` made of `task`:
/// `<task>-` and a [`nonce`], two numbers. A longer task id that starts with
/// `<task>-` is another lane.
fn is_quarantine_of(name: &str, task: &str) -> bool {
    let number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    name.strip_prefix(task)
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|nonce| nonce.split_once('-'))
        .is_some_and(|(nanos, next)| number(nanos) && number(next))
}

/// Every path a rescue would consider under a state directory: `None` for a
/// directory, a [`FileDigest`] for a file. Holds no file contents, so a
/// large scratch directory costs no memory.
type StateSnapshot = BTreeMap<PathBuf, Option<FileDigest>>;

/// A file's length and SHA-256. Its modified time is left out on purpose: a
/// late write that leaves the same bytes is not a change to restore for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileDigest {
    len: u64,
    sha256: [u8; 32],
}

impl FileDigest {
    fn read(path: &Path) -> io::Result<Self> {
        use sha2::{Digest, Sha256};
        let mut file = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; 64 * 1024];
        let mut len = 0;
        loop {
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    hasher.update(&buffer[..read]);
                    len += read as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(Self {
            len,
            sha256: hasher.finalize().into(),
        })
    }
}

/// Skips exactly what [`check_copy`] and [`copy_without_overwrite`] skip
/// ([`rescue_skip`]), so a lane the pre-check calls removable is not refused
/// here over a symlink inside a virtualenv.
fn snapshot_state(root: &Path) -> Result<StateSnapshot> {
    fn collect(root: &Path, path: &Path, result: &mut StateSnapshot) -> Result<()> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .expect("snapshot root")
                .to_path_buf();
            let kind = entry.file_type()?;
            match rescue_skip(&entry.file_name(), &relative, kind.is_dir()) {
                RescueSkip::Excluded | RescueSkip::Regenerable => continue,
                RescueSkip::None => {}
            }
            if kind.is_dir() {
                result.insert(relative, None);
                collect(root, &path, result)?;
            } else if kind.is_file() {
                result.insert(relative, Some(FileDigest::read(&path)?));
            } else {
                return Err(WorktreeError::Refused(
                    "unsafe artifact during state snapshot".into(),
                ));
            }
        }
        Ok(())
    }
    let mut result = BTreeMap::new();
    collect(root, root, &mut result)?;
    Ok(result)
}

/// Mirrors Python's `lane_artifacts` exclusion (`worktrees.py:2678-2713`):
/// the self-ignoring marker `ensure_state_dir` writes is not a writer's
/// output, a nested lane's own `worktrees/` is rescued with *that* lane,
/// not folded into this one, and `--input`'s copy of something the
/// project already handed the lane is not something the lane produced.
/// Checked at every recursion depth, same as Python's — a `worktrees`
/// directory several levels down is excluded exactly like a top-level one.
fn is_rescue_excluded(name: &std::ffi::OsStr) -> bool {
    matches!(name.to_str(), Some(".gitignore" | "worktrees" | "input"))
}

/// Whether `relative` is a `*.lock` file directly at the lane's
/// `.multiverse/` root — `worktrees.lock`, `dispatch.lock`,
/// `routing.log.lock` and the like, left behind by a prune, merge or
/// dispatch that once ran inside the lane. A lock file is coordination
/// state, never a writer's output, and its diagnostic pid differs from the
/// project's own copy — which the running prune itself holds — so rescuing
/// it used to keep every such lane as a rescue conflict on
/// `.multiverse/worktrees.lock` (card `20261206-b-8c756a`). Only the root
/// is excluded: a `*.lock` a task wrote under `tasks/<task>/` is still an
/// artifact and still rescued.
fn is_state_root_lock(name: &std::ffi::OsStr, relative: &Path) -> bool {
    relative.components().count() == 1
        && name
            .to_str()
            .is_some_and(|n| n.len() > ".lock".len() && n.ends_with(".lock"))
}

/// Whether `relative` (from the lane's `.multiverse/` root) is a
/// regenerable cache inside `.multiverse/tasks/<task>/` — a venv, a
/// `__pycache__`, `*.egg-info`, and the rest of the built-in list.
/// Rescue skips these (never copies or follows them) rather than refusing
/// the whole lane on the symlinks they contain (card `20261122-b-4961e4`).
/// `is_dir` describes `relative` itself, as in [`is_regenerable_cache`];
/// each of its ancestors is a directory already.
pub(crate) fn is_task_regenerable_cache(relative: &Path, is_dir: bool) -> bool {
    let mut comps = relative.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(tasks)), Some(Component::Normal(_id))) if tasks == "tasks" => {
            let mut comps = comps.peekable();
            while let Some(component) = comps.next() {
                let is_dir = is_dir || comps.peek().is_some();
                if matches!(component, Component::Normal(name) if is_regenerable_cache(name, is_dir))
                {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

/// Whether an entry is one regenerable cache directory: a name from the set
/// the builder brief names (`venv`/`.venv`, `__pycache__`, `node_modules`,
/// `*.egg-info`, `.pytest_cache`, `target`) on a real directory. `is_dir`
/// must come from an lstat, so a symlink is never a directory here: a
/// regular file or symlink with one of these names is a writer's output like
/// any other, and skipping it used to lose its only copy (card
/// `20261225-b-dcfc47`). Rescue applies it under `tasks/<id>/`; the
/// unrescued-output walker applies it at any depth.
pub(crate) fn is_regenerable_cache(name: &std::ffi::OsStr, is_dir: bool) -> bool {
    is_dir
        && name.to_str().is_some_and(|n| {
            matches!(
                n,
                "venv" | ".venv" | "__pycache__" | "node_modules" | ".pytest_cache" | "target"
            ) || n.ends_with(".egg-info")
        })
}

/// How [`check_copy`]/[`copy_without_overwrite`]/[`snapshot_state`] treat
/// one directory entry, given its name, its path relative to the
/// `.multiverse/` root, and whether an lstat calls it a directory.
enum RescueSkip {
    None,
    Excluded,
    Regenerable,
}

fn rescue_skip(name: &std::ffi::OsStr, relative: &Path, is_dir: bool) -> RescueSkip {
    if is_rescue_excluded(name) || is_state_root_lock(name, relative) {
        RescueSkip::Excluded
    } else if is_task_regenerable_cache(relative, is_dir) {
        RescueSkip::Regenerable
    } else {
        RescueSkip::None
    }
}

fn join_relative(relative: &Path, name: &std::ffi::OsStr) -> PathBuf {
    if relative.as_os_str().is_empty() {
        PathBuf::from(name)
    } else {
        relative.join(name)
    }
}

fn unsafe_state_artifact(src: &Path, kind: fs::FileType) -> WorktreeError {
    if kind.is_symlink() {
        WorktreeError::Refused(format!(
            "unsafe state artifact: symlink at {}; refuses to follow symlinks out of the lane",
            src.display()
        ))
    } else {
        WorktreeError::Refused(format!(
            "unsafe state artifact: {} is not a regular file or directory; refusing to copy it",
            src.display()
        ))
    }
}

/// How long `Worktrees::prune_quarantine` keeps a `.multiverse/worktree-state/`
/// copy it cannot prove redundant (card `20261106-b-3d2774`): `remove_lane`'s
/// own "never delete quarantine" guard protects against a write still
/// landing *during* the race Git's own removal runs, not forever, so a copy
/// this old has long outlived any descriptor that could still have been
/// writing to it. Two weeks comfortably outlasts the longest gap this
/// project has seen between a lane's removal and someone noticing a rescue
/// conflict worth investigating, while still bounding how long copies this
/// cannot otherwise account for keep accumulating unexamined.
const WORKTREE_STATE_RETENTION: Duration = Duration::from_secs(14 * 86400);

/// How long `Worktrees::prune_failed_start_evidence` keeps a capture whose
/// task has a recorded outcome.
const FAILED_START_EVIDENCE_RETENTION: Duration = Duration::from_secs(30 * 86400);

/// What `mv-engine`'s `capture_failed_to_start_evidence` puts after the task
/// id in the name of a failed start's final capture.
const FAILED_START_EVIDENCE_SUFFIX: &str = "-failed-to-start.txt";

/// The first file under `source`, part of a quarantine copy, that rescue left
/// out because it is named `input` or `worktrees` or is below a folder of that
/// name (`excluded`), and that `mirror`, the same place in the project's
/// `.multiverse/`, does not hold byte for byte. These do not count:
///
/// - `.gitignore`: every lane has one, and it says only what git may ignore;
/// - a regenerable cache, which nothing saves anywhere;
/// - a git repository, which [`nested_work`] has already judged.
fn unsaved_excluded_file(
    source: &Path,
    mirror: &Path,
    excluded: bool,
) -> io::Result<Option<PathBuf>> {
    let mut entries = fs::read_dir(source)?
        .map(|entry| entry.map(|entry| (entry.file_name(), entry)))
        .collect::<io::Result<Vec<_>>>()?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let names: Vec<_> = entries.iter().map(|(name, _)| name.clone()).collect();
    if repository_kind(&names).is_some() {
        return Ok(None);
    }
    for (name, entry) in entries {
        let kind = entry.file_type()?;
        if name == ".gitignore" || is_regenerable_cache(&name, kind.is_dir()) {
            continue;
        }
        let excluded = excluded || is_rescue_excluded(&name);
        let path = entry.path();
        let mirror = mirror.join(&name);
        if kind.is_dir() {
            if let Some(unsaved) = unsaved_excluded_file(&path, &mirror, excluded)? {
                return Ok(Some(unsaved));
            }
        } else if kind.is_file() && excluded {
            let saved = fs::symlink_metadata(&mirror).is_ok_and(|meta| {
                meta.is_file() && meta.len() == entry.metadata().map_or(0, |m| m.len())
            }) && fs::read(&path)? == fs::read(&mirror)?;
            if !saved {
                return Ok(Some(path));
            }
        }
    }
    Ok(None)
}

/// [`unsaved_excluded_file`] of the whole `copy`, as a reason to keep it.
fn unsaved_excluded_reason(copy: &Path, project_state: &Path) -> Option<String> {
    match unsaved_excluded_file(copy, project_state, false) {
        Ok(None) => None,
        Ok(Some(path)) => Some(format!(
            "{} is not saved in the project's .multiverse/; move it there first",
            path.strip_prefix(copy).unwrap_or(&path).display()
        )),
        Err(error) => Some(format!("cannot check what rescue left out: {error}")),
    }
}

/// Whether every file under `quarantine` is byte-identical to its mirror at
/// the same relative path under `project_state` — meaning rescue already
/// placed everything this copy holds into the project's own live
/// `.multiverse/`, so the copy itself protects nothing further. A name
/// `is_rescue_excluded` would have skipped during rescue (a nested lane's
/// own `worktrees/`, `input`, `.gitignore`) is never provably redundant this
/// way: rescue never copied it anywhere, so this quarantine copy is its only
/// copy. Neither is a symlink, a special file, or any entry whose mirror is
/// missing or differs — every one of those falls through to
/// `prune_quarantine`'s own retention window instead of being proven safe
/// here.
fn quarantine_is_redundant(quarantine: &Path, project_state: &Path) -> Result<bool> {
    for entry in fs::read_dir(quarantine)? {
        let entry = entry?;
        if is_rescue_excluded(&entry.file_name()) {
            return Ok(false);
        }
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Ok(false);
        }
        let mirror = project_state.join(entry.file_name());
        if kind.is_dir() {
            let mirror_is_dir = fs::symlink_metadata(&mirror)
                .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
            if !mirror_is_dir || !quarantine_is_redundant(&entry.path(), &mirror)? {
                return Ok(false);
            }
        } else if kind.is_file() {
            match fs::read(&mirror) {
                Ok(mirror_bytes) if fs::read(entry.path())? == mirror_bytes => {}
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        } else {
            return Ok(false);
        }
    }
    Ok(true)
}

fn check_copy(source: &Path, destination: &Path) -> Result<()> {
    check_copy_from(source, destination, Path::new(""))
}

fn check_copy_from(source: &Path, destination: &Path, relative: &Path) -> Result<()> {
    match fs::symlink_metadata(source) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            return Err(WorktreeError::Refused(format!(
                "unsafe state directory: {} is a symlink or not a directory",
                source.display()
            )))
        }
        Ok(_) => (),
    }
    match fs::symlink_metadata(destination) {
        Ok(meta) if !meta.is_dir() || meta.file_type().is_symlink() => {
            return Err(WorktreeError::Refused(format!(
                "unsafe rescue directory: {} is a symlink or not a directory",
                destination.display()
            )))
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => (),
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let child = join_relative(relative, &name);
        let meta = entry.file_type()?;
        match rescue_skip(&name, &child, meta.is_dir()) {
            RescueSkip::Excluded | RescueSkip::Regenerable => continue,
            RescueSkip::None => {}
        }
        let src = entry.path();
        let dst = destination.join(&name);
        if meta.is_symlink() || (!meta.is_file() && !meta.is_dir()) {
            return Err(unsafe_state_artifact(&src, meta));
        }
        if let Ok(target) = fs::symlink_metadata(&dst) {
            if target.file_type().is_symlink() || target.is_dir() != meta.is_dir() {
                return Err(WorktreeError::Refused(format!(
                    "unsafe rescue destination: {} is a symlink or does not match the source type",
                    dst.display()
                )));
            }
            if meta.is_file() && fs::read(&src)? != fs::read(&dst)? {
                // Diagnostic captures (failed-start pane text, evidence)
                // suffix instead of refusing: a pre-existing rescue target
                // used to abort prune with os error 17 / rescue conflict
                // (card `20261205-b-7bc954`). Occupant artifacts
                // (`result.md`, `status`, `brief.md`) still conflict.
                if !allows_rescue_suffix(&name, &child) {
                    return Err(WorktreeError::Refused(format!(
                        "rescue conflict: {}",
                        dst.display()
                    )));
                }
            }
        }
        if meta.is_dir() {
            check_copy_from(&src, &dst, &child)?;
        }
    }
    Ok(())
}

/// Diagnostic leftover names a rescue may write beside an existing target
/// instead of refusing: pane captures and evidence files. Occupant
/// artifacts (`result.md`, `status`, `brief.md`) still conflict so
/// upgrade-prep can see a genuine result clash.
fn allows_rescue_suffix(name: &std::ffi::OsStr, relative: &Path) -> bool {
    if relative.components().any(|c| c.as_os_str() == "evidence") {
        return true;
    }
    let Some(n) = name.to_str() else {
        return false;
    };
    n == "failed-start-pane.txt"
        || (n.starts_with("failed-start-pane-") && n.ends_with(".txt"))
        || n.ends_with(FAILED_START_EVIDENCE_SUFFIX)
        || n.ends_with("-failed-start-pane.txt")
        || n.ends_with("-never-started-first-pane.txt")
}

/// `path`, or the first of `stem-2.ext`, `stem-3.ext`, … that does not
/// exist — `rebind_free_task_id`'s own scheme, reused here so a
/// pre-existing rescue target is never overwritten (card
/// `20261205-b-7bc954`).
fn unique_rescue_dest(path: &Path) -> Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(path.to_path_buf()),
        Err(e) => return Err(e.into()),
        Ok(_) => {}
    }
    let file_name = path.file_name().unwrap_or_default().to_string_lossy();
    let (stem, ext) = match file_name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (file_name.as_ref(), String::new()),
    };
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    for n in 2..100 {
        let candidate = parent.join(format!("{stem}-{n}{ext}"));
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
    }
    Err(WorktreeError::Refused(format!(
        "no free rescue name for {}",
        path.display()
    )))
}

/// Opens a rescue source its caller's lstat called a file. A symlink swapped
/// in since is refused, never followed, and so is anything else whose open
/// handle is not a regular file; `NONBLOCK` keeps a FIFO from hanging the
/// open.
fn open_rescue_source(src: &Path) -> Result<File> {
    use rustix::fs::{open, Mode, OFlags};
    use rustix::io::Errno;
    #[cfg(test)]
    race_window(RaceWindow::BeforeOpen, src);
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = match open(src, flags, Mode::empty()) {
        Ok(opened) => File::from(opened),
        Err(Errno::LOOP) => {
            let kind = fs::symlink_metadata(src)?.file_type();
            return Err(unsafe_state_artifact(src, kind));
        }
        Err(error) => return Err(io::Error::from(error).into()),
    };
    #[cfg(test)]
    race_window(RaceWindow::AfterOpen, src);
    let kind = file.metadata()?.file_type();
    if !kind.is_file() {
        return Err(unsafe_state_artifact(src, kind));
    }
    Ok(file)
}

/// Copies `src` to a `dst` that does not exist yet. `dst` only ever appears
/// complete ([`write_atomic_new`]): a crash or a full disk partway leaves no
/// truncated artifact for a reader to trust, or for the next rescue to
/// refuse as a conflict. `src` is opened once ([`open_rescue_source`]) and
/// every byte copied or compared comes from that handle.
fn copy_rescue_file(
    src: &Path,
    dst: &Path,
    name: &std::ffi::OsStr,
    relative: &Path,
    copied: &mut Vec<PathBuf>,
) -> Result<()> {
    copy_opened_rescue_file(&mut open_rescue_source(src)?, dst, name, relative, copied)
}

fn copy_opened_rescue_file(
    input: &mut File,
    dst: &Path,
    name: &std::ffi::OsStr,
    relative: &Path,
    copied: &mut Vec<PathBuf>,
) -> Result<()> {
    use std::io::Seek;
    input.rewind()?;
    let written: io::Result<()> = match fs::symlink_metadata(dst) {
        // Already there, usually from the rescue just before a removal:
        // skip the copy the final no-overwrite move would only refuse.
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => write_atomic_new(dst, |output| {
            io::copy(input, output)?;
            let meta = input.metadata()?;
            output.set_times(
                std::fs::FileTimes::new()
                    .set_accessed(meta.accessed()?)
                    .set_modified(meta.modified()?),
            )
        }),
        Err(e) => Err(e),
    };
    match written {
        Ok(()) => {
            copied.push(dst.to_path_buf());
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let mut bytes = Vec::new();
            input.rewind()?;
            input.read_to_end(&mut bytes)?;
            if bytes == fs::read(dst)? {
                return Ok(());
            }
            if !allows_rescue_suffix(name, relative) {
                return Err(WorktreeError::Refused("rescue conflict".into()));
            }
            let dest = unique_rescue_dest(dst)?;
            if dest == dst {
                return Err(WorktreeError::Refused("rescue conflict".into()));
            }
            copy_opened_rescue_file(input, &dest, name, relative, copied)
        }
        Err(e) => Err(e.into()),
    }
}

/// Returns every destination path actually written — mirrors Python's
/// `rescue`'s own `copied` list, which only names a freshly-created file,
/// never one already present with identical bytes (`rescue_plan`'s
/// `to_copy`/conflict split). Directories are never themselves reported,
/// matching `lane_artifacts`'s file-only `rglob`. Regenerable caches
/// inside `.multiverse/tasks/<task>/` are listed on [`RescueReport::skipped`]
/// instead of being copied. Diagnostic captures whose destination already
/// exists with different bytes are written to a suffixed name rather than
/// refused (card `20261205-b-7bc954`).
fn copy_without_overwrite(source: &Path, destination: &Path) -> Result<RescueReport> {
    check_copy(source, destination)?;
    copy_without_overwrite_from(source, destination, Path::new(""))
}

fn copy_without_overwrite_from(
    source: &Path,
    destination: &Path,
    relative: &Path,
) -> Result<RescueReport> {
    private_dir(destination)?;
    let mut copied = Vec::new();
    let mut skipped = Vec::new();
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let child = join_relative(relative, &name);
        let src = entry.path();
        let is_dir = entry.file_type()?.is_dir();
        match rescue_skip(&name, &child, is_dir) {
            RescueSkip::Excluded => continue,
            RescueSkip::Regenerable => {
                skipped.push(src);
                continue;
            }
            RescueSkip::None => {}
        }
        let dst = destination.join(&name);
        if is_dir {
            let nested = copy_without_overwrite_from(&src, &dst, &child)?;
            copied.extend(nested.copied);
            skipped.extend(nested.skipped);
        } else {
            copy_rescue_file(&src, &dst, &name, &child, &mut copied)?;
        }
    }
    fsync_dir(destination)?;
    Ok(RescueReport { copied, skipped })
}

/// [`copy_without_overwrite`]'s own preview: the same traversal and the
/// same conflict refusal (via [`check_copy`]), reporting the paths that
/// would be freshly written without creating a directory or a byte of
/// `destination`, plus the regenerable caches that would be skipped.
fn would_copy_without_overwrite(source: &Path, destination: &Path) -> Result<RescueReport> {
    check_copy(source, destination)?;
    would_copy_without_overwrite_from(source, destination, Path::new(""))
}

fn would_copy_without_overwrite_from(
    source: &Path,
    destination: &Path,
    relative: &Path,
) -> Result<RescueReport> {
    let mut copied = Vec::new();
    let mut skipped = Vec::new();
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let child = join_relative(relative, &name);
        let src = entry.path();
        let is_dir = entry.file_type()?.is_dir();
        match rescue_skip(&name, &child, is_dir) {
            RescueSkip::Excluded => continue,
            RescueSkip::Regenerable => {
                skipped.push(src);
                continue;
            }
            RescueSkip::None => {}
        }
        let dst = destination.join(&name);
        if is_dir {
            let nested = would_copy_without_overwrite_from(&src, &dst, &child)?;
            copied.extend(nested.copied);
            skipped.extend(nested.skipped);
        } else if !dst.exists() {
            copied.push(dst);
        } else if allows_rescue_suffix(&name, &child)
            && fs::read(&src).ok().as_deref() != fs::read(&dst).ok().as_deref()
        {
            copied.push(unique_rescue_dest(&dst)?);
        }
    }
    Ok(RescueReport { copied, skipped })
}

/// Process inspection fails closed on an unavailable probe. Individual gone
/// processes are normal races; other processes with unreadable cwd are unknown.
fn has_process_cwd(lane: &Path) -> Result<bool> {
    Ok(!process_cwd_holders(lane)?.is_empty())
}

/// The refusal [`Worktrees::clean`] (and [`Worktrees::adopt`]) return for a
/// lane some process still uses as its cwd — matched by [`Worktrees::merge`]
/// to name those holders, and by `worktrees --prune`'s own reaper notes.
const LIVE_CWD_REFUSAL: &str = "lane has a live process cwd";

/// Per-invocation bound for each `ps` [`process_cwd_holders`] runs, and
/// the floor of both macOS `lsof` passes' [`cwd_lsof_timeout`]. Same 10s `mv_engine::dockerreport::host_probe` uses for host-wide
/// `ps`/`lsof` (its private `DEFAULT_TIMEOUT`). Shorter than
/// [`lock::LOCK_ACQUIRE_TIMEOUT`] (30s) so a hung probe cannot occupy the
/// fleet/project lock for as long as another waiter would wait for it.
const CWD_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Both macOS `lsof` passes' bound: [`CWD_LSOF_TIME_PER_PID`] for each
/// of this uid's pids `ps` listed, clamped to `[base, CWD_LSOF_MAX_TIMEOUT]`
/// (see [`cwd_lsof_timeout`]; `base` is [`CWD_PROBE_TIMEOUT`] in
/// production). One formula for both, because both walk the same pids:
///
/// - the per-pid recheck (`lsof -p <pids>`, card `20261124-b-b3678e`):
///   about 1ms per pid at load ~30 on a ~780-process macOS host, and
///   enough more at load ~80 that a flat [`CWD_PROBE_TIMEOUT`] overran
///   and every prune refused;
/// - the host-wide pass (`lsof -u <uid>`, card `20261124-b-e08803`): still
///   under the flat [`CWD_PROBE_TIMEOUT`] after the recheck was scaled,
///   and timed out at load ~30, so prune/merge/adopt failed closed on an
///   ordinary busy host. `-u` limits it to the same uid's processes the
///   recheck reads — a lane's leftovers always run as the operator, and a
///   non-root `lsof` cannot read another uid's cwd anyway.
const CWD_LSOF_TIME_PER_PID: Duration = Duration::from_millis(30);

/// Upper bound on [`cwd_lsof_timeout`]: still under
/// [`lock::LOCK_ACQUIRE_TIMEOUT`] (30s), for the reason
/// [`CWD_PROBE_TIMEOUT`] gives.
const CWD_LSOF_MAX_TIMEOUT: Duration = Duration::from_secs(20);

/// Either `lsof` pass's deadline for `pids` pids (see
/// [`CWD_LSOF_TIME_PER_PID`]): that much each, clamped to
/// `[base, CWD_LSOF_MAX_TIMEOUT]` (a test's tiny injected `base` stays tiny
/// for a small pid list).
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn cwd_lsof_timeout(base: Duration, pids: usize) -> Duration {
    let per_pid = CWD_LSOF_TIME_PER_PID.saturating_mul(u32::try_from(pids).unwrap_or(u32::MAX));
    per_pid.clamp(base, CWD_LSOF_MAX_TIMEOUT.max(base))
}

/// A subprocess [`run_with_deadline`] either reaped, or killed because its
/// bound elapsed. `TimedOut.pid` is the direct child, already sent SIGKILL
/// (process group) and `wait`ed, so a caller can assert it is gone.
enum DeadlineRun {
    Finished(Output),
    TimedOut {
        /// Direct child, already SIGKILL'd and reaped. Tests assert it is
        /// gone; production only cares that the wait ended.
        #[cfg_attr(not(test), allow(dead_code))]
        pid: u32,
    },
}

/// Run `command` through the shared [`proc::run_bounded`], so a hung
/// `lsof`/`ps`, or a helper it left holding the pipe, cannot hold a lock
/// forever.
fn run_with_deadline(command: &mut Command, timeout: Duration) -> io::Result<DeadlineRun> {
    let output = proc::run_bounded(command, None, Limits::within(timeout))?;
    let pid = output.pid;
    Ok(output
        .finished()
        .map_or(DeadlineRun::TimedOut { pid }, DeadlineRun::Finished))
}

/// Map a probe subprocess's I/O error: a deadline is unknown (keep/refuse
/// with a reason), anything else stays an I/O failure.
fn probe_deadline<T>(result: io::Result<T>, what: &str) -> Result<T> {
    result.map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            WorktreeError::Refused(format!(
                "cannot confirm no process has its cwd in the lane: {what} timed out"
            ))
        } else {
            error.into()
        }
    })
}

#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn timed_out(program: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, format!("{program} timed out"))
}

/// One process [`process_cwd_holders`] found with its cwd at or under a
/// lane: its pid, that cwd, and its command line (empty when `ps` could not
/// name it — the process may have exited since the cwd probe ran).
#[derive(Debug, Clone, PartialEq, Eq)]
struct CwdHolder {
    pid: u32,
    cwd: PathBuf,
    command: String,
}

/// Card `20261122-b-78bcf9`: `merge`'s "live process cwd" refusal used to
/// name nothing, so a dead lane's leftovers (`tail -f`, a `zsh -c`, an ssh
/// mux master reparented to pid 1) blocked it with no way to tell which
/// pids to end. Replaces a [`LIVE_CWD_REFUSAL`] from `clean` with one that
/// lists every holder's pid, command and cwd and names the reap verb; any
/// other error, or a holder probe that now fails or finds nothing (the
/// holder exited in between), passes the original error through.
fn name_cwd_holders(_project: &Path, lane: &Path, error: WorktreeError) -> WorktreeError {
    if !matches!(&error, WorktreeError::Refused(message) if message == LIVE_CWD_REFUSAL) {
        return error;
    }
    let Ok(holders) = process_cwd_holders(lane) else {
        return error;
    };
    if holders.is_empty() {
        return error;
    }
    let named = holders
        .iter()
        .map(|holder| {
            let command: String = holder
                .command
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(160)
                .collect();
            let command = if command.is_empty() {
                "?".to_string()
            } else {
                command
            };
            format!(
                "pid {} `{command}` (cwd {})",
                holder.pid,
                holder.cwd.display()
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    WorktreeError::Refused(format!(
        "{LIVE_CWD_REFUSAL}: {named}; end them by hand, then retry the merge"
    ))
}

/// Every process whose cwd is at or under `lane` (path components, so a
/// sibling `<lane>-other` never matches), with the same fail-closed rules
/// [`has_process_cwd`] documents. Never includes this process itself.
fn process_cwd_holders(lane: &Path) -> Result<Vec<CwdHolder>> {
    Ok(lane_cwd_pids(lane)?
        .into_iter()
        .map(|(pid, cwd)| CwdHolder {
            pid,
            command: process_command(pid),
            cwd,
        })
        .collect())
}

// Card `20261124-b-b3678e`: the pids with a cwd in a lane that
// `prune`/`merge`/`adopt`/`clean` read under test — none unless a test
// injects one naming its own spawned child. The real host probe (`lsof`
// twice plus `ps` on macOS) timed out under full-suite load and refused a
// prune the test expected to succeed. A thread-local, as `mv-cli`'s
// `lane_process_table` is, so parallel `#[test]` functions never see each
// other's holders.
#[cfg(test)]
thread_local! {
    static LANE_CWD_PIDS: std::cell::RefCell<Vec<(u32, PathBuf)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// [`host_lane_cwd_pids`] — under test, the holders this thread injected
/// whose cwd is at or under `lane`, instead; with the `test-support`
/// feature, this thread's [`CwdProbeOverride`] when one is installed,
/// else whatever [`CWD_PROBE_OVERRIDE_ENV`] says, when it is set.
fn lane_cwd_pids(lane: &Path) -> Result<Vec<(u32, PathBuf)>> {
    #[cfg(test)]
    return Ok(LANE_CWD_PIDS.with(|pids| {
        pids.borrow()
            .iter()
            .filter(|(_, cwd)| cwd.starts_with(lane))
            .cloned()
            .collect()
    }));
    #[cfg(not(test))]
    {
        #[cfg(feature = "test-support")]
        if let Some(pids) = CwdProbeOverride::holders_under(lane) {
            return Ok(pids);
        }
        #[cfg(feature = "test-support")]
        if let Some(pids) = cwd_probe_override(std::env::var_os(CWD_PROBE_OVERRIDE_ENV).as_deref())?
        {
            return Ok(pids);
        }
        host_lane_cwd_pids(lane)
    }
}

/// Card `20261124-b-831813`: test-only. The environment variable that
/// stands in for the host cwd probe in a build of this crate with the
/// `test-support` feature — enabled only from `mv-state`'s and `mv-cli`'s
/// own `[dev-dependencies]`, so a release `cargo build -p mv-cli` never
/// compiles the read at all. Integration tests link this crate without
/// `cfg(test)`, so the thread-local `#[cfg(test)]` injection never
/// reaches them, and `mv-cli`'s run the binary as a subprocess; under
/// full-suite load the real `lsof`/`ps` timed out and kept lanes the
/// tests expected `prune` to remove. Unset or empty reads the host as
/// usual; `none` means no process holds any lane; any other value is a
/// refusal ("cannot confirm"), never a silent fall back to the host.
#[cfg(any(test, feature = "test-support"))]
pub const CWD_PROBE_OVERRIDE_ENV: &str = "MULTIVERSE_TEST_CWD_PROBE";

/// [`CWD_PROBE_OVERRIDE_ENV`]'s answer for [`lane_cwd_pids`]: `None` —
/// read the host — unless it is explicitly set (unset or empty never
/// overrides), no holders for `none`, and a refusal for anything else, so
/// a mistyped override fails closed rather than silently probing the host.
#[cfg(any(test, feature = "test-support"))]
fn cwd_probe_override(value: Option<&std::ffi::OsStr>) -> Result<Option<Vec<(u32, PathBuf)>>> {
    match value {
        None => Ok(None),
        Some(value) if value.is_empty() => Ok(None),
        Some(value) if value == "none" => Ok(Some(Vec::new())),
        Some(value) => Err(WorktreeError::Refused(format!(
            "cannot confirm no process has its cwd in the lane: \
             {CWD_PROBE_OVERRIDE_ENV}={} is not `none`",
            value.to_string_lossy()
        ))),
    }
}

/// What a [`CwdProbeOverride`] answers: every `(pid, cwd)` holding a lane
/// right now, re-read on each probe.
#[cfg(feature = "test-support")]
type CwdHolders = Box<dyn Fn() -> Vec<(u32, PathBuf)>>;

// Card `20261124-b-a1b918`: the installing thread's [`CwdProbeOverride`].
// A thread-local, as the `#[cfg(test)]` `LANE_CWD_PIDS` is, so parallel
// `#[test]` functions never see each other's holders.
#[cfg(feature = "test-support")]
thread_local! {
    static CWD_PROBE: std::cell::RefCell<Option<CwdHolders>> =
        const { std::cell::RefCell::new(None) };
}

/// Card `20261124-b-a1b918`: test-only, and like [`CWD_PROBE_OVERRIDE_ENV`]
/// compiled only with the `test-support` feature, so a release build never
/// contains it. While the guard lives, every cwd probe on the thread that
/// installed it — `prune`/`merge`/`adopt`/`clean`'s live-process check —
/// reads its holders instead of the host `lsof`/`ps`, which timed out
/// under full-suite load and failed closed. For `mv-cli`'s own unit tests,
/// which call [`Worktrees`] in-process: an environment variable would be
/// process-wide, and the `#[cfg(test)]` injection never reaches another
/// crate. Dropping the guard restores whatever was installed before it.
#[cfg(feature = "test-support")]
pub struct CwdProbeOverride {
    previous: Option<CwdHolders>,
}

#[cfg(feature = "test-support")]
impl CwdProbeOverride {
    /// No process holds any lane.
    pub fn none() -> Self {
        Self::holders(Vec::new)
    }

    /// `holders` names every process holding a lane, as `(pid, cwd)`;
    /// a probe of one lane sees those whose cwd is at or under it. Called
    /// afresh on every probe, so a holder it stops naming once its process
    /// has ended is gone, as the host probe stops listing an exited one.
    pub fn holders(holders: impl Fn() -> Vec<(u32, PathBuf)> + 'static) -> Self {
        let previous = CWD_PROBE.with(|probe| probe.borrow_mut().replace(Box::new(holders)));
        Self { previous }
    }

    /// This thread's override's holders at or under `lane`, or `None`
    /// when no override is installed.
    fn holders_under(lane: &Path) -> Option<Vec<(u32, PathBuf)>> {
        CWD_PROBE.with(|probe| {
            probe.borrow().as_ref().map(|holders| {
                holders()
                    .into_iter()
                    .filter(|(_, cwd)| cwd.starts_with(lane))
                    .collect()
            })
        })
    }
}

#[cfg(feature = "test-support")]
impl Drop for CwdProbeOverride {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CWD_PROBE.with(|probe| *probe.borrow_mut() = previous);
    }
}

/// The host's own answer for [`process_cwd_holders`]: `/proc` on Linux,
/// [`lsof_lane_cwds`] on macOS.
#[cfg_attr(test, allow(dead_code))]
fn host_lane_cwd_pids(lane: &Path) -> Result<Vec<(u32, PathBuf)>> {
    let own = std::process::id();
    let mut found: Vec<(u32, PathBuf)> = Vec::new();
    #[cfg(target_os = "linux")]
    {
        // Our own effective uid: `/proc/<pid>/cwd` is only readable for a
        // process owned by the reader (or root), so a shared host's own
        // system daemons — sshd, cron, the container runtime, all root —
        // deny it unconditionally, every time, not as a race. That denial
        // is not "unknown"; a process we do not own could never be the one
        // whose cwd this check is guarding against, so it is skipped like
        // one already gone. A same-uid process still denies this rarely
        // enough that it stays the one case this still fails closed on.
        //
        // Some hosts (hidepid-restricted procfs, a container's own pid
        // namespace) deny even `stat`-ing `/proc/<pid>` itself for a
        // process we do not own, as `EACCES`/`EPERM` rather than
        // `ENOENT` — both land on `PermissionDenied`. We cannot learn
        // that pid's uid at all in that case, but the same reasoning
        // applies: a process a denial like this hides from us could
        // never be a process we started, so it is skipped the same way.
        let own_uid = fs::metadata("/proc/self")?.uid();
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if pid == own {
                continue;
            }
            match fs::metadata(entry.path()) {
                Ok(meta) if meta.uid() != own_uid => continue,
                Ok(_) => (),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue
                }
                Err(e) => return Err(e.into()),
            }
            match fs::read_link(entry.path().join("cwd")) {
                Ok(path) if path.starts_with(lane) => found.push((pid, path)),
                Ok(_) => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                // A same-uid process can still deny this: the kernel's
                // ptrace rules hide a non-dumpable process's `cwd` link
                // (`PR_SET_DUMPABLE` 0, e.g. a setuid binary or a runner
                // helper) behind `EACCES`, even from its own uid. The
                // agents multiverse starts are ordinary dumpable
                // processes, so a process hidden this way cannot be a
                // lane's agent, and is skipped the same as one already
                // gone.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => (),
                Err(e) => return Err(e.into()),
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        found.extend(lsof_lane_cwds(lane, own, &mut HostLsof::default())?);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (lane, own);
        return Err(WorktreeError::Refused(
            "process cwd inspection unsupported".into(),
        ));
    }
    Ok(found)
}

/// One `lsof` run as [`lsof_lane_cwds`] judges it: its exit code (`None`
/// when a signal ended it), stdout and stderr.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct LsofRun {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// The process sources [`lsof_lane_cwds`] reads, injectable so its
/// fail-closed rules are unit-testable without the host's own `lsof`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
trait LsofProbe {
    /// This process's own effective uid, and every pid `ps` enumerates
    /// with it — independently of `lsof`'s own walk. Card
    /// `20261124-b-b3678e`: only those, as the Linux `/proc` walk in
    /// [`host_lane_cwd_pids`] skips another uid's processes, so both
    /// passes' cost (linear in these pids) leaves out the host's system
    /// daemons. Read first: its count sizes both passes' deadline
    /// ([`cwd_lsof_timeout`], card `20261124-b-e08803`).
    fn pids(&mut self) -> io::Result<SameUidPids>;
    /// [`host_wide_lsof`]: every process of `same_uid.uid` that `lsof`
    /// itself enumerates, bounded by [`cwd_lsof_timeout`] over
    /// `same_uid.pids`.
    fn host_wide(&mut self, same_uid: &SameUidPids) -> io::Result<LsofRun>;
    /// [`recheck_lsof`]: the cwd of exactly these pids.
    fn confirm(&mut self, pids: &[u32]) -> io::Result<LsofRun>;
}

/// This process's own effective uid and every pid `ps` listed with it
/// (see [`same_uid_pids`]).
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
struct SameUidPids {
    uid: u32,
    pids: Vec<u32>,
}

/// The host's own `lsof` and `ps`. `timeout` is [`CWD_PROBE_TIMEOUT`] in
/// production; tests inject a tiny deadline so a never-exiting child is
/// killed without waiting in real time.
#[cfg(target_os = "macos")]
struct HostLsof {
    timeout: Duration,
}

#[cfg(target_os = "macos")]
impl Default for HostLsof {
    fn default() -> Self {
        Self {
            timeout: CWD_PROBE_TIMEOUT,
        }
    }
}

#[cfg(target_os = "macos")]
impl LsofProbe for HostLsof {
    fn pids(&mut self) -> io::Result<SameUidPids> {
        let mut command = Command::new("ps");
        command.args(["-axo", "pid=,uid="]);
        let output = match run_with_deadline(&mut command, self.timeout)? {
            DeadlineRun::Finished(output) => output,
            DeadlineRun::TimedOut { .. } => return Err(timed_out("ps")),
        };
        if !output.status.success() {
            return Err(io::Error::other("ps could not list processes"));
        }
        same_uid_pids(&String::from_utf8_lossy(&output.stdout), std::process::id())
    }

    fn host_wide(&mut self, same_uid: &SameUidPids) -> io::Result<LsofRun> {
        let (args, timeout) = host_wide_lsof(self.timeout, same_uid);
        lsof_run(&args, timeout)
    }

    fn confirm(&mut self, pids: &[u32]) -> io::Result<LsofRun> {
        let (args, timeout) = recheck_lsof(self.timeout, pids);
        lsof_run(&args, timeout)
    }
}

/// No host, port or login-name lookups: none appears in `-Fn` cwd output,
/// and each can stall on a loaded host. Never `-w` — a warning on stderr
/// is one of the ways [`lsof_lane_cwds`] keeps the lane.
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
const LSOF_NO_LOOKUPS: [&str; 3] = ["-n", "-P", "-l"];

/// The host-wide pass's `lsof` argv and deadline: the cwd of every
/// process of `same_uid.uid`, bounded by [`cwd_lsof_timeout`] over
/// `same_uid.pids` (card `20261124-b-e08803`; see
/// [`CWD_LSOF_TIME_PER_PID`]).
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn host_wide_lsof(base: Duration, same_uid: &SameUidPids) -> (Vec<String>, Duration) {
    let args = LSOF_NO_LOOKUPS
        .into_iter()
        .map(String::from)
        .chain(["-a".into(), "-u".into(), same_uid.uid.to_string()])
        .chain(["-d", "cwd", "-Fn"].map(String::from))
        .collect();
    (args, cwd_lsof_timeout(base, same_uid.pids.len()))
}

/// The per-pid recheck's `lsof` argv and deadline: the cwd of exactly
/// `pids`, bounded by [`cwd_lsof_timeout`] over them.
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn recheck_lsof(base: Duration, pids: &[u32]) -> (Vec<String>, Duration) {
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let args = LSOF_NO_LOOKUPS
        .into_iter()
        .chain(["-a", "-d", "cwd", "-Fn", "-p"])
        .map(String::from)
        .chain([list])
        .collect();
    (args, cwd_lsof_timeout(base, pids.len()))
}

/// The pids in `ps -o pid=,uid=` output whose uid is `own`'s own, read
/// from `own`'s own row. No row for `own`, or a row that does not parse,
/// is an error — a partial process list is unknown, never a shorter one.
/// A uid is read as signed: macOS `ps` prints `nobody` as -2, a readable
/// row of another user that is skipped like any other (card
/// `20261130-b-6a6549`).
#[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
fn same_uid_pids(ps: &str, own: u32) -> io::Result<SameUidPids> {
    let mut rows = Vec::new();
    for line in ps.lines().filter(|line| !line.trim().is_empty()) {
        let mut fields = line.split_whitespace();
        let (Some(Ok(pid)), Some(Ok(uid)), None) = (
            fields.next().map(str::parse::<u32>),
            fields.next().map(str::parse::<i64>),
            fields.next(),
        ) else {
            return Err(io::Error::other(format!(
                "ps listed an unreadable row `{line}`"
            )));
        };
        rows.push((pid, uid));
    }
    let Some(&(_, own_uid)) = rows.iter().find(|(pid, _)| *pid == own) else {
        return Err(io::Error::other(format!(
            "ps did not list this process itself (pid {own})"
        )));
    };
    let Ok(uid) = u32::try_from(own_uid) else {
        return Err(io::Error::other(format!(
            "ps listed an unreadable uid {own_uid} for this process itself"
        )));
    };
    Ok(SameUidPids {
        uid,
        pids: rows
            .into_iter()
            .filter(|(_, row_uid)| *row_uid == own_uid)
            .map(|(pid, _)| pid)
            .collect(),
    })
}

#[cfg(target_os = "macos")]
fn lsof_run(args: &[String], timeout: Duration) -> io::Result<LsofRun> {
    let mut command = Command::new("lsof");
    command.args(args);
    match run_with_deadline(&mut command, timeout)? {
        DeadlineRun::Finished(output) => Ok(LsofRun {
            code: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        }),
        DeadlineRun::TimedOut { .. } => Err(timed_out("lsof")),
    }
}

/// Card `20261123-b-e7ad5d`: at host load ~83 a host-wide `lsof` pass
/// exited 0 without listing a live process whose cwd was inside the lane,
/// and `prune` removed the lane under it. So "nothing holds this lane" now
/// needs two passes that agree: the host-wide pass, then — only when that
/// one names no holder — a second pass over the pids `ps` enumerates on
/// its own (this process's own uid's, card `20261124-b-b3678e`). `ps`
/// runs first, since its pid count sizes both passes' deadline (card
/// `20261124-b-e08803`). Anything short of that is unknown, and keeps the
/// lane:
///
/// - either pass writing to stderr (an `lsof` warning), or ended by a
///   signal; the host-wide pass exiting non-zero (the confirming pass
///   exits 1 whenever a pid `ps` listed has exited since, a normal race);
/// - `ps` hitting [`CWD_PROBE_TIMEOUT`] (card `20261123-b-923b50`), or
///   either `lsof` pass hitting its own [`cwd_lsof_timeout`]: a hung probe
///   is unknown, never an empty list;
/// - partial output: a process record with no cwd name, an unparsable
///   pid, a cut-off last line, or a pass that does not list this process
///   itself — always alive, same uid, with a readable cwd, so a pass that
///   misses it missed others too;
/// - the confirming pass finding a holder the host-wide pass did not.
///
/// Never includes `own` among the holders.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn lsof_lane_cwds(
    lane: &Path,
    own: u32,
    probe: &mut impl LsofProbe,
) -> Result<Vec<(u32, PathBuf)>> {
    let unknown = |why: String| {
        WorktreeError::Refused(format!(
            "cannot confirm no process has its cwd in the lane: {why}"
        ))
    };
    let same_uid = probe_deadline(probe.pids(), "ps")?;
    let host_wide = probe_deadline(probe.host_wide(&same_uid), "host-wide lsof")?;
    if host_wide.code != Some(0) {
        return Err(WorktreeError::Refused("cannot inspect process cwd".into()));
    }
    let found = lsof_cwds(lane, own, &host_wide, "host-wide lsof").map_err(unknown)?;
    if !found.is_empty() {
        return Ok(found);
    }
    let mut pids = same_uid.pids;
    if !pids.contains(&own) {
        pids.push(own);
    }
    let confirm = probe_deadline(probe.confirm(&pids), "per-pid lsof recheck")?;
    if !matches!(confirm.code, Some(0 | 1)) {
        return Err(unknown("lsof's per-pid recheck failed".into()));
    }
    let confirmed = lsof_cwds(lane, own, &confirm, "per-pid lsof recheck").map_err(unknown)?;
    if !confirmed.is_empty() {
        let named = confirmed
            .iter()
            .map(|(pid, cwd)| format!("pid {pid} (cwd {})", cwd.display()))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(WorktreeError::Refused(format!(
            "lane may have a live process cwd: host-wide lsof listed none, but a per-pid \
             recheck found {named}; keeping the lane"
        )));
    }
    Ok(Vec::new())
}

/// One `lsof -Fn` pass's processes with their cwd at or under `lane`, or
/// why that pass cannot be trusted (see [`lsof_lane_cwds`]). `-F n`
/// output: a `p<pid>` line opens each process's own record, followed by
/// its `f`/`n` lines for the one `cwd` descriptor.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn lsof_cwds(
    lane: &Path,
    own: u32,
    run: &LsofRun,
    pass: &str,
) -> std::result::Result<Vec<(u32, PathBuf)>, String> {
    if let Some(warning) = String::from_utf8_lossy(&run.stderr)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
    {
        return Err(format!("{pass} warned: {warning}"));
    }
    if !run.stderr.is_empty() {
        return Err(format!("{pass} wrote to stderr"));
    }
    let stdout = String::from_utf8_lossy(&run.stdout);
    if !stdout.is_empty() && !stdout.ends_with('\n') {
        return Err(format!("{pass} output was cut off"));
    }
    let mut found = Vec::new();
    let mut seen_own = false;
    // The open record's pid, and whether it has named its cwd yet.
    let mut record: Option<(u32, bool)> = None;
    for line in stdout.lines() {
        if let Some(value) = line.strip_prefix('p') {
            if let Some((pid, false)) = record {
                return Err(format!("{pass} listed pid {pid} without its cwd"));
            }
            let Ok(pid) = value.parse::<u32>() else {
                return Err(format!("{pass} listed an unreadable pid `{value}`"));
            };
            seen_own |= pid == own;
            record = Some((pid, false));
        } else if let Some(path) = line.strip_prefix('n') {
            let Some((pid, named)) = record.as_mut() else {
                return Err(format!("{pass} named a cwd outside any process record"));
            };
            *named = true;
            if *pid != own && Path::new(path).starts_with(lane) {
                found.push((*pid, PathBuf::from(path)));
            }
        }
    }
    if let Some((pid, false)) = record {
        return Err(format!("{pass} listed pid {pid} without its cwd"));
    }
    if !seen_own {
        return Err(format!(
            "{pass} did not list this process itself (pid {own}), so its output is partial"
        ));
    }
    Ok(found)
}

/// `pid`'s own command line via `ps -o command=`, or empty when `ps`
/// cannot name it (already exited, or no `ps` at all). Descriptive only:
/// nothing decides anything from it.
fn process_command(pid: u32) -> String {
    let mut command = Command::new("ps");
    command.args(["-o", "command=", "-p", &pid.to_string()]);
    match run_with_deadline(&mut command, CWD_PROBE_TIMEOUT) {
        Ok(DeadlineRun::Finished(output)) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => String::new(),
    }
}

/// Card `20261212-b-dd1ba7`: test-only fixtures shared by this crate's,
/// `mv-engine`'s and `mv-cli`'s unit tests. Like
/// [`CWD_PROBE_OVERRIDE_ENV`]
/// it compiles only under `cfg(test)` or the `test-support` feature, so a
/// release build never contains it.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    /// A `git` command for a test fixture, isolated from the host's own
    /// git config (no system or global file) so a host hook, signing key
    /// or maintenance schedule never reaches it, with auto gc and auto
    /// maintenance off so no detached maintenance process outlives the
    /// command and races a fixture's `remove_dir_all`, and with a fixed
    /// identity so a commit never depends on the host's `user.name`.
    /// Command-line config reaches any git child process too. Add `-C`,
    /// the subcommand and its arguments as usual.
    pub fn git() -> Command {
        let mut command = Command::new("git");
        for setting in [
            "user.name=Multiverse Test",
            "user.email=test@example.invalid",
            "commit.gpgsign=false",
            "maintenance.auto=false",
            "gc.auto=0",
        ] {
            command.args(["-c", setting]);
        }
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        command
    }

    /// Set in the child [`rerun_with_hangable_git`] starts: the directory
    /// holding its fake `git`.
    const HANGABLE_GIT_ENV: &str = "MV_TEST_HANGABLE_GIT";

    /// The fake `git`'s directory in a [`rerun_with_hangable_git`] child,
    /// `None` in the test process that has to start one.
    pub fn hangable_git_dir() -> Option<PathBuf> {
        std::env::var_os(HANGABLE_GIT_ENV).map(PathBuf::from)
    }

    /// Runs `test`, a full test name, alone in a child copy of this test
    /// binary whose `PATH` starts with a `git` written into `dir`. It hands
    /// every call to the real one until [`while_git_hangs`] or
    /// [`while_git_fails`] says otherwise. A `git.once` file beside it limits
    /// that to the next matching call.
    /// A child, because `PATH` is process-wide and parallel tests run git.
    pub fn rerun_with_hangable_git(test: &str, dir: &Path) {
        let git = dir.join("git");
        std::fs::write(
            &git,
            "#!/bin/sh\n\
             for how in hang fail; do\n\
             [ -e \"$0.$how\" ] || continue\n\
             pattern=$(cat \"$0.$how\")\n\
             case \"$*\" in $pattern) ;; *) continue ;; esac\n\
             if [ -e \"$0.once\" ]; then rm \"$0.once\" \"$0.$how\"; fi\n\
             if [ \"$how\" = hang ]; then exec sleep 120; fi\n\
             echo 'fatal: fake git failure' >&2\n\
             exit 128\n\
             done\n\
             PATH=\"$MV_TEST_REAL_PATH\"\n\
             export PATH\n\
             exec git \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o700)).unwrap();
        let real_path = std::env::var("PATH").unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .env(HANGABLE_GIT_ENV, dir)
            .env("PATH", format!("{}:{real_path}", dir.display()))
            .env("MV_TEST_REAL_PATH", &real_path)
            .env("HERDR_BIN_PATH", "/usr/bin/false")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "child failed\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Runs `call` while the fake `git` in `dir` never answers a call whose
    /// arguments match the shell `pattern`, with this thread's quick-query
    /// deadline cut to half a second. Fails if `call` waited for that `git`.
    pub fn while_git_hangs<T>(dir: &Path, pattern: &str, call: impl FnOnce() -> T) -> T {
        while_git_hangs_for(dir, pattern, Duration::from_millis(500), call)
    }

    /// [`while_git_hangs`] with that deadline named, for a `call` that also
    /// needs answers from a `git` that is not hung.
    pub fn while_git_hangs_for<T>(
        dir: &Path,
        pattern: &str,
        limit: Duration,
        call: impl FnOnce() -> T,
    ) -> T {
        let hang = dir.join("git.hang");
        std::fs::write(&hang, pattern).unwrap();
        super::TEST_QUICK_GIT_TIMEOUT.with(|slot| slot.set(Some(limit)));
        let started = Instant::now();
        let answer = call();
        let elapsed = started.elapsed();
        super::TEST_QUICK_GIT_TIMEOUT.with(|slot| slot.set(None));
        std::fs::remove_file(&hang).unwrap();
        assert!(
            elapsed < Duration::from_secs(60),
            "`git {pattern}` held its caller for {elapsed:?}"
        );
        answer
    }

    /// Runs `call` while the fake `git` in `dir` fails every call whose
    /// arguments match the shell `pattern`.
    pub fn while_git_fails<T>(dir: &Path, pattern: &str, call: impl FnOnce() -> T) -> T {
        let fail = dir.join("git.fail");
        std::fs::write(&fail, pattern).unwrap();
        let answer = call();
        std::fs::remove_file(&fail).unwrap();
        answer
    }

    /// How many descriptors this process holds open on the file at `path`,
    /// matched by inode through `/dev/fd` (macOS reports its own device
    /// number there, so only the inode is compared). A missing file or an
    /// unreadable `/dev/fd` counts as none.
    pub fn open_descriptors(path: &Path) -> usize {
        let Ok(target) = std::fs::metadata(path) else {
            return 0;
        };
        let Ok(entries) = std::fs::read_dir("/dev/fd") else {
            return 0;
        };
        entries
            .filter_map(|entry| std::fs::metadata(entry.ok()?.path()).ok())
            .filter(|open| open.is_file() && open.ino() == target.ino())
            .count()
    }

    /// Waits until this process holds at least `count` descriptors on the
    /// lock file at `path`: a positive signal that a waiter on another
    /// thread has opened it inside `mv_core::lock::acquire`, the step just
    /// before it polls the held `flock`. A waiter that never takes the
    /// lock never opens the file, so this fails after 30s instead of a
    /// short sleep passing whether or not the waiter was blocked.
    pub fn wait_for_open_descriptors(path: &Path, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let open = open_descriptors(path);
            if open >= count {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {count} open descriptors on {} (have {open})",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/support/process_inspection.rs"]
mod process_inspection;

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::thread;
    use std::time::Duration;

    pub(crate) struct TempRepo(pub PathBuf);
    impl TempRepo {
        pub(crate) fn new() -> Self {
            Self::with_initial_branch("main")
        }

        fn with_initial_branch(branch: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("mv-lanes-{}-{}", std::process::id(), nonce()));
            fs::create_dir(&path).unwrap();
            Self::init(fs::canonicalize(path).unwrap(), branch)
        }

        /// A repository in `path`, an existing canonical directory.
        fn init(path: PathBuf, branch: &str) -> Self {
            let repo = Self(path);
            repo.fixture_git(&["init", "-b", branch]);
            // Card `20261212-b-dd1ba7`: repo-local, so the production git
            // calls under test (lane worktrees, merges, reflog rewrites)
            // never start a detached auto gc or maintenance that could race
            // Drop's `remove_dir_all` or prune a vanished lane's metadata.
            for (key, value) in [
                ("user.name", "Lane Test"),
                ("user.email", "lane@example.invalid"),
                ("commit.gpgsign", "false"),
                ("gc.auto", "0"),
                ("maintenance.auto", "false"),
                ("gc.worktreePruneExpire", "never"),
            ] {
                repo.fixture_git(&["config", key, value]);
            }
            fs::write(repo.0.join(".gitignore"), ".multiverse/\nignored/\n").unwrap();
            fs::write(repo.0.join("README.md"), "initial\n").unwrap();
            repo.fixture_git(&["add", "."]);
            repo.fixture_git(&["commit", "-m", "initial"]);
            repo
        }
        /// The fixture's own git, isolated from the host's config by
        /// [`test_support::git`].
        fn fixture_git(&self, args: &[&str]) {
            let output = test_support::git()
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        fn store(&self) -> Worktrees {
            Worktrees::new(&self.0).unwrap()
        }
    }
    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn outcome_task(outcome: &PruneOutcome) -> &str {
        match outcome {
            PruneOutcome::Kept { task, .. }
            | PruneOutcome::WouldRemove { task, .. }
            | PruneOutcome::WouldArchive { task, .. }
            | PruneOutcome::Removed { task, .. }
            | PruneOutcome::Archived { task, .. } => task,
        }
    }

    /// A `sleep 3600` with its cwd in a lane, killed and reaped on drop so
    /// a failed assertion never leaks it. Card `20261123-b-491c58`: a
    /// shorter sleep can exit on its own while a loaded host's prune or
    /// merge is still running, leaving no live process to keep or refuse
    /// the lane for. Spawned with `process_group(0)` so Drop can use
    /// [`mv_core::proc::kill_own_group`].
    struct LaneChild(std::process::Child);
    impl LaneChild {
        fn sleep_in(dir: &Path) -> Self {
            use std::os::unix::process::CommandExt;
            Self(
                Command::new("sleep")
                    .arg("3600")
                    .current_dir(dir)
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            )
        }

        fn id(&self) -> u32 {
            self.0.id()
        }
    }
    impl Drop for LaneChild {
        fn drop(&mut self) {
            if mv_core::proc::kill_own_group(&mut self.0).is_err() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }

    /// Card `20261124-b-b3678e`: tell this thread's [`lane_cwd_pids`] that
    /// `pid` has its cwd at `cwd`, standing in for the host `lsof`/`/proc`
    /// probe no `mv-state` unit test reads.
    fn hold_lane_cwd(pid: u32, cwd: &Path) {
        LANE_CWD_PIDS.with(|pids| pids.borrow_mut().push((pid, cwd.to_path_buf())));
    }

    struct Observer {
        live: bool,
        recorded: usize,
    }
    impl Observer {
        fn idle() -> Self {
            Self {
                live: false,
                recorded: 0,
            }
        }
    }
    impl LaneObserver for Observer {
        fn check(&mut self, _: &Lane, _: bool) -> Result<()> {
            if self.live {
                Err(WorktreeError::Refused("live occupant".into()))
            } else {
                Ok(())
            }
        }
        fn record_prune(
            &mut self,
            lane: &Lane,
            _task_records: &[crate::index::IndexedRecord],
        ) -> Result<()> {
            assert!(lane.path.exists(), "outcome must precede removal");
            self.recorded += 1;
            Ok(())
        }
    }

    fn deep_old(path: &Path) {
        File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3 * 86400))
            .unwrap();
    }

    /// [`deep_old`] for `path` and everything under it, symlinks included
    /// (not followed).
    fn deep_old_tree(path: &Path) {
        if fs::symlink_metadata(path).unwrap().is_dir() {
            for entry in deep_prune_entries(path).unwrap() {
                deep_old_tree(&entry);
            }
        }
        let old = std::time::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_secs()
            .saturating_sub(3 * 86400);
        let old = rustix::fs::Timespec {
            tv_sec: old as i64,
            tv_nsec: 0,
        };
        rustix::fs::utimensat(
            rustix::fs::CWD,
            path,
            &rustix::fs::Timestamps {
                last_access: old,
                last_modification: old,
            },
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .unwrap();
    }

    fn deep_task(root: &Path, task: &str, status: &str, old: bool) -> PathBuf {
        let task = root.join(".multiverse/tasks").join(task);
        fs::create_dir_all(task.join("unknown-build-cache")).unwrap();
        fs::write(task.join("unknown-build-cache/data"), b"cache").unwrap();
        for (name, content) in [
            ("brief.md", "brief"),
            ("result.md", "result"),
            ("status", status),
            ("agent.log", "log"),
            ("notes", "small text"),
        ] {
            fs::write(task.join(name), content).unwrap();
        }
        fs::write(task.join("large.log"), vec![0xff; 9000]).unwrap();
        fs::write(task.join("binary"), [0xff]).unwrap();
        fs::write(task.join("large.txt"), vec![b'a'; 8193]).unwrap();
        if old {
            deep_old_tree(&task);
        }
        task
    }

    #[test]
    fn deep_prune_keeps_audit_logs_small_text_unfinished_and_young_tasks() {
        let repo = TempRepo::new();
        let finished = deep_task(&repo.0, "finished", "status=done\n", true);
        // Audit names must survive independently of the small-text rule.
        for name in ["brief.md", "result.md"] {
            fs::write(finished.join(name), vec![0xff; 8193]).unwrap();
        }
        let status = format!("status=done\n{}", "x".repeat(8193));
        fs::write(finished.join("status"), &status).unwrap();
        deep_old_tree(&finished);
        let running = deep_task(&repo.0, "running", "working\n", true);
        let young = deep_task(&repo.0, "young", "blocked\n", false);
        let expected = deep_prune_size(&finished.join("unknown-build-cache")) + 1 + 8193;
        let mut out = Vec::new();
        repo.store().deep_prune(&[], false, &mut out).unwrap();
        for name in [
            "brief.md",
            "result.md",
            "status",
            "agent.log",
            "large.log",
            "notes",
        ] {
            assert!(finished.join(name).is_file(), "lost {name}");
        }
        assert_eq!(
            fs::read(finished.join("brief.md")).unwrap(),
            vec![0xff; 8193]
        );
        assert_eq!(
            fs::read(finished.join("result.md")).unwrap(),
            vec![0xff; 8193]
        );
        assert_eq!(fs::read_to_string(finished.join("status")).unwrap(), status);
        for name in ["unknown-build-cache", "binary", "large.txt"] {
            assert!(!finished.join(name).exists(), "retained {name}");
            assert!(running.join(name).exists(), "swept unfinished task");
            assert!(young.join(name).exists(), "swept young task");
        }
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("deep kept running — task is in progress or has no terminal outcome"));
        assert!(out.contains("— task audit record"));
        assert!(out.contains("— log file"));
        assert!(out.contains("— small text file"));
        assert!(out.ends_with(&format!(
            "\ndeep cleanup: freed {expected} bytes in 3 path(s)\n"
        )));
    }

    /// Finding A32: a task's Markdown files are its audit record, so none is
    /// swept for its size or encoding. Other text keeps the 8192-byte limit.
    #[test]
    fn deep_prune_keeps_every_task_markdown_file_of_any_size() {
        let repo = TempRepo::new();
        let task = deep_task(&repo.0, "finished", "done\n", true);
        fs::write(task.join("findings.md"), vec![b'a'; 100_000]).unwrap();
        fs::write(task.join("latin1.md"), vec![0xe9; 8193]).unwrap();
        fs::write(task.join("findings.md.bin"), [0xff]).unwrap();
        fs::create_dir(task.join("directory.md")).unwrap();
        deep_old_tree(&task);
        let mut out = Vec::new();
        repo.store().deep_prune(&[], false, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        for (name, size) in [("findings.md", 100_000u64), ("latin1.md", 8193)] {
            assert_eq!(fs::metadata(task.join(name)).unwrap().len(), size);
            assert!(
                out.contains(&format!("{name} ({size} bytes) — task audit record")),
                "{out}"
            );
        }
        for name in ["findings.md.bin", "directory.md", "large.txt"] {
            assert!(!task.join(name).exists(), "retained {name}");
        }
    }

    /// Finding A32: editing a file in place leaves its directory's time
    /// alone, so an old directory can hold recent work, at any depth.
    #[test]
    fn deep_prune_keeps_a_task_whose_file_was_edited_in_place_recently() {
        let repo = TempRepo::new();
        let edited = deep_task(&repo.0, "edited", "done\n", true);
        fs::write(edited.join("large.txt"), vec![b'b'; 9000]).unwrap();
        let nested = deep_task(&repo.0, "nested", "done\n", true);
        fs::write(nested.join("unknown-build-cache/data"), b"fresh").unwrap();
        let untouched = deep_task(&repo.0, "untouched", "done\n", true);
        repo.store()
            .deep_prune(&[], false, &mut Vec::new())
            .unwrap();
        for task in [&edited, &nested] {
            for name in ["unknown-build-cache/data", "binary", "large.txt"] {
                assert!(task.join(name).exists(), "swept {name}");
            }
        }
        assert!(!untouched.join("large.txt").exists());
    }

    #[test]
    fn deep_prune_dry_run_preserves_every_candidate_and_counts_bytes() {
        let repo = TempRepo::new();
        let task = deep_task(&repo.0, "finished", "failed\n", true);
        let scratch = repo.0.join(".multiverse/scratch/tmp/old");
        fs::create_dir_all(&scratch).unwrap();
        fs::write(scratch.join("data"), b"scratch").unwrap();
        deep_old(&scratch.join("data"));
        deep_old(&scratch);
        let expected = deep_prune_size(&task.join("unknown-build-cache"))
            + 1
            + 8193
            + deep_prune_size(&scratch);
        let before = deep_prune_size(&task) + deep_prune_size(&scratch);
        let mut out = Vec::new();
        repo.store().deep_prune(&[], true, &mut out).unwrap();
        assert_eq!(before, deep_prune_size(&task) + deep_prune_size(&scratch));
        for path in [
            task.join("unknown-build-cache/data"),
            task.join("binary"),
            task.join("large.txt"),
            scratch.join("data"),
        ] {
            assert!(path.exists());
        }
        assert!(!repo.0.join(".multiverse/worktrees.lock").exists());
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("deep would remove"));
        assert!(out.ends_with(&format!(
            "\ndeep cleanup: would free {expected} bytes in 4 path(s) — nothing was changed\n"
        )));
    }

    #[test]
    fn deep_prune_project_scratch_uses_newest_descendant_and_never_follows_links() {
        let repo = TempRepo::new();
        let scratch = repo.0.join(".multiverse/scratch/tmp");
        fs::create_dir_all(scratch.join("recent-child")).unwrap();
        fs::write(scratch.join("recent-child/data"), "new").unwrap();
        deep_old(&scratch.join("recent-child"));
        fs::write(scratch.join("old-file"), "old").unwrap();
        deep_old(&scratch.join("old-file"));
        fs::write(scratch.join("young-file"), "young").unwrap();
        let external = repo.0.join("precious");
        fs::create_dir_all(&external).unwrap();
        fs::write(external.join("data"), "keep").unwrap();
        let task = deep_task(&repo.0, "finished", "done", true);
        std::os::unix::fs::symlink(&external, task.join("linked-cache")).unwrap();
        deep_old_tree(&task);
        repo.store()
            .deep_prune(&[], false, &mut Vec::new())
            .unwrap();
        assert!(!scratch.join("old-file").exists());
        assert!(scratch.join("young-file").exists());
        assert!(scratch.join("recent-child/data").exists());
        assert!(external.join("data").exists());
        assert!(fs::symlink_metadata(task.join("linked-cache")).is_err());

        fs::remove_dir_all(repo.0.join(".multiverse/tasks")).unwrap();
        std::os::unix::fs::symlink(&external, repo.0.join(".multiverse/tasks")).unwrap();
        repo.store()
            .deep_prune(&[], false, &mut Vec::new())
            .unwrap();
        assert!(external.join("data").exists());
    }

    #[test]
    fn deep_prune_finished_clean_lane_scratch_ignores_age_but_dirty_and_unfinished_survive() {
        let repo = TempRepo::new();
        let store = repo.store();
        let clean = store.create("clean", "HEAD").unwrap();
        let dirty = store.create("dirty", "HEAD").unwrap();
        let running = store.create("running", "HEAD").unwrap();
        for lane in [&clean, &dirty, &running] {
            deep_task(
                &lane.path,
                &lane.task,
                if lane.task == "running" {
                    "working"
                } else {
                    "done"
                },
                true,
            );
            let tmp = lane.path.join(".multiverse/scratch/tmp");
            for cache in [
                ".cache",
                ".lane-gocache",
                ".node-gyp",
                ".npm",
                ".pnpm-store",
                ".pytest_cache",
                ".yarn",
                "node_modules",
                "pytest-of-test",
                "pytest-tmp-test",
                "other",
            ] {
                fs::create_dir_all(tmp.join(cache)).unwrap();
                fs::write(tmp.join(cache).join("data"), "young").unwrap();
            }
        }
        fs::write(dirty.path.join("README.md"), "dirty").unwrap();
        let adopted = deep_task(&repo.0, "adopted", "done", true);
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-01-01T00:00:00Z\tevent=dispatch\ttask=adopted\tbranch=multiverse/dirty\n",
        )
        .unwrap();
        let lanes = [clean.clone(), dirty.clone(), running.clone()];
        store.deep_prune(&lanes, true, &mut Vec::new()).unwrap();
        assert!(clean
            .path
            .join(".multiverse/scratch/tmp/.cache/data")
            .exists());
        store.deep_prune(&lanes, false, &mut Vec::new()).unwrap();
        assert!(!clean.path.join(".multiverse/scratch/tmp/.cache").exists());
        assert!(!clean
            .path
            .join(".multiverse/scratch/tmp/pytest-tmp-test")
            .exists());
        assert!(clean
            .path
            .join(".multiverse/scratch/tmp/other/data")
            .exists());
        for lane in [&dirty, &running] {
            assert!(lane
                .path
                .join(".multiverse/scratch/tmp/.cache/data")
                .exists());
            assert!(lane
                .path
                .join(".multiverse/tasks")
                .join(&lane.task)
                .join("binary")
                .exists());
        }
        assert!(adopted.join("binary").exists());
    }

    #[test]
    fn deep_prune_log_outcomes_reset_on_redispatch_and_status_fallback_is_exact() {
        let repo = TempRepo::new();
        let recorded = deep_task(&repo.0, "recorded", "working", true);
        let redispatched = deep_task(&repo.0, "redispatched", "working", true);
        let fallback = deep_task(&repo.0, "fallback", " status=blocked \n", true);
        let malformed = deep_task(
            &repo.0,
            "malformed",
            "STATUS=done\nstatus= done\nDONE",
            true,
        );
        let missing = deep_task(&repo.0, "missing", "done", true);
        fs::remove_file(missing.join("status")).unwrap();
        deep_old(&missing);
        let history = [
            "event=dispatch\ttask=recorded",
            "event=result\ttask=recorded\tstatus=done",
            "event=dispatch\ttask=redispatched",
            "event=result\ttask=redispatched\tstatus=done",
            "event=dispatch\ttask=redispatched",
            "event=dispatch\ttask=fallback",
            "event=dispatch\ttask=malformed",
        ]
        .map(|line| format!("2026-01-01T00:00:00Z\t{line}\n"))
        .concat();
        fs::write(repo.0.join(".multiverse/routing.log"), history).unwrap();
        fs::write(recorded.join("boundary-text"), vec![b'a'; 8192]).unwrap();
        fs::create_dir(recorded.join("directory.log")).unwrap();
        fs::create_dir(recorded.join("brief.md-dir")).unwrap();
        deep_old_tree(&recorded);
        repo.store()
            .deep_prune(&[], false, &mut Vec::new())
            .unwrap();
        assert!(!recorded.join("binary").exists());
        assert!(!fallback.join("binary").exists());
        assert!(recorded.join("boundary-text").exists());
        assert!(!recorded.join("directory.log").exists());
        assert!(!recorded.join("brief.md-dir").exists());
        for task in [&redispatched, &malformed, &missing] {
            assert!(task.join("binary").exists());
        }
    }

    /// Finding B24. The fixture directory holds one file per rule, so each
    /// file still there names the rule that kept it.
    #[test]
    fn failed_start_evidence_past_retention_goes_only_when_recorded_and_unnamed() {
        let dir = mv_core::test_support::private_tempdir();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let repo = TempRepo::init(project, "main");
        let evidence = repo.0.join(".multiverse/evidence");
        fs::create_dir_all(&evidence).unwrap();
        let history = [
            "event=dispatch\ttask=expired",
            "event=result\ttask=expired\tstatus=failed\tstate=failed-to-start",
            "event=result\ttask=young\tstatus=failed\tstate=failed-to-start",
            "event=result\ttask=named\tstatus=failed\tstate=failed-to-start",
            "event=result\ttask=again\tstatus=failed\tstate=failed-to-start",
            "event=dispatch\ttask=again",
            "event=dispatch\ttask=open",
        ]
        .map(|line| format!("2026-01-01T00:00:00Z\t{line}\n"))
        .concat();
        fs::write(repo.0.join(".multiverse/routing.log"), history).unwrap();
        let day = Duration::from_secs(86400);
        let write = |name: &str, age: Duration| {
            let path = evidence.join(name);
            fs::write(&path, "reason: start-error\n").unwrap();
            File::open(&path)
                .unwrap()
                .set_modified(SystemTime::now() - age)
                .unwrap();
        };
        write("young-failed-to-start.txt", day * 29);
        for name in [
            "expired-failed-to-start.txt",
            "named-failed-to-start.txt",
            "again-failed-to-start.txt",
            "open-failed-to-start.txt",
            "unknown-failed-to-start.txt",
            "expired-secrets.txt",
            "expired-never-started-first-pane.txt",
            "20260101T000000Z-claude.txt",
        ] {
            write(name, day * 31);
        }
        std::os::unix::fs::symlink(
            repo.0.join("README.md"),
            evidence.join("expired-2-failed-to-start.txt"),
        )
        .unwrap();
        let names = || -> BTreeSet<String> {
            fs::read_dir(&evidence)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        };
        let before = names();
        // The same file reached through another spelling of the project path.
        let breakers = BreakerMap::from([(
            "claude".to_string(),
            crate::breaker_store::BreakerEntry {
                evidence_path: Some(
                    "/elsewhere/.multiverse/evidence/named-failed-to-start.txt".into(),
                ),
                ..Default::default()
            },
        )]);
        let store = repo.store();

        let mut out = Vec::new();
        store
            .prune_failed_start_evidence(&breakers, true, &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(names(), before, "a preview must not delete");
        assert!(
            out.ends_with(
                "\nevidence cleanup: would free 20 bytes in 1 path(s) — nothing was changed\n"
            ),
            "{out}"
        );

        let mut out = Vec::new();
        store
            .prune_failed_start_evidence(&breakers, false, &mut out)
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        let mut expected = before;
        assert!(expected.remove("expired-failed-to-start.txt"));
        assert_eq!(names(), expected);
        assert!(
            out.contains("named-failed-to-start.txt — named by a breaker entry"),
            "{out}"
        );
        for task in ["again", "open", "unknown"] {
            assert!(
                out.contains(&format!(
                    "{task}-failed-to-start.txt — task has no recorded outcome"
                )),
                "{out}"
            );
        }
        assert!(
            out.ends_with("\nevidence cleanup: freed 20 bytes in 1 path(s)\n"),
            "{out}"
        );
    }

    #[test]
    fn deep_prune_refuses_symlinked_parents_and_counts_only_successful_removals() {
        let repo = TempRepo::new();
        let outside = repo.0.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("precious"), "keep").unwrap();
        fs::create_dir(repo.0.join(".multiverse")).unwrap();
        std::os::unix::fs::symlink(&outside, repo.0.join(".multiverse/scratch")).unwrap();
        assert!(deep_prune_remove(&repo.0.join(".multiverse/scratch/precious"), &repo.0).is_err());
        assert_eq!(
            fs::read_to_string(outside.join("precious")).unwrap(),
            "keep"
        );
        let mut out = Vec::new();
        let mut cleanup = DeepPrune {
            project: &repo.0,
            dry_run: false,
            out: &mut out,
            bytes: 0,
            removed: 0,
        };
        cleanup
            .remove(&outside.join("missing"), &repo.0, "")
            .unwrap();
        assert_eq!((cleanup.bytes, cleanup.removed), (0, 0));
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("— could not remove:"));
    }

    #[test]
    fn deep_prune_empty_lane_does_not_authorize_young_scratch_cleanup() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("empty", "HEAD").unwrap();
        let tmp = lane.path.join(".multiverse/scratch/tmp/.cache");
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("data"), "keep").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse/tasks")).unwrap();
        store.deep_prune(&[lane], false, &mut Vec::new()).unwrap();
        assert!(tmp.join("data").exists());
    }

    #[test]
    fn branch_names_preserve_old_ids_but_new_roles_are_enforced() {
        assert_eq!(
            branch_name("20261101-fixer-abcdef").unwrap(),
            "multiverse/20261101-fixer-abcdef"
        );
        assert_eq!(
            lane_id("20261102", "builder", "012abc").unwrap(),
            "20261102-builder-012abc"
        );
        assert!(lane_id("20261102", "fixer", "012abc").is_err());
        for id in ["../escape", ".lane-venv-x", "-flag", "a/b", ""] {
            assert!(branch_name(id).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn utf8_path_refuses_a_non_utf8_lane_path() {
        use std::os::unix::ffi::OsStrExt;
        let path = Path::new(std::ffi::OsStr::from_bytes(b"/\xff"));
        let err = utf8_path(path).unwrap_err();
        assert!(err.to_string().contains("non-UTF-8 lane path"), "{err}");
    }

    #[test]
    fn lane_touched_files_lists_what_changed_since_the_lanes_own_cut_point() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        fs::write(lane.path.join("auth.rs"), "changed\n").unwrap();
        fs::write(lane.path.join("README.md"), "initial\nmore\n").unwrap();
        git(&lane.path, &["add", "."], None).unwrap();
        git(&lane.path, &["commit", "-m", "work"], None).unwrap();

        let mut touched = lane_touched_files(&repo.0, "20261101-fixer-abcdef").unwrap();
        touched.sort();
        assert_eq!(
            touched,
            vec!["README.md".to_string(), "auth.rs".to_string()]
        );
    }

    /// Finding A14: a rename must list the old name too, and a name git
    /// would quote must come back as itself.
    #[test]
    fn lane_touched_files_lists_both_rename_names_and_unquoted_paths() {
        let repo = TempRepo::new();
        let task = "20261101-fixer-abcdef";
        let lane = repo.store().create(task, "HEAD").unwrap();
        git(&lane.path, &["mv", "README.md", "MOVED.md"], None).unwrap();
        fs::write(lane.path.join("tab\tand \"quote\".rs"), "x\n").unwrap();
        fs::write(lane.path.join("\u{65e5}\u{672c}.rs"), "x\n").unwrap();
        git(&lane.path, &["add", "."], None).unwrap();
        git(&lane.path, &["commit", "-m", "work"], None).unwrap();

        let mut touched = lane_touched_files(&repo.0, task).unwrap();
        touched.sort();
        assert_eq!(
            touched,
            [
                "MOVED.md",
                "README.md",
                "tab\tand \"quote\".rs",
                "\u{65e5}\u{672c}.rs"
            ]
        );
        assert!(changed_paths(&repo.0, "no-such-ref..HEAD").is_err());
    }

    /// Finding A14: a `.multiverse/` file git would quote started with `"`,
    /// so the committed-audit-files refusal missed it.
    #[test]
    fn multiverse_commit_refusal_sees_a_path_git_would_quote() {
        let repo = TempRepo::new();
        let task = "20261101-fixer-abcdef";
        let lane = repo.store().create(task, "HEAD").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse")).unwrap();
        fs::write(lane.path.join(".multiverse/no\ttes.md"), "x\n").unwrap();
        git(&lane.path, &["add", "-f", ".multiverse/no\ttes.md"], None).unwrap();
        git(&lane.path, &["commit", "-m", "work"], None).unwrap();
        let refusal = multiverse_commit_refusal(&repo.0, task).unwrap().unwrap();
        assert!(refusal.ends_with(": .multiverse/no\\ttes.md"), "{refusal}");
    }

    /// Finding the cut point of a lane with no recorded base walks the
    /// history, so it keeps `git_timeout`'s deadline, not the quick one.
    /// Revert: take the base from `lane_base`.
    #[test]
    fn lane_touched_files_gives_merge_base_more_than_the_quick_deadline() {
        let repo = TempRepo::new();
        let task = "20261101-fixer-abcdef";
        let lane = repo.store().create(task, "HEAD").unwrap();
        fs::write(lane.path.join("work.rs"), "done\n").unwrap();
        git(&lane.path, &["add", "."], None).unwrap();
        git(&lane.path, &["commit", "-m", "work"], None).unwrap();
        let base_ref = format!("refs/multiverse/base/{task}");
        git(&repo.0, &["update-ref", "-d", &base_ref], None).unwrap();

        GIT_DEADLINES.with(std::cell::RefCell::take);
        assert_eq!(lane_touched_files(&repo.0, task).unwrap(), ["work.rs"]);
        let calls = GIT_DEADLINES.with(std::cell::RefCell::take);
        assert!(
            calls.contains(&("merge-base".to_string(), proc::GIT_TIMEOUT)),
            "{calls:?}"
        );
        assert!(
            calls.contains(&("diff".to_string(), proc::LONG_GIT_TIMEOUT)),
            "{calls:?}"
        );
    }

    #[test]
    fn lane_touched_files_refuses_a_branch_that_does_not_exist() {
        let repo = TempRepo::new();
        let err = lane_touched_files(&repo.0, "20261101-fixer-abcdef").unwrap_err();
        assert!(matches!(err, WorktreeError::Refused(_)));
    }

    /// `--wait`'s handback report (scout-gaps #4 remainder, card
    /// `20261105-b-5e4d10`): `uncommitted_changes` must distinguish a clean
    /// lane (`Ok("")`) from one git could not even read (`Err`) — never
    /// let the latter pass for the former.
    #[test]
    fn uncommitted_changes_reports_dirty_and_clean_lanes() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        let limit = proc::LONG_GIT_TIMEOUT;
        assert_eq!(uncommitted_changes(&lane.path, limit).unwrap(), "");

        fs::write(lane.path.join("scratch.txt"), "dirty\n").unwrap();
        let status = uncommitted_changes(&lane.path, limit).unwrap();
        assert!(status.contains("scratch.txt"), "{status}");

        let missing = uncommitted_changes(&repo.0.join("no-such-lane"), limit).unwrap_err();
        assert!(!missing.timed_out(), "{missing}");
    }

    #[test]
    fn has_commits_is_false_until_the_agent_commits() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        assert!(!has_commits(&repo.0, "20261101-fixer-abcdef").unwrap());

        fs::write(lane.path.join("work.rs"), "done\n").unwrap();
        git(&lane.path, &["add", "."], None).unwrap();
        git(&lane.path, &["commit", "-m", "work"], None).unwrap();
        assert!(has_commits(&repo.0, "20261101-fixer-abcdef").unwrap());
    }

    #[test]
    fn handback_tells_a_human_to_commit_first_when_dirty_and_uncommitted() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        fs::write(lane.path.join("scratch.txt"), "dirty\n").unwrap();

        let lines = handback(
            &repo.0,
            "20261101-fixer-abcdef",
            "multiverse/20261101-fixer-abcdef",
            &lane.path,
            &uncommitted_changes(&lane.path, proc::LONG_GIT_TIMEOUT),
        );
        assert!(lines[0].contains("never committed"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("add -A")), "{lines:?}");
    }

    #[test]
    fn handback_recommends_merge_when_clean_and_committed() {
        let repo = TempRepo::new();
        let store = repo.store();
        let branch = "multiverse/20261101-fixer-abcdef";
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        fs::write(lane.path.join("work.rs"), "done\n").unwrap();
        git(&lane.path, &["add", "."], None).unwrap();
        git(&lane.path, &["commit", "-m", "work"], None).unwrap();

        let status = uncommitted_changes(&lane.path, proc::LONG_GIT_TIMEOUT);
        let lines = handback(
            &repo.0,
            "20261101-fixer-abcdef",
            branch,
            &lane.path,
            &status,
        );
        assert!(
            lines.iter().any(|l| l.contains(&format!("merge {branch}"))),
            "{lines:?}"
        );
        assert!(!lines.iter().any(|l| l.contains("refused")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("discard")), "{lines:?}");
    }

    /// Card `20261229-b-090241`: a lane `git` could not describe may hold
    /// the only copy of something, so its handback says that and never offers
    /// the discard command, with or without commits on the branch.
    #[test]
    fn handback_never_offers_to_discard_a_lane_it_could_not_read() {
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "worktrees::tests::handback_never_offers_to_discard_a_lane_it_could_not_read",
                dir.path(),
            );
            return;
        };
        let repo = TempRepo::new();
        let task = "20261101-fixer-abcdef";
        let lane = repo.store().create(task, "HEAD").unwrap();
        let report = |limit: Duration| {
            let status = uncommitted_changes(&lane.path, limit);
            handback(&repo.0, task, &lane.branch, &lane.path, &status).join("\n")
        };
        let assert_unreadable = |report: &str, why: &str| {
            assert!(
                report.starts_with(&format!("The lane's state could not be read{why}.")),
                "{report}"
            );
            assert!(!report.contains("discard"), "{report}");
            assert!(!report.contains("worktree remove"), "{report}");
        };
        let (long, short) = (proc::LONG_GIT_TIMEOUT, Duration::from_millis(500));
        let merge = format!("merge {}", lane.branch);
        let status = "status --porcelain";
        for committed in [false, true] {
            if committed {
                fs::write(lane.path.join("work.rs"), "done\n").unwrap();
                git(&lane.path, &["add", "."], None).unwrap();
                git(&lane.path, &["commit", "-m", "work"], None).unwrap();
            }
            let failed = test_support::while_git_fails(&fake, status, || report(long));
            assert_unreadable(&failed, "");
            assert_eq!(failed.contains(&merge), committed, "{failed}");
            let hung = test_support::while_git_hangs(&fake, status, || report(short));
            assert_unreadable(&hung, ": git timed out");
        }

        // A clean checkout whose commits could not be looked up is no more
        // known than one whose files could not.
        let commits = "rev-parse --verify multiverse/*";
        let failed = test_support::while_git_fails(&fake, commits, || report(long));
        assert_unreadable(&failed, "");
        let hung = test_support::while_git_hangs(&fake, commits, || report(long));
        assert_unreadable(&hung, ": git timed out");

        // Once git answers, the same lane gets the whole handback.
        let readable = report(long);
        assert!(readable.starts_with("To review"), "{readable}");
        assert!(readable.contains("To discard it entirely:"), "{readable}");
    }

    /// Card `20261229-b-14a13e`: when `git` could not say whether the lane
    /// commits `.multiverse/` files, its handback says the check was not made
    /// and never offers the plain merge that would land them.
    #[test]
    fn handback_never_offers_a_merge_it_could_not_check_for_multiverse_files() {
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "worktrees::tests::\
                 handback_never_offers_a_merge_it_could_not_check_for_multiverse_files",
                dir.path(),
            );
            return;
        };
        let repo = TempRepo::new();
        let task = "20261101-fixer-abcdef";
        let lane = repo.store().create(task, "HEAD").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse")).unwrap();
        fs::write(lane.path.join(".multiverse/notes.md"), "x\n").unwrap();
        git(&lane.path, &["add", "-f", ".multiverse/notes.md"], None).unwrap();
        git(&lane.path, &["commit", "-m", "work"], None).unwrap();
        let status = uncommitted_changes(&lane.path, proc::LONG_GIT_TIMEOUT);
        let report = || handback(&repo.0, task, &lane.branch, &lane.path, &status).join("\n");
        let assert_unchecked = |report: &str, why: &str| {
            let said = format!(
                "To land it: the check for committed .multiverse files could not be made{why}."
            );
            assert!(report.contains(&said), "{report}");
            assert!(
                !report.contains(&format!("merge {}", lane.branch)),
                "{report}"
            );
        };
        let limit = Duration::from_secs(2);
        for query in [
            "rev-parse --verify --quiet refs/heads/*",
            "diff --name-only *",
        ] {
            assert_unchecked(&test_support::while_git_fails(&fake, query, report), "");
            assert_unchecked(
                &test_support::while_git_hangs_for(&fake, query, limit, report),
                ": git timed out",
            );
        }

        // Once git answers, the same lane is refused for what it commits.
        let checked = report();
        assert!(checked.contains("To land it: refused"), "{checked}");
        assert!(checked.contains(".multiverse/notes.md"), "{checked}");
    }

    /// Lane and the project's main checkout both edit the same file after
    /// the recorded cut point. `merge_readiness` must notice regardless of
    /// whether that checkout's branch is named `main`.
    fn merge_readiness_after_overlapping_trunk_and_lane_edits(repo: &TempRepo) -> Option<String> {
        let store = repo.store();
        let task = "20261101-fixer-abcdef";
        let lane = store.create(task, "HEAD").unwrap();
        fs::write(lane.path.join("README.md"), "lane\n").unwrap();
        git(&lane.path, &["add", "README.md"], None).unwrap();
        git(&lane.path, &["commit", "-m", "lane edit"], None).unwrap();
        fs::write(repo.0.join("README.md"), "trunk\n").unwrap();
        git(&repo.0, &["add", "README.md"], None).unwrap();
        git(&repo.0, &["commit", "-m", "trunk edit"], None).unwrap();
        merge_readiness(&repo.0, task)
    }

    #[test]
    fn merge_readiness_warns_when_main_moved_and_both_changed_a_file() {
        let repo = TempRepo::new();
        let warning = merge_readiness_after_overlapping_trunk_and_lane_edits(&repo).unwrap();
        assert!(warning.contains("README.md"), "{warning}");
    }

    #[test]
    fn merge_readiness_warns_when_master_moved_and_both_changed_a_file() {
        let repo = TempRepo::with_initial_branch("master");
        let warning = merge_readiness_after_overlapping_trunk_and_lane_edits(&repo);
        assert!(
            warning.is_some(),
            "a trunk named master must still report the moved-trunk overlap"
        );
        let warning = warning.unwrap();
        assert!(warning.contains("README.md"), "{warning}");
    }

    #[test]
    fn merge_readiness_warns_when_the_changed_files_cannot_be_listed() {
        let repo = TempRepo::new();
        merge_readiness_after_overlapping_trunk_and_lane_edits(&repo).unwrap();
        let branch = "refs/heads/multiverse/20261101-fixer-abcdef";
        git(&repo.0, &["update-ref", "-d", branch], None).unwrap();
        let warning = merge_readiness(&repo.0, "20261101-fixer-abcdef").unwrap();
        assert!(warning.contains("could not be listed"), "{warning}");
    }

    #[test]
    fn multiverse_commit_refusal_flags_a_force_added_result_file_but_exempts_roster() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse/tasks/20261101-fixer-abcdef")).unwrap();
        fs::write(
            lane.path
                .join(".multiverse/tasks/20261101-fixer-abcdef/result.md"),
            "done\n",
        )
        .unwrap();
        fs::write(lane.path.join(".multiverse/roster.toml"), "x = 1\n").unwrap();
        git(
            &lane.path,
            &[
                "add",
                "-f",
                ".multiverse/tasks/20261101-fixer-abcdef/result.md",
                ".multiverse/roster.toml",
            ],
            None,
        )
        .unwrap();
        git(&lane.path, &["commit", "-m", "oops"], None).unwrap();

        let refusal = multiverse_commit_refusal(&repo.0, "20261101-fixer-abcdef")
            .unwrap()
            .unwrap();
        assert!(refusal.contains("result.md"), "{refusal}");
        assert!(
            !refusal.contains("roster.toml"),
            "roster.toml is the one file a project genuinely commits: {refusal}"
        );

        let lines = handback(
            &repo.0,
            "20261101-fixer-abcdef",
            "multiverse/20261101-fixer-abcdef",
            &lane.path,
            &uncommitted_changes(&lane.path, proc::LONG_GIT_TIMEOUT),
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("refused: .multiverse commit")),
            "{lines:?}"
        );
    }

    /// Scout-gaps #27 (card `20261105-b-5e4d10`): diff-scope re-review needs
    /// a durable "last reviewed at" marker per lane, independent of the
    /// lane's worktree ever existing on disk.
    #[test]
    fn record_reviewed_marks_the_branch_tip_and_last_reviewed_commit_reads_it_back() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        assert_eq!(last_reviewed_commit(&repo.0, "20261101-fixer-abcdef"), None);

        fs::write(lane.path.join("work.rs"), "v1\n").unwrap();
        git(&lane.path, &["add", "."], None).unwrap();
        git(&lane.path, &["commit", "-m", "v1"], None).unwrap();
        let v1 = git(&lane.path, &["rev-parse", "HEAD"], None)
            .unwrap()
            .trim()
            .to_string();

        record_reviewed(&repo.0, "20261101-fixer-abcdef", None);
        assert_eq!(
            last_reviewed_commit(&repo.0, "20261101-fixer-abcdef"),
            Some(v1.clone())
        );

        // A second round of commits moves the branch tip; the marker must
        // not move until `record_reviewed` is called again.
        fs::write(lane.path.join("work.rs"), "v2\n").unwrap();
        git(&lane.path, &["add", "."], None).unwrap();
        git(&lane.path, &["commit", "-m", "v2"], None).unwrap();
        assert_eq!(
            last_reviewed_commit(&repo.0, "20261101-fixer-abcdef"),
            Some(v1)
        );

        // An explicit `--commits` override stamps exactly that sha, not the
        // tip — a reviewer handed a commit list ending before the tip must
        // not have the marker silently jump past what it actually reviewed.
        let v2 = git(&lane.path, &["rev-parse", "HEAD"], None)
            .unwrap()
            .trim()
            .to_string();
        record_reviewed(&repo.0, "20261101-fixer-abcdef", Some(&v2));
        assert_eq!(
            last_reviewed_commit(&repo.0, "20261101-fixer-abcdef"),
            Some(v2)
        );
    }

    #[test]
    fn record_reviewed_is_silently_a_no_op_for_an_unknown_task_with_no_explicit_commit() {
        let repo = TempRepo::new();
        record_reviewed(&repo.0, "20261101-fixer-abcdef", None);
        assert_eq!(last_reviewed_commit(&repo.0, "20261101-fixer-abcdef"), None);
    }

    #[test]
    fn create_adopt_and_silent_non_lane_discovery() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        let root = lane.path.parent().unwrap();
        fs::create_dir(root.join(".lane-venv-helper")).unwrap();
        fs::write(root.join("foreign-file"), "keep").unwrap();
        std::os::unix::fs::symlink(&lane.path, root.join("symlink-lane")).unwrap();
        assert_eq!(store.lanes().unwrap(), vec![lane.clone()]);
        assert_eq!(
            store.adopt(&lane.task, &mut Observer::idle()).unwrap(),
            lane
        );
        assert!(store.create("20261101-FIXER-ABCDEF", "HEAD").is_err());
        assert!(store
            .adopt(
                &lane.task,
                &mut Observer {
                    live: true,
                    recorded: 0
                }
            )
            .is_err());
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(matches!(&outcomes[0], PruneOutcome::Removed { .. }));
        assert!(root.join(".lane-venv-helper").is_dir());
        assert_eq!(
            fs::read_to_string(root.join("foreign-file")).unwrap(),
            "keep"
        );
    }

    /// `--into` must refuse a lane whose own task was actually dispatched
    /// (its `.multiverse/tasks/<task>` directory exists — `write_brief`'s
    /// own evidence of a real attempt) and never recorded a terminal
    /// status — the exact "no occupant task still unsettled" guarantee
    /// `RealDispatchStore::prepare`'s own doc comment claims `adopt` gives
    /// parity with `prune` on. Before this fix, `adopt` called only
    /// `observer.check`, never `terminal_statuses` — the same gap
    /// `prune_keeps_a_lane_with_no_recorded_pane_on_missing_status_alone`
    /// documents `HerdrLaneObserver::check` alone "stepping aside" on, with
    /// `terminal_statuses` as `prune`'s own backstop. A crash between
    /// `write_brief` and the first `event=started` routing-log record (no
    /// pane ever minted) leaves exactly this shape: a task directory with
    /// no status and no pane for `HerdrLaneObserver` to ever find live.
    #[test]
    fn adopt_refuses_a_lane_whose_own_task_was_dispatched_but_never_settled() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks").join(&lane.task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("brief.md"), "scoped task\n").unwrap();

        let error = store.adopt(&lane.task, &mut Observer::idle()).unwrap_err();
        assert!(
            error.to_string().contains("missing terminal status"),
            "{error}"
        );

        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        assert_eq!(
            store.adopt(&lane.task, &mut Observer::idle()).unwrap(),
            lane
        );
    }

    /// Critic finding 5: `branch_exists` is what lets a caller detect a
    /// same-day task-id collision and rebind, instead of only ever
    /// learning about it from a failed `create`.
    #[test]
    fn branch_exists_reports_a_created_lanes_branch_and_nothing_else() {
        let repo = TempRepo::new();
        let store = repo.store();
        assert!(!store.branch_exists("20261101-fixer-abcdef").unwrap());
        store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        assert!(store.branch_exists("20261101-fixer-abcdef").unwrap());
        assert!(!store.branch_exists("20261101-fixer-ffffff").unwrap());
    }

    #[test]
    fn live_dirty_unmerged_and_ignored_lanes_refuse_prune_even_with_force() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let result = store
            .prune(
                &mut Observer {
                    live: true,
                    recorded: 0,
                },
                true,
                false,
                &[],
            )
            .unwrap();
        assert!(matches!(&result[0], PruneOutcome::Kept { reason, .. } if reason.contains("live")));
        fs::write(lane.path.join("README.md"), "dirty").unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), true, false, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("uncommitted"))
        );
        git(&lane.path, &["add", "README.md"], None).unwrap();
        git(&lane.path, &["commit", "-m", "unique"], None).unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), true, false, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("not merged"))
        );
        assert!(store.reclaim("owner").is_err());
        git(&repo.0, &["merge", "--ff-only", &lane.branch], None).unwrap();
        fs::create_dir(lane.path.join("ignored")).unwrap();
        fs::write(lane.path.join("ignored/data"), "unrescued").unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), true, false, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("ignored"))
        );
        assert!(lane.path.exists());
    }

    /// Card `20261124-b-458d3f`: a clean, failed-to-start lane whose `done`
    /// status outlived its `result.md` — in the lane's own copy or, after
    /// `--rescue`, the project's — was kept on a bare "No such file or
    /// directory (os error 2)" even with `force`, the ENOENT coming from
    /// `terminal_statuses` reading that missing `result.md`. Without
    /// `force` (and with nothing in the routing log) it is still kept, but
    /// the reason names the missing file; with `force` it is removed.
    #[test]
    fn prune_treats_a_done_lanes_missing_result_as_absent() {
        let task = "20261124-builder-458d3f";
        for rescued in [false, true] {
            let repo = TempRepo::new();
            let store = repo.store();
            let lane = store.create(task, "HEAD").unwrap();
            let root = if rescued { &repo.0 } else { &lane.path };
            let task_dir = root.join(".multiverse/tasks").join(task);
            fs::create_dir_all(&task_dir).unwrap();
            fs::write(task_dir.join("status"), "done\n").unwrap();
            let missing = task_dir.join("result.md");

            let kept = store
                .prune(&mut Observer::idle(), false, false, &[])
                .unwrap();
            let PruneOutcome::Kept { reason, .. } = &kept[0] else {
                panic!("rescued={rescued}: expected Kept, got {:?}", kept[0]);
            };
            assert!(
                reason.contains(&missing.display().to_string()) && !reason.contains("os error"),
                "rescued={rescued}: {reason}"
            );
            assert!(lane.path.exists());

            let outcomes = store
                .prune(&mut Observer::idle(), true, false, &[])
                .unwrap();
            assert!(
                matches!(&outcomes[0], PruneOutcome::Removed { .. }),
                "rescued={rescued}: {:?}",
                outcomes[0]
            );
            assert!(!lane.path.exists());
        }
    }

    /// The same missing `result.md` needs no `force` once the routing log
    /// already records a terminal outcome for the task — the log is the
    /// authority, exactly as for a missing status file.
    #[test]
    fn prune_accepts_a_missing_result_when_the_log_records_an_outcome() {
        let repo = TempRepo::new();
        let store = repo.store();
        let task = "20261124-builder-458d3f";
        let lane = store.create(task, "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-11-24T07:00:00Z\tevent=dispatch\ttask={task}\tbranch={}\n\
                 2026-11-24T07:05:00Z\tevent=result\ttask={task}\tstatus=failed\n",
                lane.branch
            ),
        )
        .unwrap();
        let outcomes = store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::WouldRemove { .. }),
            "{:?}",
            outcomes[0]
        );
    }

    /// Treating a missing `result.md` as absent relaxes only that file:
    /// a dirty or unmerged-committed lane is still kept, even with `force`.
    #[test]
    fn prune_still_refuses_a_dirty_or_committed_lane_missing_its_result() {
        let repo = TempRepo::new();
        let store = repo.store();
        let task = "20261124-builder-458d3f";
        let lane = store.create(task, "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(lane.path.join("README.md"), "dirty").unwrap();
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::Kept { reason, .. } if reason.contains("uncommitted")),
            "{:?}",
            outcomes[0]
        );
        git(&lane.path, &["commit", "-am", "unique"], None).unwrap();
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::Kept { reason, .. } if reason.contains("not merged")),
            "{:?}",
            outcomes[0]
        );
        assert!(lane.path.exists());
    }

    /// The I/O error itself names its path, so any other missing file a
    /// guarded read trips over is no longer a bare "os error 2".
    #[test]
    fn read_regular_names_the_missing_path() {
        let repo = TempRepo::new();
        let relative = Path::new(".multiverse/tasks/20261124-builder-458d3f/result.md");
        fs::create_dir_all(repo.0.join(relative).parent().unwrap()).unwrap();
        let error = read_regular(&repo.0, relative).unwrap_err();
        assert!(
            matches!(&error, WorktreeError::Io(e) if e.kind() == io::ErrorKind::NotFound),
            "{error:?}"
        );
        assert!(
            error
                .to_string()
                .contains(&repo.0.join(relative).display().to_string()),
            "expected the missing path in {error}"
        );
    }

    /// Card `20261108-b-51a656`: a finished lane `prune` keeps anyway (here,
    /// for an uncommitted change) still loses its own lane-root `target/`,
    /// since nothing regenerable should survive a finished, idle lane —
    /// everything else about the lane, including files `prune` has no
    /// reason to touch, must survive untouched.
    #[test]
    fn prune_frees_lane_root_target_for_a_kept_terminal_lane() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        let target = lane.path.join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(target.join("debug/build-artifact"), vec![0u8; 4096]).unwrap();
        let target_size = deep_prune_size(&target);
        assert!(target_size > 0);
        fs::write(lane.path.join("README.md"), "dirty").unwrap();

        let outcomes = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        match &outcomes[0] {
            PruneOutcome::Kept {
                reason,
                target_freed,
                ..
            } => {
                assert!(reason.contains("uncommitted"));
                assert_eq!(*target_freed, Some(target_size));
            }
            other => panic!("expected Kept, got {other:?}"),
        }
        assert!(lane.path.exists(), "the lane itself must survive");
        assert!(!target.exists(), "target/ must be gone");
        assert!(
            lane.path.join("README.md").exists(),
            "unrelated files must survive"
        );
    }

    /// A lane still doing live work must never lose its `target/`, even
    /// though it already has a terminal status file — the pane, not the
    /// status, is what decides this.
    #[test]
    fn prune_leaves_lane_root_target_untouched_for_a_live_lane() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        fs::create_dir_all(lane.path.join("target/debug")).unwrap();
        fs::write(lane.path.join("target/debug/build-artifact"), b"x").unwrap();

        let outcomes = store
            .prune(
                &mut Observer {
                    live: true,
                    recorded: 0,
                },
                false,
                false,
                &[],
            )
            .unwrap();
        assert!(matches!(
            &outcomes[0],
            PruneOutcome::Kept {
                target_freed: None,
                ..
            }
        ));
        assert!(
            lane.path.join("target").exists(),
            "a live lane's target/ must survive"
        );
    }

    /// `occupant_tasks` folds in every task the project's routing log ever
    /// dispatched onto this lane's branch, which is exactly how an
    /// unfinished `--into` follow-up is detected here too: the lane's own
    /// task is done, but the follow-up occupant has no terminal status, so
    /// `terminal_statuses` refuses and `target/` is left alone.
    #[test]
    fn prune_leaves_lane_root_target_untouched_for_an_unfinished_into_followup() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        fs::create_dir_all(lane.path.join("target/debug")).unwrap();
        fs::write(lane.path.join("target/debug/build-artifact"), b"x").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=followup\tbranch={}\n",
                lane.branch
            ),
        )
        .unwrap();

        let outcomes = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        match &outcomes[0] {
            PruneOutcome::Kept {
                reason,
                target_freed,
                ..
            } => {
                assert!(reason.contains("followup"), "reason was: {reason}");
                assert_eq!(*target_freed, None);
            }
            other => panic!("expected Kept, got {other:?}"),
        }
        assert!(lane.path.join("target").exists());
    }

    /// `--dry-run` must report the exact bytes a same-flags real run would
    /// free, and delete nothing.
    #[test]
    fn prune_dry_run_reports_lane_root_target_bytes_without_deleting() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        let target = lane.path.join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(target.join("debug/build-artifact"), vec![0u8; 2048]).unwrap();
        fs::write(lane.path.join("README.md"), "dirty").unwrap();
        let target_size = deep_prune_size(&target);

        let preview = store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        match &preview[0] {
            PruneOutcome::Kept { target_freed, .. } => {
                assert_eq!(*target_freed, Some(target_size))
            }
            other => panic!("expected Kept, got {other:?}"),
        }
        assert!(target.exists(), "dry run must not delete target/");
        assert_eq!(
            deep_prune_size(&target),
            target_size,
            "dry run must not change target/'s bytes"
        );

        let real = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        match &real[0] {
            PruneOutcome::Kept { target_freed, .. } => {
                assert_eq!(*target_freed, Some(target_size))
            }
            other => panic!("expected Kept, got {other:?}"),
        }
        assert!(!target.exists(), "the real run must delete target/");
    }

    /// Writes `.cargo/config.toml` directly into `repo`'s own working tree
    /// (never committed — `shared_build_root` reads `self.project`'s own
    /// checkout, not any lane's, so this never needs to reach a lane's
    /// checked-out tree the way a real `cargo metadata` call would).
    fn write_build_dir_template(repo: &TempRepo, template: &str) {
        fs::create_dir_all(repo.0.join(".cargo")).unwrap();
        fs::write(
            repo.0.join(".cargo/config.toml"),
            format!("[build]\nbuild-dir = \"{template}\"\n"),
        )
        .unwrap();
    }

    /// A fake cargo dep-info (`.d`) file under `hash_dir`, naming each of
    /// `workspace_paths` on its own line — the same shape `find_build_dir`'s
    /// own scan looks for, standing in for a real `cargo build` here since
    /// this feature never runs cargo at all (card `20261115-b-47f043`,
    /// second attempt).
    fn write_build_evidence(hash_dir: &Path, workspace_paths: &[&Path]) {
        let deps = hash_dir.join("debug/deps");
        fs::create_dir_all(&deps).unwrap();
        let content: String = workspace_paths
            .iter()
            .map(|path| format!("{}/src/lib.rs\n", path.display()))
            .collect();
        fs::write(deps.join("fixture.d"), content).unwrap();
    }

    /// `shared_root`'s own real two-level hash-dir shape — a 2-hex-digit
    /// bucket, then a 14-hex-digit leaf — rather than the single flat
    /// level earlier fixtures here used, which no longer matches what
    /// `hash_dir_candidates` will ever consider a candidate. `leaf` is
    /// padded to 14 hex digits so callers can pass a short, readable
    /// literal (`"1"`, `"2"`, …) and still get a shape that passes
    /// `is_hash_component`.
    fn hash_dir(shared_root: &Path, bucket: &str, leaf: &str) -> PathBuf {
        shared_root.join(bucket).join(format!("{leaf:0>14}"))
    }

    /// Scopes `CARGO_HOME` to a throwaway directory for the duration of a
    /// `shared_build_root`/`cargo_cache_home` resolution a test makes, so
    /// `{cargo-cache-home}` never resolves into the real, shared `~/.cargo`.
    /// The directory is canonical (`private_tempdir`), including on hosts
    /// where `TMPDIR` is a symlink alias (`/var` vs `/private/var` on
    /// macOS), so computed hash dirs and `read_dir` listings under it
    /// compare equal. Also clears inherited `CARGO_BUILD_BUILD_DIR` (the
    /// Nexus and every lane export one) so `{cargo-cache-home}` templates
    /// are not shadowed; `BuildDirEnvGuard::set` can still pin a different
    /// override while this guard is held. `std::env::set_var` is
    /// process-wide, so concurrent tests touching this still need the lock
    /// even though each uses its own directory — same save/restore-under-
    /// a-lock shape as `mv_config::load`'s own `StateDirEnvGuard`. This
    /// lock is *not* shared with `BuildDirEnvGuard`: tests nest both
    /// guards, and a shared `Mutex` would deadlock. Owns the throwaway
    /// directory itself (card `20261115-b-c8065f`: the directory used to
    /// outlive the guard and leak into `TMPDIR`), so dropping the guard
    /// also removes it.
    struct CargoHomeEnvGuard {
        dir: PathBuf,
        previous: Option<std::ffi::OsString>,
        previous_build_dir: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
        _temp: tempfile::TempDir,
    }
    impl CargoHomeEnvGuard {
        fn new() -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let temp = mv_core::test_support::private_tempdir();
            let dir = temp.path().to_path_buf();
            let previous = std::env::var_os("CARGO_HOME");
            let previous_build_dir = std::env::var_os("CARGO_BUILD_BUILD_DIR");
            std::env::set_var("CARGO_HOME", &dir);
            std::env::remove_var("CARGO_BUILD_BUILD_DIR");
            Self {
                dir,
                previous,
                previous_build_dir,
                _lock: held,
                _temp: temp,
            }
        }
    }
    impl Drop for CargoHomeEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("CARGO_HOME", value),
                None => std::env::remove_var("CARGO_HOME"),
            }
            match self.previous_build_dir.take() {
                Some(value) => std::env::set_var("CARGO_BUILD_BUILD_DIR", value),
                None => std::env::remove_var("CARGO_BUILD_BUILD_DIR"),
            }
        }
    }

    /// Scopes `CARGO_BUILD_BUILD_DIR` to a value a test supplies for its own
    /// duration, restoring it on drop — same save/restore-under-a-lock
    /// shape as `CargoHomeEnvGuard` just above, needed for the same reason:
    /// `std::env::set_var` is process-wide (card `20261115-b-98b977`).
    /// `lock()` is shared by both `set` and `cleared` below — a `static`
    /// local to just one of them would not serialize against the other,
    /// so a test that only clears the variable could still race a
    /// concurrent test that sets it to a different value (fix round,
    /// card `20261115-b-98b977`: the Nexus and every lane export
    /// `CARGO_BUILD_BUILD_DIR` to their own `$TMPDIR` path, so any test
    /// reaching `shared_build_root` without pinning this variable under
    /// the same lock inherits whichever value won the race).
    struct BuildDirEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl BuildDirEnvGuard {
        fn lock() -> std::sync::MutexGuard<'static, ()> {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            LOCK.lock().unwrap_or_else(|e| e.into_inner())
        }

        fn set(value: &str) -> Self {
            let held = Self::lock();
            let previous = std::env::var_os("CARGO_BUILD_BUILD_DIR");
            std::env::set_var("CARGO_BUILD_BUILD_DIR", value);
            Self {
                previous,
                _lock: held,
            }
        }

        /// Clears any inherited `CARGO_BUILD_BUILD_DIR` for the duration of
        /// a test that means to exercise `shared_build_root`'s own
        /// `.cargo/config.toml` fallback: an inherited override (the Nexus
        /// and every lane export one to a `$TMPDIR` path with no
        /// `{workspace-path-hash}` placeholder) would otherwise shadow that
        /// fallback and resolve to `None` instead.
        fn cleared() -> Self {
            let held = Self::lock();
            let previous = std::env::var_os("CARGO_BUILD_BUILD_DIR");
            std::env::remove_var("CARGO_BUILD_BUILD_DIR");
            Self {
                previous,
                _lock: held,
            }
        }
    }
    impl Drop for BuildDirEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("CARGO_BUILD_BUILD_DIR", value),
                None => std::env::remove_var("CARGO_BUILD_BUILD_DIR"),
            }
        }
    }

    /// Prepends `dir` to `PATH` for the duration of a test, restoring the
    /// original value on drop — used only to put a fake, recording
    /// `cargo`/`rustup` ahead of the real ones so a test can prove neither
    /// is ever invoked (card `20261115-b-47f043`, second attempt: the first
    /// attempt's `cargo metadata` call ran rustup inside every lane).
    struct PathEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl PathEnvGuard {
        fn prepend(dir: &Path) -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::var_os("PATH");
            let mut new_path = std::ffi::OsString::from(dir);
            if let Some(existing) = &previous {
                new_path.push(":");
                new_path.push(existing);
            }
            std::env::set_var("PATH", &new_path);
            Self {
                previous,
                _lock: held,
            }
        }
    }
    impl Drop for PathEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("PATH", value),
                None => std::env::remove_var("PATH"),
            }
        }
    }

    /// A shell script at `path` that records its own invocation by
    /// creating `marker`, then exits non-zero — so a test using this as a
    /// fake `cargo`/`rustup` fails loudly (via the real command it stands
    /// in for erroring) if production code ever actually runs it, rather
    /// than silently succeeding and masking the call.
    fn write_fake_executable(path: &Path, marker: &Path) {
        let script = format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display());
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A throwaway directory for fake `cargo`/`rustup` stand-ins, removed
    /// on drop (card `20261115-b-c8065f`: it used to leak into `TMPDIR`).
    /// `Deref`s to `Path` so call sites read exactly like the plain
    /// `PathBuf` this replaced.
    struct TempBinDir(PathBuf);
    impl TempBinDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mv-fake-bin-{}-{}",
                std::process::id(),
                nonce()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl std::ops::Deref for TempBinDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempBinDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A throwaway workspace directory in `TMPDIR` that a build-evidence
    /// fixture names, removed on drop — including unwind — so a panic
    /// cannot leak `mv-live-workspace-*` dirs (card `20261122-b-40b12b`).
    struct TempWorkspace(PathBuf);
    impl TempWorkspace {
        fn live(bucket: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mv-live-workspace-{bucket}-{}-{}",
                std::process::id(),
                nonce()
            ));
            let guard = Self(path);
            write_workspace_marker(&guard.0);
            guard
        }
    }
    impl std::ops::Deref for TempWorkspace {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A `CARGO_BUILD_BUILD_DIR` override root a test points `{workspace-
    /// path-hash}` templates at — never created directly, only implied by
    /// `write_build_evidence`'s own `create_dir_all` underneath it, but
    /// still a `TMPDIR` entry that must not survive the test (card
    /// `20261115-b-c8065f`: `prune` only ever removes the leaf hash dir it
    /// resolved, never this root).
    struct TempOverrideRoot(PathBuf);
    impl TempOverrideRoot {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mv-build-override-{}-{}",
                std::process::id(),
                nonce()
            ));
            Self(dir)
        }
    }
    impl std::ops::Deref for TempOverrideRoot {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempOverrideRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Card `20261115-b-47f043`, second attempt: a lane `--prune` actually
    /// removes must also lose its own per-worktree cargo build-dir, found
    /// read-only under the shared build root (no `cargo`/`rustup`
    /// subprocess — see `find_build_dir`) — the main checkout's own
    /// build-dir, and an unrelated sibling hash dir, both under the same
    /// shared root, must survive untouched. `--dry-run` must report the
    /// same bytes a real run would free, deleting nothing.
    #[test]
    fn prune_removes_a_removed_lanes_build_dir() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let lane_hash_dir = hash_dir(&shared_root, "2a", "1");
        write_build_evidence(&lane_hash_dir, &[&lane.path]);
        let main_hash_dir = hash_dir(&shared_root, "5a", "2");
        write_build_evidence(&main_hash_dir, &[&repo.0]);
        let sibling_hash_dir = hash_dir(&shared_root, "8b", "3");
        write_build_evidence(
            &sibling_hash_dir,
            &[&repo.0.join(".multiverse/worktrees/other-task")],
        );
        let lane_build_size = deep_prune_size(&lane_hash_dir);

        let preview = store.prune(&mut Observer::idle(), true, true, &[]).unwrap();
        match &preview[0] {
            PruneOutcome::WouldRemove {
                build_dir_freed, ..
            } => assert_eq!(*build_dir_freed, Some(lane_build_size)),
            other => panic!("expected WouldRemove, got {other:?}"),
        }
        assert!(
            lane_hash_dir.exists(),
            "dry run must not delete the build-dir"
        );

        let real = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        match &real[0] {
            PruneOutcome::Removed {
                build_dir_freed, ..
            } => assert_eq!(*build_dir_freed, Some(lane_build_size)),
            other => panic!("expected Removed, got {other:?}"),
        }
        assert!(
            !lane_hash_dir.exists(),
            "the real run must delete the lane's build-dir"
        );
        assert!(
            main_hash_dir.exists(),
            "the main checkout's own build-dir must survive"
        );
        assert!(
            sibling_hash_dir.exists(),
            "an unrelated hash dir must survive"
        );
    }

    /// Card `20261119-b-73759c`: without the CLI's `--yes`
    /// (`free_caches: false`) a real prune still removes the lane, but its
    /// build-dir is only measured — the same bytes a dry run reports — and
    /// stays on disk.
    #[test]
    fn prune_without_free_caches_removes_the_lane_but_keeps_its_build_dir() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let lane_hash_dir = hash_dir(&shared_root, "2a", "1");
        write_build_evidence(&lane_hash_dir, &[&lane.path]);
        let lane_build_size = deep_prune_size(&lane_hash_dir);

        let real = store
            .prune_with_ignored(&mut Observer::idle(), true, false, false, false, &[])
            .unwrap();
        match &real[0] {
            PruneOutcome::Removed {
                build_dir_freed, ..
            } => assert_eq!(*build_dir_freed, Some(lane_build_size)),
            other => panic!("expected Removed, got {other:?}"),
        }
        assert!(!lane.path.exists(), "the lane itself is still removed");
        assert!(
            lane_hash_dir.exists(),
            "an unconfirmed prune must not delete the build-dir"
        );
    }

    /// Card `20261119-b-73759c`'s twin for a kept lane's lane-root
    /// `target/`: reported, never deleted, without `free_caches`.
    #[test]
    fn prune_without_free_caches_keeps_a_kept_lanes_target() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        let target = lane.path.join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        fs::write(target.join("debug/build-artifact"), vec![0u8; 4096]).unwrap();
        let target_size = deep_prune_size(&target);
        fs::write(lane.path.join("README.md"), "dirty").unwrap();

        let outcomes = store
            .prune_with_ignored(&mut Observer::idle(), false, false, false, false, &[])
            .unwrap();
        match &outcomes[0] {
            PruneOutcome::Kept { target_freed, .. } => {
                assert_eq!(*target_freed, Some(target_size))
            }
            other => panic!("expected Kept, got {other:?}"),
        }
        assert!(target.exists(), "target/ must survive an unconfirmed prune");
    }

    /// The same eligibility `kept_target_bytes` already uses (finished,
    /// idle, pane clear) also frees a kept lane's own cargo build-dir —
    /// card `20261115-b-47f043` extends `--prune`'s existing lane-root
    /// `target/` reclaim to it, now resolved without any `cargo`
    /// subprocess.
    #[test]
    fn prune_frees_build_dir_for_a_kept_terminal_lane() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        fs::write(lane.path.join("README.md"), "dirty").unwrap();

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let lane_hash_dir = hash_dir(&shared_root, "2a", "4");
        write_build_evidence(&lane_hash_dir, &[&lane.path]);
        let build_size = deep_prune_size(&lane_hash_dir);

        match &store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap()[0]
        {
            PruneOutcome::Kept {
                reason,
                build_dir_freed,
                ..
            } => {
                assert!(reason.contains("uncommitted"), "reason was: {reason}");
                assert_eq!(*build_dir_freed, Some(build_size));
            }
            other => panic!("expected Kept, got {other:?}"),
        }
        assert!(lane.path.exists(), "the lane itself must survive");
        assert!(!lane_hash_dir.exists(), "build-dir must be gone");
    }

    /// A `.cargo/config.toml` whose `build-dir` has no
    /// `{workspace-path-hash}` placeholder — this workspace's own
    /// pre-`20261115-b-d9ef30` shape — resolves every workspace to the
    /// very same directory. `shared_build_root` must refuse to resolve a
    /// shared root at all in that case, so no lane's build-dir is ever
    /// scanned for, let alone deleted.
    #[test]
    fn prune_never_touches_an_unnamespaced_shared_build_dir() {
        let repo = TempRepo::new();
        write_build_dir_template(&repo, "{cargo-cache-home}/shared-build");
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();
        assert!(
            shared_build_root(&repo.0).is_none(),
            "an unnamespaced template must not resolve a shared root"
        );

        let store = repo.store();
        store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();

        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        match &outcomes[0] {
            PruneOutcome::Removed {
                build_dir_freed, ..
            } => assert_eq!(*build_dir_freed, None),
            other => panic!("expected Removed, got {other:?}"),
        }
    }

    /// Card `20261115-b-98b977`: `CARGO_BUILD_BUILD_DIR` is cargo's own
    /// higher-precedence override of `.cargo/config.toml`'s `build-dir` —
    /// no evidence is ever written under the config template's own root, so
    /// a lane's build-dir is found here only by actually honoring the
    /// override: a mutation that falls back to the config template instead
    /// resolves `shared_root` to a directory with no matching hash dir and
    /// reports nothing freed.
    #[test]
    fn prune_honors_cargo_build_build_dir_over_the_config_template() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();

        let override_root = TempOverrideRoot::new();
        let _build_dir = BuildDirEnvGuard::set(&format!(
            "{}/{{workspace-path-hash}}",
            override_root.display()
        ));

        assert_eq!(
            shared_build_root(&repo.0),
            Some(override_root.to_path_buf()),
            "CARGO_BUILD_BUILD_DIR must win over the config template"
        );

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();

        let lane_hash_dir = hash_dir(&override_root, "2a", "1");
        write_build_evidence(&lane_hash_dir, &[&lane.path]);
        let lane_build_size = deep_prune_size(&lane_hash_dir);

        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        match &outcomes[0] {
            PruneOutcome::Removed {
                build_dir_freed, ..
            } => assert_eq!(*build_dir_freed, Some(lane_build_size)),
            other => panic!("expected Removed, got {other:?}"),
        }
        assert!(
            !lane_hash_dir.exists(),
            "the real run must delete the lane's build-dir under the override root"
        );
    }

    /// `guard_build_dir_candidate`'s own `main_checkout_dir` guard — not
    /// the shared-root structural guarantee `find_build_dir` already
    /// provides — is what this proves: a single hash dir's build evidence
    /// names both the main checkout's own source tree and this lane's, the
    /// way a stray `include!` or a build script reading a path outside its
    /// own workspace might produce in the wild. `find_build_dir` alone
    /// would happily return it as "this lane's own build-dir"; only the
    /// explicit `main_checkout_dir` comparison refuses it. Removing that
    /// comparison makes this test fail: the ambiguous hash dir would be
    /// deleted along with the lane.
    #[test]
    fn prune_never_deletes_the_main_checkouts_build_dir_when_a_lane_resolves_to_it() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let ambiguous_hash_dir = hash_dir(&shared_root, "2a", "5");
        write_build_evidence(&ambiguous_hash_dir, &[&repo.0, &lane.path]);
        fs::write(ambiguous_hash_dir.join("marker"), b"keep me").unwrap();

        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        match &outcomes[0] {
            PruneOutcome::Removed {
                build_dir_freed, ..
            } => assert_eq!(*build_dir_freed, None),
            other => panic!("expected Removed, got {other:?}"),
        }
        assert!(
            ambiguous_hash_dir.join("marker").exists(),
            "a hash dir that also names the main checkout's own sources must survive"
        );
    }

    /// `find_build_dir` can never itself return `shared_root` — every
    /// candidate it considers is a full two-level hash dir nested under it
    /// (see `hash_dir_candidates`), never the root itself — so this guard
    /// can only be exercised directly against
    /// `guard_build_dir_candidate`, not through a fixture `prune` call: it
    /// protects against a future change to that scan ever resolving to the
    /// root itself, the same guard shape the first attempt's
    /// `scoped_lane_build_dir` had for its own (differently sourced)
    /// candidate path.
    #[test]
    fn guard_build_dir_candidate_refuses_the_shared_root_itself() {
        let shared_root = std::env::temp_dir().join(format!(
            "mv-shared-root-guard-{}-{}",
            std::process::id(),
            nonce()
        ));
        assert_eq!(
            guard_build_dir_candidate(shared_root.clone(), &shared_root, None),
            None
        );
    }

    /// `guard_build_dir_candidate`'s own `strip_prefix` check — distinct
    /// from the "root itself" guard above, which covers an *empty*
    /// relative path once `strip_prefix` already succeeded. This covers
    /// `strip_prefix` failing outright: a candidate that is not nested
    /// under `shared_root` at all.
    #[test]
    fn guard_build_dir_candidate_refuses_a_path_outside_the_shared_root() {
        let shared_root = std::env::temp_dir().join(format!(
            "mv-shared-root-guard-{}-{}",
            std::process::id(),
            nonce()
        ));
        let outside = std::env::temp_dir().join(format!(
            "mv-outside-guard-{}-{}",
            std::process::id(),
            nonce()
        ));
        assert_eq!(guard_build_dir_candidate(outside, &shared_root, None), None);
    }

    /// Proof that this feature never shells out to `cargo` or `rustup` at
    /// all — not even the now-removed `cargo metadata` call the first
    /// attempt made, which ran rustup inside every lane during `--prune
    /// --dry-run` (reverted in `bb794a6`) — by putting fake, recording
    /// stand-ins for both at the front of `PATH` and asserting neither is
    /// ever invoked by a real or a `--dry-run` `--prune`.
    #[test]
    fn prune_never_invokes_cargo_or_rustup() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        write_build_evidence(&hash_dir(&shared_root, "2a", "6"), &[&lane.path]);

        let bin_dir = TempBinDir::new();
        let cargo_invoked = bin_dir.join("cargo-invoked");
        let rustup_invoked = bin_dir.join("rustup-invoked");
        write_fake_executable(&bin_dir.join("cargo"), &cargo_invoked);
        write_fake_executable(&bin_dir.join("rustup"), &rustup_invoked);
        let _path = PathEnvGuard::prepend(&bin_dir);

        store.prune(&mut Observer::idle(), true, true, &[]).unwrap();
        store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();

        assert!(!cargo_invoked.exists(), "prune must never invoke cargo");
        assert!(!rustup_invoked.exists(), "prune must never invoke rustup");
    }

    /// Fix round for card `20261115-b-47f043`: two lanes whose own hashes
    /// happen to share a first-level bucket (the real shape observed on
    /// disk — `~/.cargo/shared-build/2a/…`) must not share a fate.
    /// Against the pre-fix scan, which returned the bucket itself (a
    /// `shared_root` immediate child) as the candidate, this test fails:
    /// pruning `lane_hash_dir` would delete the whole `2a/` bucket,
    /// taking `other_hash_dir` with it even though nothing about the
    /// other lane changed.
    #[test]
    fn prune_in_a_shared_bucket_leaves_the_other_hash_dir_intact() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let bucket = shared_root.join("2a");
        let lane_hash_dir = hash_dir(&shared_root, "2a", "11111111111111");
        write_build_evidence(&lane_hash_dir, &[&lane.path]);
        let other_hash_dir = hash_dir(&shared_root, "2a", "22222222222222");
        write_build_evidence(
            &other_hash_dir,
            &[&repo.0.join(".multiverse/worktrees/other-task")],
        );

        store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();

        assert!(
            !lane_hash_dir.exists(),
            "the pruned lane's own hash dir must still be deleted"
        );
        assert!(
            other_hash_dir.exists(),
            "a sibling hash dir sharing only the bucket must survive"
        );
        assert!(
            bucket.exists(),
            "the shared bucket directory itself must never be the thing deleted"
        );
    }

    /// Fix round for card `20261115-b-47f043`: `debug/` is the operator's
    /// pre-namespacing shared tree (`f1b19f8` and earlier) — every project
    /// and every lane built before that card used it directly, so it can
    /// still carry dep-info naming any one of them. It fails cargo's own
    /// hash shape at the very first depth, so it must never be treated as
    /// a candidate even when its evidence happens to name this lane.
    /// Against the pre-fix scan, which accepted any `shared_root` child
    /// whose subtree named the marker, this test fails: `debug/` would
    /// resolve as the lane's own build-dir and be deleted — taking every
    /// other project's pre-namespacing cache with it.
    #[test]
    fn prune_never_resolves_a_lanes_legacy_debug_evidence_to_debug_itself() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let legacy_debug = shared_root.join("debug");
        write_build_evidence(&legacy_debug, &[&lane.path]);

        assert!(
            find_build_dir(&shared_root, &lane.path).is_none(),
            "a lane named only in legacy debug/ evidence must resolve to no candidate"
        );

        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        match &outcomes[0] {
            PruneOutcome::Removed {
                build_dir_freed, ..
            } => assert_eq!(*build_dir_freed, None),
            other => panic!("expected Removed, got {other:?}"),
        }
        assert!(
            legacy_debug.exists(),
            "legacy debug/ must survive a lane prune even though it names the lane"
        );
    }

    /// Fix round for card `20261115-b-47f043`: the main checkout's own
    /// hash dir can share a lane's bucket the same way two lanes can (see
    /// `prune_in_a_shared_bucket_leaves_the_other_hash_dir_intact`) —
    /// distinct from `guard_build_dir_candidate`'s own exact-path equality
    /// guard, which this test does not exercise, since the two hash dirs
    /// here are never equal, only bucket-siblings. Against the pre-fix
    /// scan this fails the same way: deleting the bucket takes the main
    /// checkout's own hash dir with it.
    #[test]
    fn prune_never_deletes_the_main_checkouts_hash_dir_sharing_a_lanes_bucket() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let lane_hash_dir = hash_dir(&shared_root, "2a", "33333333333333");
        write_build_evidence(&lane_hash_dir, &[&lane.path]);
        let main_hash_dir = hash_dir(&shared_root, "2a", "44444444444444");
        write_build_evidence(&main_hash_dir, &[&repo.0]);

        store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();

        assert!(
            !lane_hash_dir.exists(),
            "the pruned lane's own hash dir must still be deleted"
        );
        assert!(
            main_hash_dir.exists(),
            "the main checkout's own hash dir, sharing the lane's bucket, must survive"
        );
    }

    /// Writes a `Cargo.toml` and a `src/lib.rs` at `path`, creating it
    /// first if needed — `src/lib.rs` is the exact path
    /// `write_build_evidence` names and `names_an_existing_workspace` now
    /// checks for (fix round, card `20261115-b-673528`: the prior rule
    /// walked ancestors for a `Cargo.toml`, so only that file needed to
    /// exist; the corrected rule checks the named path itself). Standing
    /// in for a real `cargo build`'s own workspace the same way
    /// `write_build_evidence` stands in for its dep-info.
    fn write_workspace_marker(path: &Path) {
        fs::create_dir_all(path.join("src")).unwrap();
        fs::write(path.join("Cargo.toml"), "[package]\nname = \"fixture\"\n").unwrap();
        fs::write(path.join("src/lib.rs"), "").unwrap();
    }

    /// Card `20261115-b-673528`: a hash dir whose own evidence names only a
    /// workspace root — a `Cargo.toml`-holding dir — that no longer exists
    /// on disk is reclaimed, independent of whether it was ever one of this
    /// project's own lanes. Dry-run first, matching the no-delete/real-
    /// delete pairing every other build-dir test in this module uses.
    #[test]
    fn prune_orphaned_build_dirs_reclaims_a_hash_dir_naming_only_a_deleted_workspace() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");

        let vanished = std::env::temp_dir().join(format!(
            "mv-vanished-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        write_workspace_marker(&vanished);
        let orphan_hash_dir = hash_dir(&shared_root, "2a", "9");
        write_build_evidence(&orphan_hash_dir, &[&vanished]);
        let size = deep_prune_size(&orphan_hash_dir);
        fs::remove_dir_all(&vanished).unwrap();

        let preview = store.prune_orphaned_build_dirs(true).unwrap();
        assert_eq!(
            preview,
            vec![OrphanedBuildDir {
                path: orphan_hash_dir.clone(),
                bytes: size,
                kept: None,
            }]
        );
        assert!(
            orphan_hash_dir.exists(),
            "dry run must not delete the orphaned build-dir"
        );

        let real = store.prune_orphaned_build_dirs(false).unwrap();
        assert_eq!(
            real,
            vec![OrphanedBuildDir {
                path: orphan_hash_dir.clone(),
                bytes: size,
                kept: None,
            }]
        );
        assert!(
            !orphan_hash_dir.exists(),
            "the real run must delete the orphaned build-dir"
        );
    }

    /// Card `20261115-b-673528`: a hash dir naming a workspace that still
    /// exists on disk — nothing about it says this project's own lanes
    /// track it — must never be reclaimed.
    #[test]
    fn prune_orphaned_build_dirs_keeps_a_hash_dir_naming_a_live_workspace() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");

        let live = std::env::temp_dir().join(format!(
            "mv-live-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        write_workspace_marker(&live);
        let hash_dir_path = hash_dir(&shared_root, "2a", "a");
        write_build_evidence(&hash_dir_path, &[&live]);

        let outcomes = store.prune_orphaned_build_dirs(false).unwrap();
        assert!(
            outcomes.is_empty(),
            "a hash dir naming a live workspace must never be reclaimed"
        );
        assert!(hash_dir_path.exists());

        fs::remove_dir_all(&live).unwrap();
    }

    /// Card `20261115-b-673528`: mixed evidence — one still-existing
    /// workspace root alongside one vanished one — must keep the hash dir.
    /// One live line is enough to save it, same as the per-lane scan's own
    /// `prune_in_a_shared_bucket_leaves_the_other_hash_dir_intact` spirit:
    /// nothing here is deleted on a guess.
    #[test]
    fn prune_orphaned_build_dirs_keeps_a_hash_dir_naming_both_a_live_and_a_deleted_workspace() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");

        let live = std::env::temp_dir().join(format!(
            "mv-live-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        write_workspace_marker(&live);
        let vanished = std::env::temp_dir().join(format!(
            "mv-vanished-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        write_workspace_marker(&vanished);
        let hash_dir_path = hash_dir(&shared_root, "2a", "b");
        write_build_evidence(&hash_dir_path, &[&vanished, &live]);
        fs::remove_dir_all(&vanished).unwrap();

        let outcomes = store.prune_orphaned_build_dirs(false).unwrap();
        assert!(
            outcomes.is_empty(),
            "mixed evidence naming one live workspace must keep the hash dir"
        );
        assert!(hash_dir_path.exists());

        fs::remove_dir_all(&live).unwrap();
    }

    /// Card `20261115-b-673528`: a hash dir with no readable build-evidence
    /// file at all — never a license to delete, the same rule a budget
    /// running out already follows.
    #[test]
    fn prune_orphaned_build_dirs_keeps_a_hash_dir_with_no_readable_evidence() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let hash_dir_path = hash_dir(&shared_root, "2a", "c");
        fs::create_dir_all(&hash_dir_path).unwrap();

        let outcomes = store.prune_orphaned_build_dirs(false).unwrap();
        assert!(outcomes.is_empty(), "no evidence must never be reclaimed");
        assert!(hash_dir_path.exists());
    }

    /// Card `20261115-b-673528`'s own registry/git-checkout exclusion: a
    /// real dep-info file for a deleted workspace almost always also names
    /// its dependencies' own source under `CARGO_HOME`'s registry, which
    /// persists — Cargo.toml and all — long after the workspace that built
    /// against it is gone. Without `is_cargo_cache_source` excluding it,
    /// that persistent Cargo.toml would read as "still live" forever and
    /// this hash dir would never be reclaimed at all.
    #[test]
    fn prune_orphaned_build_dirs_reclaims_a_deleted_workspace_even_with_a_live_registry_source_in_its_evidence(
    ) {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");

        let registry_pkg = cargo_home
            .dir
            .join("registry/src/example-index/some-dep-1.0.0");
        write_workspace_marker(&registry_pkg);
        let vanished = std::env::temp_dir().join(format!(
            "mv-vanished-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        write_workspace_marker(&vanished);
        let hash_dir_path = hash_dir(&shared_root, "2a", "e");
        write_build_evidence(&hash_dir_path, &[&vanished, &registry_pkg]);
        let size = deep_prune_size(&hash_dir_path);
        fs::remove_dir_all(&vanished).unwrap();

        let outcomes = store.prune_orphaned_build_dirs(false).unwrap();
        assert_eq!(
            outcomes,
            vec![OrphanedBuildDir {
                path: hash_dir_path.clone(),
                bytes: size,
                kept: None,
            }]
        );
        assert!(
            !hash_dir_path.exists(),
            "a deleted workspace must still be reclaimed even with a live registry source in its evidence"
        );
    }

    /// Fix round, card `20261115-b-673528`: a lane lives nested inside the
    /// main checkout's own working tree
    /// (`<project>/.multiverse/worktrees/<task>/`), whose own root also
    /// holds a `Cargo.toml` — the real fleet layout the prior,
    /// ancestor-walking `names_an_existing_workspace` was useless against:
    /// every path inside a deleted lane still had that same `Cargo.toml`
    /// as an ancestor, so its hash dir was never reclaimed. Proves both
    /// halves of the fix at once, sharing one `shared_root`: the deleted
    /// lane's own hash dir is reclaimed, and the still-live main checkout's
    /// hash dir survives untouched.
    #[test]
    fn prune_orphaned_build_dirs_reclaims_a_nested_deleted_lane_while_keeping_the_live_main_checkout(
    ) {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");

        write_workspace_marker(&repo.0);
        let main_hash_dir = hash_dir(&shared_root, "2a", "f");
        write_build_evidence(&main_hash_dir, &[&repo.0]);

        let lane = repo.0.join(".multiverse/worktrees/deleted-task");
        write_workspace_marker(&lane);
        let lane_hash_dir = hash_dir(&shared_root, "5a", "10");
        write_build_evidence(&lane_hash_dir, &[&lane]);
        let lane_size = deep_prune_size(&lane_hash_dir);
        fs::remove_dir_all(&lane).unwrap();

        let outcomes = store.prune_orphaned_build_dirs(false).unwrap();
        assert_eq!(
            outcomes,
            vec![OrphanedBuildDir {
                path: lane_hash_dir.clone(),
                bytes: lane_size,
                kept: None,
            }]
        );
        assert!(
            !lane_hash_dir.exists(),
            "a deleted lane nested under a live main checkout must still be reclaimed"
        );
        assert!(
            main_hash_dir.exists(),
            "the main checkout's own hash dir must never be reclaimed"
        );
    }

    /// Fix round, card `20261115-b-673528`: a live workspace where one
    /// source file was later renamed or deleted must stay live — only one
    /// of its evidence lines now names a vanished path, but
    /// `scan_orphan_evidence` stops at the first *other* line still
    /// naming a file that exists, so the hash dir as a whole is kept.
    #[test]
    fn prune_orphaned_build_dirs_keeps_a_live_workspace_with_one_renamed_source_file() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");

        let live = std::env::temp_dir().join(format!(
            "mv-live-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        write_workspace_marker(&live);
        fs::write(live.join("src/other.rs"), "").unwrap();

        let hash_dir_path = hash_dir(&shared_root, "2a", "11");
        let deps = hash_dir_path.join("debug/deps");
        fs::create_dir_all(&deps).unwrap();
        fs::write(
            deps.join("renamed.d"),
            format!("{}/src/other.rs\n", live.display()),
        )
        .unwrap();
        fs::write(
            deps.join("surviving.d"),
            format!("{}/src/lib.rs\n", live.display()),
        )
        .unwrap();
        fs::remove_file(live.join("src/other.rs")).unwrap();

        let outcomes = store.prune_orphaned_build_dirs(false).unwrap();
        assert!(
            outcomes.is_empty(),
            "a live workspace missing one renamed source file must stay live"
        );
        assert!(hash_dir_path.exists());

        fs::remove_dir_all(&live).unwrap();
    }

    /// `count` junk dep-info files under `hash_dir`, each naming no
    /// absolute path at all — cheap filler that still counts as a
    /// build-evidence file `is_build_evidence` must open before it can
    /// tell there is nothing useful on that particular line. Named so a
    /// lexicographic walk reads every one of them before `marker_name`
    /// (chosen to sort last, e.g. `"zzz-live.d"`), the same way a real
    /// cargo build-dir's own fingerprint/dep-info files sort in no order
    /// that favors whichever one happens to name a still-live workspace.
    fn write_junk_evidence_files(hash_dir: &Path, count: usize) {
        let deps = hash_dir.join("debug/deps");
        fs::create_dir_all(&deps).unwrap();
        for i in 0..count {
            fs::write(
                deps.join(format!("junk{i:05}.d")),
                "no-workspace-path-here\n",
            )
            .unwrap();
        }
    }

    /// Card `20261116-b-891676` / `20261122-b-40b12b`: two junk-laden live
    /// hash dirs sorted first (`"00"`, `"01"`), each with 2200 junk
    /// evidence files in front of a live-workspace marker that sorts last
    /// within its own dir, then three small vanished-lane hash dirs
    /// (`"02"`..`"04"`) sorted after both. The live workspace dirs are
    /// owned so a panic cannot leak `mv-live-workspace-*` into `TMPDIR`.
    fn two_big_live_then_three_vanished(
        shared_root: &Path,
    ) -> (Vec<TempWorkspace>, Vec<PathBuf>, Vec<(PathBuf, u64)>) {
        let mut live_workspaces = Vec::new();
        let mut live_hash_dirs = Vec::new();
        for bucket in ["00", "01"] {
            let live = TempWorkspace::live(bucket);
            let big_hash_dir = hash_dir(shared_root, bucket, "1");
            write_junk_evidence_files(&big_hash_dir, 2200);
            fs::write(
                big_hash_dir.join("debug/deps/zzz-live.d"),
                format!("{}/src/lib.rs\n", live.display()),
            )
            .unwrap();
            live_hash_dirs.push(big_hash_dir);
            live_workspaces.push(live);
        }

        let mut vanished_dirs = Vec::new();
        for (bucket, leaf) in [("02", "1"), ("03", "1"), ("04", "1")] {
            let vanished = std::env::temp_dir().join(format!(
                "mv-vanished-workspace-{bucket}-{}-{}",
                std::process::id(),
                nonce()
            ));
            write_workspace_marker(&vanished);
            let hash_dir_path = hash_dir(shared_root, bucket, leaf);
            write_build_evidence(&hash_dir_path, &[&vanished]);
            let size = deep_prune_size(&hash_dir_path);
            fs::remove_dir_all(&vanished).unwrap();
            vanished_dirs.push((hash_dir_path, size));
        }
        (live_workspaces, live_hash_dirs, vanished_dirs)
    }

    fn assert_vanished_dirs_reclaimed(
        outcomes: &[OrphanedBuildDir],
        vanished_dirs: &[(PathBuf, u64)],
        live_hash_dirs: &[PathBuf],
    ) {
        let reclaimed_paths: std::collections::BTreeSet<_> =
            outcomes.iter().map(|o| o.path.clone()).collect();
        for (path, size) in vanished_dirs {
            assert!(
                reclaimed_paths.contains(path),
                "{} must be reclaimed in the same pass as the two big dirs ahead of it",
                path.display()
            );
            assert!(!path.exists(), "a reclaimed vanished dir must be deleted");
            assert_eq!(
                outcomes.iter().find(|o| &o.path == path).unwrap().bytes,
                *size
            );
        }
        for path in live_hash_dirs {
            assert!(
                path.exists(),
                "a big dir sorted ahead of the vanished ones must survive"
            );
        }
    }

    /// Card `20261116-b-891676`: on the installed release, `--prune --yes`
    /// removed 5 merged lanes but froze none of their shared-build hash
    /// dirs in that same run — two big live hash dirs, sorted before the
    /// small vanished-lane ones, exhausted the single whole-root
    /// `BuildDirScanBudget` (4000 files total) before the vanished ones
    /// were ever read, and a dir this scan never finishes reading is
    /// always kept (`OrphanVerdict::cut_short`), never reclaimed. Rebuilds
    /// that exact shape. One reclaim pass must delete all three vanished
    /// dirs and keep both candidates sorted ahead of them — whether a
    /// candidate is kept because it is proven live or merely because its
    /// own per-dir cap cut the scan short before proving anything, either
    /// is the same safe "never deleted on a guess" outcome
    /// `OrphanVerdict::cut_short` already guarantees.
    #[test]
    fn prune_orphaned_build_dirs_reclaims_vanished_dirs_sorted_after_two_big_live_dirs() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let (_live_workspaces, live_hash_dirs, vanished_dirs) =
            two_big_live_then_three_vanished(&shared_root);

        let outcomes = store.prune_orphaned_build_dirs(false).unwrap();
        assert_vanished_dirs_reclaimed(&outcomes, &vanished_dirs, &live_hash_dirs);
    }

    /// Card `20261122-b-40b12b`: the load flake was the whole-scan
    /// wall-clock deadline expiring while the two junk-laden dirs sorted
    /// first were still being walked, so the vanished dirs after them
    /// were never started (`if budget.exhausted() { break }`). Injecting
    /// a budget that is already spent is that slow path without sleeping
    /// or raising timeouts. After the per-dir time-slice fix, the same
    /// spent budget still reclaims every vanished dir.
    #[test]
    fn prune_orphaned_build_dirs_reclaims_vanished_dirs_when_the_whole_scan_deadline_is_already_spent(
    ) {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let (_live_workspaces, live_hash_dirs, vanished_dirs) =
            two_big_live_then_three_vanished(&shared_root);

        let spent: fn(usize) -> BuildDirScanBudget = |_| BuildDirScanBudget {
            deadline: Instant::now(),
        };
        let outcomes = store
            .prune_orphaned_build_dirs_within(
                false,
                &[],
                spent,
                &mut free_orphaned_build_dir,
                &mut |_| {},
            )
            .unwrap();
        assert_vanished_dirs_reclaimed(&outcomes, &vanished_dirs, &live_hash_dirs);
    }

    /// Card `20261122-b-40b12b`: a panic while the live-workspace fixtures
    /// are still held must not leave `mv-live-workspace-*` in `TMPDIR`.
    #[test]
    fn temp_workspace_guard_removes_its_dir_on_panic() {
        let path = std::env::temp_dir().join(format!(
            "mv-live-workspace-panic-{}-{}",
            std::process::id(),
            nonce()
        ));
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _live = {
                let guard = TempWorkspace(path.clone());
                write_workspace_marker(&path);
                guard
            };
            assert!(path.exists());
            panic!("forced");
        }));
        assert!(panicked.is_err());
        assert!(
            !path.exists(),
            "TempWorkspace Drop must remove the dir after panic"
        );
    }

    /// Card `20261116-b-891676`'s second half: a lane `--prune --yes`
    /// removes in a run must have its own shared-build hash dir freed in
    /// that *same* run, not a later one — the combined `store.prune(...)`
    /// (removal) then `store.prune_orphaned_build_dirs(...)` (the global
    /// backstop sweep) call sequence the real CLI makes in one
    /// invocation. Two big junk-laden hash dirs sort ahead of the lane's
    /// own, the same shape as
    /// `prune_orphaned_build_dirs_reclaims_vanished_dirs_sorted_after_two_big_live_dirs`,
    /// so this also proves the per-dir cap does not regress the ordinary
    /// per-lane path (`scoped_lane_build_dir`, exercised inside
    /// `store.prune`) that a removed lane's own build-dir reclaim already
    /// relies on.
    #[test]
    fn prune_frees_a_just_removed_lanes_build_dir_in_the_same_run() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        for bucket in ["00", "01"] {
            let junk_hash_dir = hash_dir(&shared_root, bucket, "1");
            write_junk_evidence_files(&junk_hash_dir, 2200);
        }
        let lane_hash_dir = hash_dir(&shared_root, "5a", "2");
        write_build_evidence(&lane_hash_dir, &[&lane.path]);

        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(matches!(&outcomes[0], PruneOutcome::Removed { .. }));
        assert!(!lane.path.exists(), "the lane itself must be removed");

        let orphaned = store.prune_orphaned_build_dirs(false).unwrap();
        assert!(
            !lane_hash_dir.exists(),
            "the lane's own build-dir must be freed in this same run, either by \
             `store.prune`'s own per-lane reclaim or by this backstop sweep"
        );
        for outcome in &orphaned {
            assert_ne!(
                outcome.path, lane_hash_dir,
                "the lane's build-dir was already freed by `store.prune` itself"
            );
        }
    }

    /// A hash dir laid out the way cargo really writes one, mirroring the
    /// lane 0.1.9 left behind (card `20261116-b-891676`): `CACHEDIR.TAG`
    /// and `tmp/` next to `debug/`, a `debug/.fingerprint/` tree of 1376
    /// files that name no absolute path (hashes and cargo's own relative
    /// JSON), a build-script dep-info under `build/`, a registry dep's
    /// dep-info, workspace members' dep-info with the *relative* source
    /// paths cargo gives rustc for them, and one `mv_engine` dep-info whose
    /// `include_str!` inputs are the only absolute `workspace` paths. Every
    /// file sorts so that `.fingerprint/` is read first, as it is on disk.
    /// The named `prompts/` files are created under `workspace` so they
    /// exist exactly as long as the workspace does.
    fn write_real_build_dir_layout(hash_dir: &Path, workspace: &Path, cargo_home: &Path) {
        let debug = hash_dir.join("debug");
        fs::create_dir_all(hash_dir.join("tmp")).unwrap();
        fs::write(
            hash_dir.join("CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )
        .unwrap();
        for i in 0..344 {
            let unit = debug.join(format!(".fingerprint/pkg{i:03}-{i:016x}"));
            fs::create_dir_all(&unit).unwrap();
            fs::write(unit.join(format!("dep-lib-pkg{i:03}")), [0u8, 1, 2, 0xff]).unwrap();
            fs::write(
                unit.join("invoked.timestamp"),
                "This file has an mtime of when this was started.",
            )
            .unwrap();
            fs::write(unit.join(format!("lib-pkg{i:03}")), format!("{i:016x}")).unwrap();
            fs::write(
                unit.join(format!("lib-pkg{i:03}.json")),
                format!(r#"{{"rustc":1,"path":{i},"local":[{{"CheckDepInfo":{{"dep_info":"debug/.fingerprint/pkg{i:03}-{i:016x}/dep-lib-pkg{i:03}"}}}}]}}"#),
            )
            .unwrap();
        }
        let out = |name: &str| debug.join(format!("deps/{name}")).display().to_string();
        let script = debug.join("build/serde-0123456789abcdef");
        fs::create_dir_all(&script).unwrap();
        let registry = cargo_home.join("registry/src/index.crates.io-0000000000000000/serde-1.0.0");
        fs::write(
            script.join("build_script_build-0123456789abcdef.d"),
            format!("{}: {}/build.rs\n", script.display(), registry.display()),
        )
        .unwrap();
        fs::create_dir_all(debug.join("deps")).unwrap();
        fs::write(
            debug.join("deps/serde-0123456789abcdef.d"),
            format!(
                "{}: {}/src/lib.rs\n",
                out("libserde.rmeta"),
                registry.display()
            ),
        )
        .unwrap();
        fs::write(
            debug.join("deps/mv_core-0123456789abcdef.d"),
            format!(
                "{}: crates/mv-core/src/lib.rs\n\ncrates/mv-core/src/lib.rs:\n",
                out("libmv_core.rmeta")
            ),
        )
        .unwrap();
        fs::create_dir_all(workspace.join("prompts")).unwrap();
        let prompt = workspace.join("prompts/role-builder.md");
        fs::write(&prompt, "builder\n").unwrap();
        fs::write(
            debug.join("deps/mv_engine-0123456789abcdef.d"),
            format!(
                "{}: crates/mv-engine/src/lib.rs {prompt}\n\ncrates/mv-engine/src/lib.rs:\n{prompt}:\n\n# env-dep:CARGO_PKG_NAME=mv-engine\n",
                out("libmv_engine.rmeta"),
                prompt = prompt.display()
            ),
        )
        .unwrap();
    }

    /// Card `20261116-b-891676`, observed on installed 0.1.9: `--prune
    /// --yes` removed a merged lane and printed nothing about its
    /// build-dir, which stayed. The home config sets an un-namespaced
    /// `build-dir`, the repo config overrides it with
    /// `{workspace-path-hash}`, and the lane's own hash dir sorts first
    /// (`02/…`). Its `.fingerprint/` tree used up the whole
    /// `PerDirFileBudget` before the scan reached the one `deps/*.d` file
    /// naming the lane, so both the per-lane reclaim and the orphan sweep
    /// gave up without a word. Runs the same `prune` then
    /// `prune_orphaned_build_dirs` sequence the CLI does.
    #[test]
    fn prune_frees_a_lane_build_dir_behind_a_real_fingerprint_tree() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let cargo_home = CargoHomeEnvGuard::new();
        fs::write(
            cargo_home.dir.join("config.toml"),
            "[build]\nbuild-dir = \"{cargo-cache-home}/shared-build\"\n",
        )
        .unwrap();
        let _build_dir = BuildDirEnvGuard::cleared();
        // Tracked, so the lane checks it out clean and the layout below
        // rewrites it with identical content.
        fs::create_dir_all(repo.0.join("prompts")).unwrap();
        fs::write(repo.0.join("prompts/role-builder.md"), "builder\n").unwrap();
        git(&repo.0, &["add", "prompts"], None).unwrap();
        git(&repo.0, &["commit", "-m", "prompts"], None).unwrap();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        assert_eq!(shared_root, cargo_home.dir.join("shared-build"));
        let legacy = shared_root.join("debug/deps");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(
            legacy.join("legacy.d"),
            format!("{}/prompts/role-builder.md\n", lane.path.display()),
        )
        .unwrap();
        let lane_hash_dir = shared_root.join("02/7179bbe4c308d8");
        write_real_build_dir_layout(&lane_hash_dir, &lane.path, &cargo_home.dir);
        let main_hash_dir = shared_root.join("4b/be360cdd949358");
        write_real_build_dir_layout(&main_hash_dir, &repo.0, &cargo_home.dir);
        let lane_build_size = deep_prune_size(&lane_hash_dir);

        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        match &outcomes[0] {
            PruneOutcome::Removed {
                build_dir_freed,
                build_dir_kept,
                ..
            } => {
                assert_eq!(*build_dir_kept, None);
                assert_eq!(*build_dir_freed, Some(lane_build_size));
            }
            other => panic!("expected Removed, got {other:?}"),
        }
        assert!(!lane.path.exists(), "the lane itself must be removed");
        assert!(
            !lane_hash_dir.exists(),
            "the lane's build-dir must be freed by the same prune that removed the lane"
        );
        assert!(store.prune_orphaned_build_dirs(false).unwrap().is_empty());
        assert!(
            main_hash_dir.exists(),
            "the main checkout's build-dir must survive"
        );
        assert!(
            legacy.exists(),
            "the legacy un-namespaced tree must survive"
        );
    }

    /// The orphan sweep's half of the same 0.1.9 layout: a workspace
    /// removed outside `--prune` leaves a real-shaped hash dir whose only
    /// absolute evidence sits behind a 1376-file `.fingerprint/` tree. It
    /// must be reclaimed, not kept as a scan cut short.
    #[test]
    fn prune_orphaned_build_dirs_reclaims_a_real_layout_behind_its_fingerprint_tree() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let vanished = std::env::temp_dir().join(format!(
            "mv-vanished-lane-{}-{}",
            std::process::id(),
            nonce()
        ));
        let hash_dir_path = shared_root.join("02/7179bbe4c308d8");
        write_real_build_dir_layout(&hash_dir_path, &vanished, &cargo_home.dir);
        let size = deep_prune_size(&hash_dir_path);

        assert!(
            store.prune_orphaned_build_dirs(true).unwrap().is_empty(),
            "a live workspace's hash dir must be kept"
        );
        fs::remove_dir_all(&vanished).unwrap();
        let outcomes = store.prune_orphaned_build_dirs(false).unwrap();
        assert_eq!(
            outcomes,
            vec![OrphanedBuildDir {
                path: hash_dir_path.clone(),
                bytes: size,
                kept: None,
            }]
        );
        assert!(!hash_dir_path.exists());
    }

    /// Critic `5a1612`'s High (card `20261119-b-087c6c`): the same real
    /// layout, but the workspace stays and only its `include_str!` input —
    /// the one absolute workspace path cargo wrote — is deleted. Its
    /// members' own dep-info names `crates/…` relative to the workspace
    /// root, so the vanished prompt never proved the workspace gone; on
    /// 0.1.11 the sweep read only that absolute path and deleted a live
    /// workspace's build. Kept both when the workspace root holds its
    /// `Cargo.toml` and, separately, when only its relative sources
    /// resolve.
    #[test]
    fn prune_orphaned_build_dirs_keeps_a_live_real_layout_whose_only_absolute_input_vanished() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();
        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");

        type MarkLive = fn(&Path);
        let live_marker: [(&str, MarkLive); 2] = [
            ("Cargo.toml", |workspace| {
                fs::write(workspace.join("Cargo.toml"), "[workspace]\n").unwrap();
            }),
            ("relative sources", |workspace| {
                for member in ["mv-core", "mv-engine"] {
                    let src = workspace.join(format!("crates/{member}/src"));
                    fs::create_dir_all(&src).unwrap();
                    fs::write(src.join("lib.rs"), "").unwrap();
                }
            }),
        ];
        for (label, mark_live) in live_marker {
            let workspace = std::env::temp_dir().join(format!(
                "mv-live-real-layout-{}-{}",
                std::process::id(),
                nonce()
            ));
            let hash_dir_path = shared_root.join("02/7179bbe4c308d8");
            write_real_build_dir_layout(&hash_dir_path, &workspace, &cargo_home.dir);
            mark_live(&workspace);
            fs::remove_file(workspace.join("prompts/role-builder.md")).unwrap();

            let outcomes = store.prune_orphaned_build_dirs(false).unwrap();
            let workspace_existed = workspace.exists();
            fs::remove_dir_all(&workspace).unwrap();
            assert!(workspace_existed);
            assert!(outcomes.is_empty(), "{label}: {outcomes:?}");
            assert!(
                hash_dir_path.exists(),
                "{label}: a live workspace's build-dir must be kept"
            );
            fs::remove_dir_all(&hash_dir_path).unwrap();
        }
    }

    /// Critic `5a1612`'s Medium (card `20261119-b-087c6c`): a lane whose
    /// dep-info spells its path another way (here through a symlink, as
    /// `/var` vs `/private/var` does on macOS) misses the per-lane lookup,
    /// and the 0.1.11 sweep then freed that same live lane's build-dir in
    /// the same run — `kept build-dir` followed by `freed`. The miss's own
    /// reason names no machine path, carries no hash dir, and the sweep now
    /// keeps the dir: the lane still holds its `Cargo.toml`.
    #[test]
    fn prune_never_reports_a_lane_build_dir_kept_while_the_sweep_frees_it() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();
        fs::write(repo.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        git(&repo.0, &["add", "Cargo.toml"], None).unwrap();
        git(&repo.0, &["commit", "-m", "workspace"], None).unwrap();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();
        let spelled = std::env::temp_dir().join(format!(
            "mv-lane-spelling-{}-{}",
            std::process::id(),
            nonce()
        ));
        std::os::unix::fs::symlink(&lane.path, &spelled).unwrap();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let lane_hash_dir = shared_root.join("02/7179bbe4c308d8");
        write_real_build_dir_layout(&lane_hash_dir, &spelled, &cargo_home.dir);
        fs::remove_file(lane.path.join("prompts/role-builder.md")).unwrap();

        let outcomes = store.prune(&mut Observer::idle(), true, true, &[]).unwrap();
        let reported: Vec<PathBuf> = outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                PruneOutcome::Kept { build_dir, .. }
                | PruneOutcome::WouldRemove { build_dir, .. }
                | PruneOutcome::WouldArchive { build_dir, .. }
                | PruneOutcome::Removed { build_dir, .. }
                | PruneOutcome::Archived { build_dir, .. } => build_dir.clone(),
            })
            .collect();
        let swept = store
            .prune_orphaned_build_dirs_skipping(false, &reported)
            .unwrap();
        fs::remove_file(&spelled).unwrap();
        assert!(swept.is_empty(), "{swept:?}");
        assert!(
            lane_hash_dir.exists(),
            "a live lane's build-dir must survive the sweep"
        );
        match &outcomes[0] {
            PruneOutcome::WouldRemove {
                build_dir_freed: None,
                build_dir_kept: Some(reason),
                build_dir: None,
                ..
            } => assert!(
                !reason.contains(&shared_root.display().to_string()),
                "reason was: {reason}"
            ),
            other => panic!("expected WouldRemove with a kept reason, got {other:?}"),
        }
    }

    /// Critic `5a1612`'s Low (card `20261119-b-087c6c`): the per-lane
    /// lookup matched any `.d` line containing `{lane}/` as a raw
    /// substring, so another hash dir sorted first whose dep-info only
    /// *mentions* the lane — an env-dep value, a path that embeds it —
    /// resolved as the lane's own build-dir, the one `--prune --yes`
    /// deletes. It now matches whole paths, filtered the way the sweep
    /// filters them.
    #[test]
    fn find_build_dir_ignores_dep_info_that_only_mentions_the_lane() {
        let _cargo_home = CargoHomeEnvGuard::new();
        let root = std::env::temp_dir().join(format!(
            "mv-lane-mention-{}-{}",
            std::process::id(),
            nonce()
        ));
        let lane = root.join("lane");
        let shared_root = root.join("shared-build");
        let mentions = hash_dir(&shared_root, "02", "1");
        fs::create_dir_all(mentions.join("debug/deps")).unwrap();
        fs::write(
            mentions.join("debug/deps/other.d"),
            format!(
                "{out}: /mirror{lane}/src/lib.rs\n\n/mirror{lane}/src/lib.rs:\n\n# env-dep:LANE_DIR={lane}/src\n",
                out = mentions.join("debug/deps/libother.rmeta").display(),
                lane = lane.display()
            ),
        )
        .unwrap();
        let owns = hash_dir(&shared_root, "03", "1");
        write_build_evidence(&owns, &[&lane]);

        let found = find_build_dir(&shared_root, &lane);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(found, Some(owns));
    }

    /// `workspace_path_hash` is cargo's own `{workspace-path-hash}` (card
    /// `20261119-b-4ec912`). The hasher vector is `rustc-stable-hash`'s own
    /// `test_hash_usize` (`[12037165114281468837, 3094087741167521712]`),
    /// read through the same `Hasher::finish` halves-combining cargo's
    /// `short_hash` reads. The `/private/tmp` manifest was cross-checked
    /// once against a real `cargo build`/`cargo metadata` of a tiny
    /// workspace there (`build_directory` `…/sb/84/49e87fc242ff5b`); the
    /// `/work` one is a neutral stand-in for a lane path, computed here.
    #[test]
    fn workspace_path_hash_matches_cargo() {
        let mut hasher = rustc_stable_hash::StableSipHasher128::new();
        0xABCD_EF01_usize.hash(&mut hasher);
        assert_eq!(
            Hasher::finish(&hasher),
            12037165114281468837_u64
                .wrapping_mul(3)
                .wrapping_add(3094087741167521712)
        );
        for (manifest, expected) in [
            (
                "/private/tmp/mv-hash-xcheck/ws/Cargo.toml",
                "84/49e87fc242ff5b",
            ),
            (
                "/work/project/.multiverse/worktrees/20261119-builder-4f2684/Cargo.toml",
                "a3/5b99de94ab95ff",
            ),
        ] {
            assert_eq!(
                workspace_path_hash(Path::new(manifest)),
                PathBuf::from(expected),
                "{manifest}"
            );
        }
    }

    /// A vanished workspace's manifest canonicalizes through its nearest
    /// still-existing ancestor, so a lane removed in an earlier run still
    /// computes the hash dir cargo built it into while it existed.
    #[test]
    fn computed_hash_dir_is_the_same_before_and_after_the_workspace_vanishes() {
        let root = std::env::temp_dir().join(format!(
            "mv-computed-vanish-{}-{}",
            std::process::id(),
            nonce()
        ));
        let lane = root.join("worktrees/lane");
        write_workspace_marker(&lane);
        let shared_root = Path::new("/shared-build");
        let before = computed_hash_dir(shared_root, &lane);
        let canonical = fs::canonicalize(lane.join("Cargo.toml")).unwrap();
        fs::remove_dir_all(root.join("worktrees")).unwrap();
        let after = computed_hash_dir(shared_root, &lane);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(before, after);
        assert_eq!(before, shared_root.join(workspace_path_hash(&canonical)));
    }

    /// Card `20261119-b-4ec912`, observed on 0.1.13 under host load ~20-30:
    /// the per-lane lookup printed "scan budget ran out" and kept a merged
    /// lane's 2 GB build-dir. The lane's own computed hash dir is now found
    /// without the scan at all — here with a scan budget already spent,
    /// which on its own leaves the scan inconclusive. A computed dir that
    /// exists but does not name the lane is kept, never traded for a scan.
    #[test]
    fn scoped_lane_build_dir_resolves_the_computed_hash_dir_with_a_zero_scan_budget() {
        let _cargo_home = CargoHomeEnvGuard::new();
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "mv-computed-hash-{}-{}",
                std::process::id(),
                nonce()
            ));
        let lane = root.join("lane");
        write_workspace_marker(&lane);
        let shared_root = root.join("shared-build");
        let other = hash_dir(&shared_root, "00", "1");
        write_build_evidence(&other, &[&root.join("other")]);
        let computed = computed_hash_dir(&shared_root, &lane);
        write_build_evidence(&computed, &[&lane]);
        let spent: fn(usize) -> BuildDirScanBudget = |_| BuildDirScanBudget {
            deadline: Instant::now(),
        };

        let scan = find_build_dir_evidence_within(&shared_root, &lane, None, spent);
        let resolved = scoped_lane_build_dir_within(
            &shared_root,
            None,
            &lane,
            spent,
            BuildDirScanBudget::for_complete_reads,
        );
        write_build_evidence(&computed, &[&root.join("other")]);
        let unproven = scoped_lane_build_dir_within(
            &shared_root,
            None,
            &lane,
            spent,
            BuildDirScanBudget::for_complete_reads,
        );
        fs::remove_dir_all(&root).unwrap();

        assert!(matches!(scan, BuildDirLookup::Inconclusive { .. }));
        assert_eq!(resolved.ok(), Some(computed.clone()));
        match unproven {
            Err(BuildDirReclaim {
                freed: None,
                kept: Some(reason),
                path: Some(path),
            }) => {
                assert_eq!(path, computed);
                assert!(reason.contains("does not name this lane"), "{reason}");
            }
            other => panic!("expected a kept computed dir, got {other:?}"),
        }
    }

    /// A repo laid out like this one: the main checkout holds `Cargo.toml`
    /// and the member sources a lane's dep-info names relative to its root,
    /// plus the `prompts/` file `write_real_build_dir_layout` names
    /// absolutely (tracked, so a lane checks it out clean).
    fn commit_nested_workspace(repo: &TempRepo) {
        fs::write(repo.0.join("Cargo.toml"), "[workspace]\n").unwrap();
        for member in ["mv-core", "mv-engine"] {
            let src = repo.0.join(format!("crates/{member}/src"));
            fs::create_dir_all(&src).unwrap();
            fs::write(src.join("lib.rs"), "").unwrap();
        }
        fs::create_dir_all(repo.0.join("prompts")).unwrap();
        fs::write(repo.0.join("prompts/role-builder.md"), "builder\n").unwrap();
        git(&repo.0, &["add", "."], None).unwrap();
        git(&repo.0, &["commit", "-m", "workspace"], None).unwrap();
    }

    /// Skip-list identity is directory identity, not path spelling: a
    /// symlink alias of an existing hash dir must match, as `/var` vs
    /// `/private/var` does on macOS.
    #[test]
    fn listed_existing_path_matches_a_symlink_alias() {
        let dir = mv_core::test_support::private_tempdir();
        let real = fs::canonicalize(dir.path()).unwrap();
        let alias_root = mv_core::test_support::private_tempdir();
        let alias = alias_root.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert!(listed_existing_path(std::slice::from_ref(&real), &alias));
        assert!(listed_existing_path(std::slice::from_ref(&alias), &real));
        assert!(!listed_existing_path(&[], &real));
    }

    /// Card `20261119-b-4ec912`: a run with `free_caches` false removes a
    /// lane but only measures its build-dir, and that run's own sweep
    /// passes it over (card `20261119-b-c3f9f5`). Nested in the main
    /// checkout, the lane's relative sources then always read as possibly
    /// live to the generic sweep, so no later run freed it. The next run
    /// now frees it through the lane's computed hash dir, whose dep-info
    /// names only the vanished lane.
    #[test]
    fn prune_orphaned_build_dirs_frees_an_earlier_removed_lanes_computed_hash_dir() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();
        // Committed with the workspace below: the `src/lib.rs` that
        // `write_build_evidence` names for the main checkout must exist,
        // or its hash dir names only a missing file and reads as orphaned.
        write_workspace_marker(&repo.0);
        commit_nested_workspace(&repo);

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let lane_hash_dir = computed_hash_dir(&shared_root, &lane.path);
        write_real_build_dir_layout(&lane_hash_dir, &lane.path, &cargo_home.dir);
        let main_hash_dir = computed_hash_dir(&shared_root, &repo.0);
        // One dep-info line naming a source that exists is enough for the
        // generic sweep to keep the main checkout's dir. A full
        // `write_real_build_dir_layout` fingerprint tree is walked before
        // `debug/deps/` and can burn the whole-scan deadline on a loaded
        // macOS host, reporting the live dir as kept-out-of-time and
        // failing the skip assertion.
        write_build_evidence(&main_hash_dir, &[&repo.0]);
        assert!(
            repo.0.join("src/lib.rs").exists(),
            "the main checkout's evidence must name a live source"
        );
        let lane_hash_dir = fs::canonicalize(&lane_hash_dir).unwrap();
        let main_hash_dir = fs::canonicalize(&main_hash_dir).unwrap();
        let size = deep_prune_size(&lane_hash_dir);

        let outcomes = store
            .prune_with_ignored(&mut Observer::idle(), true, false, false, false, &[])
            .unwrap();
        let reported = match &outcomes[0] {
            PruneOutcome::Removed {
                build_dir_freed: Some(freed),
                build_dir: Some(dir),
                ..
            } => {
                assert_eq!(*freed, size);
                fs::canonicalize(dir).unwrap()
            }
            other => panic!("expected Removed with a measured build-dir, got {other:?}"),
        };
        assert_eq!(reported, lane_hash_dir);
        assert!(!lane.path.exists(), "the lane itself must be removed");
        let swept = store
            .prune_orphaned_build_dirs_skipping(false, std::slice::from_ref(&reported))
            .unwrap();
        assert!(swept.is_empty(), "{swept:?}");
        assert!(main_hash_dir.exists(), "a live workspace's dir is kept");
        assert!(lane_hash_dir.exists(), "a measure-only run keeps it");

        let alias_root = mv_core::test_support::private_tempdir();
        let alias = alias_root.path().join("reported");
        std::os::unix::fs::symlink(&reported, &alias).unwrap();
        let swept_alias = store
            .prune_orphaned_build_dirs_skipping(false, std::slice::from_ref(&alias))
            .unwrap();
        assert!(swept_alias.is_empty(), "{swept_alias:?}");
        assert!(
            lane_hash_dir.exists(),
            "a skip list entry that names the dir through a symlink must still pass it over"
        );

        let expected = vec![OrphanedBuildDir {
            path: lane_hash_dir.clone(),
            bytes: size,
            kept: None,
        }];
        assert_eq!(store.prune_orphaned_build_dirs(true).unwrap(), expected);
        assert!(lane_hash_dir.exists(), "a preview never deletes");
        assert_eq!(store.prune_orphaned_build_dirs(false).unwrap(), expected);
        assert!(!lane_hash_dir.exists(), "the next run frees it");
        assert!(
            main_hash_dir.exists(),
            "the main checkout's build-dir must survive"
        );
    }

    /// Card `20261119-b-4ec912`: a removed lane's computed hash dir whose
    /// dep-info also names a still-existing workspace is kept — the hash
    /// proves only where cargo would build the lane, not that nothing else
    /// was ever built there — while the same dir naming only the lane is
    /// freed.
    #[test]
    fn prune_orphaned_build_dirs_keeps_a_computed_hash_dir_that_also_names_a_live_workspace() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();
        commit_nested_workspace(&repo);

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(matches!(&outcomes[0], PruneOutcome::Removed { .. }));
        assert!(!lane.path.exists());

        let live = std::env::temp_dir().join(format!(
            "mv-live-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        write_workspace_marker(&live);
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let lane_hash_dir = computed_hash_dir(&shared_root, &lane.path);
        write_build_evidence(&lane_hash_dir, &[&lane.path, &live]);

        let kept = store.prune_orphaned_build_dirs(false).unwrap();
        let kept_dir = lane_hash_dir.exists();
        write_build_evidence(&lane_hash_dir, &[&lane.path]);
        let freed = store.prune_orphaned_build_dirs(false).unwrap();
        fs::remove_dir_all(&live).unwrap();

        assert!(kept.is_empty(), "{kept:?}");
        assert!(kept_dir, "a dir naming a live workspace must be kept");
        assert_eq!(freed.len(), 1, "{freed:?}");
        assert_eq!(freed[0].path, lane_hash_dir);
        assert!(!lane_hash_dir.exists());
    }

    /// Card `20261119-b-a9f95f`, item 1: a lane's computed hash dir whose
    /// read runs out of budget before reaching the dep-info that names the
    /// lane used to be reported as "does not name this lane", and its
    /// `Some(computed)` path put it on the same run's sweep skip list. A
    /// cut-short read now says the scan ran out and resolves no dir.
    #[test]
    fn scoped_lane_build_dir_reports_a_cut_short_computed_read_as_the_scan_running_out() {
        let cargo_home = CargoHomeEnvGuard::new();
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "mv-computed-cut-{}-{}",
                std::process::id(),
                nonce()
            ));
        let lane = root.join("lane");
        let shared_root = root.join("shared-build");
        let computed = computed_hash_dir(&shared_root, &lane);
        write_real_build_dir_layout(&computed, &lane, &cargo_home.dir);
        let spent: fn(usize) -> BuildDirScanBudget = |_| BuildDirScanBudget {
            deadline: Instant::now(),
        };

        let cut_short = scoped_lane_build_dir_within(&shared_root, None, &lane, spent, spent);
        let complete = scoped_lane_build_dir_within(
            &shared_root,
            None,
            &lane,
            spent,
            BuildDirScanBudget::for_complete_reads,
        );
        fs::remove_dir_all(&root).unwrap();

        match cut_short {
            Err(BuildDirReclaim {
                freed: None,
                kept: Some(reason),
                path,
            }) => {
                assert!(reason.contains("scan budget ran out"), "{reason}");
                assert!(!reason.contains("does not name"), "{reason}");
                assert_eq!(path, None, "an unread dir must not join the skip list");
            }
            other => panic!("expected a kept, unresolved build-dir, got {other:?}"),
        }
        assert_eq!(complete.ok(), Some(computed));
    }

    /// Card `20261119-b-a9f95f`, item 2: a lane that ran this repo's full
    /// check suite left 866 `.d` files outside `.fingerprint/` in its hash
    /// dir — more than `PerDirFileBudget::FILE_BUDGET`. Its computed dir is
    /// one known dir, so it is read in full: the dep-info naming the lane
    /// is found even sorted after 1000 other `.d` files.
    #[test]
    fn scoped_lane_build_dir_reads_a_computed_hash_dir_past_the_per_dir_file_cap() {
        let _cargo_home = CargoHomeEnvGuard::new();
        let root = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!(
                "mv-computed-big-{}-{}",
                std::process::id(),
                nonce()
            ));
        let lane = root.join("lane");
        write_workspace_marker(&lane);
        let shared_root = root.join("shared-build");
        let computed = computed_hash_dir(&shared_root, &lane);
        write_junk_evidence_files(&computed, PerDirFileBudget::FILE_BUDGET * 2);
        fs::write(
            computed.join("debug/deps/zzz.d"),
            format!("{}/src/lib.rs\n", lane.display()),
        )
        .unwrap();

        let resolved = scoped_lane_build_dir(&shared_root, None, &lane);
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(resolved.ok(), Some(computed));
    }

    /// Card `20261119-b-a9f95f`, item 2: a vanished lane's computed hash
    /// dir holding more `.d` files than `PerDirFileBudget::FILE_BUDGET`,
    /// every one naming only that lane, used to be cut short and kept by
    /// the vanished-lane sweep — and the generic sweep keeps it too, since
    /// its relative sources resolve under the main checkout. It is now
    /// read in full and freed.
    #[test]
    fn prune_orphaned_build_dirs_frees_a_vanished_lanes_computed_dir_past_the_file_cap() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();
        commit_nested_workspace(&repo);

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(matches!(&outcomes[0], PruneOutcome::Removed { .. }));
        assert!(!lane.path.exists());

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let lane_hash_dir = computed_hash_dir(&shared_root, &lane.path);
        let deps = lane_hash_dir.join("debug/deps");
        fs::create_dir_all(&deps).unwrap();
        let prompt = lane.path.join("prompts/role-builder.md");
        for i in 0..1100 {
            fs::write(
                deps.join(format!("unit{i:04}.d")),
                format!(
                    "{out}: crates/mv-core/src/lib.rs {prompt}\n",
                    out = deps.join(format!("libunit{i:04}.rmeta")).display(),
                    prompt = prompt.display()
                ),
            )
            .unwrap();
        }
        let size = deep_prune_size(&lane_hash_dir);

        let freed = store.prune_orphaned_build_dirs(false).unwrap();

        assert_eq!(
            freed,
            vec![OrphanedBuildDir {
                path: lane_hash_dir.clone(),
                bytes: size,
                kept: None,
            }]
        );
        assert!(!lane_hash_dir.exists(), "a dir read in full must be freed");
    }

    /// Restores `0o755` on each dir on drop, so a test that made one
    /// read-only still leaves nothing behind in `TMPDIR` when it fails.
    struct ReadOnlyDirs(Vec<PathBuf>);
    impl ReadOnlyDirs {
        fn new(dirs: Vec<PathBuf>) -> Self {
            for dir in &dirs {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
            }
            Self(dirs)
        }
    }
    impl Drop for ReadOnlyDirs {
        fn drop(&mut self) {
            for dir in &self.0 {
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
            }
        }
    }

    /// Card `20261119-b-a9f95f`, item 4: both orphan-sweep loops — the
    /// vanished-lane one and the generic one — ignored a failed
    /// `deep_prune_remove` and reported the dir's bytes as freed while it
    /// was still on disk. A read-only subdir now makes each one report the
    /// dir kept, with the reason.
    #[test]
    fn prune_orphaned_build_dirs_reports_a_failed_delete_as_kept_in_both_loops() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(matches!(&outcomes[0], PruneOutcome::Removed { .. }));
        assert!(!lane.path.exists());

        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let lane_hash_dir = computed_hash_dir(&shared_root, &lane.path);
        write_build_evidence(&lane_hash_dir, &[&lane.path]);
        let vanished = std::env::temp_dir().join(format!(
            "mv-vanished-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        let orphan_hash_dir = hash_dir(&shared_root, "2a", "9");
        write_build_evidence(&orphan_hash_dir, &[&vanished]);
        let lane_size = deep_prune_size(&lane_hash_dir);
        let orphan_size = deep_prune_size(&orphan_hash_dir);
        let _read_only = ReadOnlyDirs::new(vec![
            lane_hash_dir.join("debug/deps"),
            orphan_hash_dir.join("debug/deps"),
        ]);
        let probe = lane_hash_dir.join("debug/deps").join(".mode-probe");
        if fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .is_ok()
        {
            let _ = fs::remove_file(&probe);
            eprintln!(
                "skipping prune_orphaned_build_dirs_reports_a_failed_delete_as_kept_in_both_loops: \
                 this process can still create a file in a 0o555 directory \
                 (permission bits not enforced, e.g. uid 0)"
            );
            return;
        }

        let swept = store.prune_orphaned_build_dirs(false).unwrap();

        let summary: Vec<_> = swept
            .iter()
            .map(|outcome| (outcome.path.clone(), outcome.bytes))
            .collect();
        assert_eq!(
            summary,
            [
                (lane_hash_dir.clone(), lane_size),
                (orphan_hash_dir.clone(), orphan_size)
            ]
        );
        for outcome in &swept {
            let reason = outcome.kept.as_deref().unwrap_or_default();
            assert!(
                reason.starts_with("removing its hash dir failed: "),
                "{outcome:?}"
            );
        }
        assert!(lane_hash_dir.join("debug/deps/fixture.d").exists());
        assert!(orphan_hash_dir.join("debug/deps/fixture.d").exists());
    }

    /// Two orphan shared-build hash dirs, each naming only a lane of
    /// `repo` that no longer exists on disk (and that the routing log
    /// never recorded, so only the generic sweep can decide them) — the
    /// shape card `20261122-b-a5e62d` saw on 0.1.16, sorted the same way.
    fn two_vanished_lane_hash_dirs(repo: &TempRepo, shared_root: &Path) -> [PathBuf; 2] {
        let worktrees = repo.0.join(".multiverse/worktrees");
        let first = hash_dir(shared_root, "29", "5a434937c16426");
        let second = hash_dir(shared_root, "e7", "bb1edf3e1ddaa3");
        write_build_evidence(&first, &[&worktrees.join("20261121-builder-aaaaaa")]);
        write_build_evidence(&second, &[&worktrees.join("20261121-builder-bbbbbb")]);
        [first, second]
    }

    /// Card `20261122-b-a5e62d`: on 0.1.16 `--prune --dry-run` listed two
    /// orphan hash dirs, `--prune --yes` freed the first and printed
    /// nothing about the second. The sweep measured and deleted each dir
    /// on its own scan deadline, so one multi-GB delete used it up and the
    /// next candidate was dropped without a line. A `free` that takes
    /// longer than the whole deadline is simulated by advancing a test
    /// clock on each delete: one real run must still free both, and
    /// agree with its own dry run.
    #[test]
    fn prune_orphaned_build_dirs_frees_every_orphan_its_dry_run_lists_despite_a_slow_delete() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();
        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let [first, second] = two_vanished_lane_hash_dirs(&repo, &shared_root);
        let expected = vec![
            OrphanedBuildDir {
                path: first.clone(),
                bytes: deep_prune_size(&first),
                kept: None,
            },
            OrphanedBuildDir {
                path: second.clone(),
                bytes: deep_prune_size(&second),
                kept: None,
            },
        ];

        struct ScanClock;
        impl Drop for ScanClock {
            fn drop(&mut self) {
                BUILD_DIR_SCAN_CLOCK.with(|clock| clock.set(None));
            }
        }
        let _clock = ScanClock;
        BUILD_DIR_SCAN_CLOCK.with(|clock| clock.set(Some(Instant::now())));
        let deadline: fn(usize) -> BuildDirScanBudget = |_| BuildDirScanBudget {
            deadline: BuildDirScanBudget::now() + Duration::from_secs(60),
        };
        let deletes = std::cell::Cell::new(0);
        let mut slow_free = |root: &Path, dir: PathBuf, dry_run: bool| {
            let outcome = free_orphaned_build_dir(root, dir, dry_run);
            if !dry_run {
                deletes.set(deletes.get() + 1);
                BUILD_DIR_SCAN_CLOCK.with(|clock| {
                    clock.set(Some(clock.get().unwrap() + Duration::from_secs(120)));
                });
            }
            outcome
        };
        let mut after_candidate = |budget: &mut BuildDirScanBudget| {
            // The per-candidate floor could hide an unpaused delete. Check
            // that the full scan allowance survived, not just its floor.
            assert_eq!(
                budget.deadline,
                BuildDirScanBudget::now() + Duration::from_secs(60)
            );
        };
        let preview = store
            .prune_orphaned_build_dirs_within(
                true,
                &[],
                deadline,
                &mut slow_free,
                &mut after_candidate,
            )
            .unwrap();
        assert_eq!(preview, expected, "the dry run lists both orphans");
        assert_eq!(deletes.get(), 0);
        let real = store
            .prune_orphaned_build_dirs_within(
                false,
                &[],
                deadline,
                &mut slow_free,
                &mut after_candidate,
            )
            .unwrap();
        assert_eq!(deletes.get(), 2);
        assert_eq!(real, preview, "one real run frees what its dry run listed");
        assert!(!first.exists() && !second.exists());
    }

    /// Card `20261122-b-a5e62d`: a candidate the whole-scan deadline cuts
    /// off is reported kept with its reason — in the dry run and the real
    /// run alike — never dropped without a line. Combined with card
    /// `20261122-b-40b12b`, `ensure_dir_slice` would un-expire a deadline
    /// that ran out after the first candidate was handled, so this expires
    /// the budget as the second candidate is started, after its per-dir
    /// slice is granted.
    #[test]
    fn prune_orphaned_build_dirs_reports_a_candidate_past_the_scan_deadline_as_kept() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();
        let store = repo.store();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        let [first, second] = two_vanished_lane_hash_dirs(&repo, &shared_root);
        let expected = vec![
            OrphanedBuildDir {
                path: first.clone(),
                bytes: deep_prune_size(&first),
                kept: None,
            },
            OrphanedBuildDir {
                path: second.clone(),
                bytes: 0,
                kept: Some(ORPHAN_SCAN_OUT_OF_TIME.into()),
            },
        ];

        let run = |dry_run: bool| {
            let mut handled = 0;
            store
                .prune_orphaned_build_dirs_within(
                    dry_run,
                    &[],
                    BuildDirScanBudget::for_candidates,
                    &mut free_orphaned_build_dir,
                    &mut |budget| {
                        handled += 1;
                        if handled == 2 {
                            budget.deadline = Instant::now();
                        }
                    },
                )
                .unwrap()
        };
        assert_eq!(run(true), expected);
        assert_eq!(run(false), expected);
        assert!(!first.exists(), "the first orphan is freed");
        assert!(
            second.join("debug/deps/fixture.d").exists(),
            "an orphan the scan never decided stays on disk"
        );
    }

    /// `dep_info_paths` reads rustc's own dep-info shape: rule targets and
    /// prerequisites alike, `\ `-escaped spaces kept inside one path, and
    /// `#` lines skipped whole.
    #[test]
    fn dep_info_paths_unescapes_spaces_and_skips_comment_lines() {
        let content = "/b/out.rmeta: crates/a/src/lib.rs /w/My\\ Project/x.md\n\n\
                       crates/a/src/lib.rs:\n/w/My\\ Project/x.md:\n\n\
                       # env-dep:HOME=/w/home\n";
        assert_eq!(
            dep_info_paths(content),
            [
                "/b/out.rmeta",
                "crates/a/src/lib.rs",
                "/w/My Project/x.md",
                "crates/a/src/lib.rs",
                "/w/My Project/x.md",
            ]
        );
    }

    /// A lane whose build-dir `--prune` cannot find or cannot prove safe
    /// now says so (card `20261116-b-891676`): a lane that never built
    /// reports the complete miss, and a lane whose dep-info sits behind
    /// more than `PerDirFileBudget::FILE_BUDGET` other `.d` files reports
    /// the scan running out — never a silent `None`.
    #[test]
    fn prune_reports_why_it_kept_a_lanes_build_dir() {
        let repo = TempRepo::new();
        write_build_dir_template(
            &repo,
            "{cargo-cache-home}/shared-build/{workspace-path-hash}",
        );
        let _cargo_home = CargoHomeEnvGuard::new();
        let _build_dir = BuildDirEnvGuard::cleared();

        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();
        let shared_root = shared_build_root(&repo.0).expect("shared root resolves");
        fs::create_dir_all(&shared_root).unwrap();

        match &store.prune(&mut Observer::idle(), true, true, &[]).unwrap()[0] {
            PruneOutcome::WouldRemove {
                build_dir_freed: None,
                build_dir_kept: Some(reason),
                ..
            } => {
                assert_eq!(
                    reason, "no shared-build hash dir names this lane in its dep-info",
                    "a kept reason never names a machine path"
                );
            }
            other => panic!("expected WouldRemove with a kept reason, got {other:?}"),
        }

        let lane_hash_dir = hash_dir(&shared_root, "02", "1");
        write_junk_evidence_files(&lane_hash_dir, PerDirFileBudget::FILE_BUDGET + 1);
        fs::write(
            lane_hash_dir.join("debug/deps/zzz.d"),
            format!("{}/src/lib.rs\n", lane.path.display()),
        )
        .unwrap();
        match &store.prune(&mut Observer::idle(), true, true, &[]).unwrap()[0] {
            PruneOutcome::WouldRemove {
                build_dir_freed: None,
                build_dir_kept: Some(reason),
                ..
            } => assert!(
                reason.contains("scan budget ran out"),
                "reason was: {reason}"
            ),
            other => panic!("expected WouldRemove with a kept reason, got {other:?}"),
        }
        assert!(lane_hash_dir.exists());
    }

    /// Nexus mutated `hash_dir_is_orphaned` (now `OrphanVerdict::orphaned`)
    /// to ignore `verdict.cut_short` entirely (`verdict.saw_dead && !verdict.saw_live`), and every
    /// existing test still passed — none of them ever exhausted the
    /// budget mid-scan. A per-dir cut-short scan is a real risk on a real,
    /// multi-GB shared root (card `20261115-b-673528`, fix round): a hash
    /// dir whose live evidence sorts after its dead evidence must stay
    /// kept rather than being judged on only the evidence this scan
    /// reached before running out. Injects a `PerDirFileBudget` with one
    /// file of headroom directly — `PerDirFileBudget::new`'s own limit
    /// (500) is far too generous to exhaust deterministically in a unit
    /// test — so the scan reads exactly the dead evidence file
    /// (`a-dead.d` sorts first) before running out, never reaching the
    /// live one (`b-live.d`) that sorts after it. The whole-scan `budget`
    /// is given generous headroom so only the per-dir cap is in play.
    #[test]
    fn hash_dir_is_orphaned_keeps_a_budget_cut_short_scan_even_with_dead_evidence_seen_first() {
        let dir = std::env::temp_dir().join(format!(
            "mv-cut-short-hash-dir-{}-{}",
            std::process::id(),
            nonce()
        ));
        let deps = dir.join("debug/deps");
        fs::create_dir_all(&deps).unwrap();

        let vanished = std::env::temp_dir().join(format!(
            "mv-vanished-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        write_workspace_marker(&vanished);
        fs::remove_dir_all(&vanished).unwrap();
        let live = std::env::temp_dir().join(format!(
            "mv-live-workspace-{}-{}",
            std::process::id(),
            nonce()
        ));
        write_workspace_marker(&live);

        fs::write(
            deps.join("a-dead.d"),
            format!("{}/src/lib.rs\n", vanished.display()),
        )
        .unwrap();
        fs::write(
            deps.join("b-live.d"),
            format!("{}/src/lib.rs\n", live.display()),
        )
        .unwrap();

        let mut budget = BuildDirScanBudget::for_candidates(1);
        let mut per_dir = PerDirFileBudget { files_remaining: 1 };
        assert!(
            !hash_dir_orphan_verdict(&dir, None, None, &mut budget, &mut per_dir).orphaned(),
            "a scan cut short before reaching its live evidence must never read as orphaned"
        );

        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&live).unwrap();
    }

    #[test]
    fn prune_reclaims_only_a_merged_branch_with_a_recorded_outcome() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("recorded", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n",
        )
        .unwrap();
        let preview = store.prune(&mut Observer::idle(), true, true, &[]).unwrap();
        assert!(matches!(&preview[0], PruneOutcome::WouldRemove { .. }));
        assert!(lane.path.exists());
        assert!(store.branch_exists("recorded").unwrap());
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(matches!(&outcomes[0], PruneOutcome::Removed { .. }));
        assert!(!lane.path.exists());
        assert!(!store.branch_exists("recorded").unwrap());

        let unrecorded = store.create("unrecorded", "HEAD").unwrap();
        store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(!unrecorded.path.exists());
        assert!(store.branch_exists("unrecorded").unwrap());

        let unique = store.create("unique", "HEAD").unwrap();
        fs::write(unique.path.join("README.md"), "unique work\n").unwrap();
        git(&unique.path, &["commit", "-am", "unique"], None).unwrap();
        let tip = store.tip("unique").unwrap();
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(matches!(&outcomes[0], PruneOutcome::Kept { .. }));
        assert_eq!(store.tip("unique").unwrap(), tip);
        assert!(unique.path.exists());
    }

    #[test]
    fn ignored_confirmation_keeps_unmerged_work_and_live_occupants() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        fs::create_dir(lane.path.join("ignored")).unwrap();
        fs::write(lane.path.join("ignored/data"), "confirmed disposal").unwrap();
        fs::write(lane.path.join("README.md"), "unique work\n").unwrap();
        git(&lane.path, &["commit", "-am", "unique"], None).unwrap();
        let tip = store.tip("owner").unwrap();
        let outcomes = store
            .prune_with_ignored(&mut Observer::idle(), true, false, true, true, &[])
            .unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::Kept { reason, .. } if reason.contains("not merged"))
        );
        assert_eq!(store.tip("owner").unwrap(), tip);
        assert!(lane.path.exists());
        git(&repo.0, &["merge", "--ff-only", &lane.branch], None).unwrap();
        let outcomes = store
            .prune_with_ignored(
                &mut Observer {
                    live: true,
                    recorded: 0,
                },
                true,
                false,
                true,
                true,
                &[],
            )
            .unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::Kept { reason, .. } if reason.contains("live"))
        );
        let child = LaneChild::sleep_in(&lane.path);
        hold_lane_cwd(child.id(), &lane.path);
        let outcomes =
            store.prune_with_ignored(&mut Observer::idle(), true, false, true, true, &[]);
        assert!(
            matches!(&outcomes.unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("live process"))
        );
        assert!(store.branch_exists("owner").unwrap());
    }

    #[test]
    fn process_cwd_refuses_prune() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let child = LaneChild::sleep_in(&lane.path);
        hold_lane_cwd(child.id(), &lane.path);
        let result = store.prune(&mut Observer::idle(), true, false, &[]);
        assert!(
            matches!(&result.unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("live process"))
        );
    }

    /// Canned `lsof`/`ps` output for [`lsof_lane_cwds`], with no host
    /// `lsof` involved; records whether the confirming pass ran at all.
    /// A `*_timeout` flag stands in for a hung subprocess so the mapping
    /// to "unknown" is testable without waiting in real time.
    struct FakeLsof {
        host_wide: (Option<i32>, String, String),
        pids: Vec<u32>,
        confirm: (Option<i32>, String, String),
        confirmed: bool,
        /// The pid count `host_wide` was handed: `ps` ran before it.
        host_wide_pids: Option<usize>,
        host_wide_timeout: bool,
        pids_timeout: bool,
        confirm_timeout: bool,
    }

    const OWN: u32 = 100;
    const OWN_UID: u32 = 501;

    impl FakeLsof {
        fn new(host_wide: &str, confirm: &str) -> Self {
            Self {
                host_wide: (Some(0), host_wide.into(), String::new()),
                pids: vec![1, OWN, 4242],
                confirm: (Some(1), confirm.into(), String::new()),
                confirmed: false,
                host_wide_pids: None,
                host_wide_timeout: false,
                pids_timeout: false,
                confirm_timeout: false,
            }
        }
    }

    impl LsofProbe for FakeLsof {
        fn host_wide(&mut self, same_uid: &SameUidPids) -> io::Result<LsofRun> {
            assert_eq!(same_uid.uid, OWN_UID);
            self.host_wide_pids = Some(same_uid.pids.len());
            if self.host_wide_timeout {
                return Err(timed_out("lsof"));
            }
            let (code, stdout, stderr) = self.host_wide.clone();
            Ok(LsofRun {
                code,
                stdout: stdout.into_bytes(),
                stderr: stderr.into_bytes(),
            })
        }

        fn pids(&mut self) -> io::Result<SameUidPids> {
            if self.pids_timeout {
                return Err(timed_out("ps"));
            }
            Ok(SameUidPids {
                uid: OWN_UID,
                pids: self.pids.clone(),
            })
        }

        fn confirm(&mut self, pids: &[u32]) -> io::Result<LsofRun> {
            assert!(pids.contains(&OWN), "{pids:?}");
            self.confirmed = true;
            if self.confirm_timeout {
                return Err(timed_out("lsof"));
            }
            let (code, stdout, stderr) = self.confirm.clone();
            Ok(LsofRun {
                code,
                stdout: stdout.into_bytes(),
                stderr: stderr.into_bytes(),
            })
        }
    }

    const LANE: &str = "/lanes/owner";
    const OWN_ONLY: &str = "p100\nfcwd\nn/repo\n";
    const WITH_HOLDER: &str = "p100\nfcwd\nn/repo\np4242\nfcwd\nn/lanes/owner/src\n";

    /// Card `20261123-b-e7ad5d`: a host-wide pass that misses the holder a
    /// per-pid recheck then finds keeps the lane, naming that pid.
    #[test]
    fn lsof_probe_keeps_the_lane_when_only_the_recheck_finds_a_holder() {
        let mut probe = FakeLsof::new(OWN_ONLY, WITH_HOLDER);
        let error = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
            .unwrap_err()
            .to_string();
        assert!(error.contains("live process cwd"), "{error}");
        assert!(error.contains("pid 4242"), "{error}");
    }

    #[test]
    fn lsof_probe_keeps_the_lane_on_an_lsof_warning() {
        let mut probe = FakeLsof::new(OWN_ONLY, OWN_ONLY);
        probe.host_wide.2 = "lsof: WARNING: can't stat() hfs file system /x\n".into();
        let error = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("cannot confirm") && error.contains("WARNING: can't stat()"),
            "{error}"
        );

        let mut probe = FakeLsof::new(OWN_ONLY, OWN_ONLY);
        probe.confirm.2 = "lsof: WARNING: something\n".into();
        let error = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
            .unwrap_err()
            .to_string();
        assert!(error.contains("per-pid lsof recheck warned"), "{error}");
    }

    /// Partial output — a record with no cwd, a cut-off last line, or a
    /// pass that does not even list this process — is unknown, not empty.
    #[test]
    fn lsof_probe_keeps_the_lane_on_partial_output() {
        for (host_wide, expected) in [
            (
                "p100\nfcwd\nn/repo\np4242\nfcwd\n",
                "pid 4242 without its cwd",
            ),
            ("p100\nfcwd\nn/repo\np4242\nfcwd\nn/lanes/ow", "cut off"),
            ("p7\nfcwd\nn/repo\n", "did not list this process itself"),
            ("", "did not list this process itself"),
        ] {
            let mut probe = FakeLsof::new(host_wide, OWN_ONLY);
            let error = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{host_wide:?}: {error}");
        }
        let mut probe = FakeLsof::new(OWN_ONLY, "");
        let error = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("per-pid lsof recheck did not list"),
            "{error}"
        );
    }

    #[test]
    fn lsof_probe_keeps_the_lane_when_either_pass_fails() {
        let mut probe = FakeLsof::new(OWN_ONLY, OWN_ONLY);
        probe.host_wide.0 = Some(1);
        assert!(lsof_lane_cwds(Path::new(LANE), OWN, &mut probe).is_err());
        let mut probe = FakeLsof::new(OWN_ONLY, OWN_ONLY);
        probe.confirm.0 = None;
        assert!(lsof_lane_cwds(Path::new(LANE), OWN, &mut probe).is_err());
    }

    /// Both passes agreeing nothing holds the lane is the one way to an
    /// empty answer, i.e. a removable lane; a sibling `<lane>-other` and
    /// this process's own cwd in the lane never count as holders.
    #[test]
    fn lsof_probe_reports_no_holder_only_when_both_passes_agree() {
        let clean = "p100\nfcwd\nn/lanes/owner\np5\nfcwd\nn/lanes/owner-other\n";
        let mut probe = FakeLsof::new(clean, clean);
        assert!(lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
            .unwrap()
            .is_empty());
        assert_eq!(probe.host_wide_pids, Some(3));
        assert!(probe.confirmed);
    }

    /// A holder the host-wide pass already lists is the answer; the
    /// confirming pass costs nothing extra then.
    #[test]
    fn lsof_probe_skips_the_recheck_once_the_host_wide_pass_finds_a_holder() {
        let mut probe = FakeLsof::new(WITH_HOLDER, "");
        let found = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe).unwrap();
        assert_eq!(found, vec![(4242, PathBuf::from("/lanes/owner/src"))]);
        assert!(!probe.confirmed);
    }

    /// Card `20261124-b-831813`: the integration-test override stays out
    /// of the way unless explicitly set — unset and empty both leave the
    /// host probe in charge.
    #[test]
    fn cwd_probe_override_is_ignored_unless_explicitly_set() {
        assert_eq!(cwd_probe_override(None).unwrap(), None);
        assert_eq!(
            cwd_probe_override(Some(std::ffi::OsStr::new(""))).unwrap(),
            None
        );
    }

    #[test]
    fn cwd_probe_override_none_reports_no_holder() {
        assert_eq!(
            cwd_probe_override(Some(std::ffi::OsStr::new("none"))).unwrap(),
            Some(Vec::new())
        );
    }

    /// A mistyped override is unknown, not "no holder" and not a silent
    /// fall back to the host probe.
    #[test]
    fn cwd_probe_override_fails_closed_on_any_other_value() {
        for value in ["None", "off", "/tmp/holders"] {
            let error = cwd_probe_override(Some(std::ffi::OsStr::new(value)))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("cannot confirm") && error.contains(CWD_PROBE_OVERRIDE_ENV),
                "{value}: {error}"
            );
        }
    }

    /// Card `20261124-b-a1b918`: an installed [`CwdProbeOverride`] answers
    /// for the lane under it (never a `<lane>-other` sibling), re-reads its
    /// holders on every probe, and dropping it restores the one before it,
    /// down to no override at all.
    #[cfg(feature = "test-support")]
    #[test]
    fn cwd_probe_override_guard_scopes_its_holders_to_the_lane_and_restores_on_drop() {
        let lane = Path::new("/lanes/task");
        assert_eq!(CwdProbeOverride::holders_under(lane), None);
        let outer = CwdProbeOverride::none();
        assert_eq!(CwdProbeOverride::holders_under(lane), Some(Vec::new()));
        {
            let alive = std::rc::Rc::new(std::cell::Cell::new(true));
            let _inner = {
                let alive = std::rc::Rc::clone(&alive);
                CwdProbeOverride::holders(move || {
                    let mut holders = vec![(7, PathBuf::from("/lanes/task-other"))];
                    if alive.get() {
                        holders.push((42, PathBuf::from("/lanes/task/nested")));
                    }
                    holders
                })
            };
            assert_eq!(
                CwdProbeOverride::holders_under(lane),
                Some(vec![(42, PathBuf::from("/lanes/task/nested"))])
            );
            alive.set(false);
            assert_eq!(CwdProbeOverride::holders_under(lane), Some(Vec::new()));
        }
        assert_eq!(CwdProbeOverride::holders_under(lane), Some(Vec::new()));
        drop(outer);
        assert_eq!(CwdProbeOverride::holders_under(lane), None);
    }

    /// Card `20261123-b-923b50`: a hung `lsof`/`ps` is unknown, never an
    /// empty holder list. Instant flags so these never wait in real time;
    /// the live-child kill is [`run_with_deadline_times_out_and_kills_the_child`].
    #[test]
    fn lsof_probe_keeps_the_lane_when_host_wide_lsof_times_out() {
        let mut probe = FakeLsof::new(OWN_ONLY, OWN_ONLY);
        probe.host_wide_timeout = true;
        let error = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("cannot confirm") && error.contains("host-wide lsof timed out"),
            "{error}"
        );
        assert!(!probe.confirmed);
    }

    #[test]
    fn lsof_probe_keeps_the_lane_when_ps_times_out() {
        let mut probe = FakeLsof::new(OWN_ONLY, OWN_ONLY);
        probe.pids_timeout = true;
        let error = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("cannot confirm") && error.contains("ps timed out"),
            "{error}"
        );
        assert_eq!(probe.host_wide_pids, None);
        assert!(!probe.confirmed);
    }

    #[test]
    fn lsof_probe_keeps_the_lane_when_the_recheck_times_out() {
        let mut probe = FakeLsof::new(OWN_ONLY, OWN_ONLY);
        probe.confirm_timeout = true;
        let error = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("cannot confirm") && error.contains("per-pid lsof recheck timed out"),
            "{error}"
        );
        assert!(probe.confirmed);
    }

    /// Injected runner: a child that never exits (`sleep 5`) is killed
    /// within the injected deadline, and the probe refuses with that
    /// timeout as the unknown reason. `sleep 5` (not 3600) so a reverted
    /// deadline fails this test in 5s instead of hanging the suite.
    #[test]
    fn lsof_probe_times_out_a_hung_lsof_within_the_injected_deadline() {
        struct HungLsof {
            timeout: Duration,
            killed_pid: Option<u32>,
        }
        impl LsofProbe for HungLsof {
            fn host_wide(&mut self, _: &SameUidPids) -> io::Result<LsofRun> {
                let mut command = Command::new("sleep");
                command.arg("5");
                match run_with_deadline(&mut command, self.timeout)? {
                    DeadlineRun::TimedOut { pid } => {
                        self.killed_pid = Some(pid);
                        Err(timed_out("lsof"))
                    }
                    DeadlineRun::Finished(output) => Ok(LsofRun {
                        code: output.status.code(),
                        stdout: output.stdout,
                        stderr: output.stderr,
                    }),
                }
            }
            fn pids(&mut self) -> io::Result<SameUidPids> {
                Ok(SameUidPids {
                    uid: OWN_UID,
                    pids: vec![OWN],
                })
            }
            fn confirm(&mut self, _: &[u32]) -> io::Result<LsofRun> {
                panic!("host-wide timeout must not reach confirm");
            }
        }

        let mut probe = HungLsof {
            timeout: Duration::from_millis(30),
            killed_pid: None,
        };
        let started = Instant::now();
        let error = lsof_lane_cwds(Path::new(LANE), OWN, &mut probe)
            .unwrap_err()
            .to_string();
        // Card `20261212-b-dd1ba7`: just under the child's own 5s, so only a
        // kill at the injected deadline returns this early on a loaded host.
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "hung lsof waited {:?}",
            started.elapsed()
        );
        assert!(
            error.contains("cannot confirm") && error.contains("host-wide lsof timed out"),
            "{error}"
        );
        let pid = probe.killed_pid.expect("timeout must name the child");
        assert!(
            !process_alive(pid),
            "pid {pid} still alive after deadline kill"
        );
    }

    /// Cards `20261124-b-b3678e`/`20261124-b-e08803`: both `lsof` passes'
    /// bound grows with the pid list, never below the base deadline nor
    /// above the cap.
    #[test]
    fn cwd_lsof_timeout_scales_with_the_pid_count_within_its_bounds() {
        assert_eq!(cwd_lsof_timeout(CWD_PROBE_TIMEOUT, 0), CWD_PROBE_TIMEOUT);
        assert_eq!(cwd_lsof_timeout(CWD_PROBE_TIMEOUT, 100), CWD_PROBE_TIMEOUT);
        assert_eq!(
            cwd_lsof_timeout(CWD_PROBE_TIMEOUT, 500),
            Duration::from_secs(15)
        );
        assert_eq!(
            cwd_lsof_timeout(CWD_PROBE_TIMEOUT, 100_000),
            CWD_LSOF_MAX_TIMEOUT
        );
        assert_eq!(
            cwd_lsof_timeout(Duration::from_millis(30), 1),
            Duration::from_millis(30)
        );
    }

    /// Card `20261124-b-e08803`: the host-wide pass skips name/port/login
    /// lookups, reads only this uid's processes, and is bounded by the
    /// same pid-scaled deadline as the recheck, not a flat
    /// [`CWD_PROBE_TIMEOUT`].
    #[test]
    fn host_wide_lsof_reads_only_this_uid_within_a_pid_scaled_deadline() {
        let same_uid = SameUidPids {
            uid: OWN_UID,
            pids: (1..=600).collect(),
        };
        let (args, timeout) = host_wide_lsof(CWD_PROBE_TIMEOUT, &same_uid);
        assert_eq!(
            args,
            ["-n", "-P", "-l", "-a", "-u", "501", "-d", "cwd", "-Fn"]
        );
        assert_eq!(timeout, Duration::from_secs(18));
        let few = SameUidPids {
            uid: 0,
            pids: vec![OWN],
        };
        let (args, timeout) = host_wide_lsof(CWD_PROBE_TIMEOUT, &few);
        assert_eq!(args[4..6], ["-u", "0"]);
        assert_eq!(timeout, CWD_PROBE_TIMEOUT);
    }

    #[test]
    fn recheck_lsof_reads_exactly_its_pids_within_a_pid_scaled_deadline() {
        let (args, timeout) = recheck_lsof(CWD_PROBE_TIMEOUT, &[7, OWN, 4242]);
        assert_eq!(
            args,
            [
                "-n",
                "-P",
                "-l",
                "-a",
                "-d",
                "cwd",
                "-Fn",
                "-p",
                "7,100,4242"
            ]
        );
        assert_eq!(timeout, CWD_PROBE_TIMEOUT);
        let pids: Vec<u32> = (1..=500).collect();
        assert_eq!(
            recheck_lsof(CWD_PROBE_TIMEOUT, &pids).1,
            Duration::from_secs(15)
        );
    }

    /// Only this process's own uid's pids reach the recheck, read from
    /// its own row; no own row, or an unreadable row, is an error.
    #[test]
    fn same_uid_pids_keeps_only_this_processs_uid_and_fails_closed() {
        let ps = "    1     0\n  100   501\n  200   501\n  300    0\n";
        assert_eq!(
            same_uid_pids(ps, 100).unwrap(),
            SameUidPids {
                uid: 501,
                pids: vec![100, 200]
            }
        );
        assert_eq!(
            same_uid_pids(ps, 300).unwrap(),
            SameUidPids {
                uid: 0,
                pids: vec![1, 300]
            }
        );
        let error = same_uid_pids(ps, 7).unwrap_err().to_string();
        assert!(
            error.contains("did not list this process itself"),
            "{error}"
        );
        let error = same_uid_pids("  100   501\n  2x0   501\n", 100)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unreadable row"), "{error}");
        let error = same_uid_pids("  100   501\n  200   5x1\n", 100)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unreadable row"), "{error}");
        assert!(same_uid_pids("  100\n", 100).is_err());
    }

    /// macOS `ps` prints uid -2 for `nobody` (`/usr/sbin/distnoted`):
    /// a negative uid is a readable row of another user, skipped — not
    /// an unreadable row that fails the whole probe closed (card
    /// `20261130-b-6a6549`).
    #[test]
    fn same_uid_pids_skips_a_negative_uid_row_of_another_user() {
        let ps = "    1     0\n  100   501\n26493    -2\n  200   501\n";
        assert_eq!(
            same_uid_pids(ps, 100).unwrap(),
            SameUidPids {
                uid: 501,
                pids: vec![100, 200]
            }
        );
        let error = same_uid_pids(ps, 26493).unwrap_err().to_string();
        assert!(error.contains("unreadable uid"), "{error}");
    }

    #[test]
    fn run_with_deadline_returns_stdout_of_a_finished_command() {
        let mut command = Command::new("echo");
        command.arg("cwd-probe");
        match run_with_deadline(&mut command, CWD_PROBE_TIMEOUT).unwrap() {
            DeadlineRun::Finished(output) => {
                assert!(output.status.success(), "{:?}", output.status);
                assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "cwd-probe");
            }
            DeadlineRun::TimedOut { pid } => panic!("echo timed out, pid {pid}"),
        }
    }

    /// Finding A10: `lsof` answers and exits while a helper it started still
    /// holds its stdout. The deadline bounds that wait too.
    #[test]
    fn run_with_deadline_does_not_wait_for_a_leftover_pipe_holder() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 60 & echo answered"]);
        let started = Instant::now();
        match run_with_deadline(&mut command, Duration::from_secs(5)).unwrap() {
            DeadlineRun::Finished(output) => assert_eq!(output.stdout, b"answered\n"),
            DeadlineRun::TimedOut { pid } => panic!("sh itself exited in time, pid {pid}"),
        }
        assert!(started.elapsed() < Duration::from_secs(50));
    }

    /// Finding A9: a stuck `git` used to be waited for without end, usually
    /// under the worktree lock.
    #[test]
    fn a_git_that_never_finishes_is_an_error_at_its_deadline() {
        let started = Instant::now();
        let error = git_output_with(
            "/bin/sh",
            Path::new("/"),
            &["-c", "sleep 60"],
            None,
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(50));
        assert!(matches!(error, WorktreeError::Git { .. }), "{error:?}");
        assert!(
            error.to_string().contains("did not finish within 1s"),
            "{error}"
        );
    }

    /// Card `20261225-b-e294eb`: dispatch asks these under `dispatch.lock`.
    /// Each must give up at the quick deadline, and none may turn "no answer"
    /// into "no branch", "no commits" or "nothing here".
    #[test]
    fn a_hung_quick_git_query_is_an_error_and_never_an_answer() {
        assert_eq!(quick_git_timeout(), Duration::from_secs(30));
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "worktrees::tests::a_hung_quick_git_query_is_an_error_and_never_an_answer",
                dir.path(),
            );
            return;
        };
        let repo = TempRepo::new();
        let store = repo.store();
        let task = "20261101-fixer-abcdef";
        let lane = store.create(task, "HEAD").unwrap();
        fs::write(lane.path.join("work.rs"), "done\n").unwrap();
        git(&lane.path, &["add", "."], None).unwrap();
        git(&lane.path, &["commit", "-m", "work"], None).unwrap();
        // Merged, so `merge-base HEAD <branch>` is the lane's own tip and a
        // wrong fallback to it would read as "no commits".
        repo.fixture_git(&["merge", "--no-ff", "-m", "land", &lane.branch]);
        assert!(has_commits(&repo.0, task).unwrap());

        let timed_out = |pattern: &str, call: &dyn Fn() -> Option<WorktreeError>| {
            let error = test_support::while_git_hangs(&fake, pattern, call)
                .unwrap_or_else(|| panic!("`git {pattern}` hung and still gave an answer"));
            assert!(error.timed_out(), "{pattern}: {error}");
        };
        timed_out("rev-parse --show-toplevel", &|| {
            Worktrees::new(&repo.0).err()
        });
        timed_out("show-ref --verify *", &|| store.branch_exists(task).err());
        // Card `20261229-b-289c23`: `dispatch --into`.
        timed_out("worktree list *", &|| {
            store.adopt(task, &mut Observer::idle()).err()
        });
        for pattern in [
            "rev-parse --verify --quiet refs/multiverse/base/*",
            "rev-parse --verify refs/multiverse/base/*",
            "rev-parse --verify multiverse/*",
        ] {
            timed_out(pattern, &|| has_commits(&repo.0, task).err());
        }
        timed_out("rev-parse --verify refs/heads/*", &|| {
            store.reclaim(task).err()
        });

        let summary = || store.lane_summary(&lane, false, &[]);
        assert_eq!(summary(), "[clean]  holds nothing");
        assert_eq!(
            test_support::while_git_hangs(&fake, "rev-parse --verify refs/heads/*", summary),
            "[clean]  holds work"
        );

        // Without a recorded base the fallback is asked, and bounded too.
        repo.fixture_git(&["update-ref", "-d", &format!("refs/multiverse/base/{task}")]);
        timed_out("merge-base HEAD *", &|| has_commits(&repo.0, task).err());
        assert!(store.branch_exists(task).unwrap());
    }

    /// Card `20261225-b-fcf91a`: a lane whose `git status` never answers is
    /// not a clean one, and the caller's own limit is what ends the wait.
    #[test]
    fn a_hung_git_status_never_summarizes_a_lane_as_clean() {
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "worktrees::tests::a_hung_git_status_never_summarizes_a_lane_as_clean",
                dir.path(),
            );
            return;
        };
        let limit = Duration::from_millis(500);
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        let summary = || store.lane_summary_within(&lane, false, &[], limit);
        assert_eq!(
            test_support::while_git_hangs(&fake, "status --porcelain", summary),
            "[state could not be read: git status timed out]  holds work"
        );
        let error = test_support::while_git_hangs(&fake, "status --porcelain", || {
            uncommitted_changes(&lane.path, limit).unwrap_err()
        });
        assert!(error.timed_out(), "{error}");

        // Any other failure is no more an answer than a timeout is.
        fs::write(lane.path.join(".git"), "gitdir: /nonexistent\n").unwrap();
        let unreadable = store.lane_summary(&lane, false, &[]);
        assert!(
            unreadable.starts_with("[state could not be read"),
            "{unreadable}"
        );
        assert!(unreadable.ends_with("holds work"), "{unreadable}");
    }

    /// Card `20261229-b-090241`: a lane whose ignored files could not be
    /// listed may hold the only copy of one, so it never holds nothing, even
    /// for a caller that already confirmed discarding ignored files.
    #[test]
    fn an_unlisted_ignored_file_never_summarizes_a_lane_as_holding_nothing() {
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "worktrees::tests::\
                 an_unlisted_ignored_file_never_summarizes_a_lane_as_holding_nothing",
                dir.path(),
            );
            return;
        };
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join("ignored")).unwrap();
        fs::write(lane.path.join("ignored/secret"), "x").unwrap();
        let listing = "ls-files --others *";
        for allow_ignored in [false, true] {
            let summary = || store.lane_summary(&lane, allow_ignored, &[]);
            assert_eq!(
                test_support::while_git_fails(&fake, listing, summary),
                "[clean, ignored files could not be read]  holds work"
            );
            assert_eq!(
                test_support::while_git_hangs(&fake, listing, || {
                    // Long enough for the `git status` that does answer.
                    let limit = Duration::from_secs(2);
                    store.lane_summary_within(&lane, allow_ignored, &[], limit)
                }),
                "[clean, ignored files could not be read: git ls-files timed out]  holds work"
            );
        }
        assert_eq!(
            store.lane_summary(&lane, true, &[]),
            "[clean, 1 ignored file(s)]  holds nothing"
        );
    }

    /// Card `20261229-b-14a13e`: a lane whose own commits `git` could not
    /// read never holds nothing. One whose branch never existed still does:
    /// `lane_summary_degrades_to_holds_nothing_when_the_lane_branch_was_never_created`.
    #[test]
    fn unread_commits_never_summarize_a_lane_as_holding_nothing() {
        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "worktrees::tests::unread_commits_never_summarize_a_lane_as_holding_nothing",
                dir.path(),
            );
            return;
        };
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-fixer-abcdef", "HEAD").unwrap();
        let summary = || store.lane_summary(&lane, false, &[]);
        let limit = Duration::from_secs(2);
        for query in [
            "rev-parse --verify --quiet refs/heads/*",
            "diff --name-only *",
        ] {
            assert_eq!(
                test_support::while_git_fails(&fake, query, summary),
                "[clean]  holds work",
                "failed: {query}"
            );
            assert_eq!(
                test_support::while_git_hangs_for(&fake, query, limit, summary),
                "[clean]  holds work",
                "hung: {query}"
            );
        }
        assert_eq!(
            test_support::while_git_fails(&fake, "merge-base --is-ancestor *", summary),
            "[clean]  holds work"
        );
        assert_eq!(summary(), "[clean]  holds nothing");
    }

    /// Card `20261229-b-090241`: prune lists a lane's ignored files once more
    /// just before removing it, to name what it drops. A `git` that gives no
    /// answer there keeps the lane, though every check around it passed.
    #[test]
    fn prune_keeps_a_lane_whose_ignored_files_could_not_be_listed() {
        /// Breaks the first ignored-file listing after the outcome is
        /// recorded, and only that one.
        struct BreakNextListing {
            fake: PathBuf,
            how: &'static str,
        }
        impl LaneObserver for BreakNextListing {
            fn check(&mut self, _: &Lane, _: bool) -> Result<()> {
                Ok(())
            }
            fn record_prune(&mut self, _: &Lane, _: &[crate::index::IndexedRecord]) -> Result<()> {
                fs::write(self.fake.join("git.once"), "").unwrap();
                fs::write(self.fake.join(self.how), "ls-files --others *").unwrap();
                if self.how == "git.hang" {
                    TEST_QUICK_GIT_TIMEOUT.with(|slot| slot.set(Some(Duration::from_secs(2))));
                }
                Ok(())
            }
        }

        let Some(fake) = test_support::hangable_git_dir() else {
            let dir = mv_core::test_support::private_tempdir();
            test_support::rerun_with_hangable_git(
                "worktrees::tests::prune_keeps_a_lane_whose_ignored_files_could_not_be_listed",
                dir.path(),
            );
            return;
        };
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        for (how, why) in [
            ("git.fail", "fake git failure"),
            ("git.hang", "did not finish"),
        ] {
            let mut observer = BreakNextListing {
                fake: fake.clone(),
                how,
            };
            let started = Instant::now();
            let outcomes = store.prune(&mut observer, true, false, &[]).unwrap();
            TEST_QUICK_GIT_TIMEOUT.with(|slot| slot.set(None));
            assert!(started.elapsed() < Duration::from_secs(60), "{how}");
            assert!(!fake.join(how).exists(), "{how}: no listing was broken");
            assert!(
                matches!(
                    &outcomes[0],
                    PruneOutcome::Kept { reason, .. }
                        if reason.contains("ls-files") && reason.contains(why)
                ),
                "{how}: {outcomes:?}"
            );
            assert!(lane.path.exists(), "{how}");
            assert!(store.branch_exists("owner").unwrap(), "{how}");
        }

        // Nothing but the unanswered listing kept it.
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), true, false, &[])
                .unwrap()[0],
            PruneOutcome::Removed { .. }
        ));
        assert!(!lane.path.exists());
    }

    /// Finding A9: a scan cut off at its deadline has not passed.
    #[test]
    fn a_scanner_that_never_finishes_fails_the_scan() {
        let started = Instant::now();
        let result = run_scanner(
            Path::new("/"),
            "/bin/sh",
            &["-c".to_string(), "sleep 60".to_string()],
            1,
            None,
            Duration::from_secs(1),
        );
        assert!(started.elapsed() < Duration::from_secs(50));
        match result {
            Err(ScanError::Failed(message)) => {
                assert!(message.contains("did not finish within 1s"), "{message}");
            }
            Err(ScanError::Missing) => panic!("/bin/sh is not missing"),
            Ok(found) => panic!("an unfinished scan passed: {found:?}"),
        }
    }

    /// Finding A8: started from another repository's hook, every module's
    /// `git` must still act on the project it was given. The environment is
    /// process-wide, so the assertions run in a child test process.
    #[test]
    fn an_inherited_git_dir_never_redirects_a_git_call() {
        const PROJECT: &str = "MV_TEST_GIT_DIR_PROJECT";
        let Some(project) = std::env::var_os(PROJECT) else {
            let project = TempRepo::new();
            let other = TempRepo::with_initial_branch("other");
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "worktrees::tests::an_inherited_git_dir_never_redirects_a_git_call",
                    "--nocapture",
                ])
                .env(PROJECT, &project.0)
                .env("GIT_DIR", other.0.join(".git"))
                .env("GIT_WORK_TREE", &other.0)
                .env("GIT_INDEX_FILE", other.0.join(".git/index"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };
        let project = PathBuf::from(project);
        let branch = ["symbolic-ref", "--short", "HEAD"];
        assert_eq!(git(&project, &branch, None).unwrap().trim(), "main");
        assert_eq!(
            crate::tasks::git_stdout(&project, &branch)
                .as_deref()
                .map(str::trim),
            Some("main")
        );
        assert_eq!(
            crate::github_freshness::git(&project, &branch, Duration::from_secs(60))
                .as_deref()
                .map(str::trim),
            Ok("main")
        );
        let scan = ["-c", "git symbolic-ref --short HEAD; exit 1"].map(String::from);
        match run_scanner(&project, "/bin/sh", &scan, 1, None, Duration::from_secs(60)) {
            Ok(Some(found)) => assert_eq!(found, b"main\n"),
            Ok(None) => panic!("the scanner stand-in exits 1"),
            Err(ScanError::Missing) => panic!("/bin/sh is not missing"),
            Err(ScanError::Failed(message)) => panic!("{message}"),
        }
    }

    /// Finding A8: no production `git` call in this crate may skip the shared
    /// builder that drops an inherited repository location.
    #[test]
    fn every_git_call_in_this_crate_uses_the_shared_builder() {
        let raw = format!("Command::new({:?})", "git");
        for (name, source) in [
            ("worktrees.rs", include_str!("worktrees.rs")),
            ("tasks.rs", include_str!("tasks.rs")),
            ("scratch.rs", include_str!("scratch.rs")),
            ("github_freshness.rs", include_str!("github_freshness.rs")),
        ] {
            // Fixtures start at the first test-only module.
            let end = ["\nmod tests {", "\npub mod test_support {"]
                .iter()
                .filter_map(|module| source.find(module))
                .min()
                .unwrap_or_else(|| panic!("{name} has no test module"));
            let production = &source[..end];
            assert!(
                production.contains("proc::git_command"),
                "{name}: the scan no longer reaches its git calls"
            );
            assert!(!production.contains(&raw), "{name} calls git directly");
        }
    }

    /// Direct child of a 5s `sleep` is killed at a 30ms deadline and
    /// reaped (not a zombie). Reverting the kill leaves the pid alive;
    /// reverting the deadline lets `sleep 5` finish and this asserts
    /// `TimedOut`.
    #[test]
    fn run_with_deadline_times_out_and_kills_the_child() {
        let mut command = Command::new("sleep");
        command.arg("5");
        let started = Instant::now();
        match run_with_deadline(&mut command, Duration::from_millis(30)).unwrap() {
            DeadlineRun::TimedOut { pid } => {
                // Card `20261212-b-dd1ba7`: just under `sleep 5`'s own
                // runtime, so only the deadline kill returns this early.
                assert!(
                    started.elapsed() < Duration::from_secs(4),
                    "deadline waited {:?}",
                    started.elapsed()
                );
                for _ in 0..20 {
                    if !process_alive(pid) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                panic!("pid {pid} still alive after deadline kill");
            }
            DeadlineRun::Finished(_) => panic!("sleep 5 finished before a 30ms deadline"),
        }
    }

    fn process_alive(pid: u32) -> bool {
        let Ok(pid_i32) = i32::try_from(pid) else {
            return false;
        };
        let Some(pid) = rustix::process::Pid::from_raw(pid_i32) else {
            return false;
        };
        rustix::process::test_kill_process(pid).is_ok()
    }

    /// Card `20261122-b-78bcf9`: a lane kept for any reason — here an
    /// unmerged branch with no archive authority, the exact "holds work"
    /// shape a done, unmerged lane has — is `lane_dead` once its pane check
    /// passes and its outcome is settled, so `--prune` can report its
    /// leftovers; a still-live pane, or a never-dispatched lane
    /// with no recorded pane and no terminal status, never is.
    #[test]
    fn prune_marks_a_kept_lane_dead_only_once_its_pane_is_gone_and_it_settled() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "finished");
        let pristine = store.create("pristine", "HEAD").unwrap();
        fs::write(pristine.path.join("dirty.txt"), "x").unwrap();

        let dead = |outcomes: &[PruneOutcome], task: &str| {
            outcomes
                .iter()
                .find_map(|outcome| match outcome {
                    PruneOutcome::Kept {
                        task: kept,
                        lane_dead,
                        ..
                    } if kept == task => Some(*lane_dead),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{task} was not kept: {outcomes:?}"))
        };

        let outcomes = store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        assert!(dead(&outcomes, "finished"), "{outcomes:?}");
        assert!(!dead(&outcomes, "pristine"), "{outcomes:?}");

        let mut live = Observer {
            live: true,
            recorded: 0,
        };
        let outcomes = store.prune(&mut live, false, true, &[]).unwrap();
        assert!(!dead(&outcomes, "finished"), "{outcomes:?}");
    }

    // A same-uid process that has made itself non-dumpable (e.g. a runner
    // helper under `PR_SET_DUMPABLE` 0) hides its `/proc/<pid>/cwd` link
    // behind `EACCES` even from its own uid; only `root` is exempt, so this
    // only reproduces the gap when the test itself runs unprivileged, which
    // is how `cargo test --workspace` runs on `ubuntu-latest`.
    #[cfg(target_os = "linux")]
    #[test]
    fn process_cwd_skips_a_same_uid_non_dumpable_process() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let mut child = Command::new("python3")
            .args([
                "-c",
                "import ctypes,time;ctypes.CDLL(None).prctl(4, 0, 0, 0, 0);time.sleep(20)",
            ])
            .current_dir(&lane.path)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let result = host_lane_cwd_pids(&lane.path);
        child.kill().unwrap();
        child.wait().unwrap();
        result.unwrap();
    }

    #[test]
    fn ignored_build_outputs_are_regenerable_but_arbitrary_ignored_data_is_not() {
        let repo = TempRepo::new();
        fs::write(
            repo.0.join(".gitignore"),
            ".multiverse/\ntarget/\n.venv/\nignored/\n",
        )
        .unwrap();
        git(&repo.0, &["add", ".gitignore"], None).unwrap();
        git(&repo.0, &["commit", "-m", "build ignores"], None).unwrap();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        for directory in ["target", ".venv"] {
            fs::create_dir(lane.path.join(directory)).unwrap();
            fs::write(lane.path.join(directory).join("generated"), "regenerable\n").unwrap();
        }
        assert!(matches!(
            &store.prune(&mut Observer::idle(), true, true, &[]).unwrap()[0],
            PruneOutcome::WouldRemove { .. }
        ));
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), true, false, &[])
                .unwrap()[0],
            PruneOutcome::Removed { .. }
        ));
        assert!(!lane.path.exists());
    }

    /// Fails when a folder is listed file by file, when the lane's own state is
    /// named, or when a path that may exist nowhere else comes after a cache.
    #[test]
    fn ignored_paths_name_folders_once_and_undeclared_paths_first() {
        let repo = TempRepo::new();
        fs::write(
            repo.0.join(".gitignore"),
            ".multiverse/\ntarget/\nsite/\nzone/\n*.env\n",
        )
        .unwrap();
        git(&repo.0, &["add", ".gitignore"], None).unwrap();
        git(&repo.0, &["commit", "-m", "ignores"], None).unwrap();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        assert!(store.ignored_paths(&lane, &[]).unwrap().is_empty());
        for file in [
            ".multiverse/tasks/owner/status",
            "local.env",
            "site/a/index.html",
            "site/b.html",
            "target/debug/app",
            "zone/data",
        ] {
            let file = lane.path.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "x\n").unwrap();
        }
        assert_eq!(
            store.ignored_paths(&lane, &["site/".into()]).unwrap(),
            ["local.env", "zone/", "site/", "target/"]
        );
    }

    #[test]
    fn prune_honors_project_regenerable_ignored_paths() {
        let repo = TempRepo::new();
        fs::write(repo.0.join(".gitignore"), ".multiverse/\nsite/\nprivate/\n").unwrap();
        git(&repo.0, &["add", ".gitignore"], None).unwrap();
        git(&repo.0, &["commit", "-m", "ignore generated output"], None).unwrap();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        fs::create_dir(lane.path.join("site")).unwrap();
        fs::write(lane.path.join("site/index.html"), "generated\n").unwrap();
        assert!(matches!(
            &store.prune(&mut Observer::idle(), true, false, &[]).unwrap()[0],
            PruneOutcome::Kept { reason, .. } if reason.contains("unrescued ignored file")
        ));
        fs::write(
            repo.0.join(".multiverse/roster.toml"),
            "[lane_setup]\nregenerable = [\"site/\"]\n",
        )
        .unwrap();
        let regenerable = mv_config::roster::lane_setup_regenerable(&repo.0).unwrap();
        fs::create_dir(lane.path.join("private")).unwrap();
        fs::write(lane.path.join("private/notes.txt"), "keep\n").unwrap();
        assert!(matches!(
            &store.prune(&mut Observer::idle(), true, false, &regenerable).unwrap()[0],
            PruneOutcome::Kept { reason, .. } if reason.contains("private/notes.txt")
        ));
        fs::remove_dir_all(lane.path.join("private")).unwrap();
        assert_eq!(
            store.lane_summary(&lane, false, &regenerable),
            "[clean]  holds nothing"
        );
        assert!(
            crate::tasks::lanes_holding_unrescued_output(&repo.0, proc::LONG_GIT_TIMEOUT)
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), true, true, &regenerable)
                .unwrap()[0],
            PruneOutcome::WouldRemove { .. }
        ));
        assert!(matches!(
            &store.prune(&mut Observer::idle(), true, false, &regenerable).unwrap()[0],
            PruneOutcome::Removed { skipped_regenerable, rescued, .. }
                if skipped_regenerable == &[PathBuf::from("site/index.html")] && rescued.is_empty()
        ));
        assert!(!lane.path.exists());
        assert!(!repo.0.join("site/index.html").exists());
    }

    // card 20261108-b-2416b2: `disposable_ignored` matched only root-level
    // prefixes, so nested Python bytecode and a nested cargo `target/` (as
    // under `conformance/history/runner/target/`) still read as "unrescued
    // ignored work" and blocked prune on an otherwise-clean, merged lane.
    #[test]
    fn nested_pycache_and_cargo_target_are_disposable_but_other_nested_ignored_files_still_hold_work(
    ) {
        let repo = TempRepo::new();
        fs::write(
            repo.0.join(".gitignore"),
            ".multiverse/\nignored/\n__pycache__/\n*.pyc\ntarget/\n",
        )
        .unwrap();
        git(&repo.0, &["add", ".gitignore"], None).unwrap();
        git(&repo.0, &["commit", "-m", "nested build ignores"], None).unwrap();
        let store = repo.store();

        let lane = store.create("pycache", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join("conformance/__pycache__")).unwrap();
        fs::write(
            lane.path
                .join("conformance/__pycache__/normalize.cpython-315.pyc"),
            "bytecode",
        )
        .unwrap();
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), true, false, &[])
                .unwrap()[0],
            PruneOutcome::Removed { .. }
        ));
        assert!(!lane.path.exists());

        let lane = store.create("cargo-target", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join("conformance/history/runner/target/debug")).unwrap();
        fs::write(
            lane.path
                .join("conformance/history/runner/target/debug/build-id"),
            "artifact",
        )
        .unwrap();
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), true, false, &[])
                .unwrap()[0],
            PruneOutcome::Removed { .. }
        ));
        assert!(!lane.path.exists());

        let lane = store.create("mixed", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join("conformance/__pycache__")).unwrap();
        fs::write(
            lane.path
                .join("conformance/__pycache__/normalize.cpython-315.pyc"),
            "bytecode",
        )
        .unwrap();
        fs::create_dir_all(lane.path.join("ignored")).unwrap();
        fs::write(lane.path.join("ignored/secret"), "unrescued").unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), true, false, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("unrescued ignored file"))
        );
        assert!(lane.path.exists());
    }

    // card 20261110-b-ef4bed: `node_modules` is installed by the project's
    // lane_setup and is regenerable, but it read as "unrescued ignored work"
    // the same way an un-rescued nested `target/` or `__pycache__` once did,
    // blocking prune on an otherwise-clean, merged lane.
    #[test]
    fn node_modules_is_disposable_but_other_nested_ignored_files_still_hold_work() {
        let repo = TempRepo::new();
        fs::write(
            repo.0.join(".gitignore"),
            ".multiverse/\nignored/\nnode_modules/\n",
        )
        .unwrap();
        git(&repo.0, &["add", ".gitignore"], None).unwrap();
        git(&repo.0, &["commit", "-m", "node_modules ignore"], None).unwrap();
        let store = repo.store();

        let lane = store.create("root-node-modules", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join("node_modules/.bin")).unwrap();
        fs::write(
            lane.path.join("node_modules/.bin/baseline-browser-mapping"),
            "#!/bin/sh\n",
        )
        .unwrap();
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), true, false, &[])
                .unwrap()[0],
            PruneOutcome::Removed { .. }
        ));
        assert!(!lane.path.exists());

        let lane = store.create("nested-node-modules", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join("web/node_modules/.bin")).unwrap();
        fs::write(
            lane.path
                .join("web/node_modules/.bin/baseline-browser-mapping"),
            "#!/bin/sh\n",
        )
        .unwrap();
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), true, false, &[])
                .unwrap()[0],
            PruneOutcome::Removed { .. }
        ));
        assert!(!lane.path.exists());

        let lane = store.create("mixed", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join("node_modules/.bin")).unwrap();
        fs::write(
            lane.path.join("node_modules/.bin/baseline-browser-mapping"),
            "#!/bin/sh\n",
        )
        .unwrap();
        fs::create_dir_all(lane.path.join("ignored")).unwrap();
        fs::write(lane.path.join("ignored/secret"), "unrescued").unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), true, false, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("unrescued ignored file"))
        );
        assert!(lane.path.exists());
    }

    #[test]
    fn preview_is_read_only_rescue_keeps_metadata_and_removal_retains_late_writes() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let state = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&state).unwrap();
        let path = state.join("result.md");
        fs::write(&path, "initial result").unwrap();
        fs::write(state.join("status"), "done\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
        let mut observer = Observer::idle();
        assert_eq!(
            store.prune(&mut observer, false, true, &[]).unwrap(),
            vec![PruneOutcome::WouldRemove {
                task: "owner".into(),
                branch_refusal: None,
                build_dir_freed: None,
                build_dir_kept: None,
                build_dir: None,
            }]
        );
        assert_eq!(observer.recorded, 0);
        assert!(!repo.0.join(".multiverse/tasks").exists());
        let result = store.prune(&mut observer, false, false, &[]).unwrap();
        let PruneOutcome::Removed {
            retained_state: Some(retained),
            ..
        } = &result[0]
        else {
            panic!("{result:?}")
        };
        assert_eq!(observer.recorded, 1);
        assert!(!lane.path.exists());
        writeln!(writer, " late write").unwrap();
        writer.sync_all().unwrap();
        assert!(fs::read_to_string(retained.join("tasks/owner/result.md"))
            .unwrap()
            .contains("late write"));
        let rescued = repo.0.join(".multiverse/tasks/owner/result.md");
        assert_eq!(fs::read_to_string(&rescued).unwrap(), "initial result");
        // Rescue keeps mtimes but never a source's permission bits — the
        // destination stays owner-only regardless of the lane file's mode.
        assert_eq!(fs::metadata(&rescued).unwrap().mode() & 0o777, 0o600);
        store.reclaim("owner").unwrap();
        assert!(store.tip("owner").is_err());
    }

    /// A lane file group/world-writable to the agent that wrote it must
    /// never carry those bits into the shared project tree: the rescued
    /// copy is owner-only no matter how open the source was.
    #[test]
    fn rescue_never_widens_the_destination_beyond_owner_only() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse/tasks/owner")).unwrap();
        let path = lane.path.join(".multiverse/tasks/owner/result.md");
        fs::write(&path, "lane").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        store.rescue("owner", false).unwrap();
        let rescued = repo.0.join(".multiverse/tasks/owner/result.md");
        assert_eq!(fs::metadata(&rescued).unwrap().mode() & 0o777, 0o600);
    }

    #[test]
    fn rescue_conflict_and_symlink_state_keep_lane() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse/tasks/owner")).unwrap();
        fs::write(lane.path.join(".multiverse/tasks/owner/result.md"), "lane").unwrap();
        fs::create_dir_all(repo.0.join(".multiverse/tasks/owner")).unwrap();
        fs::write(repo.0.join(".multiverse/tasks/owner/result.md"), "project").unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), true, false, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("conflict"))
        );
        assert!(lane.path.exists());
        fs::remove_file(lane.path.join(".multiverse/tasks/owner/result.md")).unwrap();
        let link = lane.path.join(".multiverse/tasks/owner/result.md");
        std::os::unix::fs::symlink(repo.0.join("README.md"), &link).unwrap();
        let err = store.rescue("owner", false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("unsafe state artifact")
                && msg.contains(&link.display().to_string())
                && msg.contains("refuses to follow symlinks out of the lane"),
            "{msg}"
        );
    }

    /// Card `20261205-b-7bc954`: a pre-existing `failed-start-pane.txt`
    /// rescue target used to refuse prune with a rescue conflict (and
    /// `create_new` os error 17). Rescue now writes a suffixed name and
    /// leaves the original bytes in place, so prune can proceed.
    fn plant_failed_start_pane_rescue_conflict(store: &Worktrees, task: &str) -> (Lane, PathBuf) {
        let lane = store.create(task, "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "failed\n").unwrap();
        fs::write(task_dir.join("brief.md"), "brief\n").unwrap();
        fs::write(
            task_dir.join("failed-start-pane.txt"),
            "lane pane capture\n",
        )
        .unwrap();
        let dest_dir = store.project.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&dest_dir).unwrap();
        fs::write(dest_dir.join("failed-start-pane.txt"), "already rescued\n").unwrap();
        fs::write(
            store.project.join(".multiverse/routing.log"),
            format!(
                "2026-12-06T00:00:00Z\tevent=result\ttask={task}\tstatus=failed\t\
                 state=failed-to-start\trevisions=0\treason=not-ready-timeout\n"
            ),
        )
        .unwrap();
        (lane, dest_dir)
    }

    #[test]
    fn rescue_suffixes_a_preexisting_failed_start_pane_without_overwriting_it() {
        let repo = TempRepo::new();
        let store = repo.store();
        let (_lane, dest_dir) =
            plant_failed_start_pane_rescue_conflict(&store, "20261206-builder-dead01");
        let report = store.rescue("20261206-builder-dead01", false).unwrap();
        assert!(
            report
                .copied
                .iter()
                .any(|p| p.ends_with("failed-start-pane-2.txt")),
            "expected a suffixed capture in copied={:?}",
            report.copied
        );
        assert_eq!(
            fs::read_to_string(dest_dir.join("failed-start-pane.txt")).unwrap(),
            "already rescued\n"
        );
        assert_eq!(
            fs::read_to_string(dest_dir.join("failed-start-pane-2.txt")).unwrap(),
            "lane pane capture\n"
        );
    }

    #[test]
    fn prune_suffixes_a_preexisting_failed_start_pane_rescue_target_without_overwriting_it() {
        let repo = TempRepo::new();
        let store = repo.store();
        let (lane, dest_dir) =
            plant_failed_start_pane_rescue_conflict(&store, "20261206-builder-dead02");
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::Removed { .. }),
            "expected Removed, got {:?}",
            outcomes[0]
        );
        assert!(!lane.path.exists());
        assert_eq!(
            fs::read_to_string(dest_dir.join("failed-start-pane.txt")).unwrap(),
            "already rescued\n"
        );
        assert_eq!(
            fs::read_to_string(dest_dir.join("failed-start-pane-2.txt")).unwrap(),
            "lane pane capture\n"
        );
    }

    /// Card `20261206-b-8c756a`: a lane whose own `.multiverse/` holds the
    /// lock files a prune, merge or dispatch left behind inside it, beside
    /// a real task artifact. The stale pids differ from the project's own
    /// `worktrees.lock`, which the running prune itself holds.
    fn plant_lane_state_root_locks(store: &Worktrees, task: &str) -> Lane {
        let lane = store.create(task, "HEAD").unwrap();
        let state = lane.path.join(".multiverse");
        let task_dir = state.join("tasks").join(task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        fs::write(task_dir.join("output.lock"), "task artifact\n").unwrap();
        fs::write(state.join("worktrees.lock"), "1\n").unwrap();
        fs::write(state.join("dispatch.lock"), "1\n").unwrap();
        fs::write(state.join("routing.log.lock"), "").unwrap();
        fs::create_dir_all(store.project.join(".multiverse")).unwrap();
        fs::write(store.project.join(".multiverse/worktrees.lock"), "2\n").unwrap();
        lane
    }

    #[test]
    fn prune_skips_a_lanes_state_root_lock_files_and_rescues_its_artifacts() {
        let repo = TempRepo::new();
        let store = repo.store();
        let task = "20261206-builder-dead03";
        let lane = plant_lane_state_root_locks(&store, task);

        let preview = store.prune(&mut Observer::idle(), true, true, &[]).unwrap();
        assert!(
            matches!(&preview[0], PruneOutcome::WouldRemove { .. }),
            "expected WouldRemove, got {:?}",
            preview[0]
        );

        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::Removed { .. }),
            "expected Removed, got {:?}",
            outcomes[0]
        );
        assert!(!lane.path.exists());
        let project_state = repo.0.join(".multiverse");
        let project_task = project_state.join("tasks").join(task);
        assert_eq!(
            fs::read_to_string(project_task.join("result.md")).unwrap(),
            "findings\n"
        );
        assert_eq!(
            fs::read_to_string(project_task.join("output.lock")).unwrap(),
            "task artifact\n",
            "a *.lock under tasks/<task>/ is an artifact and is still rescued"
        );
        assert!(!project_state.join("dispatch.lock").exists());
        assert!(!project_state.join("routing.log.lock").exists());
        // The project's own lock was neither overwritten by the lane's stale
        // copy nor left holding an exited pid: clean release clears its
        // diagnostic pid before releasing the flock.
        let main_lock = project_state.join("worktrees.lock");
        assert_eq!(fs::read_to_string(&main_lock).unwrap(), "");
        let file = File::open(&main_lock).unwrap();
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .expect("prune released the worktree lock");
    }

    /// Card `20261122-b-4961e4`: a pip venv inside the task dir (with a
    /// `python -> python3.15` symlink) plus an `*.egg-info` cache must not
    /// refuse rescue. Real artifacts still copy; the caches are skipped.
    fn plant_task_venv_and_egg_info(lane: &Lane, task: &str) {
        let task_dir = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        fs::write(task_dir.join("brief.md"), "brief\n").unwrap();
        let venv_bin = task_dir.join("venv/bin");
        fs::create_dir_all(&venv_bin).unwrap();
        std::os::unix::fs::symlink("python3.15", venv_bin.join("python")).unwrap();
        let egg = task_dir.join("pkg/foo.egg-info");
        fs::create_dir_all(&egg).unwrap();
        fs::write(egg.join("PKG-INFO"), "Name: foo\n").unwrap();
    }

    #[test]
    fn rescue_skips_a_task_dir_venv_and_egg_info_and_still_copies_artifacts() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        plant_task_venv_and_egg_info(&lane, "owner");

        let report = store.rescue("owner", false).unwrap();
        let mut skipped: Vec<_> = report
            .skipped
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        skipped.sort();
        assert_eq!(skipped, ["foo.egg-info", "venv"]);
        let project_task = repo.0.join(".multiverse/tasks/owner");
        assert_eq!(
            fs::read_to_string(project_task.join("result.md")).unwrap(),
            "findings\n"
        );
        assert_eq!(
            fs::read_to_string(project_task.join("status")).unwrap(),
            "done\n"
        );
        assert_eq!(
            fs::read_to_string(project_task.join("brief.md")).unwrap(),
            "brief\n"
        );
        assert!(
            !project_task.join("venv").exists(),
            "rescue must not copy the venv"
        );
        assert!(
            !project_task.join("pkg/foo.egg-info").exists(),
            "rescue must not copy egg-info"
        );
        assert!(
            report
                .copied
                .iter()
                .any(|p| p.file_name() == Some(std::ffi::OsStr::new("result.md"))),
            "{:?}",
            report.copied
        );
    }

    #[test]
    fn prune_dry_run_lists_a_lane_with_a_task_dir_venv_as_removable_after_rescue() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        plant_task_venv_and_egg_info(&lane, "owner");
        store.rescue("owner", false).unwrap();
        let outcomes = store.prune(&mut Observer::idle(), true, true, &[]).unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::WouldRemove { .. }),
            "expected WouldRemove after skipping the venv, got {:?}",
            outcomes[0]
        );
    }

    /// The real removal behind the preview above: its state snapshot used to
    /// refuse the symlink every virtualenv holds.
    #[test]
    fn prune_removes_a_lane_with_a_task_dir_venv() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        plant_task_venv_and_egg_info(&lane, "owner");
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::Removed { .. }),
            "expected Removed, got {:?}",
            outcomes[0]
        );
        assert!(!lane.path.exists());
        let project_task = repo.0.join(".multiverse/tasks/owner");
        assert_eq!(
            fs::read_to_string(project_task.join("result.md")).unwrap(),
            "findings\n"
        );
        assert!(!project_task.join("venv").exists());
    }

    /// Card `20261224-b-d4a0e8`: removing a lane drops the caches from its
    /// quarantine copy at once and keeps every other file there.
    #[test]
    fn quarantine_drops_task_caches_at_once_and_keeps_every_other_file() {
        use std::os::unix::fs::symlink;
        let temp = mv_core::test_support::private_tempdir();
        let project = temp.path().join("project");
        let outside = temp.path().join("outside");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "outside\n").unwrap();
        let repo = TempRepo::init(project, "main");
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        plant_task_venv_and_egg_info(&lane, "owner");
        let task = lane.path.join(".multiverse/tasks/owner");
        symlink(&outside, task.join("venv/lib")).unwrap();
        symlink(outside.join("keep.txt"), task.join("venv/bin/tool")).unwrap();
        fs::create_dir_all(task.join("work/node_modules/pkg")).unwrap();
        fs::write(task.join("work/node_modules/pkg/index.js"), "x\n").unwrap();
        fs::write(task.join("work/note.md"), "note\n").unwrap();
        let large = "finding\n".repeat(256 * 1024);
        fs::write(task.join("result.md"), &large).unwrap();
        // A file, not a cache tree, so neither rescue nor the drop skips it.
        fs::write(task.join("target"), "a plain file\n").unwrap();

        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        let PruneOutcome::Removed {
            retained_state: Some(retained),
            ..
        } = &outcomes[0]
        else {
            panic!("{outcomes:?}")
        };
        let kept = retained.join("tasks/owner");
        for cache in ["venv", "work/node_modules", "pkg/foo.egg-info"] {
            assert!(
                fs::symlink_metadata(kept.join(cache)).is_err(),
                "{cache} must be gone from the quarantine copy"
            );
        }
        for (file, text) in [
            ("result.md", large.as_str()),
            ("status", "done\n"),
            ("brief.md", "brief\n"),
            ("work/note.md", "note\n"),
            ("target", "a plain file\n"),
        ] {
            assert_eq!(fs::read_to_string(kept.join(file)).unwrap(), text, "{file}");
        }
        assert!(kept.join("pkg").is_dir());
        assert!(retained.join(".gitignore").is_file());
        assert_eq!(
            fs::read_to_string(outside.join("keep.txt")).unwrap(),
            "outside\n"
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);

        // Fresh and holding an unsaved `.gitignore`, so `--deep` still keeps
        // the copy.
        let outcomes = store.prune_quarantine(false).unwrap();
        assert!(matches!(&outcomes[0], QuarantineOutcome::Kept { .. }));
        assert!(kept.join("target").is_file());
    }

    #[test]
    fn quarantined_symlink_with_a_cache_name_is_kept_and_never_followed() {
        use std::os::unix::fs::symlink;
        let temp = mv_core::test_support::private_tempdir();
        let outside = temp.path().join("outside");
        fs::create_dir_all(outside.join("node_modules")).unwrap();
        fs::write(outside.join("node_modules/index.js"), "x\n").unwrap();
        let copy = temp.path().join("copy");
        let task = copy.join("tasks/owner");
        fs::create_dir_all(&task).unwrap();
        symlink(&outside, task.join("venv")).unwrap();
        symlink(temp.path().join("missing"), task.join(".venv")).unwrap();
        fs::create_dir(task.join("target")).unwrap();
        // Any other name: neither removed nor walked into either.
        symlink(&outside, task.join("linked")).unwrap();
        // Outside `tasks/<id>/`, and inside an excluded `input/`, the names
        // are not caches.
        fs::create_dir_all(copy.join("target")).unwrap();
        fs::create_dir_all(task.join("input/node_modules")).unwrap();

        drop_quarantined_caches(&copy).unwrap();

        assert!(!task.join("target").exists());
        assert_eq!(fs::read_link(task.join("venv")).unwrap(), outside);
        assert_eq!(
            fs::read_link(task.join(".venv")).unwrap(),
            temp.path().join("missing")
        );
        assert_eq!(fs::read_link(task.join("linked")).unwrap(), outside);
        assert_eq!(
            fs::read_to_string(outside.join("node_modules/index.js")).unwrap(),
            "x\n"
        );
        assert!(copy.join("target").is_dir());
        assert!(task.join("input/node_modules").is_dir());
    }

    /// Card `20261225-b-dcfc47`: rescue used to skip a regular file by its
    /// cache name, and `--deep` then deleted the only copy with the
    /// quarantine.
    #[test]
    fn files_with_cache_names_are_rescued_and_survive_deep() {
        let temp = mv_core::test_support::private_tempdir();
        let project = temp.path().join("project");
        fs::create_dir(&project).unwrap();
        let repo = TempRepo::init(project, "main");
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(task.join("work/target/debug")).unwrap();
        fs::write(task.join("work/target/debug/out"), "built\n").unwrap();
        let files = [
            ("status", "done\n"),
            ("result.md", "findings\n"),
            ("target", "a plain file\n"),
            ("notes.egg-info", "notes\n"),
        ];
        for (file, text) in files {
            fs::write(task.join(file), text).unwrap();
        }

        assert_eq!(lane_pending_artifacts(&repo.0, &lane), files.len());
        let preview = store.rescue("owner", true).unwrap();
        let report = store.rescue("owner", false).unwrap();
        let rescued = repo.0.join(".multiverse/tasks/owner");
        for (file, _) in files {
            let path = rescued.join(file);
            assert!(preview.copied.contains(&path), "{file}: {preview:?}");
            assert!(report.copied.contains(&path), "{file}: {report:?}");
        }
        assert_eq!(report.skipped, [task.join("work/target")]);
        assert_eq!(preview.skipped, report.skipped);
        assert!(!rescued.join("work/target").exists());
        assert_eq!(lane_pending_artifacts(&repo.0, &lane), 0);

        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        let PruneOutcome::Removed {
            retained_state: Some(retained),
            ..
        } = &outcomes[0]
        else {
            panic!("{outcomes:?}")
        };
        assert!(!retained.join("tasks/owner/work/target").exists());

        // A copy an older version made holds the only copy of both files.
        for file in ["target", "notes.egg-info"] {
            fs::remove_file(rescued.join(file)).unwrap();
        }
        quarantine_old(retained);
        let outcomes = store.prune_quarantine(false).unwrap();
        assert!(
            matches!(&outcomes[0], QuarantineOutcome::Removed { .. }),
            "{outcomes:?}"
        );
        assert!(!retained.exists());
        quarantine_old(&rescued);
        store.deep_prune(&[], false, &mut Vec::new()).unwrap();
        for (file, text) in files {
            assert_eq!(
                fs::read_to_string(rescued.join(file)).unwrap(),
                text,
                "{file}"
            );
        }
    }

    #[test]
    fn a_symlink_with_a_cache_name_refuses_rescue_and_keeps_the_lane() {
        let temp = mv_core::test_support::private_tempdir();
        let project = temp.path().join("project");
        let outside = temp.path().join("outside");
        fs::create_dir(&project).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), "outside\n").unwrap();
        let repo = TempRepo::init(project, "main");
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("status"), "done\n").unwrap();
        let link = task.join("target");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        for dry_run in [true, false] {
            let error = store.rescue("owner", dry_run).unwrap_err().to_string();
            assert!(
                error.contains(&format!("symlink at {}", link.display())),
                "{error}"
            );
        }
        assert!(snapshot_state(&lane.path.join(".multiverse")).is_err());
        let outcomes = store
            .prune(&mut Observer::idle(), true, false, &[])
            .unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::Kept { .. }),
            "{outcomes:?}"
        );

        assert_eq!(fs::read_link(&link).unwrap(), outside);
        let rescued = repo.0.join(".multiverse/tasks/owner/target");
        assert!(fs::symlink_metadata(rescued).is_err());
        assert_eq!(
            fs::read_to_string(outside.join("keep.txt")).unwrap(),
            "outside\n"
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    /// Deleting an entry touches its parent directory, which would restart
    /// the copy's retention; dropping the newest file would shorten it.
    #[test]
    fn dropping_quarantined_caches_leaves_the_retention_clock_unchanged() {
        let temp = mv_core::test_support::private_tempdir();
        let copy = temp.path().join("copy");
        let task = copy.join("tasks/owner");
        let cache = task.join("__pycache__");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("m.pyc"), "x").unwrap();
        fs::write(task.join("result.md"), "result").unwrap();
        quarantine_old(&copy);
        let newest = SystemTime::now() - Duration::from_secs(3 * 86400);
        File::open(cache.join("m.pyc"))
            .unwrap()
            .set_modified(newest)
            .unwrap();
        let before = deep_prune_newest_mtime(&copy).unwrap();

        drop_quarantined_caches(&copy).unwrap();

        assert!(!cache.exists());
        assert_eq!(deep_prune_newest_mtime(&copy).unwrap(), before);
    }

    #[test]
    fn state_snapshot_skips_caches_and_sees_a_same_length_edit_but_not_a_touch() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        plant_task_venv_and_egg_info(&lane, "owner");
        let state = lane.path.join(".multiverse");
        let before = snapshot_state(&state).unwrap();
        let files: Vec<_> = before
            .iter()
            .filter(|(_, digest)| digest.is_some())
            .map(|(path, _)| path.to_str().unwrap())
            .collect();
        assert_eq!(
            files,
            [
                "tasks/owner/brief.md",
                "tasks/owner/result.md",
                "tasks/owner/status",
            ]
        );
        let digest = before[Path::new("tasks/owner/status")].as_ref().unwrap();
        assert_eq!(digest.len, "done\n".len() as u64);

        let status = state.join("tasks/owner/status");
        deep_old(&status);
        assert_eq!(snapshot_state(&state).unwrap(), before);
        fs::write(&status, "gone\n").unwrap();
        assert_ne!(snapshot_state(&state).unwrap(), before);
    }

    /// Arms `swap` to run once at `path` in `window`, runs `body`, and checks
    /// that the swap really happened.
    fn with_race_swap<T>(
        window: RaceWindow,
        path: &Path,
        swap: impl FnOnce() + 'static,
        body: impl FnOnce() -> T,
    ) -> T {
        let armed = RaceSwap {
            window,
            path: path.to_path_buf(),
            swap: Box::new(swap),
        };
        RACE_SWAP.with(|slot| *slot.borrow_mut() = Some(armed));
        let result = body();
        let unused = RACE_SWAP.with(|slot| slot.borrow_mut().take());
        assert!(unused.is_none(), "{window:?} never reached for {path:?}");
        result
    }

    /// Card `20261225-b-dcfc47`: the drop used to lstat a cache twice and
    /// unlink whatever was no longer a directory the second time.
    #[test]
    fn an_entry_swapped_in_for_a_quarantined_cache_is_never_deleted() {
        for window in [RaceWindow::BeforeOpen, RaceWindow::AfterOpen] {
            for link in [false, true] {
                let temp = mv_core::test_support::private_tempdir();
                let outside = temp.path().join("outside");
                fs::create_dir(&outside).unwrap();
                fs::write(outside.join("keep.txt"), "outside\n").unwrap();
                let copy = temp.path().join("copy");
                let task = copy.join("tasks/owner");
                let cache = task.join("venv");
                fs::create_dir_all(&cache).unwrap();
                fs::write(cache.join("pyvenv.cfg"), "home\n").unwrap();
                fs::create_dir(task.join("node_modules")).unwrap();
                let moved = temp.path().join("moved");

                let swap = {
                    let (cache, moved, outside) = (cache.clone(), moved.clone(), outside.clone());
                    move || {
                        fs::rename(&cache, &moved).unwrap();
                        if link {
                            std::os::unix::fs::symlink(&outside, &cache).unwrap();
                        } else {
                            fs::write(&cache, "only copy\n").unwrap();
                        }
                    }
                };
                let result =
                    with_race_swap(window, &cache, swap, || drop_quarantined_caches(&copy));

                let case = format!("{window:?}, link: {link}, {result:?}");
                if link {
                    assert_eq!(fs::read_link(&cache).unwrap(), outside, "{case}");
                } else {
                    assert_eq!(fs::read_to_string(&cache).unwrap(), "only copy\n", "{case}");
                }
                // Before the open there is no cache left to drop; after it,
                // only the opened directory is emptied and its `rmdir` fails.
                let before_open = window == RaceWindow::BeforeOpen;
                assert_eq!(result.is_ok(), before_open, "{case}");
                assert_eq!(moved.join("pyvenv.cfg").exists(), before_open, "{case}");
                assert!(!task.join("node_modules").exists(), "{case}");
                assert_eq!(
                    fs::read_to_string(outside.join("keep.txt")).unwrap(),
                    "outside\n",
                    "{case}"
                );
            }
        }
    }

    /// Card `20261225-b-dcfc47`: rescue used to follow a symlink that
    /// replaced a file after the pre-check.
    #[test]
    fn a_symlink_swapped_in_before_the_rescue_open_is_refused() {
        let temp = mv_core::test_support::private_tempdir();
        let secret = temp.path().join("secret");
        fs::write(&secret, "outside\n").unwrap();
        let state = temp.path().join("state");
        let src = state.join("tasks/owner/target");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, "a plain file\n").unwrap();
        let project = temp.path().join("project");

        let swap = {
            let (src, secret) = (src.clone(), secret.clone());
            move || {
                fs::remove_file(&src).unwrap();
                std::os::unix::fs::symlink(&secret, &src).unwrap();
            }
        };
        let error = with_race_swap(RaceWindow::BeforeOpen, &src, swap, || {
            copy_without_overwrite(&state, &project)
        })
        .unwrap_err()
        .to_string();

        assert!(
            error.contains(&format!("symlink at {}", src.display())),
            "{error}"
        );
        assert_eq!(fs::read_link(&src).unwrap(), secret);
        assert_eq!(
            fs::read_dir(project.join("tasks/owner")).unwrap().count(),
            0,
            "nothing may be copied through the symlink"
        );
    }

    /// Once the source is open, a symlink swapped in at its path is not read
    /// for a fresh copy, for the comparison with an existing target, or for
    /// the suffixed copy of a diagnostic capture.
    #[test]
    fn a_symlink_swapped_in_after_the_rescue_open_is_never_read() {
        let name = std::ffi::OsStr::new("failed-start-pane.txt");
        let relative = Path::new("tasks/owner/failed-start-pane.txt");
        for (existing, written) in [
            (None, Some("failed-start-pane.txt")),
            (Some("findings\n"), None),
            (Some("other\n"), Some("failed-start-pane-2.txt")),
        ] {
            let temp = mv_core::test_support::private_tempdir();
            let secret = temp.path().join("secret");
            fs::write(&secret, "outside\n").unwrap();
            let src = temp.path().join("source.txt");
            fs::write(&src, "findings\n").unwrap();
            let project = temp.path().join("project");
            fs::create_dir(&project).unwrap();
            let dst = project.join(name);
            if let Some(text) = existing {
                fs::write(&dst, text).unwrap();
            }

            let swap = {
                let (src, secret) = (src.clone(), secret.clone());
                move || {
                    fs::remove_file(&src).unwrap();
                    std::os::unix::fs::symlink(&secret, &src).unwrap();
                }
            };
            let mut copied = Vec::new();
            with_race_swap(RaceWindow::AfterOpen, &src, swap, || {
                copy_rescue_file(&src, &dst, name, relative, &mut copied)
            })
            .unwrap();

            let expected: Vec<_> = written.iter().map(|file| project.join(file)).collect();
            assert_eq!(copied, expected, "{existing:?}");
            for path in &copied {
                assert_eq!(fs::read_to_string(path).unwrap(), "findings\n");
            }
            if let Some(text) = existing {
                assert_eq!(fs::read_to_string(&dst).unwrap(), text);
            }
            assert_eq!(fs::read_link(&src).unwrap(), secret);
        }
    }

    /// A directory opens but is not a regular file, so it is refused before
    /// the destination is created. `write_atomic_new`'s own tests cover a
    /// copy that dies partway.
    #[test]
    fn a_refused_rescue_copy_leaves_nothing_and_a_retry_succeeds() {
        let dir = mv_core::test_support::private_tempdir();
        let root = fs::canonicalize(dir.path()).unwrap();
        let unreadable = root.join("unreadable");
        let project = root.join("project");
        fs::create_dir(&unreadable).unwrap();
        fs::create_dir(&project).unwrap();
        let name = std::ffi::OsStr::new("result.md");
        let relative = Path::new("tasks/owner/result.md");
        let dst = project.join(name);
        let mut copied = Vec::new();
        assert!(copy_rescue_file(&unreadable, &dst, name, relative, &mut copied).is_err());
        assert!(copied.is_empty());
        assert_eq!(
            fs::read_dir(&project).unwrap().count(),
            0,
            "a refused copy must leave neither the artifact nor a temporary file"
        );

        let src = root.join("result.md");
        fs::write(&src, "findings\n").unwrap();
        deep_old(&src);
        copy_rescue_file(&src, &dst, name, relative, &mut copied).unwrap();
        assert_eq!(copied, std::slice::from_ref(&dst));
        assert_eq!(fs::read_to_string(&dst).unwrap(), "findings\n");
        let meta = fs::metadata(&dst).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            meta.modified().unwrap(),
            fs::metadata(&src).unwrap().modified().unwrap()
        );

        // An artifact already there is still never overwritten.
        fs::write(&src, "other\n").unwrap();
        assert!(copy_rescue_file(&src, &dst, name, relative, &mut copied)
            .unwrap_err()
            .to_string()
            .contains("rescue conflict"));
        assert_eq!(fs::read_to_string(&dst).unwrap(), "findings\n");
    }

    #[test]
    fn rescue_project_lanes_sweeps_all_lanes_and_isolates_conflicts() {
        // Non-git directory without `.multiverse/worktrees` returns empty.
        let non_git = tempfile::tempdir().unwrap();
        assert!(rescue_project_lanes(non_git.path(), false)
            .unwrap()
            .is_empty());

        let repo = TempRepo::new();
        let store = repo.store();
        let lane_ok = store.create("20261205-builder-111111", "HEAD").unwrap();
        let lane_bad = store.create("20261205-builder-222222", "HEAD").unwrap();
        plant_task_venv_and_egg_info(&lane_ok, "20261205-builder-111111");

        // Conflict on lane_bad: project already holds different bytes.
        let bad_rel = ".multiverse/tasks/20261205-builder-222222/result.md";
        fs::create_dir_all(lane_bad.path.join(bad_rel).parent().unwrap()).unwrap();
        fs::write(lane_bad.path.join(bad_rel), "lane bytes\n").unwrap();
        fs::create_dir_all(repo.0.join(bad_rel).parent().unwrap()).unwrap();
        fs::write(repo.0.join(bad_rel), "project bytes\n").unwrap();

        let outcomes = rescue_project_lanes(&repo.0, false).unwrap();
        assert_eq!(outcomes.len(), 2);
        assert_eq!(outcomes[0].task, "20261205-builder-111111");
        let ok_report = outcomes[0].outcome.as_ref().expect("lane_ok must rescue");
        assert!(!ok_report.copied.is_empty());
        assert_eq!(ok_report.skipped.len(), 2);

        assert_eq!(outcomes[1].task, "20261205-builder-222222");
        let err = outcomes[1]
            .outcome
            .as_ref()
            .expect_err("lane_bad must report conflict");
        assert!(err.contains("rescue conflict"), "{err}");
        assert_eq!(
            fs::read_to_string(repo.0.join(bad_rel)).unwrap(),
            "project bytes\n",
            "conflicting project artifact must never be overwritten"
        );
        assert_eq!(
            fs::read_to_string(lane_bad.path.join(bad_rel)).unwrap(),
            "lane bytes\n",
            "conflicting lane artifact must remain intact"
        );

        // Second sweep on lane_ok is idempotent (0 newly copied files).
        let second = rescue_project_lanes(&repo.0, false).unwrap();
        let ok_second = second[0].outcome.as_ref().unwrap();
        assert!(ok_second.copied.is_empty());
        assert_eq!(ok_second.skipped.len(), 2);
    }

    #[test]
    fn rescue_refuses_a_symlink_pointing_outside_the_lane_and_names_the_path() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        let outside = repo.0.join("outside-secret");
        fs::write(&outside, "secret\n").unwrap();
        let link = task_dir.join("leaked.md");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let err = store.rescue("owner", false).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("unsafe state artifact")
                && msg.contains(&link.display().to_string())
                && msg.contains("refuses to follow symlinks out of the lane"),
            "{msg}"
        );
        assert!(
            !repo.0.join(".multiverse/tasks/owner/leaked.md").exists(),
            "must not copy through a symlink out of the lane"
        );
    }

    /// `git -C <dir> <args>` in a nested-repository fixture, with its own
    /// identity and no host config ([`test_support::git`]).
    fn nested_fixture_git(dir: &Path, args: &[&str]) {
        let output = test_support::git()
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// One finished, merged lane `owner` with a clone at
    /// `.multiverse/tasks/owner/clone` whose one commit is pushed. The remote
    /// is outside the project.
    struct NestedClone {
        temp: tempfile::TempDir,
        repo: TempRepo,
        lane: Lane,
        task: PathBuf,
        clone: PathBuf,
    }

    impl NestedClone {
        fn new() -> Self {
            let temp = mv_core::test_support::private_tempdir();
            let project = temp.path().join("project");
            fs::create_dir(&project).unwrap();
            let repo = TempRepo::init(project, "main");
            let lane = repo.store().create("owner", "HEAD").unwrap();
            let task = lane.path.join(".multiverse/tasks/owner");
            let clone = task.join("clone");
            fs::create_dir_all(clone.join("target")).unwrap();
            fs::write(task.join("status"), "done\n").unwrap();
            fs::write(task.join("result.md"), "finding\n").unwrap();
            fs::write(clone.join("README.md"), "pushed\n").unwrap();
            fs::write(clone.join("target/source.rs"), "tracked\n").unwrap();
            fs::write(clone.join(".gitattributes"), "*.md filter=probe\n").unwrap();
            nested_fixture_git(temp.path(), &["init", "--bare", "-b", "main", "remote.git"]);
            nested_fixture_git(&clone, &["init", "-b", "main"]);
            let remote = temp.path().join("remote.git");
            for args in [
                &["remote", "add", "origin", remote.to_str().unwrap()][..],
                &["add", "."],
                &["commit", "-m", "pushed"],
                &["push", "-u", "origin", "main"],
            ] {
                nested_fixture_git(&clone, args);
            }
            Self {
                temp,
                repo,
                lane,
                task,
                clone,
            }
        }

        fn prune(&self, confirm: bool, dry_run: bool) -> PruneOutcome {
            self.repo
                .store()
                .prune_with_ignored(
                    &mut Observer::idle(),
                    confirm,
                    dry_run,
                    confirm,
                    confirm,
                    &[],
                )
                .unwrap()
                .remove(0)
        }

        /// The one reason every kind of prune keeps the lane for.
        fn kept_reason(&self) -> String {
            let mut reasons = BTreeSet::new();
            for (confirm, dry_run) in [(false, true), (true, true), (false, false), (true, false)] {
                let outcome = self.prune(confirm, dry_run);
                let PruneOutcome::Kept { reason, .. } = outcome else {
                    panic!("confirm: {confirm}, dry run: {dry_run}: {outcome:?}")
                };
                reasons.insert(reason);
                assert!(self.clone.join(".git").exists());
            }
            assert_eq!(reasons.len(), 1, "{reasons:?}");
            reasons.pop_first().unwrap()
        }
    }

    /// Card `20261230-b-371618`. Fails when one kind of work is not looked
    /// for, when `--force` or `--yes` overrides it, or when the dry run says
    /// something else than the real run.
    #[test]
    fn prune_keeps_a_lane_whose_nested_repository_holds_work() {
        type Setup = fn(&Path);
        let cases: [(Setup, &str); 6] = [
            (
                |clone| fs::write(clone.join("README.md"), "edited\n").unwrap(),
                "1 uncommitted or untracked path(s)",
            ),
            (
                |clone| fs::write(clone.join("new.md"), "new\n").unwrap(),
                "1 uncommitted or untracked path(s)",
            ),
            (
                |clone| {
                    fs::write(clone.join("README.md"), "stashed\n").unwrap();
                    nested_fixture_git(clone, &["stash"]);
                },
                "a stash",
            ),
            (
                |clone| nested_fixture_git(clone, &["commit", "--allow-empty", "-m", "local"]),
                "1 commit(s) on no remote-tracking branch",
            ),
            (
                |clone| {
                    nested_fixture_git(clone, &["checkout", "--detach"]);
                    nested_fixture_git(clone, &["commit", "--allow-empty", "-m", "detached"]);
                },
                "1 commit(s) on no remote-tracking branch",
            ),
            (
                |clone| nested_fixture_git(clone, &["remote", "remove", "origin"]),
                "1 commit(s) and no remote",
            ),
        ];
        for (setup, holds) in cases {
            let nested = NestedClone::new();
            setup(&nested.clone);
            assert_eq!(
                nested.kept_reason(),
                format!(
                    "git repository {} holds {holds}; push or move it first",
                    nested.clone.display()
                )
            );
        }
    }

    /// Fails when a repository blocks although everything in it is pushed;
    /// when its tracked `target` folder, a ref named `target/...` or a clone
    /// inside a cache is dropped from the quarantine copy; or when an ordinary
    /// cache beside them is no longer dropped.
    #[test]
    fn a_fully_pushed_nested_repository_goes_with_the_lane_and_stays_whole_in_quarantine() {
        let nested = NestedClone::new();
        for args in [
            &["branch", "target/topic"][..],
            &["push", "origin", "target/topic"],
        ] {
            nested_fixture_git(&nested.clone, args);
        }
        let remote = nested.temp.path().join("remote.git");
        fs::create_dir(nested.task.join("target")).unwrap();
        fs::create_dir_all(nested.task.join("node_modules/pkg")).unwrap();
        nested_fixture_git(
            &nested.task,
            &["clone", remote.to_str().unwrap(), "target/inner"],
        );

        assert!(matches!(
            nested.prune(false, true),
            PruneOutcome::WouldRemove { .. }
        ));
        let outcome = nested.prune(false, false);
        let PruneOutcome::Removed {
            retained_state: Some(retained),
            ..
        } = &outcome
        else {
            panic!("{outcome:?}")
        };
        assert!(!nested.lane.path.exists());
        let task = retained.join("tasks/owner");
        assert_eq!(
            fs::read_to_string(task.join("clone/target/source.rs")).unwrap(),
            "tracked\n"
        );
        nested_fixture_git(
            &task.join("clone"),
            &["rev-parse", "--verify", "target/topic"],
        );
        nested_fixture_git(
            &task.join("target/inner"),
            &["rev-parse", "--verify", "HEAD"],
        );
        assert!(!task.join("node_modules").exists());
    }

    /// Fails when only a `.git` folder is looked for, when a pushed checkout
    /// is blamed for the repository beside it, or when a folder rescue leaves
    /// out (`input`) is not searched.
    #[test]
    fn prune_finds_a_bare_repository_and_a_checkout_with_a_git_file() {
        let nested = NestedClone::new();
        let remote = nested.temp.path().join("remote.git");
        let bare = nested.task.join("input/bare.git");
        fs::create_dir(nested.task.join("input")).unwrap();
        nested_fixture_git(
            &nested.task,
            &[
                "clone",
                "--bare",
                remote.to_str().unwrap(),
                "input/bare.git",
            ],
        );
        assert_eq!(
            nested.kept_reason(),
            format!(
                "git repository {} holds 1 commit(s) on no remote-tracking branch; \
                 push or move it first",
                bare.display()
            )
        );

        let nested = NestedClone::new();
        nested_fixture_git(&nested.clone, &["worktree", "add", "--detach", "../side"]);
        let side = nested.task.join("side");
        assert!(side.join(".git").is_file());
        assert!(matches!(
            nested.prune(false, true),
            PruneOutcome::WouldRemove { .. }
        ));
        fs::write(side.join("new.md"), "new\n").unwrap();
        assert_eq!(
            nested.kept_reason(),
            format!(
                "git repository {} holds 1 uncommitted or untracked path(s); \
                 push or move it first",
                side.display()
            )
        );
    }

    /// A submodule's commits are in its parent's `.git/modules/`. Fails when
    /// that folder is not searched, when git refuses it because the checkout
    /// it names is gone, or when one with a checkout is reported twice.
    #[test]
    fn prune_finds_the_commits_of_a_submodule_with_and_without_its_checkout() {
        let nested = NestedClone::new();
        let remote = nested.temp.path().join("remote.git");
        for args in [
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                remote.to_str().unwrap(),
                "sub",
            ][..],
            &["commit", "-m", "submodule"],
            &["push", "origin", "main"],
        ] {
            nested_fixture_git(&nested.clone, args);
        }
        assert!(matches!(
            nested.prune(false, true),
            PruneOutcome::WouldRemove { .. }
        ));
        let sub = nested.clone.join("sub");
        nested_fixture_git(&sub, &["checkout", "--detach"]);
        nested_fixture_git(&sub, &["commit", "--allow-empty", "-m", "local"]);
        nested_fixture_git(&sub, &["branch", "local"]);
        nested_fixture_git(&sub, &["checkout", "main"]);
        let reason = |path: &Path| {
            format!(
                "git repository {} holds 1 commit(s) on no remote-tracking branch; \
                 push or move it first",
                path.display()
            )
        };
        assert_eq!(nested.kept_reason(), reason(&sub));

        nested_fixture_git(&nested.clone, &["rm", "sub"]);
        nested_fixture_git(&nested.clone, &["commit", "-m", "no submodule"]);
        nested_fixture_git(&nested.clone, &["push", "origin", "main"]);
        assert!(!sub.exists());
        assert_eq!(
            nested.kept_reason(),
            reason(&nested.clone.join(".git/modules/sub"))
        );
    }

    /// Fails when a repository without a remote blocks although the project
    /// has its commits, or when a commit the project has only as an object no
    /// ref reaches counts as saved. A worktree of the project is judged the
    /// same way.
    #[test]
    fn commits_a_project_ref_reaches_need_no_remote() {
        let nested = NestedClone::new();
        let project = nested.repo.0.to_str().unwrap();
        let copy = nested.task.join("copy");
        nested_fixture_git(&nested.task, &["clone", project, "copy"]);
        nested_fixture_git(&copy, &["remote", "remove", "origin"]);
        let worktree = nested.task.join("worktree");
        nested
            .repo
            .fixture_git(&["worktree", "add", "--detach", worktree.to_str().unwrap()]);
        assert!(matches!(
            nested.prune(false, true),
            PruneOutcome::WouldRemove { .. }
        ));

        let reason = |path: &Path| {
            format!(
                "git repository {} holds 2 commit(s) and no remote; push or move it first",
                path.display()
            )
        };
        nested_fixture_git(&copy, &["commit", "--allow-empty", "-m", "local"]);
        nested
            .repo
            .fixture_git(&["fetch", copy.to_str().unwrap(), "HEAD"]);
        assert_eq!(nested.kept_reason(), reason(&copy));

        nested.repo.fixture_git(&["branch", "saved", "FETCH_HEAD"]);
        assert!(matches!(
            nested.prune(false, true),
            PruneOutcome::WouldRemove { .. }
        ));
        nested_fixture_git(&worktree, &["commit", "--allow-empty", "-m", "detached"]);
        // Its refs are the project's, so the saved commit counts for it too.
        assert_eq!(
            nested.kept_reason(),
            reason(&worktree).replace("2 commit(s)", "3 commit(s)")
        );
    }

    /// Fails when a repository git cannot read is passed over, or is answered
    /// for by the lane around it; when a `.git` symlink is followed; or when a
    /// folder nobody can look into counts as empty.
    #[test]
    fn prune_keeps_a_lane_whose_nested_repository_cannot_be_read() {
        let nested = NestedClone::new();
        fs::write(nested.clone.join(".git/HEAD"), "damaged\n").unwrap();
        let reason = nested.kept_reason();
        let unread = format!(
            "git repository {} could not be checked: ",
            nested.clone.display()
        );
        assert!(reason.starts_with(&unread), "{reason}");
        assert!(!reason.contains('\n'), "{reason}");

        let nested = NestedClone::new();
        let git_dir = nested.temp.path().join("elsewhere");
        let link = nested.clone.join(".git");
        fs::rename(&link, &git_dir).unwrap();
        std::os::unix::fs::symlink(&git_dir, &link).unwrap();
        let reason = nested.kept_reason();
        assert!(
            reason.contains(&format!("{} is a symlink", link.display())),
            "{reason}"
        );

        let nested = NestedClone::new();
        let closed = nested.task.join("input");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it all the same, and then nothing is unreadable.
        if fs::read_dir(&closed).is_err() {
            let reason = nested.kept_reason();
            assert!(
                reason.starts_with(&format!(
                    "cannot look for git repositories: {}",
                    closed.display()
                )),
                "{reason}"
            );
        }
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Fails when the owner is not compared, so that an operator's
    /// `safe.directory = *` would let git read a stranger's repository.
    #[test]
    fn a_repository_of_another_user_is_refused() {
        let temp = mv_core::test_support::private_tempdir();
        let uid = fs::metadata(temp.path()).unwrap().uid();
        refuse_foreign(temp.path(), uid).unwrap();
        let error = refuse_foreign(temp.path(), uid.wrapping_add(1)).unwrap_err();
        assert!(
            error.to_string().ends_with("belongs to another user"),
            "{error}"
        );
    }

    /// The nested config names a program for a filter, a hook and the
    /// fsmonitor. Fails when prune runs one of them or writes the index. The
    /// plain `git status` at the end runs them, so the fixture is a live one.
    #[test]
    fn judging_a_nested_repository_runs_nothing_it_configures() {
        let nested = NestedClone::new();
        let ran = nested.temp.path().join("ran");
        let hooks = nested.temp.path().join("hooks");
        fs::create_dir(&hooks).unwrap();
        let program = hooks.join("post-index-change");
        fs::write(
            &program,
            format!("#!/bin/sh\necho \"$0\" >> '{}'\ncat\n", ran.display()),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let program = program.to_str().unwrap();
        for (key, value) in [
            ("filter.probe.clean", program),
            ("filter.probe.required", "true"),
            ("filter.a=b.process", program),
            ("core.fsmonitor", program),
            ("core.hooksPath", hooks.to_str().unwrap()),
        ] {
            nested_fixture_git(&nested.clone, &["config", key, value]);
        }
        // Only its time differs from the index, so git has to read the file.
        deep_old(&nested.clone.join("README.md"));
        let index = nested.clone.join(".git/index");
        let before = (
            fs::read(&index).unwrap(),
            fs::metadata(&index).unwrap().ino(),
        );

        let outcome = nested.prune(false, true);
        assert!(
            matches!(outcome, PruneOutcome::WouldRemove { .. }),
            "{outcome:?}"
        );
        assert!(!ran.exists(), "{}", fs::read_to_string(&ran).unwrap());
        let after = (
            fs::read(&index).unwrap(),
            fs::metadata(&index).unwrap().ino(),
        );
        assert!(before == after, "the index was rewritten");

        nested_fixture_git(&nested.clone, &["status"]);
        assert!(ran.exists());
    }

    /// Fails when the search follows a symlink, or enters a git directory for
    /// more than its `modules/`.
    #[test]
    fn the_search_for_repositories_follows_no_symlink() {
        let temp = mv_core::test_support::private_tempdir();
        let outside = temp.path().join("outside");
        fs::create_dir_all(outside.join(".git")).unwrap();
        let root = temp.path().join("root");
        let bare = root.join("bare");
        for folder in ["objects/x/.git", "refs", "modules/sub/.git"] {
            fs::create_dir_all(bare.join(folder)).unwrap();
        }
        fs::write(bare.join("HEAD"), "").unwrap();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b/.git"), "").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        assert_eq!(
            nested_repositories(&root).unwrap(),
            [
                (RepositoryKind::Checkout, root.join("a/b")),
                (RepositoryKind::Checkout, bare.join("modules/sub")),
                (RepositoryKind::GitDir, bare),
            ]
        );
    }

    /// A lane kept for its nested repository still has its old task folder
    /// swept by `--deep`. Fails when that sweep deletes the repository, or
    /// still keeps it once the work is pushed.
    #[test]
    fn the_deep_task_sweep_keeps_a_nested_repository_that_holds_work() {
        let nested = NestedClone::new();
        nested_fixture_git(&nested.clone, &["commit", "--allow-empty", "-m", "local"]);
        quarantine_old(&nested.task);
        let store = nested.repo.store();
        let sweep = |dry_run| {
            let mut out = Vec::new();
            store
                .deep_prune(std::slice::from_ref(&nested.lane), dry_run, &mut out)
                .unwrap();
            String::from_utf8(out).unwrap()
        };
        let clone = nested.clone.display();
        for dry_run in [true, false] {
            let out = sweep(dry_run);
            assert!(
                out.contains(&format!(
                    "  deep kept {clone} — git repository {clone} holds 1 commit(s) on no \
                     remote-tracking branch"
                )),
                "{out}"
            );
            assert!(nested.clone.join(".git").exists());
        }

        nested_fixture_git(&nested.clone, &["push", "origin", "main"]);
        quarantine_old(&nested.task);
        let out = sweep(false);
        assert!(!nested.clone.exists(), "{out}");
    }

    /// `prune_quarantine` over the one copy there is: dry run, then for real.
    /// What it says the copy still holds, or `None` once the copy is removed.
    fn sweep_old_copy(store: &Worktrees, copy: &Path) -> Option<String> {
        quarantine_old(copy);
        let preview = store.prune_quarantine(true).unwrap().remove(0);
        let outcome = store.prune_quarantine(false).unwrap().remove(0);
        match outcome {
            QuarantineOutcome::Removed { .. } => {
                assert!(matches!(preview, QuarantineOutcome::WouldRemove { .. }));
                assert!(!copy.exists());
                None
            }
            QuarantineOutcome::Kept { ref holds, .. } => {
                assert_eq!(outcome, preview);
                assert!(copy.exists());
                Some(holds.clone().expect("a reason beyond the retention"))
            }
            other => panic!("{other:?}"),
        }
    }

    /// Fails when age alone lets `--deep` delete a copy with the only commit
    /// of a repository, or when a repository without work holds it for ever.
    #[test]
    fn an_old_quarantine_copy_stays_while_a_repository_in_it_holds_work() {
        let nested = NestedClone::new();
        let store = nested.repo.store();
        let outcome = nested.prune(false, false);
        let PruneOutcome::Removed {
            retained_state: Some(copy),
            ..
        } = &outcome
        else {
            panic!("{outcome:?}")
        };
        // Written after the check, as by a process that kept the folder open.
        let clone = copy.join("tasks/owner/clone");
        nested_fixture_git(&clone, &["commit", "--allow-empty", "-m", "late"]);
        assert_eq!(
            sweep_old_copy(&store, copy).unwrap(),
            format!(
                "git repository {} holds 1 commit(s) on no remote-tracking branch; \
                 push or move it first",
                clone.display()
            )
        );
        // A pushed clone in its place holds nothing.
        fs::remove_dir_all(&clone).unwrap();
        nested_fixture_git(
            clone.parent().unwrap(),
            &[
                "clone",
                nested.temp.path().join("remote.git").to_str().unwrap(),
                "fresh",
            ],
        );
        assert_eq!(sweep_old_copy(&store, copy), None);
    }

    /// Fails when `--deep` deletes the only copy of a file rescue skips by
    /// name, when a different file of that name counts as saved, or when a
    /// `.gitignore` or a cache alone holds a copy for ever.
    #[test]
    fn an_old_quarantine_copy_stays_while_a_file_rescue_skips_is_saved_nowhere() {
        let repo = TempRepo::new();
        let store = repo.store();
        for (task, file) in [
            ("one", "tasks/one/input/spec.md"),
            ("two", "worktrees/note.md"),
            ("three", "input"),
        ] {
            let copy = quarantined_lane(&store, task);
            let saved = repo.0.join(".multiverse").join(file);
            fs::create_dir_all(copy.join(file).parent().unwrap()).unwrap();
            fs::create_dir_all(saved.parent().unwrap()).unwrap();
            fs::write(copy.join(file), "only copy\n").unwrap();
            let reason =
                format!("{file} is not saved in the project's .multiverse/; move it there first");
            assert_eq!(sweep_old_copy(&store, &copy).unwrap(), reason);
            fs::write(&saved, "different\n").unwrap();
            assert_eq!(sweep_old_copy(&store, &copy).unwrap(), reason);
            fs::write(&saved, "only copy\n").unwrap();
            assert_eq!(sweep_old_copy(&store, &copy), None, "{file}");
        }

        let copy = quarantined_lane(&store, "four");
        assert!(copy.join(".gitignore").is_file());
        for file in ["tasks/four/work/.gitignore", "input/venv/pyvenv.cfg"] {
            fs::create_dir_all(copy.join(file).parent().unwrap()).unwrap();
            fs::write(copy.join(file), "*\n").unwrap();
        }
        assert_eq!(sweep_old_copy(&store, &copy), None);
    }

    /// Recursively backdates every entry under `path`, including `path`
    /// itself, past `Worktrees::prune_quarantine`'s own retention window —
    /// `deep_old`'s own fixed 3-day offset is well inside that window, so
    /// quarantine aging needs its own helper rather than reusing it as-is.
    fn quarantine_old(path: &Path) {
        if fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
            for entry in fs::read_dir(path).unwrap() {
                quarantine_old(&entry.unwrap().path());
            }
        }
        File::open(path)
            .unwrap()
            .set_modified(SystemTime::now() - WORKTREE_STATE_RETENTION - Duration::from_secs(86400))
            .unwrap();
    }

    /// Prunes a freshly created, already-`done` lane and returns its own
    /// `.multiverse/worktree-state/` quarantine copy — every test below
    /// starts from this same clean removal, then shapes the copy (or its
    /// age) to exercise one `prune_quarantine` guard at a time.
    fn quarantined_lane(store: &Worktrees, task: &str) -> PathBuf {
        let lane = store.create(task, "HEAD").unwrap();
        let state = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("status"), "done\n").unwrap();
        fs::write(state.join("result.md"), "result").unwrap();
        let result = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        let PruneOutcome::Removed {
            retained_state: Some(retained),
            ..
        } = &result[0]
        else {
            panic!("{result:?}")
        };
        retained.clone()
    }

    #[test]
    fn quarantine_redundant_copy_is_removed_after_a_clean_prune() {
        let repo = TempRepo::new();
        let store = repo.store();
        let retained = quarantined_lane(&store, "owner");
        // The lane's own self-ignoring marker is never rescued (see
        // `rescue_ignores_the_lanes_own_gitignore...` below), so a copy
        // that still carries one can never be proven redundant; strip it
        // to prove the actual redundancy check, not that exclusion.
        fs::remove_file(retained.join(".gitignore")).unwrap();
        assert_eq!(
            fs::read_to_string(repo.0.join(".multiverse/tasks/owner/status")).unwrap(),
            "done\n"
        );
        let outcomes = store.prune_quarantine(false).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(
            &outcomes[0],
            QuarantineOutcome::Removed {
                reason: QuarantineReason::Redundant,
                ..
            }
        ));
        assert!(!retained.exists());
    }

    #[test]
    fn quarantine_non_redundant_copy_is_kept_inside_retention() {
        let repo = TempRepo::new();
        let store = repo.store();
        let retained = quarantined_lane(&store, "owner");
        // Left as-is: the lane's own `.gitignore` marker was never rescued,
        // so this copy can never be proven redundant, and it is fresh.
        let outcomes = store.prune_quarantine(false).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(&outcomes[0], QuarantineOutcome::Kept { .. }));
        assert!(retained.exists());
    }

    #[test]
    fn quarantine_copy_with_differing_file_is_kept_not_redundant() {
        let repo = TempRepo::new();
        let store = repo.store();
        let retained = quarantined_lane(&store, "owner");
        // Same as the redundant-copy test above: strip the lane's own
        // unrescued `.gitignore` marker first, so the byte comparison in
        // `quarantine_is_redundant` is the only thing standing between this
        // copy and `Redundant`.
        fs::remove_file(retained.join(".gitignore")).unwrap();
        // Diverge the project's own rescued copy from what the quarantine
        // copy holds — the same shape as an older `result.md` left in place
        // by an earlier rescue. The byte check must keep this copy even
        // though a same-named mirror file exists.
        fs::write(
            repo.0.join(".multiverse/tasks/owner/result.md"),
            "an older result",
        )
        .unwrap();
        let outcomes = store.prune_quarantine(false).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(&outcomes[0], QuarantineOutcome::Kept { .. }));
        assert!(retained.exists());
        assert_eq!(
            fs::read_to_string(retained.join("tasks/owner/result.md")).unwrap(),
            "result"
        );
    }

    #[test]
    fn quarantine_copy_with_differing_nested_file_is_kept_not_redundant() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let state = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(state.join("sub")).unwrap();
        fs::write(state.join("status"), "done\n").unwrap();
        fs::write(state.join("result.md"), "result").unwrap();
        fs::write(state.join("sub/note.md"), "nested").unwrap();
        let result = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        let PruneOutcome::Removed {
            retained_state: Some(retained),
            ..
        } = &result[0]
        else {
            panic!("{result:?}")
        };
        let retained = retained.clone();
        fs::remove_file(retained.join(".gitignore")).unwrap();
        // Diverge the nested file one directory level below `tasks/owner`
        // itself, so the byte mismatch is only reachable through the
        // recursive directory branch rather than a top-level file.
        fs::write(
            repo.0.join(".multiverse/tasks/owner/sub/note.md"),
            "a different nested result",
        )
        .unwrap();
        let outcomes = store.prune_quarantine(false).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(&outcomes[0], QuarantineOutcome::Kept { .. }));
        assert!(retained.exists());
    }

    #[test]
    fn quarantine_copy_past_retention_with_a_byte_conflict_is_kept_not_destroyed() {
        let repo = TempRepo::new();
        let store = repo.store();
        let retained = quarantined_lane(&store, "owner");
        // Diverge it from the already-rescued copy at the same relative
        // path, same as a late write would — this is not redundant, and
        // rescuing it now would conflict with what is already saved under
        // that name. Age alone must not excuse deleting it: the only copy
        // of this specific byte string lives here and nowhere else.
        fs::write(retained.join("tasks/owner/status"), "late write\n").unwrap();
        quarantine_old(&retained);
        let outcomes = store.prune_quarantine(false).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(&outcomes[0], QuarantineOutcome::Kept { .. }));
        assert!(retained.exists());
        assert_eq!(
            fs::read_to_string(retained.join("tasks/owner/status")).unwrap(),
            "late write\n"
        );
        assert_eq!(
            fs::read_to_string(repo.0.join(".multiverse/tasks/owner/status")).unwrap(),
            "done\n"
        );
    }

    #[test]
    fn quarantine_copy_past_retention_with_no_conflict_is_rescued_then_removed() {
        let repo = TempRepo::new();
        let store = repo.store();
        let retained = quarantined_lane(&store, "owner");
        // Add a file that was never part of the original rescue — the
        // shape a late write that only *adds* something new leaves behind.
        // It is not redundant (nothing mirrors it yet), but rescuing it
        // conflicts with nothing, so retention age may now excuse removing
        // this copy: what it alone held is no longer alone.
        fs::write(retained.join("tasks/owner/late.md"), "late addition").unwrap();
        quarantine_old(&retained);
        let outcomes = store.prune_quarantine(false).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(
            &outcomes[0],
            QuarantineOutcome::Removed {
                reason: QuarantineReason::RetentionExpired,
                ..
            }
        ));
        assert!(!retained.exists());
        assert_eq!(
            fs::read_to_string(repo.0.join(".multiverse/tasks/owner/late.md")).unwrap(),
            "late addition"
        );
    }

    /// Proof for the crash window inside `remove_lane` itself (its own
    /// `fs::rename` into quarantine, immediately followed by the redirect
    /// `symlink`): stop right after the rename, as if the host died before
    /// the symlink — and before `remove_lane`'s own `rescue_state` call
    /// right after both, which never runs either. Nothing anywhere else
    /// has ever seen this task's state. Reverting the rescue-before-delete
    /// fix in `prune_quarantine` (deleting unconditionally once a copy is
    /// merely past retention) makes the final assertion here fail: the
    /// content would never have been rescued, so it would be gone, not
    /// reachable, once the quarantine copy itself is removed.
    #[test]
    fn a_remove_lane_crash_between_rename_and_symlink_is_rescued_before_prune_deletes_it() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let state = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("status"), "done\n").unwrap();
        fs::write(state.join("result.md"), "crash-only result").unwrap();

        let root = repo.0.join(".multiverse/worktree-state");
        fs::create_dir_all(&root).unwrap();
        let quarantine = root.join("owner-crash");
        fs::rename(lane.path.join(".multiverse"), &quarantine).unwrap();
        quarantine_old(&quarantine);

        let outcomes = store.prune_quarantine(false).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(matches!(
            &outcomes[0],
            QuarantineOutcome::Removed {
                reason: QuarantineReason::RetentionExpired,
                ..
            }
        ));
        assert!(!quarantine.exists());
        assert_eq!(
            fs::read_to_string(repo.0.join(".multiverse/tasks/owner/result.md")).unwrap(),
            "crash-only result"
        );
        assert_eq!(
            fs::read_to_string(repo.0.join(".multiverse/tasks/owner/status")).unwrap(),
            "done\n"
        );
    }

    #[test]
    fn quarantine_dry_run_removes_nothing_and_reports_what_it_would() {
        let repo = TempRepo::new();
        let store = repo.store();
        let redundant = quarantined_lane(&store, "redundant");
        fs::remove_file(redundant.join(".gitignore")).unwrap();
        let expired = quarantined_lane(&store, "expired");
        // A non-conflicting addition, not a byte-diverging overwrite: dry
        // run must predict this would be rescued cleanly (not kept for a
        // conflict) without ever writing it.
        fs::write(expired.join("tasks/expired/late.md"), "late addition").unwrap();
        quarantine_old(&expired);

        let outcomes = store.prune_quarantine(true).unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(matches!(
            &outcomes[0],
            QuarantineOutcome::WouldRemove {
                reason: QuarantineReason::RetentionExpired,
                ..
            }
        ));
        assert!(matches!(
            &outcomes[1],
            QuarantineOutcome::WouldRemove {
                reason: QuarantineReason::Redundant,
                ..
            }
        ));
        assert!(redundant.exists());
        assert!(expired.exists());
        assert_eq!(
            fs::read_to_string(redundant.join("tasks/redundant/status")).unwrap(),
            "done\n"
        );
        assert!(!repo.0.join(".multiverse/tasks/expired/late.md").exists());
    }

    /// A lane's own self-ignoring `.multiverse/.gitignore`
    /// (`ensure_state_dir`) almost never matches the project's own
    /// `.multiverse/.gitignore` byte for byte — differing content is
    /// expected, not lost work, so rescue must never compare it. Mirrors
    /// Python's `lane_artifacts`, which excludes any `.gitignore` by name
    /// (`worktrees.py:2707`) regardless of where it appears in the tree.
    #[test]
    fn rescue_ignores_the_lanes_own_gitignore_even_when_it_differs_from_the_projects() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        fs::write(lane.path.join(".multiverse/.gitignore"), "lane\n").unwrap();
        fs::write(repo.0.join(".multiverse/.gitignore"), "project\n").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse/tasks/owner")).unwrap();
        fs::write(lane.path.join(".multiverse/tasks/owner/result.md"), "lane").unwrap();
        store.rescue("owner", false).unwrap();
        assert_eq!(
            fs::read_to_string(repo.0.join(".multiverse/.gitignore")).unwrap(),
            "project\n"
        );
        assert_eq!(
            fs::read_to_string(repo.0.join(".multiverse/tasks/owner/result.md")).unwrap(),
            "lane"
        );
    }

    /// `(is_dir, file_contents, mtime)` for one [`fs_snapshot`] entry.
    type SnapshotEntry = (bool, Option<Vec<u8>>, Option<SystemTime>);

    /// Full recursive snapshot (paths, directory-ness, file contents, and
    /// mtimes) under `root`, or empty when `root` does not exist — strong
    /// enough that a write which happens to restore identical bytes still
    /// shows up as a changed mtime, unlike a plain content or file-count
    /// comparison.
    fn fs_snapshot(root: &Path) -> BTreeMap<PathBuf, SnapshotEntry> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, SnapshotEntry>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                let Ok(meta) = entry.metadata() else { continue };
                let mtime = meta.modified().ok();
                if meta.is_dir() {
                    out.insert(relative, (true, None, mtime));
                    walk(root, &path, out);
                } else {
                    out.insert(relative, (false, fs::read(&path).ok(), mtime));
                }
            }
        }
        let mut out = BTreeMap::new();
        if root.is_dir() {
            walk(root, root, &mut out);
        }
        out
    }

    /// Card `20261110-b-d3ba4f` defect 1: `rescue` used to call
    /// `rescue_state` unconditionally, performing the real copy despite
    /// `--dry-run`'s name. Snapshots the project's and the lane's own
    /// `.multiverse/` trees (paths, contents, mtimes) around `rescue(...,
    /// true)` and around `prune(..., true)`, asserting byte-for-byte,
    /// mtime-for-mtime equality — fails on the pre-fix `rescue`, which left
    /// the previewed artifacts actually copied into the project.
    #[test]
    fn rescue_and_prune_dry_run_write_nothing() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();

        let project_state = repo.0.join(".multiverse");
        let lane_state = lane.path.join(".multiverse");
        let before_project = fs_snapshot(&project_state);
        let before_lane = fs_snapshot(&lane_state);

        let mut previewed: Vec<PathBuf> = store
            .rescue("owner", true)
            .unwrap()
            .copied
            .into_iter()
            .map(|p| p.strip_prefix(&project_state).unwrap().to_path_buf())
            .collect();
        previewed.sort();
        assert_eq!(
            previewed,
            vec![
                PathBuf::from("tasks/owner/result.md"),
                PathBuf::from("tasks/owner/status"),
            ],
            "a truthful preview still names what it would copy"
        );
        assert_eq!(
            fs_snapshot(&project_state),
            before_project,
            "rescue --dry-run wrote to the project"
        );
        assert_eq!(
            fs_snapshot(&lane_state),
            before_lane,
            "rescue --dry-run wrote to the lane"
        );
        assert!(
            !project_state.join("tasks/owner/result.md").exists(),
            "rescue --dry-run must not actually copy anything"
        );

        store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        assert_eq!(
            fs_snapshot(&project_state),
            before_project,
            "prune --dry-run wrote to the project"
        );
        assert_eq!(
            fs_snapshot(&lane_state),
            before_lane,
            "prune --dry-run wrote to the lane"
        );
        assert!(
            lane.path.exists(),
            "prune --dry-run must not remove the lane"
        );
    }

    /// Card `20261110-b-d3ba4f` defect 2: an authorizing assessment's own
    /// `result.md`/`retire` live in *its own* lane's task directory until
    /// that lane is pruned — the same place `rescue` copies them from —
    /// never in the project directly. Before this fix,
    /// `retirement_authorized` only ever scanned the project's own
    /// `.multiverse/tasks`, so a same-batch dry-run preview (which never
    /// actually rescues anything) marked an otherwise-archivable lane
    /// "Kept — ... no archive authority", while the very next real prune
    /// of the same lanes rescued the assessment's lane first and then
    /// archived it cleanly. A bare dry-run preview and a same-flags real
    /// run must agree.
    /// The shared candidate listing must not go stale within one pass.
    /// The assessment lane here sorts first, so a real prune rescues its
    /// task dir into the main checkout and removes the lane before it
    /// reaches the builder lane. The authority must still be found there,
    /// as it was when each lane rescanned the task directories.
    #[test]
    fn prune_finds_archive_authority_rescued_from_a_lane_removed_earlier_in_the_same_pass() {
        let repo = TempRepo::new();
        let store = repo.store();
        let assessment_id = "20261102-oracle-123456";
        let assessment_lane = store.create(assessment_id, "HEAD").unwrap();
        let lane = store.create("20261103-builder-abcdef", "HEAD").unwrap();
        fs::write(lane.path.join("feature"), "unique\n").unwrap();
        git(&lane.path, &["add", "feature"], None).unwrap();
        git(&lane.path, &["commit", "-m", "unique feature"], None).unwrap();
        let own_task_dir = lane.path.join(".multiverse/tasks").join(&lane.task);
        fs::create_dir_all(&own_task_dir).unwrap();
        fs::write(own_task_dir.join("status"), "done\n").unwrap();
        fs::write(own_task_dir.join("result.md"), "builder findings\n").unwrap();
        let tip = store.tip(&lane.task).unwrap();

        let assessment_dir = assessment_lane
            .path
            .join(".multiverse/tasks")
            .join(assessment_id);
        fs::create_dir_all(&assessment_dir).unwrap();
        fs::write(assessment_dir.join("result.md"), "assessed\n").unwrap();
        fs::write(assessment_dir.join("status"), "done\n").unwrap();
        fs::write(
            assessment_dir.join("retire"),
            format!("{} {tip}\n", lane.task),
        )
        .unwrap();
        let later = SystemTime::now() + Duration::from_secs(10);
        File::options()
            .write(true)
            .open(assessment_dir.join("retire"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(later))
            .unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T10:00:00+00:00\tevent=dispatch\ttask={assessment_id}\trole=oracle\n\
                 2026-11-02T10:05:00+00:00\tevent=result\ttask={assessment_id}\tstatus=done\n"
            ),
        )
        .unwrap();

        let real = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        let assessment_real = real
            .iter()
            .find(|outcome| outcome_task(outcome) == assessment_id)
            .unwrap();
        assert!(
            matches!(assessment_real, PruneOutcome::Removed { .. }),
            "the assessment lane must be removed first: {real:?}"
        );
        let builder_real = real
            .iter()
            .find(|outcome| outcome_task(outcome) == lane.task)
            .unwrap();
        assert!(
            matches!(builder_real, PruneOutcome::Archived { .. }),
            "{real:?}"
        );
    }

    #[test]
    fn prune_dry_run_preview_finds_archive_authority_in_the_assessments_own_unrescued_lane() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-builder-abcdef", "HEAD").unwrap();
        fs::write(lane.path.join("feature"), "unique\n").unwrap();
        git(&lane.path, &["add", "feature"], None).unwrap();
        git(&lane.path, &["commit", "-m", "unique feature"], None).unwrap();
        let own_task_dir = lane.path.join(".multiverse/tasks").join(&lane.task);
        fs::create_dir_all(&own_task_dir).unwrap();
        fs::write(own_task_dir.join("status"), "done\n").unwrap();
        fs::write(own_task_dir.join("result.md"), "builder findings\n").unwrap();
        let tip = store.tip(&lane.task).unwrap();

        // The authorizing assessment's own lane, never pruned: its
        // `result.md`/`retire` exist only here, not yet rescued anywhere.
        let assessment_id = "20261102-oracle-123456";
        let assessment_lane = store.create(assessment_id, "HEAD").unwrap();
        let assessment_dir = assessment_lane
            .path
            .join(".multiverse/tasks")
            .join(assessment_id);
        fs::create_dir_all(&assessment_dir).unwrap();
        fs::write(assessment_dir.join("result.md"), "assessed\n").unwrap();
        fs::write(assessment_dir.join("status"), "done\n").unwrap();
        fs::write(
            assessment_dir.join("retire"),
            format!("{} {tip}\n", lane.task),
        )
        .unwrap();
        let later = SystemTime::now() + Duration::from_secs(10);
        File::options()
            .write(true)
            .open(assessment_dir.join("retire"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(later))
            .unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T10:00:00+00:00\tevent=dispatch\ttask={assessment_id}\trole=oracle\n\
                 2026-11-02T10:05:00+00:00\tevent=result\ttask={assessment_id}\tstatus=done\n"
            ),
        )
        .unwrap();
        assert!(
            !repo
                .0
                .join(".multiverse/tasks")
                .join(assessment_id)
                .exists(),
            "the project must not already have the assessment's artifacts"
        );
        assert!(store.retirement_authorized(&lane.task, &tip).unwrap());

        // A bare dry-run preview must already show what the same-flags
        // real run below actually does, even though neither lane has been
        // touched yet.
        let preview = store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        let builder_preview = preview
            .iter()
            .find(|outcome| outcome_task(outcome) == lane.task)
            .unwrap();
        assert!(
            matches!(builder_preview, PruneOutcome::WouldArchive { .. }),
            "{preview:?}"
        );
        assert!(lane.path.exists(), "a dry run must not remove anything");

        let real = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        let builder_real = real
            .iter()
            .find(|outcome| outcome_task(outcome) == lane.task)
            .unwrap();
        assert!(
            matches!(builder_real, PruneOutcome::Archived { .. }),
            "{real:?}"
        );
        assert!(!lane.path.exists());
    }

    #[test]
    fn all_occupants_need_terminal_status_and_project_status_wins() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), false, true, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("missing terminal"))
        );
        let local = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&local).unwrap();
        fs::write(local.join("status"), "done\n").unwrap();
        fs::write(local.join("result.md"), "result\n").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask=adopted\tbranch=multiverse/owner\n",
        )
        .unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), false, true, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("adopted"))
        );
        let project_task = repo.0.join(".multiverse/tasks/adopted");
        fs::create_dir_all(&project_task).unwrap();
        fs::write(project_task.join("status"), "blocked\n").unwrap();
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), false, true, &[])
                .unwrap()[0],
            PruneOutcome::WouldRemove { .. }
        ));
        fs::create_dir_all(repo.0.join(".multiverse/tasks/owner")).unwrap();
        fs::write(repo.0.join(".multiverse/tasks/owner/status"), "running\n").unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), true, true, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("invalid terminal"))
        );
    }

    #[test]
    fn a_crash_recovered_result_in_the_routing_log_substitutes_for_a_missing_status_file() {
        // Mirrors Python's `has_terminal_outcome` (`tasks.py:564-619`): a
        // missing status file is not itself a refusal when the routing log
        // already carries a terminal `event=result` for this task's latest
        // dispatch — `tasks.close_stranded` can recover an outcome into the
        // log after an agent crashes before writing its own status file.
        let repo = TempRepo::new();
        let store = repo.store();
        let _lane = store.create("owner", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask=owner\trole=fixer\n\
             2026-11-02T00:05:00+00:00\tevent=result\ttask=owner\tstatus=done\n",
        )
        .unwrap();
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), false, true, &[])
                .unwrap()[0],
            PruneOutcome::WouldRemove { .. }
        ));

        // A later redispatch with no result of its own reinstates the
        // refusal: an earlier run's result must never authorize removing
        // the lane out from under the run now occupying the same task id.
        let mut log = OpenOptions::new()
            .append(true)
            .open(repo.0.join(".multiverse/routing.log"))
            .unwrap();
        writeln!(
            log,
            "2026-11-02T01:00:00+00:00\tevent=dispatch\ttask=owner\trole=fixer"
        )
        .unwrap();
        drop(log);
        assert!(
            matches!(&store.prune(&mut Observer::idle(), false, true, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("missing terminal status"))
        );
    }

    /// Rewrites `task`'s own branch reflog so its one entry — the
    /// `branch: Created from ...` line `create`'s `git worktree add -b`
    /// always leaves — reads as `age` old, without sleeping or touching
    /// the lane's own files. Mirrors how other tests here backdate an
    /// mtime (`set_modified`) to exercise a retention cutoff without
    /// making the suite itself wait one out.
    fn backdate_branch_reflog(repo: &Path, task: &str, age: Duration) {
        let branch = branch_name(task).unwrap();
        let path = repo.join(".git/logs/refs/heads").join(&branch);
        let content = fs::read_to_string(&path).unwrap();
        let epoch = SystemTime::now()
            .checked_sub(age)
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .to_string();
        let rewritten: String = content
            .lines()
            .map(|line| {
                let (meta, msg) = line.split_once('\t').unwrap();
                let mut parts: Vec<&str> = meta.split(' ').collect();
                let len = parts.len();
                parts[len - 2] = &epoch;
                format!("{}\t{}\n", parts.join(" "), msg)
            })
            .collect();
        fs::write(&path, rewritten).unwrap();
    }

    /// Rank-7 (card `20261117-b-437eeb`, Scout `9c0832`): a lane
    /// `Worktrees::create` made but no `write_brief` ever followed used to
    /// be kept forever by plain `prune` — `occupant_tasks` always
    /// includes the lane's own task name, so the missing-status refusal
    /// fired on every call, with no age or ancestry ever mattering
    /// (`prune_shares_one_ledger_scan_and_candidate_listing_across_differently_shaped_lanes`'s
    /// own "missing" lane is this same shape, fresh). A fresh lane must
    /// still need `force` — the in-flight `create` → `write_brief` window
    /// is real — but once it is older than `WORKTREE_STATE_RETENTION`
    /// with no brief and no commit, `prune` must reclaim both the lane
    /// directory and its branch on its own.
    #[test]
    fn an_old_never_dispatched_lane_is_reclaimable_without_force() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("orphan", "HEAD").unwrap();

        // Fresh: still kept, same as any other never-dispatched lane —
        // the in-flight `create` → `write_brief` window must stay guarded.
        assert!(
            matches!(&store.prune(&mut Observer::idle(), false, true, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("missing terminal status"))
        );

        backdate_branch_reflog(
            &repo.0,
            "orphan",
            WORKTREE_STATE_RETENTION + Duration::from_secs(86400),
        );

        let preview = store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        assert!(
            matches!(
                &preview[0],
                PruneOutcome::WouldRemove {
                    branch_refusal: None,
                    ..
                }
            ),
            "{preview:?}"
        );

        let outcomes = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        assert!(
            matches!(
                &outcomes[0],
                PruneOutcome::Removed {
                    branch_refusal: None,
                    ..
                }
            ),
            "{outcomes:?}"
        );
        assert!(!lane.path.exists());
        assert!(!git_output(
            &repo.0,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/heads/multiverse/orphan"
            ],
            None
        )
        .unwrap()
        .status
        .success());
    }

    /// The same age and missing-brief shape, but with a real commit on
    /// the lane — rank-7's own "keeping the existing guards for any lane
    /// with work in it". Age and a missing task directory are never
    /// enough alone; `has_commits` must also hold.
    #[test]
    fn an_old_lane_with_a_real_commit_still_needs_force() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("worked", "HEAD").unwrap();
        fs::write(lane.path.join("README.md"), "real work\n").unwrap();
        git(&lane.path, &["commit", "-am", "real work"], None).unwrap();

        backdate_branch_reflog(
            &repo.0,
            "worked",
            WORKTREE_STATE_RETENTION + Duration::from_secs(86400),
        );

        assert!(
            matches!(&store.prune(&mut Observer::idle(), false, true, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("missing terminal status")),
            "a real commit must still require force even once the lane is old"
        );
        assert!(lane.path.exists());
    }

    /// Scout 67a619 finding 2: `write_brief` (`runner.rs::start_dispatch`)
    /// succeeds and returns before the project lock is dropped, but
    /// `event=dispatch` is not appended to the routing log until after —
    /// a hard kill in that exact span leaves a task directory and brief on
    /// disk with zero routing-log trace of the dispatch that wrote them.
    /// Before this fix, `abandoned_before_dispatch` keyed off the task
    /// directory's existence alone and refused this shape forever (the
    /// identical symptom rank-7/card `20261117-b-437eeb` already fixed for
    /// the sibling "no brief at all" case, just one step later in the same
    /// span) — only a routing-log dispatch record now counts as "genuinely
    /// dispatched"; the directory alone does not.
    #[test]
    fn an_old_lane_with_a_written_brief_but_no_dispatch_record_is_reclaimable_without_force() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("briefed", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse/tasks/briefed")).unwrap();
        fs::write(
            lane.path.join(".multiverse/tasks/briefed/brief.md"),
            "# Task\n",
        )
        .unwrap();

        // Fresh: still kept, same in-flight-window guard as the no-brief
        // case — a brief that landed a second ago could still be about to
        // get its `event=dispatch` appended.
        assert!(
            matches!(&store.prune(&mut Observer::idle(), false, true, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("missing terminal status"))
        );

        backdate_branch_reflog(
            &repo.0,
            "briefed",
            WORKTREE_STATE_RETENTION + Duration::from_secs(86400),
        );

        let preview = store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        assert!(
            matches!(
                &preview[0],
                PruneOutcome::WouldRemove {
                    branch_refusal: None,
                    ..
                }
            ),
            "{preview:?}"
        );

        let outcomes = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        assert!(
            matches!(
                &outcomes[0],
                PruneOutcome::Removed {
                    branch_refusal: None,
                    ..
                }
            ),
            "{outcomes:?}"
        );
        assert!(!lane.path.exists());
    }

    /// The same brief-with-no-dispatch-record shape, but with a genuine
    /// `event=dispatch` for this task id also in the log — the fix must
    /// not treat *every* task directory as unproven just because it
    /// predates this change; one that really was dispatched still needs
    /// its existing terminal-outcome guard, age or no age.
    #[test]
    fn an_old_lane_with_a_real_dispatch_record_still_needs_force() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("dispatched", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse/tasks/dispatched")).unwrap();
        fs::write(
            lane.path.join(".multiverse/tasks/dispatched/brief.md"),
            "# Task\n",
        )
        .unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-02T00:00:00+00:00\tevent=dispatch\ttask=dispatched\trole=fixer\tbranch=multiverse/dispatched\n",
        )
        .unwrap();

        backdate_branch_reflog(
            &repo.0,
            "dispatched",
            WORKTREE_STATE_RETENTION + Duration::from_secs(86400),
        );

        assert!(
            matches!(&store.prune(&mut Observer::idle(), false, true, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("missing terminal status")),
            "a genuinely dispatched task must still require force even once its lane is old"
        );
        assert!(lane.path.exists());
    }

    /// `prune_orphans`'s own half of rank-7: a never-dispatched lane
    /// whose checkout is already gone (simulated here with a direct `git
    /// worktree remove`, bypassing `remove_lane`, so only the orphan
    /// branch is left to reclaim) must not need a recorded terminal
    /// outcome either, once it is old enough — the same shape
    /// `abandoned_before_dispatch` already proves for `prune` itself.
    #[test]
    fn prune_orphans_reclaims_an_old_never_dispatched_orphan_branch() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("gone", "HEAD").unwrap();
        git(
            &repo.0,
            &[
                "worktree",
                "remove",
                "--force",
                utf8_path(&lane.path).unwrap(),
            ],
            None,
        )
        .unwrap();

        backdate_branch_reflog(
            &repo.0,
            "gone",
            WORKTREE_STATE_RETENTION + Duration::from_secs(86400),
        );

        assert_eq!(store.orphan_branches().unwrap(), vec!["gone".to_string()]);
        let outcomes = store.prune_orphans(false).unwrap();
        assert!(
            matches!(&outcomes[0], BranchOutcome::Reclaimed { task } if task == "gone"),
            "{outcomes:?}"
        );
        assert!(store.orphan_branches().unwrap().is_empty());
    }

    /// Card `20261219-b-98a734`: `prune_orphans` answers every orphan's
    /// terminal-outcome and retirement-authority checks from one ledger
    /// and one candidate listing. Three orphans in one sweep, preview and
    /// real run alike, must still each reach their own decision: one with
    /// no recorded outcome, one an assessment's `retire` sidecar names, and
    /// one with nothing authorizing its archive.
    #[test]
    fn prune_orphans_shares_one_ledger_and_listing_across_orphans() {
        let repo = TempRepo::new();
        let store = repo.store();
        let mut tips = BTreeMap::new();
        for task in ["authorized", "unauthorized", "unrecorded"] {
            let lane = store.create(task, "HEAD").unwrap();
            fs::write(lane.path.join("README.md"), format!("{task} unique\n")).unwrap();
            git(&lane.path, &["commit", "-am", "unique"], None).unwrap();
            tips.insert(task, store.tip(task).unwrap());
            git(
                &repo.0,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    utf8_path(&lane.path).unwrap(),
                ],
                None,
            )
            .unwrap();
        }
        let assessment = repo.0.join(".multiverse/tasks/assess");
        fs::create_dir_all(&assessment).unwrap();
        fs::write(assessment.join("result.md"), "assessed\n").unwrap();
        fs::write(
            assessment.join("retire"),
            format!("multiverse/authorized {}\n", tips["authorized"]),
        )
        .unwrap();
        File::options()
            .write(true)
            .open(assessment.join("retire"))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(10)),
            )
            .unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=authorized\tstatus=done\n\
             2026-11-01T00:00:00+00:00\tevent=result\ttask=unauthorized\tstatus=failed\n\
             2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=unrecorded\trole=builder\n\
             2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=assess\trole=scout\n\
             2026-11-01T00:05:00+00:00\tevent=result\ttask=assess\tstatus=done\n",
        )
        .unwrap();

        let unauthorized = BranchOutcome::Kept {
            task: "unauthorized".into(),
            reason: "no patch-id or completed assessment retirement authority \
                     (no archive ref was written)"
                .into(),
        };
        let unrecorded = BranchOutcome::Kept {
            task: "unrecorded".into(),
            reason: "no recorded outcome for unrecorded".into(),
        };
        let authorized = BranchOutcome::Archived {
            task: "authorized".into(),
            tip: tips["authorized"].clone(),
        };
        let expected = vec![authorized, unauthorized, unrecorded];
        assert_eq!(store.prune_orphans(true).unwrap(), expected);
        assert_eq!(store.prune_orphans(false).unwrap(), expected);
        assert_eq!(
            store.orphan_branches().unwrap(),
            ["unauthorized", "unrecorded"]
        );
        assert_eq!(
            store.archived().unwrap(),
            [("authorized".to_string(), tips["authorized"].clone())]
        );
    }

    /// Card `20261219-b-98a734`: after a real removal, `prune_with_ignored`
    /// updates its candidate listing in place instead of re-walking every
    /// task directory. The update must give exactly what a fresh listing
    /// gives: a rescued name moves to the project's copy, an unrescued
    /// name another lane still holds falls through to that lane, and a
    /// name nothing holds any longer drops out.
    #[test]
    fn retirement_candidates_after_removal_matches_a_fresh_listing() {
        let repo = TempRepo::new();
        let store = repo.store();
        let first = store.create("first", "HEAD").unwrap();
        let second = store.create("second", "HEAD").unwrap();
        for (lane, names) in [
            (&first, &["shared", "rescued", "dropped", "fallback"][..]),
            (&second, &["shared", "fallback", "later"][..]),
        ] {
            for name in names {
                let dir = lane.path.join(".multiverse/tasks").join(name);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("result.md"), format!("{name}\n")).unwrap();
            }
        }
        fs::create_dir_all(repo.0.join(".multiverse/tasks/project")).unwrap();
        let mut listing = store.retirement_candidates().unwrap();
        let first_tasks = first.path.join(".multiverse/tasks");
        assert_eq!(listing.candidates["shared"], first_tasks);
        assert_eq!(listing.candidates["fallback"], first_tasks);

        // Rescue as `prune` does, then take back the two names whose
        // rescued copies should not survive, before the lane goes away.
        store.rescue_state(&first.path.join(".multiverse")).unwrap();
        let project_tasks = repo.0.join(".multiverse/tasks");
        fs::remove_dir_all(project_tasks.join("dropped")).unwrap();
        fs::remove_dir_all(project_tasks.join("fallback")).unwrap();
        git(
            &repo.0,
            &[
                "worktree",
                "remove",
                "--force",
                utf8_path(&first.path).unwrap(),
            ],
            None,
        )
        .unwrap();
        store
            .retirement_candidates_after_removal(&mut listing, &first)
            .unwrap();

        let fresh = store.retirement_candidates().unwrap();
        assert_eq!(listing.candidates, fresh.candidates);
        assert_eq!(listing.lanes, fresh.lanes);
        let second_tasks = second.path.join(".multiverse/tasks");
        assert_eq!(listing.candidates["shared"], project_tasks);
        assert_eq!(listing.candidates["rescued"], project_tasks);
        assert_eq!(listing.candidates["fallback"], second_tasks);
        assert_eq!(listing.candidates["later"], second_tasks);
        assert!(!listing.candidates.contains_key("dropped"));
    }

    /// Card `20261117-b-18fd71` item 2: `prune_with_ignored` now fetches
    /// the routing log's task records and the retirement-candidate
    /// listing once per call via [`Worktrees::task_records`]/
    /// [`Worktrees::retirement_candidates`], not once per lane. Four lanes
    /// shaped to hit every branch that reads either input — missing
    /// status, a log-recovered terminal outcome, an unmerged branch with
    /// no archive authority, and an unmerged branch an assessment did
    /// authorize — must still each reach their own, independent decision
    /// from the one shared scan, in the same single `prune` call.
    #[test]
    fn prune_shares_one_ledger_scan_and_candidate_listing_across_differently_shaped_lanes() {
        let repo = TempRepo::new();
        let store = repo.store();

        let missing = store.create("missing", "HEAD").unwrap();

        let recorded = store.create("recorded", "HEAD").unwrap();

        let noauth = store.create("noauth", "HEAD").unwrap();
        fs::write(noauth.path.join("README.md"), "noauth unique\n").unwrap();
        git(&noauth.path, &["commit", "-am", "noauth unique"], None).unwrap();
        let noauth_dir = repo.0.join(".multiverse/tasks/noauth");
        fs::create_dir_all(&noauth_dir).unwrap();
        fs::write(noauth_dir.join("status"), "done\n").unwrap();
        fs::write(noauth_dir.join("result.md"), "noauth result\n").unwrap();

        let archive = store.create("archive", "HEAD").unwrap();
        fs::write(archive.path.join("README.md"), "archive unique\n").unwrap();
        git(&archive.path, &["commit", "-am", "archive unique"], None).unwrap();
        let archive_dir = repo.0.join(".multiverse/tasks/archive");
        fs::create_dir_all(&archive_dir).unwrap();
        fs::write(archive_dir.join("status"), "done\n").unwrap();
        fs::write(archive_dir.join("result.md"), "archive result\n").unwrap();
        let archive_tip = store.tip("archive").unwrap();

        let assessment_dir = repo.0.join(".multiverse/tasks/assess");
        fs::create_dir_all(&assessment_dir).unwrap();
        fs::write(assessment_dir.join("result.md"), "assessed\n").unwrap();
        fs::write(assessment_dir.join("status"), "done\n").unwrap();
        fs::write(
            assessment_dir.join("retire"),
            format!("archive {archive_tip}\n"),
        )
        .unwrap();
        let later = SystemTime::now() + Duration::from_secs(10);
        File::options()
            .write(true)
            .open(assessment_dir.join("retire"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(later))
            .unwrap();

        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=recorded\tstatus=done\n\
             2026-11-01T00:00:00+00:00\tevent=dispatch\ttask=assess\trole=oracle\n\
             2026-11-01T00:05:00+00:00\tevent=result\ttask=assess\tstatus=done\n",
        )
        .unwrap();

        let outcomes = store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        assert_eq!(outcomes.len(), 4, "{outcomes:?}");
        let by_task: BTreeMap<&str, &PruneOutcome> = outcomes
            .iter()
            .map(|outcome| (outcome_task(outcome), outcome))
            .collect();
        assert!(
            matches!(by_task["missing"], PruneOutcome::Kept { reason, .. } if reason.contains("missing terminal status")),
            "{:?}",
            by_task["missing"]
        );
        assert!(
            matches!(
                by_task["recorded"],
                PruneOutcome::WouldRemove {
                    branch_refusal: None,
                    ..
                }
            ),
            "{:?}",
            by_task["recorded"]
        );
        assert!(
            matches!(by_task["noauth"], PruneOutcome::Kept { reason, .. } if reason.contains("not merged")),
            "{:?}",
            by_task["noauth"]
        );
        assert!(
            matches!(by_task["archive"], PruneOutcome::WouldArchive { .. }),
            "{:?}",
            by_task["archive"]
        );
        for lane in [&missing, &recorded, &noauth, &archive] {
            assert!(lane.path.exists(), "dry run must not remove {}", lane.task);
        }
    }

    /// `critic-engine-state.md` finding 3: `record_prune` used to be a
    /// no-op, so a lane with only a terminal status *file* and no routing
    /// log `event=result` was pruned with the ledger never learning the
    /// dispatch ended. This exercises the replacement directly, matching
    /// Python's `record_prune_outcome` idempotence: an occupant missing a
    /// recorded outcome gets one appended; one that already has one is
    /// left untouched.
    #[test]
    fn record_prune_outcomes_appends_a_terminal_result_for_an_occupant_missing_one() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let local = lane.path.join(".multiverse/tasks/owner");
        fs::create_dir_all(&local).unwrap();
        fs::write(local.join("status"), "done\n").unwrap();
        fs::write(local.join("result.md"), "result\n").unwrap();

        assert!(!has_terminal_outcome(&repo.0, "owner"));
        record_prune_outcomes(&repo.0, &lane, &store.task_records()).unwrap();
        assert!(has_terminal_outcome(&repo.0, "owner"));
        let log = fs::read_to_string(repo.0.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("event=result\ttask=owner\tstatus=done\tstate=reconciled"),
            "expected a reconciled result line, got: {log:?}"
        );

        // Idempotent: an occupant that already has a recorded outcome is
        // left alone, not appended a second time.
        record_prune_outcomes(&repo.0, &lane, &store.task_records()).unwrap();
        let log_again = fs::read_to_string(repo.0.join(".multiverse/routing.log")).unwrap();
        assert_eq!(
            log, log_again,
            "a second call must not duplicate the record"
        );
    }

    /// `rereview-engine.md` "prune outcome recording can partially mutate
    /// the ledger before refusing": Python's `record_prune_outcome`
    /// validates every occupant before appending any of them
    /// (`worktrees.py:3346-3349` then `:3351-3360`). A two-occupant lane
    /// where the first occupant is terminal-but-unrecorded and the second
    /// has no terminal status must refuse with *no* routing-log mutation
    /// at all, not a log entry for the first occupant followed by a
    /// refusal on the second.
    #[test]
    fn record_prune_outcomes_appends_nothing_when_any_occupant_is_unrecordable() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let tasks = lane.path.join(".multiverse/tasks");
        let first = tasks.join("owner");
        fs::create_dir_all(&first).unwrap();
        fs::write(first.join("status"), "done\n").unwrap();
        fs::write(first.join("result.md"), "result\n").unwrap();
        fs::create_dir_all(tasks.join("second")).unwrap();

        let err = record_prune_outcomes(&repo.0, &lane, &store.task_records()).unwrap_err();
        assert!(
            err.to_string().contains("no terminal status available"),
            "{err}"
        );
        assert!(
            !repo.0.join(".multiverse/routing.log").exists(),
            "a refused occupant must leave no other occupant's outcome recorded either"
        );
    }

    #[test]
    fn record_prune_outcomes_refuses_when_no_terminal_status_is_available() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let err = record_prune_outcomes(&repo.0, &lane, &store.task_records()).unwrap_err();
        assert!(
            err.to_string().contains("no terminal status available"),
            "{err}"
        );
        assert!(
            !repo.0.join(".multiverse/routing.log").exists(),
            "a refused occupant must not get a partial record"
        );
    }

    /// Card `20261219-b-70848d`: [`TaskLedger`]'s one-pass answers must be
    /// exactly the per-task scans they replace, for every ordering of
    /// dispatch and result records — a re-dispatch after a terminal result
    /// unsettles the task, a non-terminal result after one does not, and a
    /// damaged line is skipped by both.
    #[test]
    fn task_ledger_answers_match_a_per_task_scan() {
        let repo = TempRepo::new();
        let when = "2026-12-19T00:00:00+00:00";
        let lines = [
            "event=dispatch\ttask=finished",
            "event=result\ttask=finished\tstatus=done",
            "event=result\ttask=redispatched\tstatus=failed",
            "event=dispatch\ttask=redispatched",
            "event=dispatch\ttask=running",
            "event=result\ttask=running\tstatus=working",
            "event=result\ttask=settled\tstatus=blocked",
            "event=result\ttask=settled\tstatus=working",
            "event=started\ttask=started-only\tpane=p1",
            "event=dispatch\ttask=adopted",
            "event=result\ttask=adopted\tstatus=failed\tstate=failed-to-start",
            "event=started\ttask=adopted\tpane=p2",
            "event=dispatch\ttask=adopted-done",
            "event=result\ttask=adopted-done\tstatus=failed\tstate=failed-to-start",
            "event=started\ttask=adopted-done\tpane=p3",
            "event=result\ttask=adopted-done\tstatus=done\tstate=reconciled",
            "event=dispatch\ttask=failed-start",
            "event=started\ttask=failed-start\tpane=p4",
            "event=result\ttask=failed-start\tstatus=failed\tstate=failed-to-start",
            "event=result\ttask=otherwise-failed\tstatus=failed\tstate=lease-expired",
            "event=started\ttask=otherwise-failed\tpane=p5",
            "v=1\tseq=9\tevent=dispatch\ttask=damaged",
        ];
        let log: String = lines
            .iter()
            .map(|line| format!("{when}\t{line}\n"))
            .collect();
        fs::create_dir_all(repo.0.join(".multiverse")).unwrap();
        fs::write(repo.0.join(".multiverse/routing.log"), log).unwrap();
        let store = repo.store();
        let ledger = store.task_ledger();
        let expected_terminal = [
            ("finished", true),
            ("redispatched", false),
            ("running", false),
            ("settled", true),
            ("started-only", false),
            ("adopted", false),
            ("adopted-done", true),
            ("failed-start", true),
            ("otherwise-failed", true),
            ("damaged", false),
            ("absent", false),
        ];
        for (task, terminal) in expected_terminal {
            assert_eq!(
                has_terminal_outcome_in(&ledger.records, task),
                terminal,
                "{task}"
            );
            assert_eq!(ledger.has_terminal_outcome(task), terminal, "{task}");
            let dispatched = ledger.records.iter().any(|record| {
                record.parse().is_ok_and(|parsed| {
                    parsed.event() == "dispatch"
                        && parsed.fields.get("task").map(String::as_str) == Some(task)
                })
            });
            assert_eq!(ledger.has_dispatch_record(task), dispatched, "{task}");
        }
        assert!(ledger.has_dispatch_record("finished"));
        assert!(!ledger.has_dispatch_record("settled"));

        // The other two folds reopen an adopted lane the same way.
        let outcomes = recorded_task_outcomes_in(&ledger.records);
        let pruned = deep_prune_records(&repo.0);
        for (task, status) in [
            ("adopted", None),
            ("adopted-done", Some("done")),
            ("failed-start", Some("failed")),
            ("otherwise-failed", Some("failed")),
        ] {
            assert_eq!(outcomes[task].result_status.as_deref(), status, "{task}");
            assert_eq!(pruned[task].status, status.unwrap_or_default(), "{task}");
        }
    }

    /// Card `20261219-b-70848d`: a warm [`RoutingLogMemo`] must answer what
    /// a fresh read would — an append between two reads is seen by the
    /// second — and must still raise [`read_regular`]'s own refusals,
    /// since only the read and decode are skipped, never the guarded open.
    #[test]
    fn routing_log_memo_sees_appends_and_keeps_the_guarded_open() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let log = repo.0.join(".multiverse/routing.log");
        fs::write(
            &log,
            format!(
                "2026-12-19T00:00:00+00:00\tevent=dispatch\ttask=first\tbranch={}\n",
                lane.branch
            ),
        )
        .unwrap();
        let routing = RoutingLogMemo::default();
        assert_eq!(
            occupant_tasks_in(&repo.0, &lane, &routing).unwrap(),
            ["first", "owner"]
        );
        assert_eq!(dispatch_pane_in(&repo.0, "first", &routing).unwrap(), None);

        let mut file = OpenOptions::new().append(true).open(&log).unwrap();
        write!(
            file,
            "2026-12-19T00:00:01+00:00\tevent=dispatch\ttask=second\tbranch={}\n\
             2026-12-19T00:00:02+00:00\tevent=started\ttask=first\tpane=p7\n",
            lane.branch
        )
        .unwrap();
        drop(file);
        assert_eq!(
            occupant_tasks_in(&repo.0, &lane, &routing).unwrap(),
            occupant_tasks(&repo.0, &lane).unwrap()
        );
        assert_eq!(
            occupant_tasks_in(&repo.0, &lane, &routing).unwrap(),
            ["first", "owner", "second"]
        );
        assert_eq!(
            dispatch_pane_in(&repo.0, "first", &routing).unwrap(),
            Some("p7".into())
        );

        let real = repo.0.join(".multiverse/routing.real");
        fs::rename(&log, &real).unwrap();
        std::os::unix::fs::symlink(&real, &log).unwrap();
        let err = occupant_tasks_in(&repo.0, &lane, &routing).unwrap_err();
        assert_eq!(
            err.to_string(),
            occupant_tasks(&repo.0, &lane).unwrap_err().to_string()
        );
    }

    /// A routing log of `count` dispatch/started pairs, numbered from
    /// `first`, each line well under [`ROUTING_LOG_SAMPLE`] so a few
    /// hundred of them span both samples and the bytes between.
    fn routing_lines(first: usize, count: usize) -> String {
        (first..first + count)
            .map(|i| {
                format!(
                    "2026-12-19T00:00:00+00:00\tevent=dispatch\ttask=t{i}\tbranch=multiverse/b{}\n\
                     2026-12-19T00:00:00+00:00\tevent=started\ttask=t{}\tpane=p{i}\n",
                    i % 7,
                    i % 11
                )
            })
            .collect()
    }

    /// Card `20261219-b-6daca5`: `routing`'s facts for `project`'s log as
    /// it is now must equal one fresh decode of the log's current bytes,
    /// and reading them must have cost `full_decodes` whole-log decodes in
    /// all — so a test can tell a tail decode from a full one.
    fn assert_memo_is_fresh(project: &Path, routing: &RoutingLogMemo, full_decodes: usize) {
        let fresh = RoutingLogFacts::decode(
            &fs::read_to_string(project.join(".multiverse/routing.log")).unwrap(),
        );
        routing
            .read(project, |facts| assert_eq!(facts, &fresh))
            .unwrap()
            .unwrap();
        assert_eq!(
            routing
                .full_decodes
                .load(std::sync::atomic::Ordering::Relaxed),
            full_decodes
        );
    }

    fn append_bytes(log: &Path, bytes: &[u8]) {
        let mut file = OpenOptions::new().append(true).open(log).unwrap();
        file.write_all(bytes).unwrap();
    }

    /// Card `20261219-b-6daca5`: an append — from this process, through
    /// `ProjectLog`, or from a second process entirely — is read and
    /// decoded on its own, never the whole log again, and the facts are
    /// still exactly a fresh decode's. Covers a log that starts shorter
    /// than one sample, so the head sample has to grow with the appends.
    #[test]
    fn routing_log_memo_decodes_only_the_appended_tail() {
        let repo = TempRepo::new();
        let log = repo.0.join(".multiverse/routing.log");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, routing_lines(0, 1)).unwrap();
        let routing = RoutingLogMemo::default();
        assert_memo_is_fresh(&repo.0, &routing, 1);
        assert_memo_is_fresh(&repo.0, &routing, 1);

        append_bytes(&log, routing_lines(1, 200).as_bytes());
        assert_memo_is_fresh(&repo.0, &routing, 1);
        {
            let decoded = routing.decoded.lock().unwrap();
            let decoded = decoded.as_ref().unwrap();
            let bytes = fs::read(&log).unwrap();
            assert!(bytes.len() > 2 * ROUTING_LOG_SAMPLE);
            assert_eq!(decoded.len, bytes.len() as u64);
            assert_eq!(decoded.head, bytes[..ROUTING_LOG_SAMPLE]);
            assert_eq!(decoded.tail, bytes[bytes.len() - ROUTING_LOG_SAMPLE..]);
        }

        crate::log::ProjectLog::new(&repo.0)
            .append("2026-12-19T00:00:01+00:00\tevent=started\ttask=t3\tpane=from-project-log")
            .unwrap();
        assert_memo_is_fresh(&repo.0, &routing, 1);

        // A second writer: another process appending with its own fd.
        let status = Command::new("sh")
            .args(["-c", "printf '%s\\n' \"$1\" >> \"$2\"", "sh"])
            .arg("2026-12-19T00:00:02+00:00\tevent=dispatch\ttask=second\tbranch=multiverse/b1")
            .arg(&log)
            .status()
            .unwrap();
        assert!(status.success());
        assert_memo_is_fresh(&repo.0, &routing, 1);
    }

    /// Card `20261219-b-6daca5`: anything other than a plain append —
    /// truncation, a rolled-back batch rewritten by a longer one, a
    /// same-size rewrite, a changed head under growth, a replacement file
    /// (a new inode) — decodes the whole log afresh, and an appended tail
    /// that is not UTF-8 raises exactly a fresh read's error.
    #[test]
    fn routing_log_memo_decodes_afresh_unless_the_log_only_grew() {
        let repo = TempRepo::new();
        let log = repo.0.join(".multiverse/routing.log");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, routing_lines(0, 200)).unwrap();
        let routing = RoutingLogMemo::default();
        assert_memo_is_fresh(&repo.0, &routing, 1);

        // Truncate to a line boundary.
        let last_line = routing_lines(199, 1);
        let kept = fs::metadata(&log).unwrap().len() - last_line.len() as u64;
        OpenOptions::new()
            .write(true)
            .open(&log)
            .unwrap()
            .set_len(kept)
            .unwrap();
        assert_memo_is_fresh(&repo.0, &routing, 2);

        // A batch rolled back (truncated away) and replaced by a longer
        // one: same inode, the file grew, but the decoded tail changed.
        append_bytes(&log, routing_lines(500, 1).as_bytes());
        assert_memo_is_fresh(&repo.0, &routing, 2);
        OpenOptions::new()
            .write(true)
            .open(&log)
            .unwrap()
            .set_len(kept)
            .unwrap();
        append_bytes(&log, routing_lines(9_000, 2).as_bytes());
        assert_memo_is_fresh(&repo.0, &routing, 3);

        // Same-size rewrite in place: only the times change.
        let mut bytes = fs::read(&log).unwrap();
        let at = bytes.len() / 2;
        bytes[at..at + 4].copy_from_slice(b"XXXX");
        fs::write(&log, &bytes).unwrap();
        assert_memo_is_fresh(&repo.0, &routing, 4);

        // An edit inside the head sample, then an append.
        let file = OpenOptions::new().write(true).open(&log).unwrap();
        std::os::unix::fs::FileExt::write_all_at(&file, b"task=zz", 50).unwrap();
        drop(file);
        append_bytes(&log, routing_lines(600, 1).as_bytes());
        assert_memo_is_fresh(&repo.0, &routing, 5);

        // Replaced by a new file holding the same bytes plus more: a
        // different inode is never trusted as the same log.
        let mut bytes = fs::read(&log).unwrap();
        bytes.extend_from_slice(routing_lines(700, 1).as_bytes());
        let replacement = repo.0.join(".multiverse/routing.next");
        fs::write(&replacement, &bytes).unwrap();
        fs::rename(&replacement, &log).unwrap();
        assert_memo_is_fresh(&repo.0, &routing, 6);

        // Invalid UTF-8 appended: the same error a fresh read raises.
        append_bytes(&log, b"\xff\xfe\n");
        let error = routing.read(&repo.0, |_| ()).unwrap_err();
        let fresh = RoutingLogMemo::default().read(&repo.0, |_| ()).unwrap_err();
        assert_eq!(error.to_string(), fresh.to_string());
    }

    /// Card `20261219-b-6daca5`: a torn tail — an append still in flight,
    /// or one a crashed writer left without its newline — is decoded as a
    /// fresh read would (as a final line), and the next read after it is a
    /// whole-log decode, whether the line was then completed in place or
    /// `ProjectLog::append`'s own torn-tail recovery truncated it away
    /// before appending. A fragment that appeared and was recovered
    /// between two reads never touched the decoded prefix, so that one is
    /// still a tail decode.
    #[test]
    fn routing_log_memo_never_extends_a_torn_tail() {
        let repo = TempRepo::new();
        let log = repo.0.join(".multiverse/routing.log");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, routing_lines(0, 100)).unwrap();
        let routing = RoutingLogMemo::default();
        assert_memo_is_fresh(&repo.0, &routing, 1);

        append_bytes(
            &log,
            b"2026-12-19T00:00:03+00:00\tevent=dispatch\ttask=torn\tbranch=multiverse/b",
        );
        assert_memo_is_fresh(&repo.0, &routing, 1);
        // Completed in place: `branch=multiverse/b` was a fragment.
        append_bytes(&log, b"2\n");
        assert_memo_is_fresh(&repo.0, &routing, 2);

        append_bytes(
            &log,
            b"2026-12-19T00:00:04+00:00\tevent=started\ttask=torn\tpane=frag",
        );
        assert_memo_is_fresh(&repo.0, &routing, 2);
        crate::log::ProjectLog::new(&repo.0)
            .append("2026-12-19T00:00:05+00:00\tevent=started\ttask=torn\tpane=recovered")
            .unwrap();
        assert_memo_is_fresh(&repo.0, &routing, 3);

        // Torn and recovered entirely between two reads.
        append_bytes(
            &log,
            b"2026-12-19T00:00:06+00:00\tevent=dispatch\ttask=gone",
        );
        crate::log::ProjectLog::new(&repo.0)
            .append("2026-12-19T00:00:07+00:00\tevent=started\ttask=torn\tpane=after")
            .unwrap();
        assert_memo_is_fresh(&repo.0, &routing, 3);
    }

    /// Card `20261219-b-6daca5`: during a prune pass `HerdrLaneObserver`
    /// reads the routing log through the pass's [`TaskLedger`] memo
    /// (`check_in`), so the pass decodes the log once, not once per memo.
    #[test]
    fn herdr_observer_check_in_reads_through_the_ledger_memo() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-12-19T00:00:00+00:00\tevent=dispatch\ttask=owner\tbranch={}\n",
                lane.branch
            ),
        )
        .unwrap();
        let ledger = store.task_ledger();
        let mut observer =
            HerdrLaneObserver::with_herdr_binary(&repo.0, "/nonexistent/fake-herdr-unused");
        observer.check_in(&lane, false, &ledger).unwrap();
        occupant_tasks_in(&repo.0, &lane, &ledger.routing).unwrap();
        let decodes =
            |memo: &RoutingLogMemo| memo.full_decodes.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(decodes(&ledger.routing), 1);
        assert_eq!(decodes(&observer.routing), 0);
        observer.check(&lane, false).unwrap();
        assert_eq!(decodes(&observer.routing), 1);
    }

    /// `prune_with_ignored` fetches `task_records` once per call and now
    /// hands that same slice to every lane's `observer.record_prune`
    /// (card `20261117-b-c9349a`), instead of `record_prune_outcomes`
    /// re-scanning the ledger per occupant. A real (non-dry-run) prune over
    /// several lanes in one call must still record exactly the same
    /// outcomes the old per-task scan did: leave an already-recorded
    /// occupant's single result line untouched, and append exactly one for
    /// an occupant that only has a terminal status file.
    #[test]
    fn real_prune_over_several_lanes_records_the_same_outcomes_as_a_per_task_scan() {
        let repo = TempRepo::new();
        let store = repo.store();

        let already_recorded = store.create("already-recorded", "HEAD").unwrap();
        let needs_recording = store.create("needs-recording", "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            "2026-11-01T00:00:00+00:00\tevent=result\ttask=already-recorded\tstatus=done\n",
        )
        .unwrap();
        let local = needs_recording
            .path
            .join(".multiverse/tasks/needs-recording");
        fs::create_dir_all(&local).unwrap();
        fs::write(local.join("status"), "done\n").unwrap();
        fs::write(local.join("result.md"), "result\n").unwrap();

        let before = fs::read_to_string(repo.0.join(".multiverse/routing.log")).unwrap();
        let mut observer =
            HerdrLaneObserver::with_herdr_binary(&repo.0, "/nonexistent/fake-herdr-unused");
        let outcomes = store.prune(&mut observer, true, false, &[]).unwrap();
        assert_eq!(outcomes.len(), 2);
        for outcome in &outcomes {
            assert!(
                matches!(outcome, PruneOutcome::Removed { .. }),
                "{outcome:?}"
            );
        }
        assert!(!already_recorded.path.exists());
        assert!(!needs_recording.path.exists());

        let after = fs::read_to_string(repo.0.join(".multiverse/routing.log")).unwrap();
        assert!(
            after.starts_with(&before),
            "an occupant that already had a recorded outcome must keep its exact existing line"
        );
        let appended = &after[before.len()..];
        assert_eq!(
            appended.matches("task=needs-recording").count(),
            1,
            "the unrecorded occupant must get exactly one appended result line: {appended:?}"
        );
        assert_eq!(
            after.matches("task=already-recorded").count(),
            1,
            "the already-recorded occupant's outcome must not be duplicated: {after:?}"
        );
    }

    /// Card `20261219-b-5f2825`: a merged lane whose only outcome is its
    /// terminal status *file* is removed, gets its `event=result` recorded
    /// by `record_prune_in`, and has its branch reclaimed in the same pass.
    /// The pass's [`TaskLedger`] is read before that append; before this
    /// card the branch check after removal asked that pre-append ledger,
    /// found no recorded outcome, and kept the branch with "no recorded
    /// outcome for <task>" (commits `c86dc9b`/`277eff2` had replaced a
    /// fresh read of the log that saw the append).
    #[test]
    fn prune_reclaims_the_branch_of_a_lane_whose_outcome_it_just_recorded() {
        let repo = TempRepo::new();
        let store = repo.store();
        let task = "20261219-builder-5f2825";
        let lane = store.create(task, "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-12-19T00:00:00+00:00\tevent=dispatch\ttask={task}\trole=builder\tbranch={}\n",
                lane.branch
            ),
        )
        .unwrap();
        let local = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&local).unwrap();
        fs::write(local.join("status"), "done\n").unwrap();
        fs::write(local.join("result.md"), "result\n").unwrap();
        assert!(!has_terminal_outcome(&repo.0, task));

        let mut observer =
            HerdrLaneObserver::with_herdr_binary(&repo.0, "/nonexistent/fake-herdr-unused");
        let outcomes = store.prune(&mut observer, false, false, &[]).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(
            matches!(
                &outcomes[0],
                PruneOutcome::Removed { task: removed, branch_refusal: None, .. }
                    if removed == task
            ),
            "{:?}",
            outcomes[0]
        );
        assert!(!lane.path.exists());
        assert!(has_terminal_outcome(&repo.0, task));
        assert!(!store.branch_exists(task).unwrap());
    }

    /// Card `20261219-b-5f2825`, archive side: an assessment lane removed
    /// earlier in a pass, whose `done` this pass recorded from its status
    /// file, authorizes a later lane's archive through its `retire`
    /// sidecar — as a fresh read of the log would, and did before commit
    /// `c86dc9b` shared one pass-start `recorded_outcomes`.
    #[test]
    fn prune_archive_authority_sees_an_assessment_outcome_recorded_earlier_in_the_pass() {
        let repo = TempRepo::new();
        let store = repo.store();
        let scout = store.create("20261101-scout-aaaaaa", "HEAD").unwrap();
        let builder = store.create("20261102-builder-bbbbbb", "HEAD").unwrap();
        fs::write(builder.path.join("feature"), "unique\n").unwrap();
        git(&builder.path, &["add", "feature"], None).unwrap();
        git(&builder.path, &["commit", "-m", "unique feature"], None).unwrap();
        let tip = store.tip(&builder.task).unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-12-19T00:00:00+00:00\tevent=dispatch\ttask={}\trole=scout\tbranch={}\n\
                 2026-12-19T00:00:01+00:00\tevent=dispatch\ttask={}\trole=builder\tbranch={}\n",
                scout.task, scout.branch, builder.task, builder.branch
            ),
        )
        .unwrap();
        for (task, status) in [(&scout.task, "done\n"), (&builder.task, "done\n")] {
            let dir = repo.0.join(".multiverse/tasks").join(task);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("status"), status).unwrap();
            fs::write(dir.join("result.md"), "result\n").unwrap();
        }
        let retire = repo
            .0
            .join(".multiverse/tasks")
            .join(&scout.task)
            .join("retire");
        fs::write(&retire, format!("{} {tip}\n", builder.task)).unwrap();
        File::options()
            .write(true)
            .open(&retire)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(10)),
            )
            .unwrap();
        // The scout's `done` is only a status file so far: nothing
        // authorizes the builder's archive before the pass records it.
        assert!(!store.retirement_authorized(&builder.task, &tip).unwrap());

        let mut observer =
            HerdrLaneObserver::with_herdr_binary(&repo.0, "/nonexistent/fake-herdr-unused");
        let outcomes = store.prune(&mut observer, false, false, &[]).unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(
            matches!(
                &outcomes[0],
                PruneOutcome::Removed { task, branch_refusal: None, .. } if task == &scout.task
            ),
            "{:?}",
            outcomes[0]
        );
        assert!(
            matches!(
                &outcomes[1],
                PruneOutcome::Archived { task, tip: archived, .. }
                    if task == &builder.task && archived == &tip
            ),
            "{:?}",
            outcomes[1]
        );
        assert!(!scout.path.exists());
        assert!(!builder.path.exists());
        assert!(!store.branch_exists(&scout.task).unwrap());
        assert!(!store.branch_exists(&builder.task).unwrap());
    }

    #[test]
    fn assessment_retirement_requires_done_other_assessment_and_exact_tip() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-builder-abcdef", "HEAD").unwrap();
        fs::write(lane.path.join("feature"), "unique\n").unwrap();
        git(&lane.path, &["add", "feature"], None).unwrap();
        git(&lane.path, &["commit", "-m", "unique feature"], None).unwrap();
        let tip = store.tip(&lane.task).unwrap();
        let assessment_id = "20261102-oracle-123456";
        let assessment = repo.0.join(".multiverse/tasks").join(assessment_id);
        fs::create_dir_all(&assessment).unwrap();
        fs::write(assessment.join("result.md"), "assessed\n").unwrap();
        fs::write(assessment.join("status"), "blocked\n").unwrap();
        fs::write(assessment.join("retire"), format!("{} {tip}\n", lane.task)).unwrap();
        let later = SystemTime::now() + Duration::from_secs(10);
        File::options()
            .write(true)
            .open(assessment.join("retire"))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(later))
            .unwrap();
        assert!(!store.retirement_authorized(&lane.task, &tip).unwrap());

        // The on-disk status file alone — even `done` — must never
        // authorize archival without a matching `event=result` record in
        // `routing.log`; an unrecorded `done` is not a logged outcome
        // (`critic-history-compat.md` finding 8).
        fs::write(assessment.join("status"), "done\n").unwrap();
        assert!(!store.retirement_authorized(&lane.task, &tip).unwrap());

        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T10:00:00+00:00\tevent=dispatch\ttask={assessment_id}\trole=oracle\n\
                 2026-11-02T10:05:00+00:00\tevent=result\ttask={assessment_id}\tstatus=done\n"
            ),
        )
        .unwrap();
        assert!(store.retirement_authorized(&lane.task, &tip).unwrap());
        assert!(!store
            .retirement_authorized(&lane.task, &"0".repeat(40))
            .unwrap_or(false));
        assert!(matches!(
            &store.prune(&mut Observer::idle(), true, true, &[]).unwrap()[0],
            PruneOutcome::WouldArchive { .. }
        ));
        assert!(
            matches!(&store.prune(&mut Observer::idle(), true, false, &[]).unwrap()[0], PruneOutcome::Archived { tip: actual, .. } if actual == &tip)
        );
        assert!(!lane.path.exists());
        assert_eq!(store.archived().unwrap(), vec![(lane.task, tip)]);
    }

    #[test]
    fn a_logged_dispatch_under_a_task_id_whose_spelling_lies_is_still_authoritative() {
        // The authorizing role must come from the log's own `dispatch`
        // record, never a `split('-').nth(1)` guess at the task id — a
        // `builder`-dispatched task id spelled `explorer` in its id string
        // must not authorize, and a genuinely scout/seer-dispatched task
        // whose id does not literally contain that word still should.
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("20261101-builder-abcdef", "HEAD").unwrap();
        fs::write(lane.path.join("feature"), "unique\n").unwrap();
        git(&lane.path, &["add", "feature"], None).unwrap();
        git(&lane.path, &["commit", "-m", "unique feature"], None).unwrap();
        let tip = store.tip(&lane.task).unwrap();

        let misleadingly_named = "20261102-explorer-abcdef";
        let assessment = repo.0.join(".multiverse/tasks").join(misleadingly_named);
        fs::create_dir_all(&assessment).unwrap();
        fs::write(assessment.join("result.md"), "assessed\n").unwrap();
        fs::write(assessment.join("status"), "done\n").unwrap();
        fs::write(assessment.join("retire"), format!("{} {tip}\n", lane.task)).unwrap();
        File::options()
            .write(true)
            .open(assessment.join("retire"))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new().set_modified(SystemTime::now() + Duration::from_secs(10)),
            )
            .unwrap();
        // The id string says "explorer", but the log says this was a
        // builder dispatch (e.g. a reused/legacy-named id) — must not
        // authorize on the id's spelling alone.
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-11-02T10:00:00+00:00\tevent=dispatch\ttask={misleadingly_named}\trole=builder\n\
                 2026-11-02T10:05:00+00:00\tevent=result\ttask={misleadingly_named}\tstatus=done\n"
            ),
        )
        .unwrap();
        assert!(!store.retirement_authorized(&lane.task, &tip).unwrap());
    }

    #[test]
    fn ordinary_prune_refuses_committed_task_artifacts() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        fs::create_dir_all(lane.path.join(".multiverse/tasks/owner")).unwrap();
        fs::write(lane.path.join(".multiverse/tasks/owner/status"), "failed\n").unwrap();
        git(
            &lane.path,
            &["add", "-f", ".multiverse/tasks/owner/status"],
            None,
        )
        .unwrap();
        git(
            &lane.path,
            &["commit", "-m", "historical committed state fixture"],
            None,
        )
        .unwrap();
        git(&repo.0, &["merge", "--ff-only", &lane.branch], None).unwrap();
        assert!(
            matches!(&store.prune(&mut Observer::idle(), true, false, &[]).unwrap()[0], PruneOutcome::Kept { reason, .. } if reason.contains("committed task state"))
        );
    }

    #[test]
    fn detected_late_write_restores_checkout_and_state() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("owner", "HEAD").unwrap();
        let state = lane.path.join(".multiverse");
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("note"), "before").unwrap();
        let before = snapshot_state(&state).unwrap();
        let retained = store
            .remove_lane(&lane, false, false, false, &[])
            .unwrap()
            .unwrap();
        fs::write(retained.join("note"), "late content").unwrap();
        assert!(store
            .restore_if_changed(&lane, &retained, &before)
            .unwrap_err()
            .to_string()
            .contains("restored"));
        assert_eq!(
            fs::read_to_string(lane.path.join(".multiverse/note")).unwrap(),
            "late content"
        );
        store.registered(&lane).unwrap();
    }

    #[test]
    fn archive_uses_patch_evidence_and_restore_keeps_archive() {
        let repo = TempRepo::new();
        let store = repo.store();
        let branch = "multiverse/20261101-fixer-abcdef";
        git(&repo.0, &["checkout", "-b", branch], None).unwrap();
        fs::write(repo.0.join("feature"), "new feature\n").unwrap();
        git(&repo.0, &["add", "feature"], None).unwrap();
        git(&repo.0, &["commit", "-m", "lane feature"], None).unwrap();
        let tip = store.tip("20261101-fixer-abcdef").unwrap();
        git(&repo.0, &["checkout", "main"], None).unwrap();
        assert!(store.archive("20261101-fixer-abcdef").is_err());
        fs::write(repo.0.join("unrelated"), "other\n").unwrap();
        git(&repo.0, &["add", "unrelated"], None).unwrap();
        git(&repo.0, &["commit", "-m", "other work"], None).unwrap();
        git(&repo.0, &["cherry-pick", &tip], None).unwrap();
        assert!(!ancestor(&repo.0, &tip).unwrap());
        assert!(store.reclaim("20261101-fixer-abcdef").is_err());
        assert_eq!(store.archive("20261101-fixer-abcdef").unwrap(), tip);
        assert!(store.tip("20261101-fixer-abcdef").is_err());
        assert_eq!(store.restore("20261101-fixer-abcdef").unwrap(), tip);
        assert_eq!(
            store.archived().unwrap(),
            vec![("20261101-fixer-abcdef".into(), tip)]
        );
        assert!(store.restore("20261101-fixer-abcdef").is_err());
        assert!(store
            .restore("unknown")
            .unwrap_err()
            .to_string()
            .contains("refs/multiverse/archive/unknown"));
    }

    #[test]
    fn restore_explains_resurrected_branch_divergence_without_overwriting_refs() {
        let repo = TempRepo::new();
        let store = repo.store();
        let archive = "refs/multiverse/archive/resurrected";
        git(&repo.0, &["update-ref", archive, "HEAD"], None).unwrap();
        let tip = git(&repo.0, &["rev-parse", archive], None).unwrap();
        let tip = tip.trim();
        let root = git(
            &repo.0,
            &["commit-tree", "HEAD^{tree}", "-m", "resurrected root"],
            None,
        )
        .unwrap();
        let root = root.trim();
        git(
            &repo.0,
            &["update-ref", "refs/heads/multiverse/resurrected", root],
            None,
        )
        .unwrap();
        let refusal = store.restore("resurrected").unwrap_err().to_string();
        assert!(
            refusal.contains("already exists but does NOT contain the archived commit"),
            "{refusal}"
        );
        assert!(refusal.contains(&tip[..12]), "{refusal}");
        assert!(
            refusal.contains("recreated at an unrelated root"),
            "{refusal}"
        );
        assert!(refusal.contains(archive), "{refusal}");
        assert_eq!(store.tip("resurrected").unwrap(), root);
        assert_eq!(
            git(&repo.0, &["rev-parse", archive], None).unwrap().trim(),
            tip
        );
        assert_eq!(
            git(
                &repo.0,
                &["rev-list", "--count", "multiverse/resurrected"],
                None
            )
            .unwrap()
            .trim(),
            "1"
        );
        git(
            &repo.0,
            &["update-ref", "refs/heads/multiverse/resurrected", tip, root],
            None,
        )
        .unwrap();
        assert_eq!(
            store.restore("resurrected").unwrap_err().to_string(),
            "multiverse/resurrected already exists"
        );
        git(&repo.0, &["branch", "multiverse/unarchived"], None).unwrap();
        assert_eq!(
            store.restore("unarchived").unwrap_err().to_string(),
            "multiverse/unarchived already exists"
        );
        assert_eq!(
            store.restore("unknown").unwrap_err().to_string(),
            "no archive ref for unknown (refs/multiverse/archive/unknown)"
        );
    }

    #[test]
    fn orphan_archive_preserves_existing_archives_and_pending_race_tips() {
        let repo = TempRepo::new();
        let store = repo.store();
        let first = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let first = first.trim();
        git(
            &repo.0,
            &["update-ref", "refs/multiverse/archive/reused", first],
            None,
        )
        .unwrap();
        git(&repo.0, &["commit", "--allow-empty", "-m", "second"], None).unwrap();
        let second = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let second = second.trim();
        git(&repo.0, &["branch", "multiverse/reused"], None).unwrap();
        assert!(store
            .archive("reused")
            .unwrap_err()
            .to_string()
            .contains("already holds"));
        assert_eq!(store.tip("reused").unwrap(), second);
        assert_eq!(
            git(
                &repo.0,
                &["rev-parse", "refs/multiverse/archive/reused"],
                None
            )
            .unwrap()
            .trim(),
            first
        );

        git(&repo.0, &["branch", "multiverse/repeated"], None).unwrap();
        git(
            &repo.0,
            &["update-ref", "refs/multiverse/archive/repeated", second],
            None,
        )
        .unwrap();
        assert_eq!(store.archive("repeated").unwrap(), second);

        git(
            &repo.0,
            &[
                "update-ref",
                "refs/multiverse/archive-pending/racing",
                first,
            ],
            None,
        )
        .unwrap();
        git(&repo.0, &["branch", "multiverse/racing", second], None).unwrap();
        assert!(store
            .finish_archive("racing", first, &"0".repeat(first.len()))
            .is_err());
        assert_eq!(store.tip("racing").unwrap(), second);
        assert_eq!(
            git(
                &repo.0,
                &["rev-parse", "refs/multiverse/archive-pending/racing"],
                None
            )
            .unwrap()
            .trim(),
            first
        );
        assert!(!store
            .archived()
            .unwrap()
            .iter()
            .any(|(task, _)| task == "racing"));
    }

    /// `task`'s branch with one unmerged commit, moved to its pending ref
    /// the way an archive that died before finalizing leaves it.
    fn archive_left_pending(repo: &TempRepo, task: &str) -> String {
        let tip = git(
            &repo.0,
            &["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", task],
            None,
        )
        .unwrap();
        let tip = tip.trim().to_owned();
        let pending = format!("refs/multiverse/archive-pending/{task}");
        git(&repo.0, &["update-ref", &pending, &tip], None).unwrap();
        tip
    }

    #[test]
    fn prune_orphans_finishes_an_archive_a_crash_left_pending() {
        let repo = TempRepo::new();
        let store = repo.store();
        let tip = archive_left_pending(&repo, "crashed");
        let pending = "refs/multiverse/archive-pending/crashed";
        let finished = BranchOutcome::Archived {
            task: "crashed".into(),
            tip: tip.clone(),
        };

        let preview = store.prune_orphans(true).unwrap();
        assert_eq!(preview, std::slice::from_ref(&finished));
        assert_eq!(store.ref_commit(pending).unwrap(), Some(tip.clone()));
        assert!(store.archived().unwrap().is_empty());

        let outcomes = store.prune_orphans(false).unwrap();
        assert_eq!(outcomes, std::slice::from_ref(&finished));
        assert_eq!(store.ref_commit(pending).unwrap(), None);
        assert_eq!(
            store.archived().unwrap(),
            vec![("crashed".into(), tip.clone())]
        );
        assert!(!store.branch_exists("crashed").unwrap());
        assert!(store.prune_orphans(false).unwrap().is_empty());
        assert_eq!(store.restore("crashed").unwrap(), tip);
    }

    #[test]
    fn restore_brings_back_a_branch_whose_archive_was_left_pending() {
        let repo = TempRepo::new();
        let store = repo.store();
        let tip = archive_left_pending(&repo, "crashed");
        assert_eq!(store.restore("crashed").unwrap(), tip);
        assert_eq!(store.tip("crashed").unwrap(), tip);
        assert_eq!(
            store
                .ref_commit("refs/multiverse/archive-pending/crashed")
                .unwrap(),
            None
        );
        assert_eq!(store.archived().unwrap(), vec![("crashed".into(), tip)]);
    }

    #[test]
    fn prune_puts_back_a_pending_branch_its_lane_still_has_checked_out() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("raced", "HEAD").unwrap();
        let tip = store.tip("raced").unwrap();
        let pending = "refs/multiverse/archive-pending/raced";
        git(&repo.0, &["update-ref", pending, &tip], None).unwrap();
        git(
            &repo.0,
            &["update-ref", "-d", "refs/heads/multiverse/raced"],
            None,
        )
        .unwrap();
        let mut live = Observer {
            live: true,
            recorded: 0,
        };

        store.prune(&mut live, false, true, &[]).unwrap();
        assert!(!store.branch_exists("raced").unwrap());
        store.prune(&mut live, false, false, &[]).unwrap();
        assert_eq!(store.tip("raced").unwrap(), tip);
        assert_eq!(store.ref_commit(pending).unwrap(), None);
        assert!(store.archived().unwrap().is_empty());
        store.registered(&lane).unwrap();
    }

    #[test]
    fn a_pending_archive_never_overwrites_a_recreated_branch_or_another_archive() {
        let repo = TempRepo::new();
        let store = repo.store();
        let head = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let head = head.trim();
        let pending = |task: &str| {
            store
                .ref_commit(&format!("refs/multiverse/archive-pending/{task}"))
                .unwrap()
        };

        // Recreated without the pending commit: both stay, and `restore`
        // names where that commit is.
        let lost = archive_left_pending(&repo, "diverged");
        git(&repo.0, &["branch", "multiverse/diverged"], None).unwrap();
        // Recreated at the pending commit: the pending ref is redundant.
        let kept = archive_left_pending(&repo, "contained");
        git(&repo.0, &["branch", "multiverse/contained", &kept], None).unwrap();
        // The archive ref holds an earlier lane's commit: the branch comes
        // back rather than either commit being dropped.
        let second = archive_left_pending(&repo, "reused");
        git(
            &repo.0,
            &["update-ref", "refs/multiverse/archive/reused", head],
            None,
        )
        .unwrap();

        store.prune_orphans(false).unwrap();
        assert_eq!(pending("diverged"), Some(lost.clone()));
        assert_eq!(store.tip("diverged").unwrap(), head);
        let refusal = store.restore("diverged").unwrap_err().to_string();
        assert!(
            refusal.contains("refs/multiverse/archive-pending/diverged")
                && refusal.contains(&lost[..12]),
            "{refusal}"
        );
        assert_eq!(pending("contained"), None);
        assert_eq!(store.tip("contained").unwrap(), kept);
        assert_eq!(pending("reused"), None);
        assert_eq!(store.tip("reused").unwrap(), second);
        assert_eq!(
            store.archived().unwrap(),
            vec![("reused".into(), head.to_owned())]
        );
    }

    #[test]
    fn unregistered_directory_and_symlink_roots_refuse_mutation() {
        let repo = TempRepo::new();
        let store = repo.store();
        fs::create_dir_all(repo.0.join(".multiverse/worktrees/foreign")).unwrap();
        assert!(store.adopt("foreign", &mut Observer::idle()).is_err());
        assert!(matches!(
            &store
                .prune(&mut Observer::idle(), true, false, &[])
                .unwrap()[0],
            PruneOutcome::Kept { .. }
        ));
        fs::remove_dir_all(repo.0.join(".multiverse/worktrees")).unwrap();
        std::os::unix::fs::symlink(&repo.0, repo.0.join(".multiverse/worktrees")).unwrap();
        assert!(store.create("owner", "HEAD").is_err());
        assert!(store.lanes().is_err());
    }

    #[test]
    fn a_main_branch_dispatch_with_no_worktree_is_clean() {
        let repo = TempRepo::new();
        assert!(dispatched_lane_is_clean(
            &repo.0,
            "20250101-fixer-aaaaaa",
            "main"
        ));
    }

    #[test]
    fn a_main_branch_dispatch_with_a_leftover_worktree_dir_is_not_clean() {
        let repo = TempRepo::new();
        fs::create_dir_all(repo.0.join(".multiverse/worktrees/20250101-fixer-aaaaaa")).unwrap();
        assert!(!dispatched_lane_is_clean(
            &repo.0,
            "20250101-fixer-aaaaaa",
            "main"
        ));
    }

    #[test]
    fn an_owned_lane_branch_is_never_assumed_clean() {
        let repo = TempRepo::new();
        assert!(!dispatched_lane_is_clean(
            &repo.0,
            "20250101-fixer-aaaaaa",
            "multiverse/20250101-fixer-aaaaaa"
        ));
    }

    /// `critic-engine-state.md` finding 5: `HerdrLaneObserver::check` used
    /// to ignore `force` outright, so a settled, merely-idle occupant could
    /// never be removed even with `--force`. `force` may now bypass only
    /// that one case — idle/done — never an unsettled occupant, a working
    /// pane, an unrecognized status string, or an unconfirmable snapshot.
    #[test]
    fn occupant_refusal_lets_force_through_only_for_a_settled_idle_or_done_pane() {
        for status in ["idle", "done"] {
            assert_eq!(
                occupant_refusal("t1", true, Some(status), false, true),
                None,
                "force must clear a settled {status} pane"
            );
            assert!(
                occupant_refusal("t1", true, Some(status), false, false).is_some(),
                "without force a settled {status} pane is still refused"
            );
        }
    }

    #[test]
    fn occupant_refusal_never_lets_force_through_a_working_or_unknown_pane() {
        for status in ["working", "blocked", "something-herdr-never-reports"] {
            assert!(
                occupant_refusal("t1", true, Some(status), false, true).is_some(),
                "force must not clear a settled {status} pane"
            );
        }
    }

    #[test]
    fn occupant_refusal_never_lets_force_through_an_unsettled_occupant() {
        assert!(
            occupant_refusal("t1", false, Some("idle"), false, true).is_some(),
            "an unsettled occupant's live pane is never overridden, force or not"
        );
        assert!(
            occupant_refusal("t1", false, None, true, true).is_some(),
            "an unconfirmable snapshot is never overridden, force or not"
        );
    }

    #[test]
    fn occupant_refusal_passes_a_settled_occupant_with_no_live_pane() {
        assert_eq!(occupant_refusal("t1", true, None, false, false), None);
    }

    #[test]
    fn lane_summary_reports_clean_merged_lane_as_holding_nothing() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("clean", "HEAD").unwrap();
        assert_eq!(
            store.lane_summary(&lane, false, &[]),
            "[clean]  holds nothing"
        );
    }

    #[test]
    fn lane_summary_counts_uncommitted_lines_and_holds_work() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("dirty", "HEAD").unwrap();
        fs::write(lane.path.join("one.txt"), "one").unwrap();
        fs::write(lane.path.join("two.txt"), "two").unwrap();
        assert_eq!(
            store.lane_summary(&lane, false, &[]),
            "[2 uncommitted]  holds work"
        );
    }

    #[test]
    fn lane_summary_lists_non_disposable_ignored_files_and_holds_work() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("ignored", "HEAD").unwrap();
        // `TempRepo::new` commits a top-level `.gitignore` with an `ignored/`
        // rule; a file under it is ignored but not one of `disposable_ignored`'s
        // known-regenerable prefixes.
        fs::create_dir_all(lane.path.join("ignored")).unwrap();
        fs::write(lane.path.join("ignored/secret"), "x").unwrap();
        assert_eq!(
            store.lane_summary(&lane, false, &[]),
            "[clean, 1 ignored file(s)]  holds work"
        );
        assert_eq!(
            store.lane_summary(&lane, true, &[]),
            "[clean, 1 ignored file(s)]  holds nothing"
        );
    }

    #[test]
    fn lane_summary_counts_artifacts_the_project_does_not_already_hold() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("artifacts", "HEAD").unwrap();
        let task = lane.path.join(".multiverse/tasks/artifacts");
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("brief.md"), "brief").unwrap();
        fs::write(task.join("result.md"), "result").unwrap();
        fs::write(task.join("status"), "done").unwrap();
        assert_eq!(
            store.lane_summary(&lane, false, &[]),
            "[clean, 3 artifact(s) are saved to .multiverse first]  holds nothing else"
        );
        let rescued = repo.0.join(".multiverse/tasks/artifacts");
        fs::create_dir_all(&rescued).unwrap();
        fs::write(rescued.join("brief.md"), "brief").unwrap();
        fs::write(rescued.join("result.md"), "result").unwrap();
        fs::write(rescued.join("status"), "done").unwrap();
        assert_eq!(
            store.lane_summary(&lane, false, &[]),
            "[clean]  holds nothing"
        );
    }

    #[test]
    fn lane_summary_holds_work_for_an_unmerged_commit_even_when_git_clean() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("unmerged", "HEAD").unwrap();
        fs::write(lane.path.join("new.txt"), "new").unwrap();
        git(&lane.path, &["add", "new.txt"], None).unwrap();
        git(&lane.path, &["commit", "-m", "lane work"], None).unwrap();
        assert_eq!(store.lane_summary(&lane, false, &[]), "[clean]  holds work");
    }

    #[test]
    fn lane_summary_degrades_to_holds_nothing_when_the_lane_branch_was_never_created() {
        // A plain directory presented as a lane (`worktrees-prune-live-lane-
        // and-non-lane-entry` in conformance/scenarios/): `Lane.branch` is
        // always the canonical `multiverse/<task>` name here, so `tip()`
        // fails outright rather than resolving to some other real branch.
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.lane("never-registered", true).unwrap();
        fs::create_dir_all(&lane.path).unwrap();
        assert_eq!(
            store.lane_summary(&lane, false, &[]),
            "[clean]  holds nothing"
        );
    }

    // -- `Worktrees::merge` (card `20261114-b-069836`, option (a)) ----------

    /// A throwaway `#!/bin/sh` scanner script, standing in for a real
    /// `gitleaks`/`trufflehog` binary — tests never touch the network or a
    /// real installed scanner. `body` is the script's own exit behavior
    /// (`"exit 0"` clean, `"echo ...; exit 1"` a gitleaks finding, etc.).
    fn fake_scanner(body: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "mv-state-fake-scanner-{}-{}",
            std::process::id(),
            nonce()
        ));
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn secrets_scan_with(gitleaks: &Path) -> SecretsScan {
        SecretsScan {
            gitleaks: gitleaks.display().to_string(),
            trufflehog: None,
            required: true,
            allowlist: ".gitleaks.toml".to_string(),
        }
    }

    /// A lane with a recorded `done` status, a non-empty `result.md`, and
    /// one committed change (the planted-secret proof needs real content
    /// in the diff gitleaks scans) — the shape `merge` requires before it
    /// will even invoke a scanner.
    fn done_lane(store: &Worktrees, task: &str) -> Lane {
        let lane = store.create(task, "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        fs::write(lane.path.join("change.txt"), "lane work\n").unwrap();
        git(&lane.path, &["add", "change.txt"], None).unwrap();
        git(&lane.path, &["commit", "-m", "lane work"], None).unwrap();
        lane
    }

    /// Fake gitleaks resolved on PATH, recording its arguments, inherited
    /// fallback, and the config bytes while the temporary file still exists.
    struct RecordingGitleaks {
        _path: PathEnvGuard,
        dir: tempfile::TempDir,
    }

    impl RecordingGitleaks {
        fn new(exit_code: i32) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("gitleaks");
            fs::write(
                &script,
                format!(
                    r#"#!/bin/sh
record_dir=$(dirname "$0")
printf '%s\n' "$@" > "$record_dir/args"
printf '%s' "$GITLEAKS_CONFIG_TOML" > "$record_dir/fallback"
printf '%s' "${{GITLEAKS_CONFIG-unset}}" > "$record_dir/config-env"
while [ "$#" -gt 0 ]; do
    if [ "$1" = "--config" ]; then
        shift
        printf '%s' "$1" > "$record_dir/config-path"
        cp "$1" "$record_dir/config-copy" || exit 97
    fi
    shift
done
exit {exit_code}
"#
                ),
            )
            .unwrap();
            fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
            let path = PathEnvGuard::prepend(dir.path());
            Self { _path: path, dir }
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.dir.path().join(name)).unwrap()
        }

        fn config(&self) -> toml::Table {
            let path = PathBuf::from(self.read("config-path"));
            assert!(!path.exists(), "temporary config survived the scan");
            assert!(
                !path.parent().unwrap().exists(),
                "private directory survived"
            );
            let config: toml::Table = toml::from_str(&self.read("config-copy")).unwrap();
            assert_eq!(config["extend"]["useDefault"].as_bool(), Some(true));
            assert_eq!(config["extend"].as_table().unwrap().len(), 1);
            assert!(!config.contains_key("rules"));
            config
        }
    }

    fn commit_allowlist(root: &Path, content: &str) {
        fs::write(root.join(".gitleaks.toml"), content).unwrap();
        git(root, &["add", ".gitleaks.toml"], None).unwrap();
        git(root, &["commit", "-m", "update allowlist"], None).unwrap();
    }

    #[test]
    fn merge_gitleaks_without_allowlist_uses_defaults_without_config_flag() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let result = store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap();
        assert!(!scanner.read("args").lines().any(|arg| arg == "--config"));
        assert_eq!(scanner.read("fallback"), "[extend]\nuseDefault = true\n");
        assert_eq!(scanner.read("config-env"), "unset");
        assert!(result.warnings[0].contains("source: none"));
        assert!(result.warnings[0].contains("lane changed: no"));
    }

    #[test]
    fn merge_gitleaks_missing_custom_path_ignores_implicit_checkout_config() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        fs::write(repo.0.join(".gitleaks.toml"), "invalid = [").unwrap();
        let mut secrets = secrets_scan_with(Path::new("gitleaks"));
        secrets.allowlist = "security/missing.toml".into();
        let result = store.merge("task", &secrets, &[]).unwrap();
        assert!(!scanner.read("args").lines().any(|arg| arg == "--config"));
        assert_eq!(scanner.read("fallback"), "[extend]\nuseDefault = true\n");
        assert!(result.warnings[0].contains("source: none"));
    }

    #[test]
    fn merge_gitleaks_lane_deletion_uses_trunk_and_reports_change() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        commit_allowlist(&repo.0, "[allowlist]\npaths = ['fixtures/.*']\n");
        let store = repo.store();
        let lane = done_lane(&store, "task");
        git(&lane.path, &["rm", ".gitleaks.toml"], None).unwrap();
        git(&lane.path, &["commit", "-m", "remove allowlist"], None).unwrap();
        let result = store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap();
        assert_eq!(
            scanner.config()["allowlist"]["paths"][0].as_str(),
            Some("fixtures/.*")
        );
        assert!(result.warnings[0].contains("source: trunk"));
        assert!(result.warnings[0].contains("lane changed: yes"));
    }

    #[test]
    fn merge_gitleaks_project_allowlist_preserves_values_and_default_rules() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let content = r#"[allowlist]
description = "fixture exceptions"
paths = ['tests/fixtures/.*', 'redacted/.*']
regexes = ['test-token-[0-9]+']
stopwords = ['fixture-marker']
commits = ['0000000000000000000000000000000000000000']
regexTarget = "line"
condition = "OR"
"#;
        commit_allowlist(&repo.0, content);
        let result = store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap();
        let original: toml::Table = toml::from_str(content).unwrap();
        let config = scanner.config();
        assert_eq!(config["allowlist"], original["allowlist"]);
        assert_eq!(config.len(), 2);
        assert!(result.warnings[0].contains("source: trunk"));
        assert!(result.warnings[0].contains("lane changed: no"));
    }

    #[test]
    fn merge_gitleaks_drops_each_repository_rule_and_extend_override() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        let content = r#"[extend]
useDefault = false
disabledRules = ['generic-api-key']
path = "untrusted.toml"
[[allowlists]]
paths = ['fixtures/.*']
[[rules]]
id = "first-fixture-rule"
regex = "unused"
[[rules.allowlists]]
paths = ['.*']
[[rules]]
id = "second-fixture-rule"
regex = "unused"
"#;
        commit_allowlist(&repo.0, content);
        let store = repo.store();
        done_lane(&store, "task");
        let result = store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap();
        let original: toml::Table = toml::from_str(content).unwrap();
        assert_eq!(scanner.config()["allowlists"], original["allowlists"]);
        for id in ["first-fixture-rule", "second-fixture-rule"] {
            assert!(result.warnings.iter().any(|line| {
                line.contains("WARNING: dropped repository gitleaks rule") && line.contains(id)
            }));
        }
        assert!(result.warnings[0].contains("source: trunk"));
        assert!(result.warnings[0].contains("lane changed: no"));
    }

    /// Finding A4: an allow-everything file the lane commits is reported,
    /// never applied, and inline allow comments are switched off.
    #[test]
    fn merge_gitleaks_ignores_a_lane_added_allowlist_and_reports_change() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        commit_allowlist(&lane.path, "[allowlist]\npaths = ['.*']\n");
        let result = store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap();
        let args = scanner.read("args");
        assert!(!args.lines().any(|arg| arg == "--config"), "{args}");
        assert!(
            args.lines().any(|arg| arg == "--ignore-gitleaks-allow"),
            "{args}"
        );
        assert!(result.warnings[0].contains("WARNING:"));
        assert!(result.warnings[0].contains("source: none"));
        assert!(result.warnings[0].contains("lane changed: yes"));
    }

    /// Finding A4: trunk means its commit, not whatever is lying in the
    /// checkout.
    #[test]
    fn merge_gitleaks_reads_the_committed_trunk_allowlist_not_the_checkout() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        commit_allowlist(&repo.0, "[allowlist]\npaths = ['committed/.*']\n");
        let store = repo.store();
        done_lane(&store, "task");
        fs::write(
            repo.0.join(".gitleaks.toml"),
            "[allowlist]\npaths = ['.*']\n",
        )
        .unwrap();
        store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap();
        assert_eq!(
            scanner.config()["allowlist"]["paths"][0].as_str(),
            Some("committed/.*")
        );
    }

    #[test]
    fn gitleaks_overlay_tightens_directory_permissions_without_changing_umask() {
        // Reproduce umask 002's directory mode explicitly: changing the process
        // umask would race unrelated filesystem operations in parallel tests.
        // Mode 000 also proves that owner access is restored after masking.
        for mode in [0o775, 0o000] {
            let dir = tempfile::tempdir().unwrap();
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(mode)).unwrap();
            let contents = b"[extend]\nuseDefault = true\n";
            write_gitleaks_overlay(dir.path(), contents).unwrap();
            assert_eq!(
                fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
                0o700
            );
            let path = dir.path().join("config.toml");
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(fs::read(&path).unwrap(), contents);
            assert_eq!(
                write_gitleaks_overlay(dir.path(), b"replacement")
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::AlreadyExists
            );
            assert_eq!(fs::read(&path).unwrap(), contents);
        }
    }

    #[test]
    fn merge_gitleaks_ignores_lane_edit_and_does_not_attribute_trunk_edits_to_lane() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        commit_allowlist(&repo.0, "[allowlist]\npaths = ['original/.*']\n");
        let store = repo.store();
        let lane = done_lane(&store, "task");
        commit_allowlist(&lane.path, "[allowlist]\npaths = ['lane/.*']\n");
        let mut messages = Vec::new();
        let trunk = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let config = store
            .gitleaks_config(
                &secrets_scan_with(Path::new("gitleaks")),
                trunk.trim(),
                &lane.branch,
                &mut messages,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            fs::metadata(config.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(config.path().join("config.toml"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let overlay = fs::read_to_string(config.path().join("config.toml")).unwrap();
        assert!(overlay.contains("original/.*"), "{overlay}");
        assert!(!overlay.contains("lane/.*"), "{overlay}");
        assert!(messages[0].contains("source: trunk"));
        assert!(messages[0].contains("lane changed: yes"));
        drop(config);
        // Revert the lane's file to its base, then move trunk independently.
        commit_allowlist(&lane.path, "[allowlist]\npaths = ['original/.*']\n");
        commit_allowlist(&repo.0, "[allowlist]\npaths = ['trunk/.*']\n");
        let trunk = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        messages.clear();
        assert!(store
            .run_gitleaks(
                &secrets_scan_with(Path::new("gitleaks")),
                trunk.trim(),
                &lane.branch,
                &mut messages,
            )
            .is_ok());
        assert_eq!(
            scanner.config()["allowlist"]["paths"][0].as_str(),
            Some("trunk/.*")
        );
        assert!(messages[0].contains("lane changed: no"));
    }

    #[test]
    fn merge_gitleaks_malformed_allowlist_refuses_before_scanning() {
        let scanner = RecordingGitleaks::new(0);
        for content in ["[allowlist\n", "allowlists = 42\n"] {
            let repo = TempRepo::new();
            let store = repo.store();
            done_lane(&store, "task");
            commit_allowlist(&repo.0, content);
            let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
            let mut secrets = secrets_scan_with(Path::new("gitleaks"));
            secrets.required = false;
            let error = store.merge("task", &secrets, &[]).unwrap_err();
            assert!(
                matches!(&error, MergeError::Refused(message) if message.contains("malformed gitleaks allowlist"))
            );
            assert_eq!(before, git(&repo.0, &["rev-parse", "HEAD"], None).unwrap());
            assert!(!scanner.dir.path().join("args").exists());
        }
    }

    #[test]
    fn merge_gitleaks_combines_legacy_and_modern_global_allowlists() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        commit_allowlist(
            &repo.0,
            "[allowlist]\npaths = ['legacy/.*']\n[[allowlists]]\nstopwords = ['fixture-marker']\n",
        );
        let store = repo.store();
        done_lane(&store, "task");
        store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap();
        let config = scanner.config();
        assert!(!config.contains_key("allowlist"));
        assert_eq!(config["allowlists"].as_array().unwrap().len(), 2);
        assert_eq!(
            config["allowlists"][0]["paths"][0].as_str(),
            Some("legacy/.*")
        );
        assert_eq!(
            config["allowlists"][1]["stopwords"][0].as_str(),
            Some("fixture-marker")
        );
    }

    #[test]
    fn merge_gitleaks_removes_temporary_config_on_findings_and_tool_failure() {
        for exit_code in [1, 2] {
            let scanner = RecordingGitleaks::new(exit_code);
            let repo = TempRepo::new();
            commit_allowlist(&repo.0, "[allowlist]\npaths = ['fixtures/.*']\n");
            let store = repo.store();
            let lane = done_lane(&store, "task");
            commit_allowlist(&lane.path, "[allowlist]\npaths = ['lane/.*']\n");
            let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
            let error = store
                .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
                .unwrap_err();
            assert!(matches!(&error, MergeError::Refused(_)));
            let message = error.to_string();
            assert!(message.contains("source: trunk"));
            assert!(message.contains("lane changed: yes"));
            scanner.config();
            assert_eq!(before, git(&repo.0, &["rev-parse", "HEAD"], None).unwrap());
        }
    }

    #[test]
    fn merge_gitleaks_scans_commits_before_a_secret_was_removed() {
        let scanner = RecordingGitleaks::new(0);
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        let trunk = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        fs::write(lane.path.join("removed.txt"), "fixture marker\n").unwrap();
        git(&lane.path, &["add", "removed.txt"], None).unwrap();
        git(&lane.path, &["commit", "-m", "add fixture marker"], None).unwrap();
        git(&lane.path, &["rm", "removed.txt"], None).unwrap();
        git(&lane.path, &["commit", "-m", "remove fixture marker"], None).unwrap();
        store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap();
        let tip = git(&lane.path, &["rev-parse", "HEAD"], None).unwrap();
        let range = format!("{}..{}", trunk.trim(), tip.trim());
        assert!(scanner
            .read("args")
            .lines()
            .any(|arg| arg == format!("--log-opts={range}")));
        assert_eq!(
            git(&repo.0, &["rev-list", "--count", &range], None)
                .unwrap()
                .trim(),
            "3"
        );
    }

    #[test]
    fn merge_refuses_a_task_with_no_recorded_terminal_status() {
        let repo = TempRepo::new();
        let store = repo.store();
        store.create("task", "HEAD").unwrap();
        let secrets = secrets_scan_with(Path::new("gitleaks"));
        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("no recorded terminal status")),
            "{error}"
        );
    }

    #[test]
    fn merge_refuses_a_task_whose_status_is_not_done() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("task", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/task");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "blocked\n").unwrap();
        let secrets = secrets_scan_with(Path::new("gitleaks"));
        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("not done")),
            "{error}"
        );
    }

    #[test]
    fn merge_refuses_a_dirty_lane() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("task", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/task");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        fs::write(lane.path.join("dirty.txt"), "oops").unwrap();
        let secrets = secrets_scan_with(Path::new("gitleaks"));
        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("uncommitted")),
            "{error}"
        );
    }

    /// Proof item: a lane whose diff adds a planted secret is refused (its
    /// own error names the evidence file), the evidence file holds the
    /// (fake) scanner's redacted output, and main is left exactly where it
    /// was — nothing merges on a finding.
    #[test]
    fn merge_refuses_on_a_gitleaks_finding_writes_evidence_and_leaves_main_unchanged() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "secret-task");
        let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let script = fake_scanner("echo 'README.md:3: AKIA-REDACTED'\nexit 1");
        let secrets = secrets_scan_with(&script);

        let error = store.merge("secret-task", &secrets, &[]).unwrap_err();
        match &error {
            MergeError::Refused(message) => {
                assert!(
                    message.contains("secrets scan (gitleaks) found"),
                    "{message}"
                );
                assert!(message.contains("secret-task-secrets.txt"), "{message}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        let evidence = repo.0.join(".multiverse/evidence/secret-task-secrets.txt");
        let contents = fs::read_to_string(&evidence).unwrap();
        assert!(contents.contains("AKIA-REDACTED"), "{contents}");
        let after = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(before, after, "a refused merge must leave main unchanged");
        assert!(
            lane.path.exists(),
            "a refused merge must not touch the lane"
        );
        fs::remove_file(&script).ok();
    }

    /// Proof item: a clean, done lane merges with the neutral no-ff
    /// subject — `Merge lane <task-id>` — never the `multiverse/` branch
    /// name, and `merge`'s own returned sha matches what main now points at.
    #[test]
    fn merge_merges_a_clean_lane_with_the_default_no_ff_message() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "clean-task");
        let script = fake_scanner("exit 0");
        let secrets = secrets_scan_with(&script);

        let result = store.merge("clean-task", &secrets, &[]).unwrap();
        assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
        assert!(result.warnings[0].contains("allowlist source: none"));
        let message = git(&repo.0, &["log", "-1", "--format=%B"], None).unwrap();
        assert_eq!(message.trim(), "Merge lane clean-task");
        assert!(
            !message.contains("multiverse/"),
            "merge subject must not name the lane branch: {message}"
        );
        let sha = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(sha.trim(), result.sha);
        let parents = git(&repo.0, &["log", "-1", "--format=%P"], None).unwrap();
        assert_eq!(parents.split_whitespace().count(), 2);
        let tip = git(
            &repo.0,
            &["rev-parse", "refs/multiverse/merged/clean-task"],
            None,
        )
        .unwrap();
        let second = git(&repo.0, &["rev-parse", "HEAD^2"], None).unwrap();
        assert_eq!(tip.trim(), second.trim());
        fs::remove_file(&script).ok();
    }

    /// `merge = "ff"`: a lane that is a descendant of HEAD fast-forwards
    /// (HEAD == lane tip, no merge commit) and still records
    /// `refs/multiverse/merged/<task>`.
    #[test]
    fn merge_ff_fast_forwards_a_descendant_lane() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "ff-task");
        let lane_tip = git(&repo.0, &["rev-parse", "multiverse/ff-task"], None)
            .unwrap()
            .trim()
            .to_string();
        let script = fake_scanner("exit 0");
        let secrets = secrets_scan_with(&script);

        let result = store
            .merge_with_mode("ff-task", &secrets, &[], ProjectMerge::Ff)
            .unwrap();
        assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
        assert!(result.warnings[0].contains("allowlist source: none"));
        let sha = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(sha.trim(), result.sha);
        assert_eq!(sha.trim(), lane_tip);
        let parents = git(&repo.0, &["log", "-1", "--format=%P"], None).unwrap();
        assert_eq!(
            parents.split_whitespace().count(),
            1,
            "ff merge must not create a merge commit"
        );
        let recorded = git(
            &repo.0,
            &["rev-parse", "refs/multiverse/merged/ff-task"],
            None,
        )
        .unwrap();
        assert_eq!(recorded.trim(), lane_tip);
        fs::remove_file(&script).ok();
    }

    /// `merge = "ff"`: when HEAD has moved on, fall back to the no-ff
    /// merge with the neutral subject.
    #[test]
    fn merge_ff_falls_back_to_no_ff_when_head_has_moved_on() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "moved-task");
        fs::write(repo.0.join("main.txt"), "trunk moved\n").unwrap();
        git(&repo.0, &["add", "main.txt"], None).unwrap();
        git(&repo.0, &["commit", "-m", "trunk moved"], None).unwrap();
        let script = fake_scanner("exit 0");
        let secrets = secrets_scan_with(&script);

        let result = store
            .merge_with_mode("moved-task", &secrets, &[], ProjectMerge::Ff)
            .unwrap();
        let sha = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(sha.trim(), result.sha);
        let message = git(&repo.0, &["log", "-1", "--format=%B"], None).unwrap();
        assert_eq!(message.trim(), "Merge lane moved-task");
        assert!(!message.contains("multiverse/"), "{message}");
        let parents = git(&repo.0, &["log", "-1", "--format=%P"], None).unwrap();
        assert_eq!(parents.split_whitespace().count(), 2);
        fs::remove_file(&script).ok();
    }

    /// `--merge` never sets `user.name`/`user.email` or passes `-c user.*`;
    /// a repo-local `user.email` is what the merge commit records.
    #[test]
    fn merge_uses_the_repos_own_identity() {
        let repo = TempRepo::new();
        git(
            &repo.0,
            &["config", "user.email", "ci@example.invalid"],
            None,
        )
        .unwrap();
        let store = repo.store();
        done_lane(&store, "ident-task");
        let script = fake_scanner("exit 0");
        let secrets = secrets_scan_with(&script);

        store.merge("ident-task", &secrets, &[]).unwrap();
        let author = git(&repo.0, &["log", "-1", "--format=%ae"], None).unwrap();
        let committer = git(&repo.0, &["log", "-1", "--format=%ce"], None).unwrap();
        assert_eq!(author.trim(), "ci@example.invalid");
        assert_eq!(committer.trim(), "ci@example.invalid");
        fs::remove_file(&script).ok();
    }

    #[test]
    fn merge_refusal_names_each_live_cwd_holder_and_the_reap_verb_skips_when_unavailable() {
        let mut output = Vec::new();
        merge_refusal_names_each_live_cwd_holder_and_the_reap_verb_with_probe(|| {
            process_inspection::skip_if_unavailable_into(false, &mut output)
        });
        assert_eq!(output, b"skipping: process inspection unavailable\n");
    }

    /// Card `20261122-b-78bcf9`: a done lane some leftover still uses as
    /// its cwd is refused with that holder's own pid, command and cwd named,
    /// plus the reap verb that ends it — never the bare "live process cwd"
    /// that named nothing. The holder is injected (card
    /// `20261124-b-b3678e`); its command is still read from `ps`.
    #[test]
    fn merge_refusal_names_each_live_cwd_holder_and_the_reap_verb() {
        merge_refusal_names_each_live_cwd_holder_and_the_reap_verb_with_probe(
            process_inspection::skip_if_unavailable,
        );
    }

    fn merge_refusal_names_each_live_cwd_holder_and_the_reap_verb_with_probe(
        skip: impl FnOnce() -> bool,
    ) {
        if skip() {
            return;
        }
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "held-task");
        let script = fake_scanner("exit 0");
        let secrets = secrets_scan_with(&script);
        let child = LaneChild::sleep_in(&lane.path);
        hold_lane_cwd(child.id(), &lane.path);

        let error = store.merge("held-task", &secrets, &[]).unwrap_err();
        fs::remove_file(&script).ok();
        let MergeError::Refused(message) = &error else {
            panic!("expected Refused, got {error:?}");
        };
        assert!(message.contains("live process cwd"), "{message}");
        assert!(
            message.contains(&format!("pid {} `sleep 3600`", child.id())),
            "{message}"
        );
        assert!(message.contains("(cwd "), "{message}");
        assert!(message.contains("end them by hand"), "{message}");
    }

    /// Proof item: gitleaks missing + `required = true` (the default)
    /// exits non-silently (an install hint) and merges nothing.
    #[test]
    fn merge_blocks_when_gitleaks_is_missing_and_required() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let missing = std::env::temp_dir().join(format!(
            "mv-state-missing-gitleaks-{}-{}",
            std::process::id(),
            nonce()
        ));
        let secrets = secrets_scan_with(&missing);

        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(&error, MergeError::ScannerMissing(m) if m.contains("install")),
            "{error}"
        );
        let after = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(
            before, after,
            "a missing required scanner must merge nothing"
        );
    }

    /// Proof item: `required = false` only warns on a missing gitleaks and
    /// still lands the merge.
    #[test]
    fn merge_warns_and_merges_when_gitleaks_is_missing_and_not_required() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let missing = std::env::temp_dir().join(format!(
            "mv-state-missing-gitleaks-{}-{}",
            std::process::id(),
            nonce()
        ));
        let mut secrets = secrets_scan_with(&missing);
        secrets.required = false;

        let result = store.merge("task", &secrets, &[]).unwrap();
        assert_eq!(result.warnings.len(), 2, "{:?}", result.warnings);
        assert!(
            result.warnings[1].starts_with("WARNING:"),
            "{:?}",
            result.warnings
        );
        assert!(
            result.warnings[1].contains("required = false"),
            "{:?}",
            result.warnings
        );
    }

    /// trufflehog only runs after gitleaks passes, and a verified finding
    /// (exit 183 — TruffleHog's own `--fail` code, not 1) blocks the merge
    /// the same way a gitleaks finding does.
    #[test]
    fn merge_blocks_on_a_trufflehog_finding_after_gitleaks_passes() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let gitleaks = fake_scanner("exit 0");
        let trufflehog = fake_scanner("echo 'verified secret'\nexit 183");
        let mut secrets = secrets_scan_with(&gitleaks);
        secrets.trufflehog = Some(trufflehog.display().to_string());

        let error = store.merge("task", &secrets, &[]).unwrap_err();
        match &error {
            MergeError::Refused(message) => {
                assert!(message.contains("trufflehog"), "{message}");
                assert!(message.contains("task-secrets.txt"), "{message}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        fs::remove_file(&gitleaks).ok();
        fs::remove_file(&trufflehog).ok();
    }

    /// Card `20261206-b-6e8764`: when `[secrets_scan] required = true` and
    /// `trufflehog` is explicitly configured, a missing binary refuses the
    /// merge with [`MergeError::ScannerMissing`] (exit 3 at the CLI boundary)
    /// and an install hint, leaving main untouched.
    #[test]
    fn merge_blocks_when_configured_trufflehog_is_missing_and_required() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let gitleaks = fake_scanner("exit 0");
        let mut secrets = secrets_scan_with(&gitleaks);
        secrets.trufflehog = Some(
            std::env::temp_dir()
                .join(format!("mv-state-missing-trufflehog-{}", nonce()))
                .display()
                .to_string(),
        );

        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(
                &error,
                MergeError::ScannerMissing(m)
                    if m.contains("trufflehog") && m.contains("install")
            ),
            "{error}"
        );
        let after = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(
            before, after,
            "a missing configured required trufflehog must merge nothing"
        );
        fs::remove_file(&gitleaks).ok();
    }

    /// Card `20261206-b-6e8764`: a non-executable configured `trufflehog`
    /// binary hits `PermissionDenied` -> `ScanError::Missing` and is refused
    /// the same way as a missing binary when `required = true`.
    #[test]
    fn merge_blocks_when_configured_trufflehog_is_not_executable_and_required() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let gitleaks = fake_scanner("exit 0");
        let non_exec = std::env::temp_dir().join(format!(
            "mv-state-nonexec-trufflehog-{}-{}",
            std::process::id(),
            nonce()
        ));
        fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = fs::metadata(&non_exec).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o644);
        fs::set_permissions(&non_exec, perms).unwrap();

        let mut secrets = secrets_scan_with(&gitleaks);
        secrets.trufflehog = Some(non_exec.display().to_string());

        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(
                &error,
                MergeError::ScannerMissing(m)
                    if m.contains("trufflehog") && m.contains("install")
            ),
            "{error}"
        );
        let after = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(
            before, after,
            "a non-executable configured required trufflehog must merge nothing"
        );
        fs::remove_file(&gitleaks).ok();
        fs::remove_file(&non_exec).ok();
    }

    /// Card `20261206-b-6e8764`: when `trufflehog` is not configured (`None`),
    /// `required = true` does not require it and the merge proceeds cleanly.
    #[test]
    fn merge_proceeds_when_trufflehog_is_unconfigured() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let gitleaks = fake_scanner("exit 0");
        let secrets = secrets_scan_with(&gitleaks);
        assert_eq!(secrets.trufflehog, None);
        assert!(secrets.required);

        let result = store.merge("task", &secrets, &[]).unwrap();
        assert_eq!(result.warnings.len(), 1, "{:?}", result.warnings);
        assert!(result.warnings[0].contains("allowlist source: none"));
        fs::remove_file(&gitleaks).ok();
    }

    /// Card `20261206-b-6e8764`: when `trufflehog` is configured and missing
    /// but `required = false`, the merge proceeds with an advisory warning.
    #[test]
    fn merge_warns_and_merges_when_configured_trufflehog_is_missing_and_not_required() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let gitleaks = fake_scanner("exit 0");
        let mut secrets = secrets_scan_with(&gitleaks);
        secrets.required = false;
        secrets.trufflehog = Some(
            std::env::temp_dir()
                .join(format!("mv-state-missing-trufflehog-{}", nonce()))
                .display()
                .to_string(),
        );

        let result = store.merge("task", &secrets, &[]).unwrap();
        assert_eq!(result.warnings.len(), 2, "{:?}", result.warnings);
        assert!(
            result.warnings[1].starts_with("WARNING:")
                && result.warnings[1].contains("trufflehog")
                && result.warnings[1].contains("required = false"),
            "{:?}",
            result.warnings
        );
        fs::remove_file(&gitleaks).ok();
    }

    /// A configured `trufflehog` that runs and fails (nonzero exit other than
    /// 183) still refuses the merge with [`MergeError::Refused`] regardless of
    /// `required`.
    #[test]
    fn merge_refuses_when_configured_trufflehog_fails_to_run_cleanly() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let gitleaks = fake_scanner("exit 0");
        let trufflehog = fake_scanner("echo 'boom' >&2\nexit 2");
        let mut secrets = secrets_scan_with(&gitleaks);
        secrets.required = false;
        secrets.trufflehog = Some(trufflehog.display().to_string());

        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("trufflehog failed")),
            "{error}"
        );
        let after = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(before, after, "a failed trufflehog must merge nothing");
        fs::remove_file(&gitleaks).ok();
        fs::remove_file(&trufflehog).ok();
    }

    /// Point 1 of card `20261116-b-9a5c0c`: a verified TruffleHog finding
    /// must never leave its raw secret in the evidence file, or in the
    /// merge's own error text — `--json`'s `Raw`/`RawV2`/`Redacted` fields
    /// are stripped before either sees it, and the merge is still refused
    /// exactly as before. Revert check (not run by CI, done by hand):
    /// removing `run_trufflehog`'s `.map(|found| found.map(|raw|
    /// redact_trufflehog_output(&raw)))` makes this test fail, since the
    /// stub's fake secret then reaches the evidence file verbatim —
    /// confirmed locally before this change was committed.
    #[test]
    fn merge_redacts_a_verified_trufflehog_finding_before_writing_evidence() {
        const FAKE_SECRET: &str = "EXAMPLE-NOT-A-REAL-SECRET-0123456789";
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let gitleaks = fake_scanner("exit 0");
        let finding = format!(
            "echo '{{\"DetectorName\":\"Generic\",\"Verified\":true,\"Raw\":\"{FAKE_SECRET}\",\"RawV2\":\"{FAKE_SECRET}\",\"Redacted\":\"{FAKE_SECRET}\"}}'\nexit 183"
        );
        let trufflehog = fake_scanner(&finding);
        let mut secrets = secrets_scan_with(&gitleaks);
        secrets.trufflehog = Some(trufflehog.display().to_string());

        let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let error = store.merge("task", &secrets, &[]).unwrap_err();
        let message = match &error {
            MergeError::Refused(message) => message.clone(),
            other => panic!("expected Refused, got {other:?}"),
        };
        assert!(
            !message.contains(FAKE_SECRET),
            "the fake secret leaked into the merge error text: {message}"
        );
        let evidence = repo.0.join(".multiverse/evidence/task-secrets.txt");
        let contents = fs::read_to_string(&evidence).unwrap();
        assert!(
            !contents.contains(FAKE_SECRET),
            "the fake secret leaked into the evidence file: {contents}"
        );
        assert!(contents.contains("[redacted]"), "{contents}");
        let after = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(before, after, "a refused merge must leave main unchanged");

        fs::remove_file(&gitleaks).ok();
        fs::remove_file(&trufflehog).ok();
    }

    /// Point 2 of card `20261116-b-9a5c0c`: the evidence leaf itself must
    /// be checked for a symlink immediately before opening, not only the
    /// `.multiverse/evidence` directory components `guarded_path` already
    /// walks.
    #[test]
    fn merge_refuses_when_the_evidence_leaf_is_a_symlink() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let script = fake_scanner("echo 'README.md:3: AKIA-REDACTED'\nexit 1");
        let secrets = secrets_scan_with(&script);

        let evidence_dir = repo.0.join(".multiverse/evidence");
        fs::create_dir_all(&evidence_dir).unwrap();
        let sentinel = std::env::temp_dir().join(format!(
            "mv-state-evidence-sentinel-{}-{}",
            std::process::id(),
            nonce()
        ));
        fs::write(&sentinel, "untouched\n").unwrap();
        let leaf = evidence_dir.join("task-secrets.txt");
        std::os::unix::fs::symlink(&sentinel, &leaf).unwrap();

        let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("symlink")),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(&sentinel).unwrap(),
            "untouched\n",
            "a symlinked evidence leaf must not be written through"
        );
        let after = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(before, after, "a refused merge must leave main unchanged");

        fs::remove_file(&script).ok();
        fs::remove_file(&sentinel).ok();
        fs::remove_file(&leaf).ok();
    }

    /// Card `20261206-b-c52281` (c): the secrets evidence file is replaced
    /// by rename, not truncated in place. A reader that opened the previous
    /// attempt's evidence before the rewrite still reads every one of its
    /// bytes — never an empty or half-written file — while a fresh open
    /// sees the whole new report, still `0o600`. Revert check: put back the
    /// `truncate(true)` open and the held reader sees the new (or no) bytes.
    #[test]
    fn secrets_evidence_is_replaced_atomically() {
        let repo = TempRepo::new();
        let store = repo.store();
        let first = store
            .write_secrets_evidence("task", "gitleaks", b"first attempt\n")
            .unwrap();
        let mut held = File::open(&first).unwrap();

        let second = store
            .write_secrets_evidence("task", "trufflehog", b"second attempt")
            .unwrap();
        assert_eq!(first, second);

        let mut seen = String::new();
        held.read_to_string(&mut seen).unwrap();
        assert_eq!(
            seen,
            "gitleaks findings for task (redacted):\nfirst attempt\n"
        );
        assert_eq!(
            fs::read_to_string(&second).unwrap(),
            "trufflehog findings for task (redacted):\nsecond attempt\n"
        );
        assert_eq!(
            fs::metadata(&second).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    /// Card `20261206-b-c52281` (c): `ensure_state_dir`'s append of the
    /// `roster.toml` exemption to an older marker replaces the marker by
    /// rename — a reader holding the old marker open still sees all of it —
    /// and keeps whatever mode that marker already had. A fresh marker is
    /// written whole. Revert check: put back `fs::write` and the held
    /// reader sees the rewritten bytes instead of the original ones.
    #[test]
    fn ensure_state_dir_rewrites_the_marker_atomically_and_keeps_its_mode() {
        let root = std::env::temp_dir().join(format!(
            "mv-state-ensure-state-dir-{}-{}",
            std::process::id(),
            nonce()
        ));
        fs::create_dir_all(&root).unwrap();

        ensure_state_dir(&root).unwrap();
        let marker = root.join(".multiverse/.gitignore");
        assert_eq!(fs::read_to_string(&marker).unwrap(), STATE_DIR_GITIGNORE);

        let older = "# an operator's own marker\n*\n";
        fs::write(&marker, older).unwrap();
        fs::set_permissions(&marker, fs::Permissions::from_mode(0o644)).unwrap();
        let mut held = File::open(&marker).unwrap();

        ensure_state_dir(&root).unwrap();

        let mut seen = String::new();
        held.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, older, "the old marker was rewritten in place");
        let rewritten = fs::read_to_string(&marker).unwrap();
        assert!(rewritten.starts_with(older), "{rewritten}");
        assert!(rewritten.ends_with("!roster.toml\n"), "{rewritten}");
        assert_eq!(
            fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o644
        );

        fs::remove_dir_all(&root).ok();
    }

    /// Card `20261206-b-c52281`: `.multiverse/.gitignore` must already
    /// carry its preserved mode at the instant the rename publishes it,
    /// with no post-rename `chmod` window. Falsifier: change
    /// `write_atomic_keeping_mode` to call `write_atomic` then
    /// `fs::set_permissions` after rename, and the concurrent reader
    /// observes `0o600` during the post-rename window.
    #[test]
    fn ensure_state_dir_publishes_marker_with_mode_already_set() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let root = std::env::temp_dir().join(format!(
            "mv-state-ensure-state-dir-mode-{}-{}",
            std::process::id(),
            nonce()
        ));
        fs::create_dir_all(&root).unwrap();
        ensure_state_dir(&root).unwrap();

        let marker = root.join(".multiverse/.gitignore");
        let older = "# an operator's own marker\n*\n";
        write_atomic_with_mode(&marker, older.as_bytes(), 0o644).unwrap();

        let done = Arc::new(AtomicBool::new(false));
        let observations = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));

        let reader_marker = marker.clone();
        let reader_done = Arc::clone(&done);
        let reader_observations = Arc::clone(&observations);
        let reader_barrier = Arc::clone(&barrier);
        let reader = thread::spawn(move || {
            let mut wrong_modes = Vec::new();
            reader_barrier.wait();
            while !reader_done.load(Ordering::Acquire) {
                match fs::metadata(&reader_marker) {
                    Ok(meta) => {
                        let mode = meta.permissions().mode() & 0o777;
                        reader_observations.fetch_add(1, Ordering::Relaxed);
                        if mode != 0o644 {
                            wrong_modes.push(mode);
                        }
                    }
                    Err(e) => panic!("marker disappeared during atomic rewrite: {e}"),
                }
            }
            wrong_modes
        });

        barrier.wait();
        for _ in 0..25 {
            write_atomic_with_mode(&marker, older.as_bytes(), 0o644).unwrap();
            ensure_state_dir(&root).unwrap();
            thread::yield_now();
        }
        done.store(true, Ordering::Release);

        let wrong_modes = reader.join().unwrap();
        assert!(
            observations.load(Ordering::Relaxed) > 0,
            "reader observed no stats during rewrites"
        );
        let distinct_wrong: Vec<_> = wrong_modes
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|m| format!("{m:04o}"))
            .collect();
        assert!(
            wrong_modes.is_empty(),
            "observed {} transient stat(s) with mode other than 0644 on .gitignore: {:?}",
            wrong_modes.len(),
            distinct_wrong
        );
        assert_eq!(
            fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o644
        );

        fs::remove_dir_all(&root).ok();
    }

    /// Proof item (a) for the half-finished-merge fix: a `MERGE_HEAD` left
    /// over from an earlier crashed or conflicted merge — produced here
    /// with a raw conflicting `git merge`, independent of `merge`'s own
    /// code — makes `merge` refuse outright, naming the stuck state and a
    /// git command to inspect it, and changes nothing: the `MERGE_HEAD`,
    /// the conflict markers, and `HEAD` are all exactly as it found them.
    #[test]
    fn merge_refuses_when_trunk_already_has_a_merge_in_progress() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");

        git(&repo.0, &["checkout", "-b", "other"], None).unwrap();
        fs::write(repo.0.join("README.md"), "other\n").unwrap();
        git(&repo.0, &["commit", "-am", "other change"], None).unwrap();
        git(&repo.0, &["checkout", "main"], None).unwrap();
        fs::write(repo.0.join("README.md"), "main\n").unwrap();
        git(&repo.0, &["commit", "-am", "main change"], None).unwrap();
        git(&repo.0, &["merge", "--no-ff", "--no-edit", "other"], None).unwrap_err();
        assert!(
            repo.0.join(".git/MERGE_HEAD").try_exists().unwrap(),
            "test setup must leave a real MERGE_HEAD"
        );
        let conflicted = fs::read_to_string(repo.0.join("README.md")).unwrap();

        let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let secrets = secrets_scan_with(Path::new("gitleaks"));
        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("MERGE_HEAD") && m.contains("git -C")),
            "{error}"
        );
        assert!(
            repo.0.join(".git/MERGE_HEAD").try_exists().unwrap(),
            "a pre-existing merge-in-progress state must be left exactly as found"
        );
        assert_eq!(
            fs::read_to_string(repo.0.join("README.md")).unwrap(),
            conflicted,
            "the refusal must not touch the conflict markers"
        );
        let after = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(before, after, "the refusal must change nothing on trunk");

        // Clean up by hand so `TempRepo`'s own teardown doesn't trip on it.
        let _ = git(&repo.0, &["merge", "--abort"], None);
    }

    /// Proof item (b): a lane whose own merge genuinely conflicts is
    /// aborted cleanly (`git merge --abort`) rather than left mid-merge,
    /// the refusal names the conflicting path, and trunk ends up exactly
    /// where it started — no `MERGE_HEAD`, no unmerged paths, same `HEAD`.
    #[test]
    fn merge_aborts_cleanly_and_reports_conflicting_paths_when_a_lane_conflicts() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = store.create("task", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/task");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        fs::write(lane.path.join("README.md"), "lane version\n").unwrap();
        git(&lane.path, &["commit", "-am", "lane edits README"], None).unwrap();

        fs::write(repo.0.join("README.md"), "trunk version\n").unwrap();
        git(&repo.0, &["commit", "-am", "trunk edits README"], None).unwrap();

        let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let script = fake_scanner("exit 0");
        let secrets = secrets_scan_with(&script);

        let error = store.merge("task", &secrets, &[]).unwrap_err();
        match &error {
            MergeError::Refused(message) => {
                assert!(message.contains("README.md"), "{message}");
                assert!(message.contains("conflicted"), "{message}");
                assert!(message.contains("aborted"), "{message}");
            }
            other => panic!("expected Refused, got {other:?}"),
        }
        assert!(
            !repo.0.join(".git/MERGE_HEAD").try_exists().unwrap(),
            "a conflicted merge must abort cleanly, leaving no MERGE_HEAD"
        );
        assert!(
            conflicting_paths(&repo.0).unwrap().is_empty(),
            "an aborted merge must leave no unmerged paths"
        );
        let after = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(
            before, after,
            "an aborted conflicted merge must leave main unchanged"
        );

        fs::remove_file(&script).ok();
    }

    /// Finding A2: a commit that lands on the lane or on trunk while the
    /// scanner runs was not scanned (or changes what was), so the merge is
    /// refused rather than carrying it along.
    #[test]
    fn merge_refuses_when_the_lane_or_trunk_moves_during_the_scan() {
        for lane_moves in [true, false] {
            let repo = TempRepo::new();
            let store = repo.store();
            let lane = done_lane(&store, "task");
            let moving = if lane_moves { &lane.path } else { &repo.0 };
            let script = fake_scanner(&format!(
                "cd '{}' && echo late > late.txt && git add late.txt && \
                 git commit -qm late || exit 9",
                moving.display()
            ));
            let error = store
                .merge("task", &secrets_scan_with(&script), &[])
                .unwrap_err();
            let name = if lane_moves {
                "multiverse/task"
            } else {
                "HEAD"
            };
            assert!(
                matches!(&error, MergeError::Refused(m) if m.starts_with(&format!("{name} moved from"))),
                "{error}"
            );
            assert!(
                !repo.0.join("change.txt").exists(),
                "a refused merge must not land the lane"
            );
            fs::remove_file(&script).ok();
        }
    }

    /// Finding A2: the clean and outcome checks hold at the merge, not only
    /// before the scan.
    #[test]
    fn merge_repeats_the_clean_and_outcome_checks_after_the_scan() {
        for (change, expected) in [
            ("echo late > late.txt", "uncommitted changes"),
            ("echo blocked > .multiverse/tasks/task/status", "not done"),
        ] {
            let repo = TempRepo::new();
            let store = repo.store();
            let lane = done_lane(&store, "task");
            let before = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
            let script = fake_scanner(&format!(
                "cd '{}' && {change} || exit 9",
                lane.path.display()
            ));
            let error = store
                .merge("task", &secrets_scan_with(&script), &[])
                .unwrap_err();
            assert!(
                matches!(&error, MergeError::Refused(m) if m.contains(expected)),
                "{error}"
            );
            assert_eq!(before, git(&repo.0, &["rev-parse", "HEAD"], None).unwrap());
            fs::remove_file(&script).ok();
        }
    }

    /// Finding A2: the second scanner is given the pinned commit too.
    #[test]
    fn merge_scans_the_pinned_tip_with_trufflehog() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        let tip = git(&lane.path, &["rev-parse", "HEAD"], None).unwrap();
        let gitleaks = fake_scanner("exit 0");
        let trufflehog = fake_scanner("printf '%s\\n' \"$@\" > \"$0.args\"");
        let mut secrets = secrets_scan_with(&gitleaks);
        secrets.trufflehog = Some(trufflehog.display().to_string());
        store.merge("task", &secrets, &[]).unwrap();
        let recorded = PathBuf::from(format!("{}.args", trufflehog.display()));
        let args = fs::read_to_string(&recorded).unwrap();
        assert!(
            args.contains(&format!("--branch\n{}\n", tip.trim())),
            "{args}"
        );
        for path in [&gitleaks, &trufflehog, &recorded] {
            fs::remove_file(path).ok();
        }
    }

    /// Leaves `repo` with a commit on `other` that conflicts with main, and
    /// returns that commit.
    fn conflicting_branch(repo: &TempRepo) -> String {
        git(&repo.0, &["checkout", "-b", "other"], None).unwrap();
        fs::write(repo.0.join("README.md"), "other\n").unwrap();
        git(&repo.0, &["commit", "-am", "other change"], None).unwrap();
        git(&repo.0, &["checkout", "main"], None).unwrap();
        fs::write(repo.0.join("README.md"), "main\n").unwrap();
        git(&repo.0, &["commit", "-am", "main change"], None).unwrap();
        git(&repo.0, &["rev-parse", "other"], None)
            .unwrap()
            .trim()
            .to_string()
    }

    /// Finding A3: a merge a person starts in the main checkout during the
    /// scan, and their half-finished resolution, survive our refusal.
    #[test]
    fn merge_leaves_a_merge_started_during_the_scan_alone() {
        let repo = TempRepo::new();
        let store = repo.store();
        done_lane(&store, "task");
        let other = conflicting_branch(&repo);
        let script = fake_scanner(
            "git merge --no-ff --no-edit other >/dev/null 2>&1\necho resolved > README.md",
        );
        let error = store
            .merge("task", &secrets_scan_with(&script), &[])
            .unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("already has a merge in progress")),
            "{error}"
        );
        assert_eq!(store.merge_head().unwrap(), Some(other));
        assert_eq!(
            fs::read_to_string(repo.0.join("README.md")).unwrap(),
            "resolved\n"
        );
        fs::remove_file(&script).ok();
    }

    /// Finding A3: the narrower race, where the other merge starts after
    /// the repeated check and makes our own `git merge` fail.
    #[test]
    fn abort_lane_merge_only_aborts_a_merge_of_the_lane_tip() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        let tip = git(&lane.path, &["rev-parse", "HEAD"], None).unwrap();
        let other = conflicting_branch(&repo);
        git(&repo.0, &["merge", "--no-ff", "--no-edit", "other"], None).unwrap_err();
        let failure = WorktreeError::Refused("git merge failed".into());

        let error = store.abort_lane_merge("task", tip.trim(), &failure);
        assert!(error.to_string().contains("left alone"), "{error}");
        assert_eq!(store.merge_head().unwrap().as_ref(), Some(&other));

        let error = store.abort_lane_merge("task", &other, &failure);
        assert!(
            error
                .to_string()
                .contains("conflicted on README.md and was aborted"),
            "{error}"
        );
        assert_eq!(store.merge_head().unwrap(), None);
    }

    // -- card 20261122-b-40cb46: newest outcome, adopted ids, regenerable --

    /// Writes `lines` as `repo`'s whole routing log, one record per line.
    fn write_routing_log(repo: &Path, lines: &[&str]) {
        fs::create_dir_all(repo.join(".multiverse")).unwrap();
        let mut text = lines.join("\n");
        text.push('\n');
        fs::write(repo.join(".multiverse/routing.log"), text).unwrap();
    }

    /// `task`'s own status and result files inside `lane`.
    fn write_lane_task(lane: &Lane, task: &str, status: &str) {
        let task_dir = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), format!("{status}\n")).unwrap();
        fs::write(task_dir.join("result.md"), "findings\n").unwrap();
    }

    /// A lane whose round 1 (`owner`) ended blocked and whose round 2 —
    /// `dispatch --into owner` under the new id `round-two`, recorded onto
    /// `multiverse/owner` — ended done, both reconciled into the log, and
    /// round 1's own status file still reads `blocked`.
    fn redone_lane(repo: &TempRepo, store: &Worktrees) -> Lane {
        let lane = done_lane(store, "owner");
        write_lane_task(&lane, "owner", "blocked");
        write_lane_task(&lane, "round-two", "done");
        write_routing_log(
            &repo.0,
            &[
                "2026-11-22T01:00:00+00:00\tevent=dispatch\ttask=owner\trole=builder\tbranch=multiverse/owner",
                "2026-11-22T01:10:00+00:00\tevent=result\ttask=owner\tstatus=blocked\tstate=reconciled\trevisions=0\tpane=p1",
                "2026-11-22T02:00:00+00:00\tevent=dispatch\ttask=round-two\trole=builder\tbranch=multiverse/owner",
                "2026-11-22T02:10:00+00:00\tevent=result\ttask=round-two\tstatus=done\tstate=reconciled\trevisions=0\tpane=p2",
            ],
        );
        lane
    }

    /// Case 1: a lane redone with `dispatch --into` merges under its
    /// original id — the newest round's recorded `done` decides, not round
    /// 1's stale `blocked` status file.
    #[test]
    fn merge_takes_the_newest_round_of_a_lane_redone_with_into() {
        let repo = TempRepo::new();
        let store = repo.store();
        redone_lane(&repo, &store);
        let script = fake_scanner("exit 0");
        let result = store
            .merge("owner", &secrets_scan_with(&script), &[])
            .unwrap();
        assert_eq!(result.branch, "multiverse/owner");
        let message = git(&repo.0, &["log", "-1", "--format=%B"], None).unwrap();
        assert_eq!(message.trim(), "Merge lane owner");
        fs::remove_file(&script).ok();
    }

    /// Case 1, adopted id: `--merge <round-two>` resolves to the worktree
    /// it adopted and lands that worktree's branch, rather than failing on
    /// a `.multiverse/worktrees/round-two` that never existed.
    #[test]
    fn merge_resolves_an_adopted_task_id_to_the_worktree_it_adopted() {
        let repo = TempRepo::new();
        let store = repo.store();
        redone_lane(&repo, &store);
        assert_eq!(
            lane_task_for(&repo.0, "round-two").unwrap().as_deref(),
            Some("owner")
        );
        let script = fake_scanner("exit 0");
        let result = store
            .merge("round-two", &secrets_scan_with(&script), &[])
            .unwrap();
        assert_eq!(result.branch, "multiverse/owner");
        let head = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        assert_eq!(head.trim(), result.sha);
        let message = git(&repo.0, &["log", "-1", "--format=%B"], None).unwrap();
        assert_eq!(message.trim(), "Merge lane owner");
        let owner_ref = git(
            &repo.0,
            &["rev-parse", "refs/multiverse/merged/owner"],
            None,
        )
        .unwrap();
        let adopted_ref = git(
            &repo.0,
            &["rev-parse", "refs/multiverse/merged/round-two"],
            None,
        )
        .unwrap();
        let tip = git(&repo.0, &["rev-parse", "HEAD^2"], None).unwrap();
        assert_eq!(owner_ref.trim(), tip.trim());
        assert_eq!(adopted_ref.trim(), tip.trim());
        fs::remove_file(&script).ok();
    }

    /// An id with no worktree and no adopting dispatch record is refused
    /// by name, not with a bare "No such file or directory".
    #[test]
    fn merge_refuses_a_task_id_that_owns_no_worktree_by_name() {
        let repo = TempRepo::new();
        let store = repo.store();
        let error = store
            .merge("ghost", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("ghost has no worktree")),
            "{error}"
        );
    }

    /// A newer round still refuses when *its* recorded outcome is not
    /// done, even though an older round's was — the newest round decides
    /// in both directions.
    #[test]
    fn merge_refuses_when_the_newest_round_is_blocked_after_an_older_done() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "owner");
        write_lane_task(&lane, "round-two", "blocked");
        write_routing_log(
            &repo.0,
            &[
                "2026-11-22T01:00:00+00:00\tevent=dispatch\ttask=owner\tbranch=multiverse/owner",
                "2026-11-22T01:10:00+00:00\tevent=result\ttask=owner\tstatus=done\tstate=reconciled\trevisions=0\tpane=p1",
                "2026-11-22T02:00:00+00:00\tevent=dispatch\ttask=round-two\tbranch=multiverse/owner",
                "2026-11-22T02:10:00+00:00\tevent=result\ttask=round-two\tstatus=blocked\tstate=reconciled\trevisions=0\tpane=p2",
            ],
        );
        let error = store
            .merge("owner", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("round-two's newest recorded outcome is \"blocked\"")),
            "{error}"
        );
    }

    /// Case 2: a blocked outcome corrected with `tasks --supersede
    /// --status done` merges even though the lane's status file still
    /// reads `blocked` — the correction targets the newest outcome line.
    #[test]
    fn merge_honors_a_supersede_correction_over_the_status_file() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        write_lane_task(&lane, "task", "blocked");
        write_routing_log(
            &repo.0,
            &[
                "2026-11-22T01:00:00+00:00\tevent=dispatch\ttask=task\tbranch=multiverse/task",
                "2026-11-22T01:10:00+00:00\tevent=result\ttask=task\tstatus=blocked\tstate=reconciled\trevisions=0\tpane=p1",
                "2026-11-22T01:20:00+00:00\tevent=supersede\ttask=task\tsupersedes=2\tsupersedes_when=2026-11-22T01:10:00+00:00\tstatus=done\tstate=verified\trevisions=0\treason=\"checked\"",
            ],
        );
        let script = fake_scanner("exit 0");
        store
            .merge("task", &secrets_scan_with(&script), &[])
            .unwrap();
        fs::remove_file(&script).ok();
    }

    /// Card `20261225-b-d9cf34`: a lane recorded failed-to-start and then
    /// adopted by an `event=started` has no recorded outcome, so its own
    /// `done` status file decides. Without the `started`, the failure does.
    #[test]
    fn merge_reads_the_status_file_of_an_adopted_failed_start() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        write_lane_task(&lane, "task", "done");
        let failed = [
            "2026-12-20T01:00:00+00:00\tevent=dispatch\ttask=task\tbranch=multiverse/task",
            "2026-12-20T01:06:00+00:00\tevent=result\ttask=task\tstatus=failed\tstate=failed-to-start\trevisions=0\tpane=p1",
        ];
        write_routing_log(&repo.0, &failed);
        let error = store.newest_outcome_done(&lane).unwrap_err();
        assert!(
            error.to_string().contains("\"failed\", not done"),
            "{error}"
        );

        let started = "2026-12-20T01:00:00+00:00\tevent=started\ttask=task\tpane=p1";
        write_routing_log(&repo.0, &[failed[0], failed[1], started]);
        store.newest_outcome_done(&lane).unwrap();
    }

    /// A supersede that corrects an *older* round's line never overrides
    /// the newer round's own recorded outcome.
    #[test]
    fn merge_ignores_a_supersede_of_an_older_rounds_outcome() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "owner");
        write_lane_task(&lane, "round-two", "blocked");
        write_routing_log(
            &repo.0,
            &[
                "2026-11-22T01:00:00+00:00\tevent=dispatch\ttask=owner\tbranch=multiverse/owner",
                "2026-11-22T01:10:00+00:00\tevent=result\ttask=owner\tstatus=blocked\tstate=reconciled\trevisions=0\tpane=p1",
                "2026-11-22T02:00:00+00:00\tevent=dispatch\ttask=round-two\tbranch=multiverse/owner",
                "2026-11-22T02:10:00+00:00\tevent=result\ttask=round-two\tstatus=blocked\tstate=reconciled\trevisions=0\tpane=p2",
                "2026-11-22T02:20:00+00:00\tevent=supersede\ttask=owner\tsupersedes=2\tsupersedes_when=2026-11-22T01:10:00+00:00\tstatus=done\tstate=verified\trevisions=0\treason=\"old\"",
            ],
        );
        let error = store
            .merge("owner", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("\"blocked\", not done")),
            "{error}"
        );
    }

    /// The status file is still the fallback while the newest round has no
    /// recorded outcome yet (written by the agent, not yet reconciled).
    #[test]
    fn merge_falls_back_to_the_newest_rounds_status_file_before_reconcile() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "owner");
        write_lane_task(&lane, "owner", "blocked");
        write_lane_task(&lane, "round-two", "done");
        write_routing_log(
            &repo.0,
            &[
                "2026-11-22T01:00:00+00:00\tevent=dispatch\ttask=owner\tbranch=multiverse/owner",
                "2026-11-22T01:10:00+00:00\tevent=result\ttask=owner\tstatus=blocked\tstate=reconciled\trevisions=0\tpane=p1",
                "2026-11-22T02:00:00+00:00\tevent=dispatch\ttask=round-two\tbranch=multiverse/owner",
            ],
        );
        let script = fake_scanner("exit 0");
        store
            .merge("owner", &secrets_scan_with(&script), &[])
            .unwrap();
        fs::remove_file(&script).ok();
    }

    // -- card 20261123-b-970200: --merge honours supersede, names paths --

    /// A lane with one committed change and no task files at all — what
    /// an abandoned round leaves behind (no status file, no result.md).
    fn abandoned_lane(store: &Worktrees, task: &str) -> Lane {
        let lane = store.create(task, "HEAD").unwrap();
        fs::write(lane.path.join("change.txt"), "lane work\n").unwrap();
        git(&lane.path, &["add", "change.txt"], None).unwrap();
        git(&lane.path, &["commit", "-m", "lane work"], None).unwrap();
        lane
    }

    /// `owner` abandoned at line 2, then resumed by a `dispatch --into`
    /// round (`round-two`) that never recorded an outcome or wrote a
    /// status file — the shape `tasks --supersede owner` must still be
    /// able to correct.
    const ABANDONED_THEN_RESUMED: &[&str] = &[
        "2026-11-23T01:00:00+00:00\tevent=dispatch\ttask=owner\trole=builder\tbranch=multiverse/owner",
        "2026-11-23T01:10:00+00:00\tevent=result\ttask=owner\tstatus=failed\tstate=abandoned: pane gone, no status file, lease expired after 60m\trevisions=0\tpane=p1",
        "2026-11-23T02:00:00+00:00\tevent=dispatch\ttask=round-two\trole=builder\tbranch=multiverse/owner",
    ];

    /// Card `20261123-b-970200` (1): abandoned -> resumed `--into` with
    /// no outcome -> `tasks --supersede owner --supersedes 2 --status
    /// done` merges without anyone hand-writing a status file or
    /// `result.md`. Before the supersede the refusal names both status
    /// paths it looked for.
    #[test]
    fn merge_honors_a_supersede_after_an_outcome_less_into_round() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = abandoned_lane(&store, "owner");
        write_routing_log(&repo.0, ABANDONED_THEN_RESUMED);
        let script = fake_scanner("exit 0");
        let secrets = secrets_scan_with(&script);

        let error = store.merge("owner", &secrets, &[]).unwrap_err();
        let missing = lane.path.join(".multiverse/tasks/round-two/status");
        assert!(
            matches!(&error, MergeError::Refused(m)
                if m.contains("round-two has no recorded terminal status")
                    && m.contains(&missing.display().to_string())),
            "{error}"
        );

        assert!(crate::tasks::append_supersede_if_absent(
            &repo.0,
            "owner",
            2,
            "done",
            "verified",
            "work checked by hand",
            0,
            None,
        )
        .unwrap());
        let result = store.merge("owner", &secrets, &[]).unwrap();
        assert_eq!(result.branch, "multiverse/owner");
        fs::remove_file(&script).ok();
    }

    /// The outcome-less round still decides against a supersede that
    /// corrects anything but the lane's newest recorded outcome line.
    #[test]
    fn merge_ignores_a_supersede_of_a_stale_line_after_an_outcome_less_round() {
        let repo = TempRepo::new();
        let store = repo.store();
        abandoned_lane(&store, "owner");
        write_routing_log(
            &repo.0,
            &[
                "2026-11-23T01:00:00+00:00\tevent=dispatch\ttask=owner\tbranch=multiverse/owner",
                "2026-11-23T01:10:00+00:00\tevent=result\ttask=owner\tstatus=failed\tstate=reconciled\trevisions=0\tpane=p1",
                "2026-11-23T02:00:00+00:00\tevent=dispatch\ttask=round-two\tbranch=multiverse/owner",
                "2026-11-23T02:10:00+00:00\tevent=result\ttask=round-two\tstatus=blocked\tstate=reconciled\trevisions=0\tpane=p2",
                "2026-11-23T03:00:00+00:00\tevent=dispatch\ttask=round-three\tbranch=multiverse/owner",
                "2026-11-23T03:10:00+00:00\tevent=supersede\ttask=owner\tsupersedes=2\tsupersedes_when=2026-11-23T01:10:00+00:00\tstatus=done\tstate=verified\trevisions=0\treason=\"stale\"",
            ],
        );
        let error = store
            .merge("owner", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m) if m.contains("round-three has no recorded terminal status")),
            "{error}"
        );
    }

    /// Card `20261123-b-970200` (2): a lane resumed by an `--into` round
    /// whose round is recorded `done` merges as done for the lane, even
    /// with no `result.md` on disk for either round.
    #[test]
    fn merge_takes_an_into_round_recorded_done_without_a_result_file() {
        let repo = TempRepo::new();
        let store = repo.store();
        abandoned_lane(&store, "owner");
        let mut log = ABANDONED_THEN_RESUMED.to_vec();
        log.push("2026-11-23T02:10:00+00:00\tevent=result\ttask=round-two\tstatus=done\tstate=reconciled\trevisions=0\tpane=p2");
        write_routing_log(&repo.0, &log);
        let script = fake_scanner("exit 0");
        let result = store
            .merge("round-two", &secrets_scan_with(&script), &[])
            .unwrap();
        assert_eq!(result.branch, "multiverse/owner");
        fs::remove_file(&script).ok();
    }

    /// Card `20261123-b-970200` (3): a recorded `done` whose `result.md`
    /// exists but is empty refuses by that file's path.
    #[test]
    fn merge_names_an_empty_result_md_under_a_recorded_done() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        let result_md = lane.path.join(".multiverse/tasks/task/result.md");
        fs::write(&result_md, "\n").unwrap();
        write_routing_log(
            &repo.0,
            &[
                "2026-11-23T01:00:00+00:00\tevent=dispatch\ttask=task\tbranch=multiverse/task",
                "2026-11-23T01:10:00+00:00\tevent=result\ttask=task\tstatus=done\tstate=reconciled\trevisions=0\tpane=p1",
            ],
        );
        let error = store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m)
                if m.contains("result.md is empty") && m.contains(&result_md.display().to_string())),
            "{error}"
        );
    }

    /// Card `20261123-b-970200` (3): on the status-file fallback, a
    /// `done` status with no `result.md` beside it refuses naming the
    /// exact missing path — never a bare "No such file or directory".
    #[test]
    fn merge_names_the_missing_result_md_behind_a_done_status_file() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        let result_md = lane.path.join(".multiverse/tasks/task/result.md");
        fs::remove_file(&result_md).unwrap();
        let error = store
            .merge("task", &secrets_scan_with(Path::new("gitleaks")), &[])
            .unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m)
                if m.contains(&format!("{} is missing", result_md.display()))),
            "{error}"
        );
    }

    /// `rewrite_lane_status` rewrites the copy inside the worktree a task
    /// ran in — its own, or the one an adopted id ran in — and does
    /// nothing for a task with no worktree.
    #[test]
    fn rewrite_lane_status_rewrites_the_worktree_copy_for_own_and_adopted_ids() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = redone_lane(&repo, &store);
        let written = rewrite_lane_status(&repo.0, "owner", "done")
            .unwrap()
            .unwrap();
        assert_eq!(written, lane.path.join(".multiverse/tasks/owner/status"));
        assert_eq!(fs::read_to_string(&written).unwrap(), "done\n");
        let adopted = rewrite_lane_status(&repo.0, "round-two", "done")
            .unwrap()
            .unwrap();
        assert_eq!(
            adopted,
            lane.path.join(".multiverse/tasks/round-two/status")
        );
        assert_eq!(rewrite_lane_status(&repo.0, "ghost", "done").unwrap(), None);
    }

    /// Card `20261122-b-4961e4` / `44d217a`: a gitignored `*.egg-info/`
    /// directory is on the built-in regenerable list, so `--merge` does
    /// not refuse it as an unrescued ignored file.
    #[test]
    fn merge_does_not_refuse_an_ignored_egg_info_directory() {
        let repo = TempRepo::new();
        fs::write(
            repo.0.join(".gitignore"),
            ".multiverse/\nignored/\n*.egg-info/\n",
        )
        .unwrap();
        git(&repo.0, &["commit", "-am", "ignore egg-info"], None).unwrap();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        let egg = lane.path.join("pkg/foo.egg-info");
        fs::create_dir_all(&egg).unwrap();
        fs::write(egg.join("PKG-INFO"), "Name: foo\n").unwrap();
        let script = fake_scanner("exit 0");
        store
            .merge("task", &secrets_scan_with(&script), &[])
            .unwrap();
        fs::remove_file(&script).ok();
    }

    /// Case 3: a gitignored `lane_setup` output (`prisma/generated/**`) is
    /// on the built-in regenerable list and never blocks a merge.
    #[test]
    fn merge_ignores_a_regenerable_prisma_client() {
        let repo = TempRepo::new();
        fs::write(
            repo.0.join(".gitignore"),
            ".multiverse/\nprisma/generated/\n",
        )
        .unwrap();
        git(&repo.0, &["commit", "-am", "ignore prisma client"], None).unwrap();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        let client = lane.path.join("prisma/generated/prisma");
        fs::create_dir_all(&client).unwrap();
        fs::write(client.join("browser.ts"), "export {}\n").unwrap();
        let script = fake_scanner("exit 0");
        store
            .merge("task", &secrets_scan_with(&script), &[])
            .unwrap();
        fs::remove_file(&script).ok();
    }

    /// Case 3, declared: an ignored path off the built-in list refuses by
    /// name with the `[lane_setup] regenerable` hint, and merges once the
    /// project declares it.
    #[test]
    fn merge_refuses_an_undeclared_ignored_file_and_accepts_it_once_declared() {
        let repo = TempRepo::new();
        let store = repo.store();
        let lane = done_lane(&store, "task");
        fs::create_dir_all(lane.path.join("ignored/gen")).unwrap();
        fs::write(lane.path.join("ignored/gen/client.ts"), "x\n").unwrap();
        let script = fake_scanner("exit 0");
        let secrets = secrets_scan_with(&script);
        let error = store.merge("task", &secrets, &[]).unwrap_err();
        assert!(
            matches!(&error, MergeError::Refused(m)
                if m.contains("unrescued ignored file: ignored/gen/client.ts")
                    && m.contains("[lane_setup] regenerable = [\"ignored/gen/\"]")
                    && m.contains("roster.toml")),
            "{error}"
        );
        store
            .merge("task", &secrets, &["ignored/gen/".to_string()])
            .unwrap();
        fs::remove_file(&script).ok();
    }

    #[test]
    fn regenerable_defaults_and_patterns_match_like_gitignore() {
        for path in [
            "prisma/generated/prisma/browser.ts",
            "apps/api/prisma/generated/index.js",
            "node_modules/x/index.js",
            "pkg/__pycache__/m.cpython-312.pyc",
            "src/mv.egg-info/PKG-INFO",
            "target/debug/x",
        ] {
            assert!(disposable_ignored(path), "{path}");
        }
        for path in ["prisma/generated", "notes.egg-info", "src/secret.env"] {
            assert!(!disposable_ignored(path), "{path}");
        }
        for relative in [
            "tasks/owner/venv",
            "tasks/owner/venv/bin/python",
            "tasks/owner/.venv",
            "tasks/owner/pkg/foo.egg-info",
            "tasks/owner/pkg/foo.egg-info/PKG-INFO",
            "tasks/owner/__pycache__",
            "tasks/owner/node_modules",
            "tasks/owner/.pytest_cache",
            "tasks/owner/target",
        ] {
            assert!(
                is_task_regenerable_cache(Path::new(relative), true),
                "{relative}"
            );
        }
        for (relative, expected) in [
            ("tasks/owner/target", false),
            ("tasks/owner/notes.egg-info", false),
            ("tasks/owner/venv/bin/python", true),
        ] {
            assert_eq!(
                is_task_regenerable_cache(Path::new(relative), false),
                expected,
                "{relative} as a file"
            );
        }
        for relative in [
            "tasks/owner/result.md",
            "tasks/owner/status",
            "tasks/owner/brief.md",
            "venv",
            "worktree-state/owner/venv",
        ] {
            assert!(
                !is_task_regenerable_cache(Path::new(relative), true),
                "{relative}"
            );
        }
        let cases: &[(&str, &str, bool)] = &[
            ("gen/", "gen/a.ts", true),
            ("gen/", "pkg/gen/a.ts", true),
            ("gen/", "gen", false),
            ("/gen/", "pkg/gen/a.ts", false),
            ("pkg/gen/", "pkg/gen/a.ts", true),
            ("pkg/gen/", "other/pkg/gen/a.ts", false),
            ("*.log", "logs/run.log", true),
            ("*.log", "run.log.txt", false),
            ("build-?/", "build-1/out", true),
            ("dist", "dist", true),
            ("dist", "dist/app.js", true),
        ];
        for (pattern, path, expected) in cases {
            assert_eq!(
                regenerable_pattern_matches(pattern, path),
                *expected,
                "{pattern} vs {path}"
            );
        }
    }

    /// Card `20261122-b-5815c2`: a lane with one unique commit and a
    /// finished, recorded-in-lane task — archivable only by authority.
    /// The commit's content names the task, so two lanes made within the
    /// same second never share a commit (card `20261123-b-3702c3`).
    fn finished_unmerged_lane(store: &Worktrees, task: &str) -> (Lane, String) {
        let lane = store.create(task, "HEAD").unwrap();
        fs::write(lane.path.join("feature"), format!("unique {task}\n")).unwrap();
        git(&lane.path, &["add", "feature"], None).unwrap();
        git(&lane.path, &["commit", "-m", "unique feature"], None).unwrap();
        let own_task_dir = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&own_task_dir).unwrap();
        fs::write(own_task_dir.join("status"), "done\n").unwrap();
        fs::write(own_task_dir.join("result.md"), "builder findings\n").unwrap();
        let tip = store.tip(task).unwrap();
        (lane, tip)
    }

    #[test]
    fn prune_archives_a_branch_its_archive_ref_already_holds_at_the_tip() {
        let repo = TempRepo::new();
        let store = repo.store();
        let task = "20261122-builder-4074d8";
        let (lane, tip) = finished_unmerged_lane(&store, task);
        let reference = format!("refs/multiverse/archive/{task}");
        git(&repo.0, &["update-ref", &reference, &tip], None).unwrap();

        let preview = store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        assert!(
            matches!(&preview[..], [PruneOutcome::WouldArchive { .. }]),
            "{preview:?}"
        );
        let outcomes = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        assert!(
            matches!(&outcomes[..], [PruneOutcome::Archived { tip: archived, .. }] if archived == &tip),
            "{outcomes:?}"
        );
        assert!(!lane.path.exists());
        assert!(!store.branch_exists(task).unwrap());
        assert_eq!(
            git(&repo.0, &["rev-parse", &reference], None)
                .unwrap()
                .trim(),
            tip
        );
    }

    #[test]
    fn prune_keeps_a_lane_whose_archive_ref_holds_a_different_commit_naming_both() {
        let repo = TempRepo::new();
        let store = repo.store();
        let task = "20261122-builder-4074d9";
        let (lane, tip) = finished_unmerged_lane(&store, task);
        let other = git(&repo.0, &["rev-parse", "HEAD"], None).unwrap();
        let other = other.trim();
        let reference = format!("refs/multiverse/archive/{task}");
        git(&repo.0, &["update-ref", &reference, other], None).unwrap();

        let outcomes = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        let [PruneOutcome::Kept { reason, .. }] = &outcomes[..] else {
            panic!("{outcomes:?}");
        };
        assert!(reason.contains(&other[..12]), "{reason}");
        assert!(reason.contains(&tip[..12]), "{reason}");
        assert!(lane.path.exists());
        assert_eq!(store.tip(task).unwrap(), tip);
        assert_eq!(
            git(&repo.0, &["rev-parse", &reference], None)
                .unwrap()
                .trim(),
            other
        );
    }

    #[test]
    fn prune_removes_a_lane_whose_branch_was_already_retired() {
        let repo = TempRepo::new();
        let store = repo.store();
        let task = "20261122-builder-4074da";
        let (lane, tip) = finished_unmerged_lane(&store, task);
        git(
            &repo.0,
            &[
                "update-ref",
                &format!("refs/multiverse/archive/{task}"),
                &tip,
            ],
            None,
        )
        .unwrap();
        git(
            &repo.0,
            &["update-ref", "-d", &format!("refs/heads/{}", lane.branch)],
            None,
        )
        .unwrap();

        let preview = store
            .prune(&mut Observer::idle(), false, true, &[])
            .unwrap();
        assert!(
            matches!(&preview[..], [PruneOutcome::WouldRemove { branch_refusal: Some(r), .. }] if r == BRANCH_ALREADY_RETIRED),
            "{preview:?}"
        );
        let outcomes = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        let [PruneOutcome::Removed {
            branch_refusal: Some(refusal),
            rescued,
            ..
        }] = &outcomes[..]
        else {
            panic!("{outcomes:?}");
        };
        assert_eq!(refusal, BRANCH_ALREADY_RETIRED);
        assert!(!lane.path.exists());
        assert!(
            rescued.iter().any(|path| path.ends_with("status")),
            "{rescued:?}"
        );
        assert_eq!(
            fs::read_to_string(repo.0.join(".multiverse/tasks").join(task).join("status")).unwrap(),
            "done\n"
        );
        assert!(!store.branch_exists(task).unwrap());
        assert!(registered_paths(&store)
            .iter()
            .all(|path| path != &lane.path));
    }

    #[test]
    fn prune_keeps_a_branchless_lane_with_changes_or_a_commit_on_no_other_ref() {
        let repo = TempRepo::new();
        let store = repo.store();
        let dirty = "20261122-builder-4074db";
        let (dirty_lane, tip) = finished_unmerged_lane(&store, dirty);
        git(
            &repo.0,
            &[
                "update-ref",
                &format!("refs/multiverse/archive/{dirty}"),
                &tip,
            ],
            None,
        )
        .unwrap();
        git(
            &repo.0,
            &[
                "update-ref",
                "-d",
                &format!("refs/heads/{}", dirty_lane.branch),
            ],
            None,
        )
        .unwrap();
        fs::write(dirty_lane.path.join("feature"), "edited\n").unwrap();

        let unreferenced = "20261122-builder-4074dc";
        let (bare_lane, bare_tip) = finished_unmerged_lane(&store, unreferenced);
        assert_ne!(
            tip, bare_tip,
            "the dirty lane's archive ref must not hold the bare tip"
        );
        git(
            &repo.0,
            &[
                "update-ref",
                "-d",
                &format!("refs/heads/{}", bare_lane.branch),
            ],
            None,
        )
        .unwrap();

        let outcomes = store
            .prune(&mut Observer::idle(), false, false, &[])
            .unwrap();
        let reason = |task: &str| match outcomes.iter().find(|o| outcome_task(o) == task) {
            Some(PruneOutcome::Kept { reason, .. }) => reason.clone(),
            other => panic!("{task}: {other:?}"),
        };
        assert_eq!(reason(dirty), "lane has uncommitted changes");
        let bare = reason(unreferenced);
        assert!(
            bare.contains("is on no other ref") && bare.contains(&bare_tip[..12]),
            "{bare}"
        );
        assert!(dirty_lane.path.exists());
        assert!(bare_lane.path.exists());
    }

    #[test]
    fn prune_keeps_a_lane_missing_its_git_file_and_still_removes_the_rest() {
        let repo = TempRepo::new();
        let store = repo.store();
        let broken = "20261201-builder-22d2a1";
        let clean = "20261201-builder-22d2a2";
        let broken_lane = store.create(broken, "HEAD").unwrap();
        let clean_lane = store.create(clean, "HEAD").unwrap();
        fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-12-01T00:00:00+00:00\tevent=result\ttask={broken}\tstatus=done\n\
                 2026-12-01T00:00:00+00:00\tevent=result\ttask={clean}\tstatus=done\n"
            ),
        )
        .unwrap();
        let git_file = broken_lane.path.join(".git");
        fs::remove_file(&git_file).unwrap();
        // Sorted first, so a pass that aborts on it never reaches `clean`.
        assert!(broken < clean);

        // `allow_ignored` is the pass whose parent-repo judgement used to
        // let the broken lane through to `git worktree remove`, whose
        // failure then aborted the whole pass.
        for (dry_run, allow_ignored) in [(true, false), (true, true), (false, true)] {
            let outcomes = store
                .prune_with_ignored(
                    &mut Observer::idle(),
                    true,
                    dry_run,
                    allow_ignored,
                    true,
                    &[],
                )
                .unwrap_or_else(|error| panic!("dry_run={dry_run}: {error}"));
            let Some(PruneOutcome::Kept { reason, .. }) =
                outcomes.iter().find(|o| outcome_task(o) == broken)
            else {
                panic!("dry_run={dry_run}: {outcomes:?}");
            };
            assert!(
                reason.contains(&git_file.display().to_string()),
                "dry_run={dry_run}: {reason}"
            );
            let removed = outcomes.iter().find(|o| outcome_task(o) == clean);
            if dry_run {
                assert!(
                    matches!(removed, Some(PruneOutcome::WouldRemove { .. })),
                    "{outcomes:?}"
                );
            } else {
                assert!(
                    matches!(removed, Some(PruneOutcome::Removed { .. })),
                    "{outcomes:?}"
                );
            }
        }
        assert!(broken_lane.path.exists());
        assert!(!clean_lane.path.exists());
        assert!(!store.branch_exists(clean).unwrap());
        assert!(store.branch_exists(broken).unwrap());
    }

    /// Card `20261206-b-323bf5`: `.multiverse/worktrees.lock` exposes the live
    /// holder's pid while `prune` holds the flock, then clears its pid content
    /// on clean release so no stale pid remains after `prune` returns.
    #[test]
    fn prune_clears_worktrees_lock_pid_on_release() {
        struct LockSpyObserver {
            lock_path: PathBuf,
            observed_during_prune: Vec<String>,
        }

        impl LaneObserver for LockSpyObserver {
            fn check(&mut self, _lane: &Lane, _force: bool) -> Result<()> {
                self.observed_during_prune
                    .push(fs::read_to_string(&self.lock_path).unwrap());
                Ok(())
            }

            fn record_prune(
                &mut self,
                _lane: &Lane,
                _task_records: &[crate::index::IndexedRecord],
            ) -> Result<()> {
                Ok(())
            }
        }

        let repo = TempRepo::new();
        let store = repo.store();
        let task = "20261206-builder-323bf5";
        let lane = store.create(task, "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks").join(task);
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();

        let lock_path = repo.0.join(".multiverse/worktrees.lock");
        // Seed a stale pid (as a crashed holder would leave behind) to verify
        // a clean prune overwrites it while running and clears it on exit.
        fs::write(&lock_path, "999999\n").unwrap();

        let mut observer = LockSpyObserver {
            lock_path: lock_path.clone(),
            observed_during_prune: Vec::new(),
        };
        let outcomes = store.prune(&mut observer, true, false, &[]).unwrap();
        assert!(
            matches!(&outcomes[..], [PruneOutcome::Removed { .. }]),
            "expected Removed, got {outcomes:?}"
        );
        let expected_pid = format!("{}\n", std::process::id());
        assert!(
            !observer.observed_during_prune.is_empty(),
            "observer must have run while prune held the worktree lock"
        );
        assert!(
            observer
                .observed_during_prune
                .iter()
                .all(|content| content == &expected_pid),
            "expected live pid {expected_pid:?} while prune held lock, got {:?}",
            observer.observed_during_prune
        );
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            "",
            "worktrees.lock must not retain a stale pid after prune returns"
        );
        let file = File::open(&lock_path).unwrap();
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .expect("prune released the worktree lock");
    }

    /// Card `20261206-b-323bf5`: clearing `.multiverse/worktrees.lock` on
    /// release preserves its inode, so two concurrent acquirers still
    /// serialize cleanly without clobbering the live holder's pid.
    #[test]
    fn concurrent_worktree_lock_acquirers_serialize_and_clear_pid() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc};

        let repo = TempRepo::new();
        let root = repo.0.clone();
        let lock_path = root.join(".multiverse/worktrees.lock");
        let expected_pid = format!("{}\n", std::process::id());

        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let (second_starting_tx, second_starting_rx) = mpsc::channel();
        let (second_acquired_tx, second_acquired_rx) = mpsc::channel();

        let first = lock(&root).unwrap();
        let held_descriptors = test_support::open_descriptors(&lock_path);
        let prev = active.fetch_add(1, Ordering::SeqCst);
        assert_eq!(prev, 0);
        max_active.fetch_max(1, Ordering::SeqCst);
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), expected_pid);

        let root_for_second = root.clone();
        let lock_for_second = lock_path.clone();
        let expected_for_second = expected_pid.clone();
        let active_for_second = Arc::clone(&active);
        let max_for_second = Arc::clone(&max_active);
        let handle = thread::spawn(move || {
            second_starting_tx.send(()).unwrap();
            let second = lock(&root_for_second).unwrap();
            let now = active_for_second.fetch_add(1, Ordering::SeqCst) + 1;
            max_for_second.fetch_max(now, Ordering::SeqCst);
            second_acquired_tx.send(()).unwrap();
            assert_eq!(
                fs::read_to_string(&lock_for_second).unwrap(),
                expected_for_second
            );
            active_for_second.fetch_sub(1, Ordering::SeqCst);
            drop(second);
        });

        second_starting_rx.recv().unwrap();
        // Card `20261212-b-dd1ba7`: a positive signal, not a sleep. Each
        // acquirer opens the lock file twice (its pid file, then the
        // flock), so the second has reached the flock poll once both of its
        // descriptors are open; one that skipped the lock never opens the
        // second and this wait fails. Then wait out a few 50ms polls so the
        // pid check below sees any clobber.
        test_support::wait_for_open_descriptors(&lock_path, held_descriptors + 2);
        thread::sleep(Duration::from_millis(180));
        assert!(
            matches!(
                second_acquired_rx.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ),
            "second acquirer entered critical section while first still held the lock"
        );
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            expected_pid,
            "contending acquirer must not clear or clobber the active holder's pid"
        );

        active.fetch_sub(1, Ordering::SeqCst);
        drop(first);

        second_acquired_rx
            .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
            .expect("second acquirer should acquire lock once first releases");
        handle.join().unwrap();

        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "concurrent worktree lock acquirers overlapped"
        );
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            "",
            "worktrees.lock must be empty after the final acquirer releases"
        );
        let file = File::open(&lock_path).unwrap();
        rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)
            .expect("worktree lock is free after both acquirers exit");
    }

    #[test]
    fn reentrant_worktree_lock_keeps_pid_until_outer_releases() {
        let repo = TempRepo::new();
        let lock_path = repo.0.join(".multiverse/worktrees.lock");
        let expected_pid = format!("{}\n", std::process::id());

        let outer = lock(&repo.0).unwrap();
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), expected_pid);

        let inner = lock(&repo.0).unwrap();
        drop(inner);
        assert_eq!(
            fs::read_to_string(&lock_path).unwrap(),
            expected_pid,
            "dropping a reentrant inner guard must not wipe the outer holder's pid"
        );

        drop(outer);
        assert_eq!(fs::read_to_string(&lock_path).unwrap(), "");
    }

    fn registered_paths(store: &Worktrees) -> Vec<PathBuf> {
        let listed = git(
            &store.project,
            &["worktree", "list", "--porcelain", "-z"],
            None,
        )
        .unwrap();
        listed
            .split('\0')
            .filter_map(|field| field.strip_prefix("worktree "))
            .map(PathBuf::from)
            .collect()
    }
}
