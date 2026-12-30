//! `multiverse down`/`multiverse up`: fleet-wide pause and resume (card
//! `20261116-b-f0612d`, Lane B — see
//! `.multiverse/inputs/20261116-builder-6181a3/fleet-up-down-design.md` for
//! the full design this file is a bounded port of).
//!
//! Thin CLI orchestration over what already exists: `halt`
//! (`mv_state::halt`), the PASSDOWN sidecar contract Lane A added to
//! `mv_engine::nexus_seed` (`resolve_passdown`/`PASSDOWN_FILE`/
//! `WRAP_PROMPT`), and `start`'s own launch path (`commands::start::run`,
//! called in-process here — never a second `multiverse` process). This
//! file never touches docker/compose, never commits or merges, never
//! prunes a worktree, and never passes `--force`
//! to a workspace close. A Nexus does the project-specific wrap/bring-up
//! work — from the prompt `down` delivers, or from the seed `up`'s `start`
//! call re-renders once Lane A's resume hook sees a pending PASSDOWN.
//!
//! `down`: halt new dispatch with a `fleet down: ` reason, ask each open
//! project's Nexus to wrap (one prompt per project, delivered through the
//! same [`mv_engine::runner::deliver_prompt_to`] `start --reseed` already
//! uses), wait for `.multiverse/passdown.state` to read `wrapped` with a
//! non-empty `PASSDOWN.md` behind it, then close the workspace. A project
//! with no open workspace is skipped with a warning unless it is already
//! wrapped — `down` never starts an agent as a side effect of itself.
//!
//! Bare `up` detects an active upgrade manifest and resumes its previously
//! open, autostart-enabled projects hub-first, requiring explicit `up`
//! acknowledgements before consuming it and clearing the original prep halt.
//! Without an active manifest (or with explicit project names), `up` starts
//! every targeted project in-process (so a pending PASSDOWN
//! is resumed exactly the way an ordinary `start`/`--reseed` already
//! would, once Lane A's seed hook lands), then wait on whichever of those
//! projects were pending or wrapped *before* this call until their
//! sidecar reads `up`, and clear the halt only when its reason still
//! carries the `fleet down: ` prefix this command writes — never a
//! `maintenance` halt or any other operator-set reason.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{fs, thread};

use clap::ArgMatches;
use mv_config::load::{Account, Config, Project};
use mv_engine::fleet_start::{close_workspace, FleetState};
use mv_engine::mv_herdr::argv;
use mv_engine::nexus_seed::{
    capture_upgrade_recovery, persist_upgrade_recovery, read_passdown_state, resolve_passdown,
    upgrade_wrap_prompt, PASSDOWN_FILE, PASSDOWN_STATE_FILE, UPGRADE_RECOVERY_FILE, WRAP_PROMPT,
};
use mv_engine::runner::{deliver_prompt_to, dialog_or_menu_reason, Herdr, ProcessHerdr, Timing};
use mv_state::activity::HUB_PROJECT_NAME;
use mv_state::halt::{
    clear_halt_state, clear_project_halt_if_prefix, format_halt_line, format_project_halt_line,
    read_halt_state, read_project_halt_states, write_halt_state, write_project_halt_state,
    HaltState,
};
use mv_state::lifecycle::{
    self as manifest_store, DispatchQueueEntry, FleetSnapshot, LaneRescueReport, LifecycleManifest,
    ManifestState, PassdownRef, PassdownState, ProdStopState, ProjectSnapshot,
};
use mv_state::queue_store::QueueStore;
use time::OffsetDateTime;

use super::doctor::{project_path, resolve_config_path, state_dir_from_config, utc_timestamp};
use super::start::find_reseed_target;
use super::{is_retired_role_key_error, MIGRATE_FIX_LINE};
use crate::exit::{Failure, ERROR, NEEDS_CONFIG};

/// Design §6 Q1's recommended default: 30 minutes, `0` meaning forever.
const DEFAULT_WRAP_TIMEOUT_SECS: u64 = 1800;

/// The halt reason prefix `down` writes, and the only one `up` is allowed
/// to clear — a `halt on --reason maintenance` (or any other operator
/// reason) must survive `up` untouched (design decision 4 / Q3).
const HALT_REASON_PREFIX: &str = "fleet down: ";

/// The halt reason prefix `upgrade-prep` / `down --for-upgrade` writes when it
/// creates or renews a prep-owned fleet halt (card `20261204-b-a5fa56`).
const UPGRADE_HALT_REASON_PREFIX: &str = "fleet upgrade-prep: ";

/// Exact readiness line printed by `upgrade-prep` / `down --for-upgrade` only
/// after every selected project has completed and the manifest has been saved
/// in [`ManifestState::Ready`].
const SAFE_TO_SHUT_DOWN_LINE: &str = "Safe to shut down / upgrade now";

/// Matches `stop.rs`'s own `LABEL_WIDTH`; duplicated rather than imported
/// since that one is private to its file.
const LABEL_WIDTH: usize = 21;

/// Same fix as `start.rs`/`stop.rs`'s own `print_config_load_error` (card
/// `20261102-b-4a5e3c`): each file in this crate keeps its own copy
/// rather than a shared helper, and this one does the same.
fn print_config_load_error(message: &str) {
    println!("config error: {message}");
    if is_retired_role_key_error(message) {
        println!("{MIGRATE_FIX_LINE}");
    } else {
        println!("Run `multiverse doctor` for a full readiness check.");
    }
}

fn load_config_or_report(args: &ArgMatches) -> Result<(PathBuf, Config), Failure> {
    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    if !config_path.is_file() {
        println!(
            "config error: no config file found at {}\nRun `multiverse doctor` for a full readiness check.",
            config_path.display()
        );
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    let config = mv_config::load::load_config(&config_path).map_err(|error| {
        print_config_load_error(&error.to_string());
        Failure::Reported(NEEDS_CONFIG)
    })?;
    if config.projects.is_empty() {
        println!("No projects configured.");
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    Ok((config_path, config))
}

/// The positional `projects...`, defaulting to every configured project
/// sorted by name (including the hub) — `up`'s own "`start --all`'s
/// wanted list, without the name-the-projects refusal" default (design
/// decision 8), reused by `down` too.
fn select_projects<'a>(
    config: &'a Config,
    requested: &[String],
) -> Result<Vec<&'a Project>, Failure> {
    if requested.is_empty() {
        let mut projects: Vec<&Project> = config.projects.values().collect();
        projects.sort_by(|a, b| a.name.cmp(&b.name));
        return Ok(projects);
    }
    let unknown: Vec<&String> = requested
        .iter()
        .filter(|name| !config.projects.contains_key(*name))
        .collect();
    if !unknown.is_empty() {
        if let Some(err) = super::renamed_projects_error(config, &unknown) {
            return Err(err);
        }
        let mut configured: Vec<&str> = config.projects.keys().map(String::as_str).collect();
        configured.sort_unstable();
        let names: Vec<&str> = unknown.iter().map(|name| name.as_str()).collect();
        eprintln!(
            "no such project: {}; configured: {} (see `multiverse projects`)",
            names.join(", "),
            configured.join(", ")
        );
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    Ok(requested
        .iter()
        .map(|name| &config.projects[name])
        .collect())
}

/// Projects first, hub last — design §4 "Home order": both the wrap
/// prompt and the post-wrap close want the hub seeing every project's
/// wrap before its own.
fn hub_last(mut projects: Vec<&Project>) -> Vec<&Project> {
    projects.sort_by_key(|project| (project.name == HUB_PROJECT_NAME, project.name.clone()));
    projects
}

/// `id`'s `--timeout SECONDS`, a finite non-negative number with `0`
/// meaning forever — deliberately a *different* arg id than the shared
/// `timeout()` helper's `"timeout"` (used by `dispatch`/`council`), whose
/// global `commands::validate` requires a strictly positive value. `down`/
/// `up` need `0` to mean "wait forever" (design §6 Q1), so each keeps its
/// own id (`down-timeout`/`up-timeout`) and validates it here instead.
fn parse_timeout(args: &ArgMatches, id: &str) -> Result<Duration, Failure> {
    match args.get_one::<String>(id) {
        None => Ok(Duration::from_secs(DEFAULT_WRAP_TIMEOUT_SECS)),
        Some(raw) => {
            let seconds: f64 = raw
                .parse()
                .ok()
                .filter(|n: &f64| n.is_finite() && *n >= 0.0)
                .ok_or_else(|| {
                    Failure::Operation(
                        "--timeout must be a finite, non-negative number of seconds (0 means \
                         wait forever)"
                            .to_string(),
                    )
                })?;
            Ok(if seconds == 0.0 {
                Duration::MAX
            } else {
                Duration::from_secs_f64(seconds)
            })
        }
    }
}

fn describe_timeout(timeout: Duration) -> String {
    if timeout == Duration::MAX {
        "no timeout".to_string()
    } else {
        format!("{}s", timeout.as_secs())
    }
}

// --- the sidecar: read/write only, never parsed for its own prompt text
// (that vocabulary belongs to `nexus_seed.rs`; this file only checks the
// handful of values the design's §2 sidecar table gives a CLI-visible
// meaning). ---------------------------------------------------------------

fn sidecar_path(repository: &Path) -> PathBuf {
    mv_core::path::join(repository, PASSDOWN_STATE_FILE)
}

/// Only an absent sidecar is `None`; unknown/empty values, non-regular files
/// (including symlinks), and all other read errors refuse decisions.
pub(crate) fn sidecar_value(repository: &Path) -> io::Result<Option<String>> {
    read_passdown_state(repository)
}

/// Preserve unknown text only for lifecycle snapshots and an operator's `down`
/// replacement. Automatic decisions use the checked `sidecar_value` reader.
fn sidecar_text(repository: &Path) -> io::Result<Option<String>> {
    let path = sidecar_path(repository);
    let result = fs::symlink_metadata(&path).and_then(|metadata| {
        if !metadata.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected a regular file; refusing symlinks and other file types",
            ));
        }
        fs::read_to_string(&path)
    });
    match result {
        Ok(text) => Ok(Some(text.trim().to_string())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("passdown.state unreadable at {}: {error}; inspect it, then remove it or restore a known value", path.display()),
        )),
    }
}

fn sidecar_is(repository: &Path, expected: &str) -> bool {
    match sidecar_value(repository) {
        Ok(value) => value.as_deref() == Some(expected),
        Err(error) => {
            eprintln!("warning: {error}; confirmation withheld");
            false
        }
    }
}

/// Refuses a pre-planted symlink at `path` before it is created, chmod'd,
/// or opened for write. `write_sidecar` calls this on both `.multiverse`
/// itself and the sidecar file: either can be swapped for a symlink by
/// anything that can plant content in the project tree ahead of a `down`
/// run, and `fs::set_permissions`/`OpenOptions::open` both follow a
/// symlink by default. The existing primitive for exactly this,
/// `guarded_path` (`crates/mv-state/src/worktrees.rs:447`), is
/// `pub(crate)` to `mv-state` and this lane's write scope excludes
/// `lib.rs`, so widening its visibility is out of reach here; this
/// restates the same `symlink_metadata` check rather than inventing a
/// different one. A `NotFound` is not a refusal — the sidecar's parent or
/// the sidecar itself is allowed to not exist yet.
fn refuse_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing a symlink at {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Write `value` atomically at 0600, creating `.multiverse/` at 0700 if
/// needed — via [`mv_core::atomic::write_atomic`] (same-directory temp file,
/// fsync, 0600, rename, parent-dir fsync) under a per-file advisory lock so
/// concurrent readers never observe an empty or truncated file.
///
/// Refuses a symlinked `.multiverse` directory, lock file, or target file
/// rather than writing through any of them (see [`refuse_symlink`]). Even if
/// a symlink were swapped in after the pre-check, `rename(2)` replaces the
/// directory entry itself rather than following it into the target.
pub(crate) fn write_sidecar(repository: &Path, value: &str) -> io::Result<()> {
    write_private_file(&sidecar_path(repository), value)
}

/// Replace a sidecar only if it still matches the caller's decision. The
/// comparison and atomic write share `ensure_pending_sidecar`'s lock, so a
/// quota pass cannot overwrite a newer fleet-down request.
pub(crate) fn compare_and_write_sidecar(
    repository: &Path,
    expected: Option<&str>,
    value: &str,
) -> io::Result<bool> {
    let path = sidecar_path(repository);
    let _lock = lock_private_file(&path)?;
    refuse_symlink(&path)?;
    if sidecar_value(repository)?.as_deref() != expected {
        return Ok(false);
    }
    mv_core::atomic::write_atomic(&path, value.as_bytes())?;
    Ok(true)
}

/// Write the stub `PASSDOWN.md` `sweep --tick` leaves for a quota park
/// whose Nexus never confirmed (card `20261130-b-f39dae`), with the same
/// symlink refusal, atomic replacement, and 0600/0700 posture as
/// [`write_sidecar`].
pub(crate) fn write_passdown(repository: &Path, text: &str) -> io::Result<()> {
    write_private_file(&mv_core::path::join(repository, PASSDOWN_FILE), text)
}

/// The quota park record `sweep --tick` keeps next to the sidecar (card
/// `20261130-b-f39dae`, slice 4: which pool and seat parked, its reset
/// clock, and where it resumed), relative to the project root.
pub(crate) const QUOTA_PARK_FILE: &str = ".multiverse/quota-park.state";

/// Write [`QUOTA_PARK_FILE`] with the same symlink refusal, atomic
/// replacement, and 0600/0700 posture as [`write_sidecar`].
pub(crate) fn write_quota_park(repository: &Path, text: &str) -> io::Result<()> {
    write_private_file(&mv_core::path::join(repository, QUOTA_PARK_FILE), text)
}

fn private_file_lock_path(path: &Path) -> PathBuf {
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    PathBuf::from(lock_path)
}

fn lock_private_file(path: &Path) -> io::Result<mv_core::lock::LockGuard> {
    if let Some(parent) = path.parent() {
        refuse_symlink(parent)?;
        fs::create_dir_all(parent)?;
        refuse_symlink(parent)?;
        mv_core::private::restrict_dir(parent)?;
    }
    refuse_symlink(path)?;
    let lock_path = private_file_lock_path(path);
    refuse_symlink(&lock_path)?;
    let guard =
        mv_core::lock::acquire_default(&lock_path, "lifecycle").map_err(|error| match error {
            mv_core::lock::LockError::Timeout(timeout) => {
                io::Error::new(io::ErrorKind::TimedOut, timeout.to_string())
            }
            mv_core::lock::LockError::Io(io_err) => io_err,
        })?;
    Ok(guard)
}

/// [`write_sidecar`]'s body, for any file directly inside `.multiverse/`.
fn write_private_file(path: &Path, value: &str) -> io::Result<()> {
    let _lock = lock_private_file(path)?;
    refuse_symlink(path)?;
    mv_core::atomic::write_atomic(path, value.as_bytes())
}

/// Idempotent per design §5: a repeat `down` on a project already
/// `pending` just rewrites the same value; one already `wrapped` is never
/// rewound back to `pending` — that would discard wrap progress a Nexus
/// already recorded. Serialized under the sidecar's lock so a concurrent
/// transition to `wrapped` cannot be overwritten.
fn ensure_pending_sidecar(repository: &Path) -> io::Result<()> {
    ensure_pending_sidecar_with(repository, &mut io::stdout())
}

fn ensure_pending_sidecar_with(repository: &Path, output: &mut impl Write) -> io::Result<()> {
    let path = sidecar_path(repository);
    let _lock = lock_private_file(&path)?;
    refuse_symlink(&path)?;
    let replaced = match sidecar_value(repository) {
        Ok(value) if value.as_deref() == Some("wrapped") => return Ok(()),
        Ok(_) => None,
        // `down` is an explicit operator action. Preserve its ability to
        // replace unknown text, but still refuse invalid UTF-8 or file types.
        Err(error) if error.kind() == io::ErrorKind::InvalidData => sidecar_text(repository)?,
        Err(error) => return Err(error),
    };
    write_private_file(&path, "pending")?;
    if let Some(value) = replaced {
        writeln!(
            output,
            "replaced unknown passdown.state value {value:?} with pending at {}",
            path.display()
        )?;
    }
    Ok(())
}

pub(crate) fn passdown_nonempty(repository: &Path) -> bool {
    fs::metadata(mv_core::path::join(repository, PASSDOWN_FILE))
        .map(|metadata| metadata.len() > 0)
        .unwrap_or(false)
}

/// Design §2's acceptance rule: `wrapped` alone is not enough — the
/// document behind it must exist and be non-empty.
fn wrap_confirmed(repository: &Path) -> bool {
    sidecar_is(repository, "wrapped") && passdown_nonempty(repository)
}

/// The quota-park twin of [`wrap_confirmed`] (card `20261130-b-f39dae`):
/// `quota-wrapped` with a non-empty `PASSDOWN.md` behind it. `sweep
/// --tick` closes such a project once its agents settle, and `down` reports
/// a closed one as already parked rather than skipped.
pub(crate) fn quota_wrap_confirmed(repository: &Path) -> bool {
    sidecar_is(repository, "quota-wrapped") && passdown_nonempty(repository)
}

/// `up`'s bring-up check uses [`resolve_passdown`] for readable or missing
/// sidecars. Check readability first: that resolver also returns `None`
/// without a PASSDOWN document, which must not confirm an unreadable sidecar.
fn bring_up_confirmed(repository: &Path) -> bool {
    match sidecar_value(repository) {
        Ok(_) => resolve_passdown(repository).is_none(),
        Err(error) => {
            eprintln!("warning: {error}; confirmation withheld");
            false
        }
    }
}

/// Sleep for `poll`, clamped to whatever remains of `budget`. The same
/// shape as `mv_engine::fleet_start`'s own private `pause`, restated here
/// because that one is not `pub` and this lane's write scope does not
/// reach `fleet_start.rs`. Returns whether there was budget left to sleep
/// through; `budget == Duration::MAX` (the `--timeout 0` "forever" case)
/// never runs out, since `Instant::elapsed()` can never catch up to it.
fn pause(start: Instant, budget: Duration, poll: Duration) -> bool {
    let remaining = budget.saturating_sub(start.elapsed());
    if remaining.is_zero() {
        return false;
    }
    thread::sleep(poll.min(remaining));
    true
}

/// Poll `confirmed(repository)` every `poll`, up to `timeout`, checking
/// once more after the budget runs out so a flip that lands exactly at
/// the boundary is not missed.
fn wait_until(
    repository: &Path,
    confirmed: impl Fn(&Path) -> bool,
    timeout: Duration,
    poll: Duration,
) -> bool {
    let start = Instant::now();
    loop {
        if confirmed(repository) {
            return true;
        }
        if !pause(start, timeout, poll) {
            return confirmed(repository);
        }
    }
}

/// Design §4: "Poll 5s." Kept as a parameter on [`wait_until`] rather than
/// hard-coded there, so this module's own tests can drive the same
/// mechanism at a poll interval small enough to stay fast.
const WRAP_POLL: Duration = Duration::from_secs(5);

// --- talking to the live Nexus --------------------------------------------

/// `(seat, short)` for `naming::agent_name` — Python-style `naming_parts`
/// in `start.rs`, restated here since that one is a private helper this
/// lane's write scope does not reach.
fn naming_parts<'a>(project: &'a Project, seat: &'a Account) -> (&'a str, &'a str) {
    (seat.short.as_str(), project.short.as_deref().unwrap_or(""))
}

/// Deliver the fixed [`WRAP_PROMPT`] using the same named/claim/label
/// lookup as `start --reseed` ([`find_reseed_target`]). Unnamed recovery
/// requires an agent rooted at the project root in its own workspace.
/// A labelled pane with no listed agent is still a valid target. A blocked
/// pane is reported, never typed into.
fn deliver_wrap_prompt<H: Herdr>(
    herdr: &mut H,
    fleet: &FleetState,
    project: &Project,
    path: &Path,
    seat_account: Option<&Account>,
    timing: &Timing,
) -> Result<(), String> {
    deliver_wrap_text(
        herdr,
        fleet,
        project,
        path,
        seat_account,
        WRAP_PROMPT,
        timing,
    )
}

/// [`deliver_wrap_prompt`] with the prompt text supplied by the caller —
/// `sweep --tick`'s quota park delivers
/// [`mv_engine::nexus_seed::quota_wrap_prompt`] through this same lookup
/// and blocked-pane refusal (card `20261130-b-f39dae`).
pub(crate) fn deliver_wrap_text<H: Herdr>(
    herdr: &mut H,
    fleet: &FleetState,
    project: &Project,
    path: &Path,
    seat_account: Option<&Account>,
    prompt: &str,
    timing: &Timing,
) -> Result<(), String> {
    let account = seat_account.ok_or_else(|| "no interactive seat is configured".to_string())?;
    let (seat, short) = naming_parts(project, account);
    let (agent_name, live) = find_reseed_target(herdr, fleet, &project.name, path, seat, short)
        .ok_or_else(|| "its Nexus pane could not be found".to_string())?;
    if live.is_blocked() {
        return Err(format!(
            "{agent_name} is blocked and may never read the wrap prompt — clear it, then retry"
        ));
    }
    deliver_prompt_to(
        herdr,
        &agent_name,
        &live.pane_id,
        prompt,
        account.kind.as_str(),
        live.state_change_seq,
        timing,
    )
    .map_err(|error| error.to_string())?;
    // A successful ordinary down/quota wrap starts a different recovery
    // cycle. Its next seed must not replay an earlier upgrade snapshot.
    match fs::remove_file(mv_core::path::join(path, UPGRADE_RECOVERY_FILE)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("could not retire old upgrade recovery: {error}")),
    }
}

/// The only upgrade-prep wake: direct delivery deliberately bypasses the
/// ordinary activity nudge's halt gate. Only an idle/done, readable Nexus
/// composer may receive it; no keystrokes go to blocked or vendor dialogs.
fn deliver_upgrade_wrap_prompt<H: Herdr>(
    herdr: &mut H,
    fleet: &FleetState,
    project: &Project,
    path: &Path,
    seat_account: Option<&Account>,
    timing: &Timing,
    prompt: &str,
) -> Result<(), String> {
    let account = seat_account.ok_or_else(|| "no interactive seat is configured".to_string())?;
    let (seat, short) = naming_parts(project, account);
    let (name, live) = find_reseed_target(herdr, fleet, &project.name, path, seat, short)
        .ok_or_else(|| "its Nexus pane could not be found".to_string())?;
    if !live.is_ready_for_input() {
        return Err(format!("{name} is not idle/done; nothing was sent"));
    }
    let visible = herdr
        .call(
            &argv::agent_read(&name, Some("visible"), None),
            Duration::from_secs(30),
        )
        .map_err(|error| error.to_string())?;
    if !visible.ok() {
        return Err("its Nexus pane could not be read; nothing was sent".into());
    }
    if let Some(reason) = dialog_or_menu_reason(&visible.stdout, account.kind.as_str()) {
        return Err(format!("{name} is parked on a {reason}; nothing was sent"));
    }
    deliver_prompt_to(
        herdr,
        &name,
        &live.pane_id,
        prompt,
        account.kind.as_str(),
        live.state_change_seq,
        timing,
    )
    .map_err(|error| error.to_string())
}

/// Close `project`'s workspace once it is safe to: no lane holds
/// unrescued task output
/// ([`mv_state::tasks::lanes_holding_unrescued_output`], the same check
/// `stop` makes before destroying pane evidence), and *every* live agent
/// in the workspace — not only the Nexus — is idle or done, the exact
/// busy rule `stop` uses ([`super::stop::LiveAgent::is_safe_to_stop`]),
/// found the same way `stop` finds them
/// ([`super::stop::Fleet::agents_for`]): closing a workspace ends every
/// pane in it, so a worker lane still `working` when the Nexus writes
/// `wrapped` must keep the workspace open too, never typed into
/// mid-turn. `Ok(false)` means there was nothing left to close (the
/// workspace is already gone). `fleet` must be a snapshot taken *after*
/// the wrap wait, not the pre-prompt one: a project's workspace can close
/// or change id while this command is polling the sidecar, and a stale
/// snapshot would miss that here.
pub(crate) fn close_if_wrapped<H: Herdr>(
    herdr: &mut H,
    fleet: &FleetState,
    project: &Project,
    path: &Path,
) -> Result<bool, String> {
    let held =
        mv_state::tasks::lanes_holding_unrescued_output(path, mv_core::proc::LONG_GIT_TIMEOUT)
            .map_err(|e| e.to_string())?;
    if !held.is_empty() {
        return Err(format!("holds unrescued output: {}", held.join(", ")));
    }
    let busy_fleet = super::stop::HerdrFleet {
        binary: super::stop::herdr_binary(),
    };
    let (_, agents) = super::stop::Fleet::agents_for(&busy_fleet, &project.name, path)?;
    if let Some(busy) = agents.iter().find(|agent| !agent.is_safe_to_stop()) {
        return Err(format!(
            "{} agent in {} is still working",
            busy.status, busy.pane_id
        ));
    }
    let Some(workspace_id) = fleet.workspace_id(&project.name, path) else {
        return Ok(false);
    };
    let has_claim = mv_state::nexus_claim::read(path)
        .map_err(|e| e.to_string())?
        .is_some();
    let _lock = if has_claim {
        let lock_path = super::start::start_lock_path(
            path,
            project.name == mv_state::activity::HUB_PROJECT_NAME,
        )
        .map_err(|e| e.to_string())?;
        Some(mv_core::lock::acquire_default(&lock_path, "close").map_err(|e| e.to_string())?)
    } else {
        None
    };
    let captured = if has_claim {
        mv_state::nexus_claim::read(path).map_err(|e| e.to_string())?
    } else {
        None
    }
    .filter(|c| c.workspace_id == workspace_id && fleet.has_pane(&workspace_id, &c.pane_id));
    close_workspace(herdr, &workspace_id)?;
    if let Some(claim) = captured {
        mv_state::nexus_claim::remove_if_token(path, &claim.token).map_err(|e| e.to_string())?;
    }
    Ok(true)
}

// --- down ------------------------------------------------------------------

/// `multiverse down`'s command handler: halt new dispatch, ask each open
/// project's Nexus to wrap, wait for `passdown.state` to read `wrapped`,
/// then close the workspace — the sequence this module's own doc comment
/// describes in full. Reports `ERROR` if any project was skipped, timed
/// out, or could not close, after still acting on every other one.
pub(crate) fn run_down(args: &ArgMatches) -> Result<(), Failure> {
    if args.get_flag("for-upgrade") {
        return run_upgrade_prep_with(args, "down-timeout");
    }
    let (config_path, config) = load_config_or_report(args)?;
    let state_dir = state_dir_from_config(&config_path);
    let requested: Vec<String> = args
        .get_many::<String>("projects")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    let selected = hub_last(select_projects(&config, &requested)?);
    let whole_fleet = config
        .projects
        .keys()
        .all(|name| selected.iter().any(|project| &project.name == name));
    let reason = args
        .get_one::<String>("reason")
        .cloned()
        .unwrap_or_else(|| "operator requested".to_string());
    let timeout = parse_timeout(args, "down-timeout")?;
    let dry_run = args.get_flag("dry-run");

    let mut herdr = ProcessHerdr;
    let fleet = FleetState::fetch(&mut herdr, true).map_err(|message| {
        eprintln!("{message}");
        Failure::Reported(ERROR)
    })?;

    let mut open_targets: Vec<(&Project, &Path)> = Vec::new();
    let mut problems: Vec<String> = Vec::new();
    for project in &selected {
        let Some(path) = project_path(project) else {
            println!(
                "  {:<width$}SKIPPED \u{2014} path is not configured",
                project.name,
                width = LABEL_WIDTH
            );
            problems.push(project.name.clone());
            continue;
        };
        // `down` may replace unknown text, but never unreadable sidecars.
        if let Err(error) = sidecar_text(path) {
            println!("  {:<LABEL_WIDTH$}KEPT — {error}", project.name);
            problems.push(project.name.clone());
            continue;
        }
        if fleet.is_open(&project.name, path) {
            open_targets.push((project, path));
        } else if wrap_confirmed(path) {
            println!(
                "  {:<width$}already down",
                project.name,
                width = LABEL_WIDTH
            );
        } else if quota_wrap_confirmed(path) {
            // A quota park `sweep --tick` already closed (card
            // `20261130-b-f39dae`): nothing for `down` to wrap or close,
            // and not a problem. Its sidecar is left as `quota-wrapped`.
            println!(
                "  {:<width$}already parked (quota)",
                project.name,
                width = LABEL_WIDTH
            );
        } else {
            println!(
                "  {:<width$}SKIPPED \u{2014} no open Nexus; down never starts one",
                project.name,
                width = LABEL_WIDTH
            );
            problems.push(project.name.clone());
        }
    }

    if dry_run {
        if whole_fleet {
            println!("would halt: {HALT_REASON_PREFIX}{reason}");
        } else {
            for project in &selected {
                println!("would halt project: {}", project.name);
            }
        }
        for (project, _) in &open_targets {
            println!(
                "  {:<width$}would wrap (wait up to {})",
                project.name,
                describe_timeout(timeout),
                width = LABEL_WIDTH
            );
        }
        return Ok(());
    }

    let halt_state = HaltState {
        halted: true,
        reason: Some(format!("{HALT_REASON_PREFIX}{reason}")),
        at: Some(utc_timestamp()),
    };
    if whole_fleet {
        write_halt_state(&state_dir, &halt_state)
            .map_err(|error| Failure::Operation(format!("could not write halt state: {error}")))?;
        println!("{}", format_halt_line(&halt_state));
    } else {
        for project in &selected {
            write_project_halt_state(&state_dir, &project.name, &halt_state).map_err(|error| {
                Failure::Operation(format!("could not write project halt state: {error}"))
            })?;
            println!("{}", format_project_halt_line(&project.name, &halt_state));
        }
    }

    let timing = Timing::default();
    let mut waiting: Vec<(&Project, &Path)> = Vec::new();
    for (project, path) in &open_targets {
        let already_wrapped = sidecar_is(path, "wrapped");
        if let Err(error) = ensure_pending_sidecar(path) {
            println!(
                "  {:<width$}KEPT \u{2014} could not write passdown.state: {error}",
                project.name,
                width = LABEL_WIDTH
            );
            problems.push(project.name.clone());
            continue;
        }
        if already_wrapped {
            println!(
                "  {:<width$}already wrapped \u{2014} waiting to close",
                project.name,
                width = LABEL_WIDTH
            );
        } else {
            // Card `20261207-b-be6aa4`: the project's own Nexus seat.
            let seat_account = config.nexus_account(&project.name);
            match deliver_wrap_prompt(&mut herdr, &fleet, project, path, seat_account, &timing) {
                Ok(()) => println!(
                    "  {:<width$}wrap prompt delivered",
                    project.name,
                    width = LABEL_WIDTH
                ),
                Err(message) => {
                    println!(
                        "  {:<width$}UNREACHABLE \u{2014} {message}",
                        project.name,
                        width = LABEL_WIDTH
                    );
                    problems.push(project.name.clone());
                    continue;
                }
            }
        }
        waiting.push((project, path));
    }

    let mut wrapped: Vec<(&Project, &Path)> = Vec::new();
    for (project, path) in &waiting {
        if wait_until(path, wrap_confirmed, timeout, WRAP_POLL) {
            wrapped.push((*project, *path));
        } else {
            println!(
                "  {:<width$}TIMEOUT \u{2014} PASSDOWN.md was not confirmed within {}",
                project.name,
                describe_timeout(timeout),
                width = LABEL_WIDTH
            );
            problems.push(project.name.clone());
        }
    }

    let fleet_after = FleetState::fetch(&mut herdr, true).map_err(|message| {
        eprintln!("{message}");
        Failure::Reported(ERROR)
    })?;
    let mut closed = 0usize;
    for (project, path) in &wrapped {
        match close_if_wrapped(&mut herdr, &fleet_after, project, path) {
            Ok(true) => {
                println!("  {:<width$}closed", project.name, width = LABEL_WIDTH);
                closed += 1;
            }
            Ok(false) => println!(
                "  {:<width$}already closed",
                project.name,
                width = LABEL_WIDTH
            ),
            Err(message) => {
                println!(
                    "  {:<width$}KEPT \u{2014} {message}",
                    project.name,
                    width = LABEL_WIDTH
                );
                problems.push(project.name.clone());
            }
        }
    }

    println!("\nclosed {closed} of {}", open_targets.len());
    if problems.is_empty() {
        Ok(())
    } else {
        Err(Failure::Reported(ERROR))
    }
}

// --- upgrade-prep (and `down --for-upgrade`) ------------------------------

/// Planned fleet-halt posture for an `upgrade-prep` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UpgradeHaltPlan {
    write_halt: bool,
    halt_owned_by_prep: bool,
    halt_reason: Option<String>,
    halt_owner_token: Option<String>,
}

/// Per-project live progress state rendered during and at the end of
/// `upgrade-prep`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PrepStatus {
    Pending,
    AlreadyDown,
    AlreadyQuotaParked,
    MissingNexus,
    SidecarError(String),
    Unreachable(String),
    Waiting,
    Wrapped,
    TimedOut(String),
    Closed,
    AlreadyClosed,
    Kept(String),
}

impl PrepStatus {
    fn summary_label(&self) -> String {
        match self {
            Self::Pending => "pending".to_string(),
            Self::AlreadyDown => "already down".to_string(),
            Self::AlreadyQuotaParked => "already parked (quota)".to_string(),
            Self::MissingNexus => {
                "MISSING NEXUS \u{2014} no open Nexus; upgrade-prep never starts one".to_string()
            }
            Self::SidecarError(msg) => format!("FAILED (sidecar) \u{2014} {msg}"),
            Self::Unreachable(msg) => format!("UNREACHABLE \u{2014} {msg}"),
            Self::Waiting => "wrapping".to_string(),
            Self::Wrapped => "wrapped".to_string(),
            Self::TimedOut(msg) => format!("TIMEOUT \u{2014} {msg}"),
            Self::Closed => "closed".to_string(),
            Self::AlreadyClosed => "already closed".to_string(),
            Self::Kept(msg) => format!("KEPT \u{2014} {msg}"),
        }
    }
}

/// Collect requested project names from repeatable `--project` (when present)
/// and positional `projects...`, deduplicating while preserving first-seen
/// order before [`hub_last`] sorts deterministically.
fn collect_requested_projects(args: &ArgMatches) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in ["project", "projects"] {
        if let Ok(Some(values)) = args.try_get_many::<String>(id) {
            for value in values {
                if seen.insert(value.clone()) {
                    out.push(value.clone());
                }
            }
        }
    }
    out
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

fn snapshot_passdown_state(repository: &Path) -> io::Result<PassdownState> {
    Ok(match sidecar_text(repository)?.as_deref() {
        Some("pending") => PassdownState::Pending,
        Some("wrapped") => PassdownState::Wrapped,
        Some("up") => PassdownState::Up,
        Some("quota-pending") => PassdownState::QuotaPending,
        Some("quota-wrapped") => PassdownState::QuotaWrapped,
        Some("none") | None => PassdownState::None,
        Some(value) => PassdownState::Unknown(value.to_string()),
    })
}

/// Use the existing failure field so v0.1.69 can read this manifest on rollback.
fn snapshot_project_passdown(
    repository: &Path,
    project: &mut ProjectSnapshot,
) -> Result<(), PrepStatus> {
    match snapshot_passdown_state(repository) {
        Ok(PassdownState::Unknown(value)) => {
            let message = format!(
                "unknown passdown state {value:?} at {}; keeping project untouched",
                sidecar_path(repository).display()
            );
            project.passdown.state = PassdownState::Unknown(value);
            project.failure = Some(message.clone());
            Err(PrepStatus::Kept(message))
        }
        Ok(state) => {
            project.passdown.state = state;
            Ok(())
        }
        Err(error) => {
            let message = error.to_string();
            project.passdown.state = PassdownState::None;
            project.failure = Some(message.clone());
            Err(PrepStatus::SidecarError(message))
        }
    }
}

/// Waiting dispatch-queue tickets as manifest metadata, under `queue.lock`.
/// A missing directory is empty and creates nothing. Never copies brief text.
fn snapshot_dispatch_queue(state_dir: &Path) -> Result<Vec<DispatchQueueEntry>, Failure> {
    let store = QueueStore::new(state_dir);
    let snap = store.snapshot_locked().map_err(|error| {
        Failure::Operation(format!("could not snapshot the dispatch queue: {error}"))
    })?;
    Ok(snap
        .waiting
        .into_iter()
        .map(|queued| DispatchQueueEntry {
            task_id: queued.ticket.task_id,
            project: queued.ticket.project,
            role: queued.ticket.role,
            seq: queued.seq,
            enqueued_at: queued.ticket.enqueued_at,
            seat_chain: queued.ticket.seat_chain,
        })
        .collect())
}

/// Warn when a snapshotted ticket is gone. Tickets stay on disk through an
/// upgrade; resume does not recreate them (the brief body is not in the
/// manifest).
fn warn_missing_dispatch_tickets(
    state_dir: &Path,
    manifest: &LifecycleManifest,
) -> Result<(), Failure> {
    if manifest.dispatch_queue.is_empty() {
        return Ok(());
    }
    let snap = QueueStore::new(state_dir).snapshot().map_err(|error| {
        Failure::Operation(format!("could not read the dispatch queue: {error}"))
    })?;
    let live: HashSet<&str> = snap
        .waiting
        .iter()
        .map(|queued| queued.ticket.task_id.as_str())
        .collect();
    for entry in &manifest.dispatch_queue {
        if !live.contains(entry.task_id.as_str()) {
            eprintln!(
                "warning: dispatch-queue ticket {} is missing after upgrade; it was not recreated",
                entry.task_id
            );
        }
    }
    Ok(())
}

fn snapshot_seat_caps(config: &Config, state_dir: &Path) -> Result<BTreeMap<String, u32>, Failure> {
    let state = mv_state::seatstate_store::load(state_dir)
        .map_err(|error| Failure::Operation(error.to_string()))?;
    let mut caps = BTreeMap::new();
    for seat in config.accounts.keys() {
        if let Some(cap) = state.get(seat).and_then(|entry| entry.cap) {
            if cap >= 1 && mv_core::id::is_valid_identifier(seat) {
                caps.insert(seat.clone(), cap);
            }
        }
    }
    Ok(caps)
}

fn compute_deadline_at(now: OffsetDateTime, timeout: Duration) -> Option<String> {
    if timeout == Duration::MAX {
        return None;
    }
    let extra_sec = u64::from(timeout.subsec_nanos() > 0);
    let secs = timeout.as_secs().saturating_add(extra_sec);
    let delta = time::Duration::seconds(secs.min(i64::MAX as u64) as i64);
    now.checked_add(delta)
        .map(mv_core::time::format_seconds_utc)
}

fn generate_halt_owner_token(now: OffsetDateTime) -> String {
    let secs = now.unix_timestamp().max(0);
    format!("prep-{secs}-{}", std::process::id())
}

fn resolve_upgrade_halt(
    existing_halt: &HaltState,
    prior_manifest: Option<&LifecycleManifest>,
    reason: &str,
    now: OffsetDateTime,
) -> UpgradeHaltPlan {
    let is_existing_prep_halt = existing_halt.halted
        && existing_halt
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with(UPGRADE_HALT_REASON_PREFIX));
    if existing_halt.halted && !is_existing_prep_halt {
        return UpgradeHaltPlan {
            write_halt: false,
            halt_owned_by_prep: false,
            halt_reason: existing_halt
                .reason
                .clone()
                .filter(|r| !r.trim().is_empty()),
            halt_owner_token: None,
        };
    }

    let token = if is_existing_prep_halt {
        prior_manifest
            .filter(|m| m.fleet.halt_owned_by_prep)
            .and_then(|m| m.fleet.halt_owner_token.clone())
            .unwrap_or_else(|| generate_halt_owner_token(now))
    } else {
        generate_halt_owner_token(now)
    };

    UpgradeHaltPlan {
        write_halt: true,
        halt_owned_by_prep: true,
        halt_reason: Some(format!("{UPGRADE_HALT_REASON_PREFIX}{reason}")),
        halt_owner_token: Some(token),
    }
}

fn manifest_recovery(state_dir: &Path) -> String {
    format!(
        "inspect {}; to abandon the pending resume and start fresh, move it aside (projects already wrapped stay wrapped; re-run `multiverse up <project>` to bring each back). This abandons the recorded fleet resume selection, order, progress, and halt ownership. Bare `multiverse up` then uses ordinary autostart selection and does not clear an upgrade-prep halt. Project PASSDOWN and local upgrade recovery files remain",
        manifest_store::manifest_path(state_dir).display()
    )
}

fn manifest_load_failure(
    state_dir: &Path,
    action: &str,
    err: manifest_store::LifecycleManifestError,
) -> Failure {
    let newer = matches!(
        &err,
        manifest_store::LifecycleManifestError::UnsupportedSchemaVersion { found, supported }
            if *found > u64::from(*supported)
    );
    let version_hint = if newer {
        "; written by a newer multiverse; upgrade, or move it aside"
    } else {
        ""
    };
    Failure::Operation(format!(
        "cannot {action}: lifecycle manifest {} is incompatible or corrupt: {err}{version_hint}; {}",
        manifest_store::manifest_path(state_dir).display(),
        manifest_recovery(state_dir)
    ))
}

/// Unknown states can be read for rollback diagnostics, but never authorize
/// prep retries, close, or recovery, even for projects recorded as closed.
fn refuse_unknown_states(
    state_dir: &Path,
    manifest: &LifecycleManifest,
    action: &str,
) -> Result<(), Failure> {
    let path = manifest_store::manifest_path(state_dir);
    if let ManifestState::Unknown(value) = &manifest.state {
        return Err(Failure::Operation(format!(
            "cannot {action}: lifecycle manifest {} has unknown state {value:?}; keeping projects untouched; {}",
            path.display(), manifest_recovery(state_dir)
        )));
    }
    for project in &manifest.projects {
        if let PassdownState::Unknown(value) = &project.passdown.state {
            return Err(Failure::Operation(format!(
                "cannot {action}: lifecycle manifest {} project {:?} has unknown passdown state {value:?}; keeping project untouched; {}",
                path.display(), project.name, manifest_recovery(state_dir)
            )));
        }
    }
    Ok(())
}

fn check_existing_manifest(state_dir: &Path) -> Result<Option<LifecycleManifest>, Failure> {
    let existing = manifest_store::load(state_dir)
        .map_err(|err| manifest_load_failure(state_dir, "run upgrade-prep", err))?;
    if let Some(ref manifest) = existing {
        refuse_unknown_states(state_dir, manifest, "run upgrade-prep")?;
        if manifest.state == ManifestState::Resuming {
            return Err(Failure::Operation(format!(
                "cannot run upgrade-prep: a lifecycle resume is already in progress (manifest {} state: resuming)",
                manifest_store::manifest_path(state_dir).display()
            )));
        }
    }
    Ok(existing)
}

fn flush_stdout() {
    let _ = io::stdout().flush();
}

/// Poll every waiting project in a single wave together until each confirms
/// `wrap_confirmed` or `timeout` elapses. Returns `(wrapped, timed_out)` in
/// deterministic wave order, invoking `on_wrapped` immediately when a project
/// flips and `on_tick` on periodic polls while projects remain pending.
fn wait_wave_wrapped<FWrap, FTick>(
    waiting: &[(usize, String, PathBuf)],
    timeout: Duration,
    poll: Duration,
    confirmed: impl Fn(&Path) -> bool,
    mut on_wrapped: FWrap,
    mut on_tick: FTick,
) -> (Vec<usize>, Vec<usize>)
where
    FWrap: FnMut(usize, &str),
    FTick: FnMut(Duration, &[(usize, String, bool)]),
{
    if waiting.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let start = Instant::now();
    let mut done = vec![false; waiting.len()];
    loop {
        for (slot, (idx, name, path)) in waiting.iter().enumerate() {
            if !done[slot] && confirmed(path) {
                done[slot] = true;
                on_wrapped(*idx, name);
            }
        }
        if done.iter().all(|&d| d) {
            break;
        }
        let snapshot: Vec<(usize, String, bool)> = waiting
            .iter()
            .enumerate()
            .map(|(slot, (idx, name, _))| (*idx, name.clone(), done[slot]))
            .collect();
        on_tick(start.elapsed(), &snapshot);
        if !pause(start, timeout, poll) {
            for (slot, (idx, name, path)) in waiting.iter().enumerate() {
                if !done[slot] && confirmed(path) {
                    done[slot] = true;
                    on_wrapped(*idx, name);
                }
            }
            break;
        }
    }
    let mut wrapped = Vec::new();
    let mut timed_out = Vec::new();
    for (slot, (idx, _, _)) in waiting.iter().enumerate() {
        if done[slot] {
            wrapped.push(*idx);
        } else {
            timed_out.push(*idx);
        }
    }
    (wrapped, timed_out)
}

/// Per-project lane rescue results captured in the `upgrade-prep` close path.
struct ProjectRescueOutcome {
    reports: Vec<LaneRescueReport>,
    conflicts: Vec<String>,
}

fn project_relative_string(project_root: &Path, canonical_root: &Path, path: &Path) -> String {
    let rel = path
        .strip_prefix(canonical_root)
        .or_else(|_| path.strip_prefix(project_root))
        .unwrap_or(path);
    rel.to_string_lossy().into_owned()
}

/// Run the existing `worktrees --rescue` sweep across every discovered lane of
/// `project_root` before checking `lanes_holding_unrescued_output` and closing
/// the workspace. Converts copied/skipped paths to deterministic, sorted
/// project-relative strings for the lifecycle manifest and collects per-lane
/// conflicts without overwriting conflicting bytes.
fn rescue_lanes_for_upgrade_close(project_root: &Path) -> Result<ProjectRescueOutcome, String> {
    let outcomes = mv_state::worktrees::rescue_project_lanes(project_root, false)
        .map_err(|err| err.to_string())?;
    let canonical_root =
        super::canonical(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let mut reports = Vec::with_capacity(outcomes.len());
    let mut conflicts = Vec::new();
    for lane in outcomes {
        match lane.outcome {
            Ok(report) => {
                let mut copied: Vec<String> = report
                    .copied
                    .iter()
                    .map(|p| project_relative_string(project_root, &canonical_root, p))
                    .collect();
                copied.sort();
                let mut skipped: Vec<String> = report
                    .skipped
                    .iter()
                    .map(|p| project_relative_string(project_root, &canonical_root, p))
                    .collect();
                skipped.sort();
                reports.push(LaneRescueReport {
                    lane: lane.task,
                    copied,
                    skipped,
                    error: None,
                });
            }
            Err(err_msg) => {
                conflicts.push(format!("{}: {err_msg}", lane.task));
                reports.push(LaneRescueReport {
                    lane: lane.task,
                    copied: Vec::new(),
                    skipped: Vec::new(),
                    error: Some(err_msg),
                });
            }
        }
    }
    Ok(ProjectRescueOutcome { reports, conflicts })
}

/// `multiverse upgrade-prep`'s command handler (also invoked via
/// `multiverse down --for-upgrade`).
///
/// Consumes `mv_state::lifecycle` (Slice 1) to acquire the lifecycle lock,
/// record halt ownership and project snapshots in
/// `<state_dir>/lifecycle/upgrade-resume.json`, wrap every open project's
/// Nexus deterministically (hub last) using today's [`deliver_wrap_prompt`]
/// delivery, poll with a live per-project progress view, rescue lane
/// `.multiverse/` artifacts before the unrescued-output guard (Slice 3) while
/// persisting per-lane rescue reports and conflicts in the manifest, close
/// settled workspaces hub-last, and print [`SAFE_TO_SHUT_DOWN_LINE`] only when
/// every selected project completed without error.
///
/// Production stop remains project-owned: only an explicit request and a
/// verified current-attempt receipt permit recording a stopped stack.
pub(crate) fn run_upgrade_prep(args: &ArgMatches) -> Result<(), Failure> {
    run_upgrade_prep_with(args, "upgrade-prep-timeout")
}

fn run_upgrade_prep_with(args: &ArgMatches, timeout_arg_id: &str) -> Result<(), Failure> {
    let (config_path, config) = load_config_or_report(args)?;
    let state_dir = absolute_path(&state_dir_from_config(&config_path));
    let config_path = absolute_path(&config_path);
    let requested = collect_requested_projects(args);
    let selected = hub_last(select_projects(&config, &requested)?);
    let timeout = parse_timeout(args, timeout_arg_id)?;
    let dry_run = args.get_flag("dry-run");
    let reason = args
        .get_one::<String>("reason")
        .cloned()
        .unwrap_or_else(|| "operator requested".to_string());

    // Resolve and validate every selected project's path before any writes so
    // an unconfigured path fails cleanly with exit 3 (`NEEDS_CONFIG`).
    let mut targets: Vec<(&Project, PathBuf)> = Vec::with_capacity(selected.len());
    for project in &selected {
        let Some(raw_path) = project_path(project) else {
            println!(
                "config error: project {} has no configured path\nRun `multiverse doctor` for a full readiness check.",
                project.name
            );
            return Err(Failure::Reported(NEEDS_CONFIG));
        };
        targets.push((project, absolute_path(raw_path)));
    }

    // Operator policy is project-local and strictly parsed before any writes.
    let prod_requests: Vec<bool> = targets
        .iter()
        .map(|(_, path)| {
            manifest_store::prod_stop_requested(path).map_err(|error| {
                Failure::Operation(format!("invalid production stop request: {error}"))
            })
        })
        .collect::<Result<_, _>>()?;

    // Read-only check of any existing manifest before mutating anything (also
    // runs on `--dry-run`, without touching the lock file).
    let existing_manifest_preview = check_existing_manifest(&state_dir)?;

    // Refuse damaged admission stores before halting or writing a manifest.
    // Keep this snapshot so no later seat-state read can refuse after halt.
    let seat_caps = snapshot_seat_caps(&config, &state_dir)?;
    mv_state::breaker_store::load(&state_dir)
        .map_err(|error| Failure::Operation(error.to_string()))?;

    let mut herdr = ProcessHerdr;
    let fleet = FleetState::fetch(&mut herdr, true).map_err(|message| {
        eprintln!("{message}");
        Failure::Reported(ERROR)
    })?;

    let now = OffsetDateTime::now_utc();
    let existing_halt_preview = read_halt_state(&state_dir);
    let halt_preview = resolve_upgrade_halt(
        &existing_halt_preview,
        existing_manifest_preview.as_ref(),
        &reason,
        now,
    );

    if dry_run {
        if halt_preview.halt_owned_by_prep {
            println!(
                "would halt: {}",
                halt_preview.halt_reason.as_deref().unwrap_or("")
            );
        } else {
            println!(
                "would preserve existing operator halt: {} (not owned by upgrade-prep)",
                halt_preview.halt_reason.as_deref().unwrap_or("halted")
            );
        }
        println!(
            "would write manifest: {}",
            manifest_store::manifest_path(&state_dir).display()
        );
        for (project, path) in &targets {
            if fleet.is_open(&project.name, path) {
                if wrap_confirmed(path) {
                    println!(
                        "  {:<width$}already wrapped \u{2014} would close",
                        project.name,
                        width = LABEL_WIDTH
                    );
                } else {
                    println!(
                        "  {:<width$}would wrap (wait up to {})",
                        project.name,
                        describe_timeout(timeout),
                        width = LABEL_WIDTH
                    );
                }
            } else if wrap_confirmed(path) {
                println!(
                    "  {:<width$}already down",
                    project.name,
                    width = LABEL_WIDTH
                );
            } else if quota_wrap_confirmed(path) {
                println!(
                    "  {:<width$}already parked (quota)",
                    project.name,
                    width = LABEL_WIDTH
                );
            } else {
                println!(
                    "  {:<width$}MISSING NEXUS \u{2014} no open Nexus; upgrade-prep never starts one",
                    project.name,
                    width = LABEL_WIDTH
                );
            }
        }
        return Ok(());
    }

    // Acquire the advisory lifecycle lock for the full prep orchestration span.
    let _lock = manifest_store::acquire_lock(&state_dir)
        .map_err(|err| Failure::Operation(format!("could not acquire lifecycle lock: {err}")))?;
    let prior_manifest = check_existing_manifest(&state_dir)?;
    let now = OffsetDateTime::now_utc();
    let created_at = mv_core::time::format_seconds_utc(now);
    let existing_halt = read_halt_state(&state_dir);
    let halt_plan = resolve_upgrade_halt(&existing_halt, prior_manifest.as_ref(), &reason, now);

    // Step 1: halt dispatch FIRST, before writing sidecars or sending any
    // wrap prompt.
    if halt_plan.write_halt {
        let halt_state = HaltState {
            halted: true,
            reason: halt_plan.halt_reason.clone(),
            at: Some(created_at.clone()),
        };
        write_halt_state(&state_dir, &halt_state)
            .map_err(|error| Failure::Operation(format!("could not write halt state: {error}")))?;
        println!("{}", format_halt_line(&halt_state));
    } else {
        println!(
            "fleet halt preserved (not owned by upgrade-prep): {}",
            halt_plan.halt_reason.as_deref().unwrap_or("halted")
        );
    }
    flush_stdout();

    // Preserve `was_open: true` across retries within the same prep cycle if a
    // project was already wrapped and closed by an earlier attempt, including
    // a completed prep repeated before resume consumes the manifest.
    let prior_open_names: HashSet<&str> = prior_manifest
        .as_ref()
        .filter(|m| m.state != ManifestState::Consumed)
        .map(|m| {
            m.projects
                .iter()
                .filter(|p| p.was_open)
                .map(|p| p.name.as_str())
                .collect()
        })
        .unwrap_or_default();

    let fleet_snapshot = FleetSnapshot {
        max_concurrent: config.max_concurrent,
        seat_caps,
        halt_reason: halt_plan.halt_reason.clone(),
        halt_owned_by_prep: halt_plan.halt_owned_by_prep,
        halt_owner_token: halt_plan.halt_owner_token.clone(),
    };
    let mut manifest = LifecycleManifest::new_preparing(
        state_dir.to_string_lossy().into_owned(),
        config_path.to_string_lossy().into_owned(),
        created_at,
        fleet_snapshot,
    );
    manifest.deadline_at = compute_deadline_at(now, timeout);
    let dispatch_queue = snapshot_dispatch_queue(&state_dir)?;
    if !dispatch_queue.is_empty() {
        manifest.dispatch_queue_supported = true;
        manifest.dispatch_queue = dispatch_queue;
    }

    let mut statuses: Vec<PrepStatus> = Vec::with_capacity(targets.len());
    let mut non_hub_open: Vec<usize> = Vec::new();
    let mut hub_open: Vec<usize> = Vec::new();

    for (idx, (project, path)) in targets.iter().enumerate() {
        let is_open = fleet.is_open(&project.name, path);
        let is_hub = project.name == HUB_PROJECT_NAME;
        let was_open =
            is_open || (prior_open_names.contains(project.name.as_str()) && wrap_confirmed(path));
        manifest.projects.push(ProjectSnapshot {
            name: project.name.clone(),
            previous_names: project.previous_names.clone(),
            path: path.to_string_lossy().into_owned(),
            hub: is_hub,
            was_open,
            close_order: ((idx + 1) * 10) as u32,
            next_steps: Vec::new(),
            passdown: PassdownRef {
                state: PassdownState::None,
                path: PASSDOWN_FILE.to_string(),
            },
            restart_notes: Vec::new(),
            pending_asks: Vec::new(),
            pending_mail: None,
            prod_stop: ProdStopState {
                requested: prod_requests[idx],
                ..ProdStopState::default()
            },
            failure: None,
            rescue_reports: Vec::new(),
            rescue_conflicts: Vec::new(),
        });
        statuses.push(PrepStatus::Pending);
        if let Err(status) = snapshot_project_passdown(path, &mut manifest.projects[idx]) {
            println!("  {:<LABEL_WIDTH$}{}", project.name, status.summary_label());
            statuses[idx] = status;
            continue;
        }
        if let Some(prior) = prior_manifest
            .as_ref()
            .filter(|m| m.state != ManifestState::Consumed)
            .and_then(|m| {
                m.projects.iter().find(|p| {
                    p.name == project.name
                        && p.path == manifest.projects[idx].path
                        && manifest.projects[idx].passdown.state != PassdownState::Up
                })
            })
        {
            manifest.projects[idx].restart_notes = prior.restart_notes.clone();
            manifest.projects[idx].next_steps = prior.next_steps.clone();
            manifest.projects[idx].pending_asks = prior.pending_asks.clone();
            manifest.projects[idx].pending_mail = prior.pending_mail;
            if prior.prod_stop.requested {
                manifest.projects[idx].prod_stop = prior.prod_stop;
            }
        }
        if let Err(error) = capture_upgrade_recovery(path, &mut manifest.projects[idx]) {
            let message = format!("could not snapshot upgrade recovery: {error}");
            manifest.projects[idx].failure = Some(message.clone());
            statuses[idx] = PrepStatus::Kept(message);
            continue;
        }

        if is_open {
            if is_hub {
                hub_open.push(idx);
            } else {
                non_hub_open.push(idx);
            }
        }
    }

    // Step 2: write the manifest in `preparing` state before prompting any
    // Nexus.
    manifest_store::save(&state_dir, &manifest)
        .map_err(|err| Failure::Operation(format!("could not write lifecycle manifest: {err}")))?;
    let manifest_file = manifest_store::manifest_path(&state_dir);
    println!("manifest: {} (state: preparing)", manifest_file.display());
    flush_stdout();

    // Classify non-open projects first so their state is visible in the
    // progress stream immediately.
    for (idx, (project, path)) in targets.iter().enumerate() {
        if fleet.is_open(&project.name, path) || manifest.projects[idx].failure.is_some() {
            continue;
        }
        if wrap_confirmed(path) {
            statuses[idx] = PrepStatus::AlreadyDown;
            manifest.projects[idx].passdown.state = PassdownState::Wrapped;
            println!(
                "  {:<width$}already down",
                project.name,
                width = LABEL_WIDTH
            );
        } else if quota_wrap_confirmed(path) {
            statuses[idx] = PrepStatus::AlreadyQuotaParked;
            manifest.projects[idx].passdown.state = PassdownState::QuotaWrapped;
            println!(
                "  {:<width$}already parked (quota)",
                project.name,
                width = LABEL_WIDTH
            );
        } else {
            let msg = "no open Nexus; upgrade-prep never starts one".to_string();
            statuses[idx] = PrepStatus::MissingNexus;
            manifest.projects[idx].failure = Some(msg);
            println!(
                "  {:<width$}MISSING NEXUS \u{2014} no open Nexus; upgrade-prep never starts one",
                project.name,
                width = LABEL_WIDTH
            );
        }
        flush_stdout();
    }

    // Step 3: wrap open projects in two deterministic waves — all non-hub
    // projects first, then the hub last — so the hub never begins wrapping
    // until every other project has completed or reported its outcome. Even
    // when a project fails or times out, all remaining projects (and the hub)
    // continue processing.
    let timing = Timing::default();
    let mut wrapped_indices: Vec<usize> = Vec::new();
    for wave in [&non_hub_open, &hub_open] {
        let mut wave_waiting: Vec<(usize, String, PathBuf)> = Vec::new();
        for &idx in wave {
            let (project, ref path) = targets[idx];
            let stop = manifest.projects[idx].prod_stop;
            let needs_stop = stop.requested && !stop.stopped;
            if let Err(status) = snapshot_project_passdown(path, &mut manifest.projects[idx]) {
                println!("  {:<LABEL_WIDTH$}{}", project.name, status.summary_label());
                statuses[idx] = status;
                continue;
            }
            let already_wrapped =
                !needs_stop && manifest.projects[idx].passdown.state == PassdownState::Wrapped;
            let pending = if needs_stop {
                // Retire any old receipt before waking this attempt. A stale
                // success must never authorize a new stop or readiness.
                let receipt = mv_core::path::join(path, manifest_store::PROD_STOP_RECEIPT_FILE);
                match fs::remove_file(receipt) {
                    Ok(()) => write_sidecar(path, "pending"),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        write_sidecar(path, "pending")
                    }
                    Err(error) => Err(error),
                }
            } else {
                ensure_pending_sidecar(path)
            };
            if let Err(error) = pending {
                let msg = format!("could not write passdown.state: {error}");
                statuses[idx] = PrepStatus::SidecarError(msg.clone());
                manifest.projects[idx].failure = Some(msg.clone());
                println!(
                    "  {:<width$}FAILED (sidecar) \u{2014} {msg}",
                    project.name,
                    width = LABEL_WIDTH
                );
                flush_stdout();
                continue;
            }
            if let Err(status) = snapshot_project_passdown(path, &mut manifest.projects[idx]) {
                println!("  {:<LABEL_WIDTH$}{}", project.name, status.summary_label());
                statuses[idx] = status;
                continue;
            }

            if already_wrapped {
                if wrap_confirmed(path) {
                    statuses[idx] = PrepStatus::Wrapped;
                    manifest.projects[idx].passdown.state = PassdownState::Wrapped;
                    println!(
                        "  {:<width$}already wrapped \u{2014} waiting to close",
                        project.name,
                        width = LABEL_WIDTH
                    );
                    flush_stdout();
                    wrapped_indices.push(idx);
                } else {
                    statuses[idx] = PrepStatus::Waiting;
                    println!(
                        "  {:<width$}already wrapped \u{2014} waiting for PASSDOWN.md",
                        project.name,
                        width = LABEL_WIDTH
                    );
                    flush_stdout();
                    wave_waiting.push((idx, project.name.clone(), path.clone()));
                }
            } else {
                match deliver_upgrade_wrap_prompt(
                    &mut herdr,
                    &fleet,
                    project,
                    path,
                    config.nexus_account(&project.name),
                    &timing,
                    &upgrade_wrap_prompt(needs_stop, &manifest.created_at),
                ) {
                    Ok(()) => {
                        statuses[idx] = PrepStatus::Waiting;
                        println!(
                            "  {:<width$}wrap prompt delivered (waiting up to {})",
                            project.name,
                            describe_timeout(timeout),
                            width = LABEL_WIDTH
                        );
                        flush_stdout();
                        wave_waiting.push((idx, project.name.clone(), path.clone()));
                    }
                    Err(message) => {
                        let failure = format!("UNREACHABLE \u{2014} {message}");
                        statuses[idx] = PrepStatus::Unreachable(message.clone());
                        manifest.projects[idx].failure = Some(failure);
                        println!(
                            "  {:<width$}UNREACHABLE \u{2014} {message}",
                            project.name,
                            width = LABEL_WIDTH
                        );
                        flush_stdout();
                    }
                }
            }
        }

        let budget_label = describe_timeout(timeout);
        let (wave_wrapped, wave_timed_out) = wait_wave_wrapped(
            &wave_waiting,
            timeout,
            WRAP_POLL,
            wrap_confirmed,
            |idx, name| {
                statuses[idx] = PrepStatus::Wrapped;
                manifest.projects[idx].passdown.state = PassdownState::Wrapped;
                println!("  {:<width$}wrapped", name, width = LABEL_WIDTH);
                flush_stdout();
            },
            |elapsed, snapshot| {
                let parts: Vec<String> = snapshot
                    .iter()
                    .map(|(_, name, done)| {
                        let label = if *done { "wrapped" } else { "wrapping" };
                        format!("{name}: {label}")
                    })
                    .collect();
                println!(
                    "  [progress {}s/{budget_label}] {}",
                    elapsed.as_secs(),
                    parts.join(", ")
                );
                flush_stdout();
            },
        );
        wrapped_indices.extend(wave_wrapped);
        for idx in wave_timed_out {
            let (project, ref path) = targets[idx];
            let msg = format!("PASSDOWN.md was not confirmed within {budget_label}");
            statuses[idx] = PrepStatus::TimedOut(msg.clone());
            if let Err(status) = snapshot_project_passdown(path, &mut manifest.projects[idx]) {
                println!("  {:<LABEL_WIDTH$}{}", project.name, status.summary_label());
                statuses[idx] = status;
                continue;
            }
            manifest.projects[idx].failure = Some(format!("TIMEOUT \u{2014} {msg}"));
            println!(
                "  {:<width$}TIMEOUT \u{2014} {msg}",
                project.name,
                width = LABEL_WIDTH
            );
            flush_stdout();
        }
    }

    // A wrapped sidecar alone cannot prove a requested production stop.
    // Check even already-closed projects, before close or readiness claims.
    for (idx, (_, path)) in targets.iter().enumerate() {
        let stop = manifest.projects[idx].prod_stop;
        if manifest.projects[idx].failure.is_none() && stop.requested && !stop.stopped {
            match manifest_store::confirmed_prod_stop(path, &manifest.created_at) {
                Ok(confirmed) => manifest.projects[idx].prod_stop = confirmed,
                Err(error) => {
                    let message = format!("production stop not confirmed: {error}");
                    statuses[idx] = PrepStatus::Kept(message.clone());
                    manifest.projects[idx].failure = Some(message);
                    wrapped_indices.retain(|&wrapped| wrapped != idx);
                }
            }
        }
    }

    // Step 4: rescue lane artifacts before the unrescued-output guard, persist
    // per-lane rescue reports and conflicts into the manifest, and close
    // settled workspaces in deterministic hub-last order.
    wrapped_indices.sort_unstable();
    if !wrapped_indices.is_empty() {
        match FleetState::fetch(&mut herdr, true) {
            Ok(fleet_after) => {
                for &idx in &wrapped_indices {
                    let (project, ref path) = targets[idx];
                    if let Err(status) =
                        snapshot_project_passdown(path, &mut manifest.projects[idx])
                    {
                        println!("  {:<LABEL_WIDTH$}{}", project.name, status.summary_label());
                        statuses[idx] = status;
                        continue;
                    }
                    match rescue_lanes_for_upgrade_close(path) {
                        Ok(rescue) => {
                            for report in &rescue.reports {
                                for skipped in &report.skipped {
                                    println!(
                                        "  {:<width$}rescue skipped (regenerable) ({}) \u{2014} {skipped}",
                                        project.name,
                                        report.lane,
                                        width = LABEL_WIDTH
                                    );
                                }
                                for copied in &report.copied {
                                    println!(
                                        "  {:<width$}rescued ({}) \u{2014} {copied}",
                                        project.name,
                                        report.lane,
                                        width = LABEL_WIDTH
                                    );
                                }
                                if let Some(ref err_msg) = report.error {
                                    println!(
                                        "  {:<width$}RESCUE FAILED ({}) \u{2014} {err_msg}",
                                        project.name,
                                        report.lane,
                                        width = LABEL_WIDTH
                                    );
                                }
                            }
                            manifest.projects[idx].rescue_reports = rescue.reports;
                            manifest.projects[idx].rescue_conflicts = rescue.conflicts;
                            if !manifest.projects[idx].rescue_conflicts.is_empty() {
                                let message = format!(
                                    "rescue failed: {}",
                                    manifest.projects[idx].rescue_conflicts.join("; ")
                                );
                                statuses[idx] = PrepStatus::Kept(message.clone());
                                manifest.projects[idx].failure =
                                    Some(format!("KEPT \u{2014} {message}"));
                                println!(
                                    "  {:<width$}KEPT \u{2014} {message}",
                                    project.name,
                                    width = LABEL_WIDTH
                                );
                                flush_stdout();
                                continue;
                            }
                        }
                        Err(err_msg) => {
                            let message = format!("rescue failed: {err_msg}");
                            statuses[idx] = PrepStatus::Kept(message.clone());
                            manifest.projects[idx].failure =
                                Some(format!("KEPT \u{2014} {message}"));
                            println!(
                                "  {:<width$}KEPT \u{2014} {message}",
                                project.name,
                                width = LABEL_WIDTH
                            );
                            flush_stdout();
                            continue;
                        }
                    }

                    // Persist the wrap's annotations, NEXT UP, and final mail
                    // high-water before destroying its pane evidence.
                    if let Err(error) = capture_upgrade_recovery(path, &mut manifest.projects[idx])
                    {
                        let message = format!("could not save upgrade recovery: {error}");
                        statuses[idx] = PrepStatus::Kept(message.clone());
                        manifest.projects[idx].failure = Some(message);
                        continue;
                    }
                    manifest_store::save(&state_dir, &manifest).map_err(|error| {
                        Failure::Operation(format!("could not save recovery manifest: {error}"))
                    })?;
                    match close_if_wrapped(&mut herdr, &fleet_after, project, path) {
                        Ok(true) => {
                            statuses[idx] = PrepStatus::Closed;
                            println!("  {:<width$}closed", project.name, width = LABEL_WIDTH);
                        }
                        Ok(false) => {
                            statuses[idx] = PrepStatus::AlreadyClosed;
                            println!(
                                "  {:<width$}already closed",
                                project.name,
                                width = LABEL_WIDTH
                            );
                        }
                        Err(message) => {
                            statuses[idx] = PrepStatus::Kept(message.clone());
                            manifest.projects[idx].failure =
                                Some(format!("KEPT \u{2014} {message}"));
                            println!(
                                "  {:<width$}KEPT \u{2014} {message}",
                                project.name,
                                width = LABEL_WIDTH
                            );
                        }
                    }
                    flush_stdout();
                }
            }
            Err(message) => {
                for &idx in &wrapped_indices {
                    statuses[idx] = PrepStatus::Kept(message.clone());
                    manifest.projects[idx].failure = Some(format!(
                        "could not refresh Herdr state before close: {message}"
                    ));
                }
                eprintln!("{message}");
            }
        }
    }

    // Step 5: print final per-project progress summary, persist manifest as
    // `ready` or `failed`, and gate `Safe to shut down / upgrade now` strictly
    // on every selected project completing with zero failures.
    println!("\nUpgrade prep summary:");
    for (idx, (project, _)) in targets.iter().enumerate() {
        println!(
            "  {:<width$}{}",
            project.name,
            statuses[idx].summary_label(),
            width = LABEL_WIDTH
        );
    }

    manifest.updated_at = Some(mv_core::time::format_seconds_utc(OffsetDateTime::now_utc()));
    let failed_projects: Vec<(&str, &str)> = manifest
        .projects
        .iter()
        .filter_map(|p| p.failure.as_deref().map(|f| (p.name.as_str(), f)))
        .collect();

    if failed_projects.is_empty() {
        manifest.state = ManifestState::Ready;
        manifest_store::save(&state_dir, &manifest).map_err(|err| {
            Failure::Operation(format!(
                "could not finalize lifecycle manifest as ready: {err}"
            ))
        })?;
        println!(
            "\nmanifest: {} (state: ready)\n{SAFE_TO_SHUT_DOWN_LINE}",
            manifest_file.display()
        );
        if !manifest.fleet.halt_owned_by_prep {
            println!(
                "Needs attention: existing operator halt ({}) was preserved and will not be cleared automatically on resume.",
                manifest
                    .fleet
                    .halt_reason
                    .as_deref()
                    .unwrap_or("halted")
            );
        }
        let quota_parked: Vec<&str> = targets
            .iter()
            .enumerate()
            .filter_map(|(idx, (project, _))| {
                matches!(statuses[idx], PrepStatus::AlreadyQuotaParked)
                    .then_some(project.name.as_str())
            })
            .collect();
        if !quota_parked.is_empty() {
            println!(
                "Needs attention: quota-parked project(s) remained quota-wrapped: {}.",
                quota_parked.join(", ")
            );
        }
        Ok(())
    } else {
        manifest.state = ManifestState::Failed;
        manifest_store::save(&state_dir, &manifest).map_err(|err| {
            Failure::Operation(format!(
                "could not persist failed lifecycle manifest: {err}"
            ))
        })?;
        println!(
            "\nmanifest: {} (state: failed)\nUpgrade prep incomplete \u{2014} do NOT shut down or upgrade yet.\nNeeds attention:",
            manifest_file.display()
        );
        for (name, failure) in &failed_projects {
            println!("  - {name}: {failure}");
        }
        println!(
            "Halt and manifest retained for retry; resolve the issue(s) above and re-run `multiverse upgrade-prep`."
        );
        Err(Failure::Reported(ERROR))
    }
}

// --- up ----------------------------------------------------------------

/// Whether `state` is a halt `up` may clear: live, and its reason still
/// carries the exact `fleet down: ` prefix `down` writes. Design decision
/// 4 / Q3: a `maintenance` halt, or any other operator reason, is never
/// `up`'s to touch.
fn clears_our_halt(state: &HaltState) -> bool {
    state.halted
        && state
            .reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with(HALT_REASON_PREFIX))
}

/// Warn and drop projects whose roster still names a retired role key,
/// so `up` never asks `start` to open their Nexus.
fn skip_blocked_projects<'a>(config: &'a Config, selected: Vec<&'a Project>) -> Vec<&'a Project> {
    selected
        .into_iter()
        .filter(
            |project| match config.blocked_project_refusal(&project.name) {
                Some(refusal) => {
                    println!("  {} skipped \u{2014} {refusal}", project.name);
                    println!("{MIGRATE_FIX_LINE}");
                    false
                }
                None => true,
            },
        )
        .collect()
}

/// The existing start seam preserves explicit project order. Both manifest
/// resume and `up` always pass their filtered targets explicitly; using
/// `--all` would reopen omitted projects or duplicate `autostart = false`
/// skip lines.
fn start_projects(config_path: &Path, names: &[String]) -> Result<(), Failure> {
    let mut argv = vec!["multiverse".to_string(), "start".to_string()];
    argv.extend_from_slice(names);
    argv.extend([
        "--config".to_string(),
        config_path.to_string_lossy().into_owned(),
    ]);
    let top = crate::args::command()
        .try_get_matches_from(argv)
        .map_err(|error| {
            Failure::Operation(format!(
                "internal: could not build a start invocation: {error}"
            ))
        })?;
    super::start::run(top.subcommand_matches("start").expect("start invocation"))
}

fn load_resume_manifest(
    config_path: &Path,
    config: &Config,
    state_dir: &Path,
) -> Result<Option<LifecycleManifest>, Failure> {
    let Some(manifest) = manifest_store::load(state_dir)
        .map_err(|err| manifest_load_failure(state_dir, "resume upgrade", err))?
    else {
        return Ok(None);
    };
    refuse_unknown_states(state_dir, &manifest, "resume upgrade")?;
    if manifest.state.is_terminal() {
        return Ok(None);
    }
    let resolved = |path: &Path| path.canonicalize().unwrap_or_else(|_| absolute_path(path));
    if resolved(Path::new(&manifest.config_path)) != resolved(config_path) {
        return Err(Failure::Operation(format!(
            "cannot resume upgrade: manifest {} belongs to a different config; {}",
            manifest_store::manifest_path(state_dir).display(),
            manifest_recovery(state_dir)
        )));
    }
    let paths: BTreeMap<String, &Path> = config
        .projects
        .values()
        .filter_map(|project| project_path(project).map(|path| (project.name.clone(), path)))
        .collect();
    manifest
        .verify_project_paths(&paths)
        .map_err(|err| manifest_load_failure(state_dir, "resume upgrade", err))?;
    // Failed prep and failed resume share a wire state. Resume failures are
    // explicitly tagged; unfinished prep must never be consumed by `up`.
    if manifest.state == ManifestState::Preparing
        || manifest.projects.iter().any(|project| {
            project
                .failure
                .as_deref()
                .is_some_and(|failure| !failure.starts_with("resume: "))
                || !project.rescue_conflicts.is_empty()
                || project
                    .rescue_reports
                    .iter()
                    .any(|report| report.error.is_some())
                || (project.was_open
                    && !matches!(
                        project.passdown.state,
                        PassdownState::Wrapped | PassdownState::Up
                    ))
        })
    {
        return Err(Failure::Operation(format!(
            "upgrade prep is incomplete (manifest {}); rerun `multiverse upgrade-prep` before `up`",
            manifest_store::manifest_path(state_dir).display()
        )));
    }
    Ok(Some(manifest))
}

/// Halt's stable wire format has no owner-token field. Its exact reason and
/// creation timestamp bind it to prep without changing that shared format.
fn clears_upgrade_halt(manifest: &LifecycleManifest, halt: &HaltState) -> bool {
    manifest.fleet.halt_owned_by_prep
        && halt.halted
        && halt.reason == manifest.fleet.halt_reason
        && halt.at.as_deref() == Some(manifest.created_at.as_str())
}

fn save_resume_manifest(state_dir: &Path, manifest: &mut LifecycleManifest) -> Result<(), Failure> {
    manifest.updated_at = Some(utc_timestamp());
    manifest_store::save(state_dir, manifest).map_err(|err| {
        Failure::Operation(format!("could not persist upgrade resume manifest: {err}"))
    })
}

fn run_upgrade_resume(
    config_path: &Path,
    config: &Config,
    state_dir: &Path,
    mut manifest: LifecycleManifest,
    timeout: Duration,
    dry_run: bool,
) -> Result<(), Failure> {
    warn_missing_dispatch_tickets(state_dir, &manifest)?;
    let mut targets = Vec::new();
    for (idx, project) in manifest.projects.iter().enumerate() {
        if !project.was_open {
            println!("  {} skipped — not open before prep", project.name);
        } else if !config.projects[&project.name].autostart {
            println!("  {} skipped — autostart = false", project.name);
        } else if let Some(refusal) = config.blocked_project_refusal(&project.name) {
            println!("  {} skipped — {refusal}", project.name);
            println!("{MIGRATE_FIX_LINE}");
        } else {
            targets.push(idx);
        }
    }
    targets.sort_by_key(|&idx| {
        let project = &manifest.projects[idx];
        (!project.hub, project.name.clone())
    });
    if dry_run {
        let names: Vec<_> = targets
            .iter()
            .map(|&idx| manifest.projects[idx].name.as_str())
            .collect();
        println!("would start: {}", names.join(", "));
        for name in names {
            println!("  {name:<LABEL_WIDTH$}would wait for passdown.state = up");
        }
        if clears_upgrade_halt(&manifest, &read_halt_state(state_dir)) {
            println!("would clear prep-owned fleet halt after all bring-up confirmations");
        }
        return Ok(());
    }

    manifest.state = ManifestState::Resuming;
    for project in &mut manifest.projects {
        project.failure = None;
    }
    save_resume_manifest(state_dir, &mut manifest)?;
    println!(
        "manifest: {} (state: resuming)",
        manifest_store::manifest_path(state_dir).display()
    );

    for idx in targets {
        let project = &manifest.projects[idx];
        let name = project.name.clone();
        let path = PathBuf::from(&project.path);
        let is_hub = project.hub;
        if let Err(error) = persist_upgrade_recovery(&path, &manifest.projects[idx]) {
            manifest.projects[idx].failure =
                Some(format!("resume: could not save recovery: {error}"));
            save_resume_manifest(state_dir, &mut manifest)?;
            if is_hub {
                break;
            }
            continue;
        }
        let failure = match start_projects(config_path, std::slice::from_ref(&name)) {
            Err(error) => Some(format!("resume: start failed: {error}")),
            Ok(()) if wait_until(&path, |path| sidecar_is(path, "up"), timeout, WRAP_POLL) => None,
            Ok(()) => Some(format!(
                "resume: TIMEOUT — bring-up was not confirmed within {}",
                describe_timeout(timeout)
            )),
        };
        if let Some(failure) = failure {
            println!("  {name:<LABEL_WIDTH$}{failure}");
            manifest.projects[idx].failure = Some(failure);
        } else {
            println!("  {name:<LABEL_WIDTH$}up");
            manifest.projects[idx].passdown.state = PassdownState::Up;
        }
        save_resume_manifest(state_dir, &mut manifest)?;
        // The hub must be available before any project is reopened. Other
        // project failures do not prevent independent projects from resuming.
        if is_hub && manifest.projects[idx].failure.is_some() {
            break;
        }
    }
    if manifest
        .projects
        .iter()
        .any(|project| project.failure.is_some())
    {
        manifest.state = ManifestState::Failed;
        save_resume_manifest(state_dir, &mut manifest)?;
        println!("Upgrade resume incomplete. Halt and manifest retained; resolve failures and rerun `multiverse up`.");
        return Err(Failure::Reported(ERROR));
    }

    // Commit the terminal record before removing the halt: a failed save
    // must never release dispatch. A clear failure remains retryable too.
    manifest.state = ManifestState::Consumed;
    save_resume_manifest(state_dir, &mut manifest)?;
    let halt = read_halt_state(state_dir);
    if clears_upgrade_halt(&manifest, &halt) {
        if let Err(error) = clear_halt_state(state_dir) {
            manifest.state = ManifestState::Failed;
            save_resume_manifest(state_dir, &mut manifest)?;
            return Err(Failure::Operation(format!(
                "could not clear prep-owned halt: {error}"
            )));
        }
        println!("prep-owned fleet halt cleared.");
    } else if halt.halted {
        println!(
            "fleet halt preserved — not the original prep-owned halt: {}",
            halt.reason.as_deref().unwrap_or("halted")
        );
    }
    println!(
        "manifest: {} (state: consumed)",
        manifest_store::manifest_path(state_dir).display()
    );
    Ok(())
}

fn clear_down_project_halts(
    state_dir: &Path,
    requested: &[String],
    dry_run: bool,
) -> Result<(), Failure> {
    let states = read_project_halt_states(state_dir).map_err(|error| {
        Failure::Operation(format!("could not read project halt states: {error}"))
    })?;
    for (name, state) in states {
        if (!requested.is_empty() && !requested.contains(&name)) || !clears_our_halt(&state) {
            continue;
        }
        if dry_run {
            println!("would clear project halt: {name}");
        } else if clear_project_halt_if_prefix(state_dir, &name, HALT_REASON_PREFIX)
            .map_err(|error| Failure::Operation(format!("could not clear project halt: {error}")))?
        {
            println!("project {name} halt cleared.");
        }
    }
    Ok(())
}

/// `multiverse up`'s command handler: bare `up` first tries the upgrade
/// manifest's hub-first resume. Otherwise snapshot which selected projects
/// have a pending PASSDOWN, `start` every selected project in-process,
/// wait on only those pending/wrapped projects to confirm bring-up, then
/// clear the fleet halt if it is still the one `down` wrote
/// ([`clears_our_halt`]). Reports `ERROR` if any pending project timed out.
pub(crate) fn run_up(args: &ArgMatches) -> Result<(), Failure> {
    // It would clear a halt and wait for a Nexus that `start` cannot open.
    super::refuse_on_windows("up")?;
    let (config_path, config) = load_config_or_report(args)?;
    let state_dir = absolute_path(&state_dir_from_config(&config_path));
    let requested: Vec<String> = args
        .get_many::<String>("projects")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    let timeout = parse_timeout(args, "up-timeout")?;
    let dry_run = args.get_flag("dry-run");
    if requested.is_empty() {
        if let Some(manifest) = load_resume_manifest(&config_path, &config, &state_dir)? {
            if dry_run {
                run_upgrade_resume(&config_path, &config, &state_dir, manifest, timeout, true)?;
                clear_down_project_halts(&state_dir, &requested, true)?;
                return Ok(());
            }
            let _lock = manifest_store::acquire_lock(&state_dir).map_err(|err| {
                Failure::Operation(format!("could not lock upgrade resume: {err}"))
            })?;
            // Re-read after acquiring the lifecycle lock; a concurrent resume
            // may already have consumed it. Never fall through to start --all.
            if let Some(manifest) = load_resume_manifest(&config_path, &config, &state_dir)? {
                run_upgrade_resume(&config_path, &config, &state_dir, manifest, timeout, false)?;
                clear_down_project_halts(&state_dir, &requested, false)?;
                return Ok(());
            }
            println!("Upgrade manifest already consumed by another lifecycle invocation.");
            clear_down_project_halts(&state_dir, &requested, false)?;
            return Ok(());
        }
    }
    let selected = select_projects(&config, &requested)?;
    let selected: Vec<&Project> = if requested.is_empty() {
        selected
            .into_iter()
            .filter(|project| {
                let keep = project.autostart;
                if !keep {
                    println!("  {} skipped \u{2014} autostart = false", project.name);
                }
                keep
            })
            .collect()
    } else {
        selected
    };
    let selected = skip_blocked_projects(&config, selected);

    // Snapshot *before* `start` runs — design §4: "wait only on projects
    // that were pending or wrapped at the start of this invocation."
    let mut pending: Vec<(String, PathBuf)> = Vec::new();
    for project in &selected {
        if let Some(path) = project_path(project) {
            if resolve_passdown(path).is_some() {
                pending.push((project.name.clone(), path.to_path_buf()));
            }
        }
    }

    if dry_run {
        let names: Vec<&str> = selected.iter().map(|p| p.name.as_str()).collect();
        println!("would start: {}", names.join(", "));
        for (name, _) in &pending {
            println!(
                "  {:<width$}would wait on its pending PASSDOWN",
                name,
                width = LABEL_WIDTH
            );
        }
        let halt = read_halt_state(&state_dir);
        if requested.is_empty() && clears_our_halt(&halt) {
            println!(
                "would clear fleet halt ({})",
                halt.reason.as_deref().unwrap_or("")
            );
        }
        clear_down_project_halts(&state_dir, &requested, true)?;
        return Ok(());
    }

    // Reuse `start`'s own launch path in-process — never a second
    // `multiverse` process (design §6 Lane B / §1 step 2). Threading the
    // same `--config` through keeps this call resolving the identical
    // config file `up` itself just loaded. Pass the already-filtered
    // project list so bare `up` never launches or double-reports
    // `autostart = false` projects, and makes no Herdr call when every
    // configured project is dormant.
    if !selected.is_empty() {
        let start_names: Vec<String> = selected.iter().map(|p| p.name.clone()).collect();
        start_projects(&config_path, &start_names)?;
    }

    let mut problems: Vec<String> = Vec::new();
    for (name, path) in &pending {
        if wait_until(path, bring_up_confirmed, timeout, WRAP_POLL) {
            println!("  {:<width$}up", name, width = LABEL_WIDTH);
        } else {
            println!(
                "  {:<width$}TIMEOUT \u{2014} bring-up was not confirmed within {}",
                name,
                describe_timeout(timeout),
                width = LABEL_WIDTH
            );
            problems.push(name.clone());
        }
    }
    for project in &selected {
        if !pending.iter().any(|(name, _)| name == &project.name) {
            println!(
                "  {:<width$}no pending PASSDOWN",
                project.name,
                width = LABEL_WIDTH
            );
        }
    }

    if !problems.is_empty() {
        return Err(Failure::Reported(ERROR));
    }
    let halt = read_halt_state(&state_dir);
    if requested.is_empty() && clears_our_halt(&halt) {
        clear_halt_state(&state_dir)
            .map_err(|error| Failure::Operation(format!("could not clear halt state: {error}")))?;
        println!("fleet halt cleared.");
    }
    clear_down_project_halts(&state_dir, &requested, false)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_config::placeholder::MaybePlaceholder;
    use std::collections::BTreeMap as Map;

    fn project(name: &str, path: &str) -> Project {
        Project {
            lane_remote: None,
            production_hosts: Vec::new(),
            name: name.to_string(),
            path: MaybePlaceholder::parse(path),
            chains: Map::new(),
            short: None,
            lane_setup: None,
            min_slots: 0,
            max_slots: None,
            autostart: true,
            previous_names: Vec::new(),
        }
    }

    #[test]
    fn select_projects_defaults_to_every_configured_project_sorted() {
        let mut projects = Map::new();
        projects.insert("b".to_string(), project("b", "/b"));
        projects.insert("a".to_string(), project("a", "/a"));
        let config = Config {
            projects,
            ..test_config()
        };
        let selected = select_projects(&config, &[]).unwrap();
        assert_eq!(
            selected.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
    }

    #[test]
    fn select_projects_refuses_an_unknown_name() {
        let mut projects = Map::new();
        projects.insert("a".to_string(), project("a", "/a"));
        let config = Config {
            projects,
            ..test_config()
        };
        assert!(select_projects(&config, &["missing".to_string()]).is_err());
    }

    #[test]
    fn hub_last_sorts_the_hub_after_every_other_project() {
        let hub = project(HUB_PROJECT_NAME, "/hub");
        let a = project("a", "/a");
        let z = project("z", "/z");
        let ordered = hub_last(vec![&hub, &z, &a]);
        assert_eq!(
            ordered.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["a", "z", HUB_PROJECT_NAME]
        );
    }

    #[test]
    fn parse_timeout_zero_means_forever() {
        let matches = crate::args::command()
            .try_get_matches_from(["multiverse", "down", "--timeout", "0"])
            .unwrap();
        let down = matches.subcommand_matches("down").unwrap();
        assert_eq!(parse_timeout(down, "down-timeout").unwrap(), Duration::MAX);
    }

    #[test]
    fn parse_timeout_defaults_to_thirty_minutes() {
        let matches = crate::args::command()
            .try_get_matches_from(["multiverse", "down"])
            .unwrap();
        let down = matches.subcommand_matches("down").unwrap();
        assert_eq!(
            parse_timeout(down, "down-timeout").unwrap(),
            Duration::from_secs(1800)
        );
    }

    #[test]
    fn parse_timeout_rejects_a_negative_value() {
        let matches = crate::args::command()
            .try_get_matches_from(["multiverse", "up", "--timeout", "-1"])
            .unwrap();
        let up = matches.subcommand_matches("up").unwrap();
        assert!(parse_timeout(up, "up-timeout").is_err());
    }

    #[test]
    fn clears_our_halt_only_matches_the_fleet_down_prefix() {
        assert!(clears_our_halt(&HaltState {
            halted: true,
            reason: Some("fleet down: operator requested".to_string()),
            at: None,
        }));
        assert!(!clears_our_halt(&HaltState {
            halted: true,
            reason: Some("maintenance".to_string()),
            at: None,
        }));
        assert!(!clears_our_halt(&HaltState {
            halted: false,
            reason: Some("fleet down: operator requested".to_string()),
            at: None,
        }));
    }

    #[test]
    fn unreadable_sidecar_refuses_pending_and_all_confirmations() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let sidecar = sidecar_path(&root);
        fs::create_dir_all(&sidecar).unwrap();
        let error = sidecar_value(&root).unwrap_err();
        assert!(error.to_string().contains(sidecar.to_str().unwrap()));
        assert!(error
            .to_string()
            .ends_with("; inspect it, then remove it or restore a known value"));
        assert!(ensure_pending_sidecar(&root).is_err());
        assert!(!wrap_confirmed(&root));
        assert!(!quota_wrap_confirmed(&root));
        assert!(!bring_up_confirmed(&root));
        write_passdown(&root, "## STATE\n").unwrap();
        assert!(!wrap_confirmed(&root));
        assert!(!quota_wrap_confirmed(&root));
        assert!(!bring_up_confirmed(&root));
        assert!(!sidecar_is(&root, "up"));
        assert!(sidecar.is_dir());
    }

    #[test]
    fn unreadable_passdown_snapshot_survives_manifest_and_refuses_resume() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let repository = root.join("project");
        let state_dir = root.join("state");
        let config_path = root.join("config.toml");
        fs::create_dir_all(sidecar_path(&repository)).unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        let mut config = test_config();
        config.projects.insert(
            "sandbox".to_string(),
            project("sandbox", repository.to_str().unwrap()),
        );
        let mut manifest = LifecycleManifest::new_preparing(
            state_dir.to_str().unwrap(),
            config_path.to_str().unwrap(),
            "2026-12-21T12:00:00Z",
            FleetSnapshot {
                max_concurrent: 4,
                seat_caps: BTreeMap::new(),
                halt_reason: None,
                halt_owned_by_prep: false,
                halt_owner_token: None,
            },
        );
        manifest.projects.push(ProjectSnapshot {
            name: "sandbox".to_string(),
            previous_names: Vec::new(),
            path: repository.to_str().unwrap().to_string(),
            hub: false,
            was_open: true,
            close_order: 10,
            next_steps: Vec::new(),
            passdown: PassdownRef {
                state: PassdownState::Wrapped,
                path: PASSDOWN_FILE.to_string(),
            },
            restart_notes: Vec::new(),
            pending_asks: Vec::new(),
            pending_mail: None,
            prod_stop: ProdStopState::default(),
            failure: None,
            rescue_reports: Vec::new(),
            rescue_conflicts: Vec::new(),
        });
        let PrepStatus::SidecarError(message) =
            snapshot_project_passdown(&repository, &mut manifest.projects[0]).unwrap_err()
        else {
            panic!("an unreadable sidecar must be a sidecar error");
        };
        assert!(message.contains("passdown.state unreadable"));
        assert!(message.contains(sidecar_path(&repository).to_str().unwrap()));
        for state in [ManifestState::Preparing, ManifestState::Failed] {
            manifest.state = state;
            manifest_store::save(&state_dir, &manifest).unwrap();
            let loaded = manifest_store::load(&state_dir).unwrap().unwrap();
            assert_eq!(loaded.projects[0].passdown.state, PassdownState::None);
            assert_eq!(
                loaded.projects[0].failure.as_deref(),
                Some(message.as_str())
            );
            let error = load_resume_manifest(&config_path, &config, &state_dir).unwrap_err();
            assert_eq!(error.code(), 1);
            assert!(error.to_string().contains("upgrade prep is incomplete"));
        }
    }

    fn unknown_state_fixture(root: &Path) -> (Config, PathBuf, PathBuf, LifecycleManifest) {
        let repository = root.join("project");
        let state_dir = root.join("state");
        let config_path = root.join("config.toml");
        fs::create_dir_all(&repository).unwrap();
        fs::create_dir_all(manifest_store::lifecycle_dir(&state_dir)).unwrap();
        write_sidecar(&repository, "wrapped").unwrap();
        let mut config = test_config();
        config.projects.insert(
            "sandbox".to_string(),
            project("sandbox", repository.to_str().unwrap()),
        );
        let mut manifest = LifecycleManifest::new_preparing(
            state_dir.to_str().unwrap(),
            config_path.to_str().unwrap(),
            "2026-12-21T12:00:00Z",
            FleetSnapshot {
                max_concurrent: 4,
                seat_caps: BTreeMap::new(),
                halt_reason: None,
                halt_owned_by_prep: false,
                halt_owner_token: None,
            },
        );
        manifest.state = ManifestState::Ready;
        manifest.projects.push(
            serde_json::from_value(serde_json::json!({
                "name": "sandbox", "path": repository, "hub": false,
                "was_open": true, "close_order": 10,
                "passdown": {"state": "wrapped", "path": PASSDOWN_FILE},
                "prod_stop": {"requested": false, "backup_verified": false, "stopped": false}
            }))
            .unwrap(),
        );
        manifest_store::save(&state_dir, &manifest).unwrap();
        assert!(check_existing_manifest(&state_dir).unwrap().is_some());
        assert!(load_resume_manifest(&config_path, &config, &state_dir)
            .unwrap()
            .is_some());
        (config, config_path, state_dir, manifest)
    }

    #[test]
    fn unknown_manifest_states_refuse_prep_and_resume_without_rewriting() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let (config, config_path, state_dir, manifest) = unknown_state_fixture(&root);
        let path = manifest_store::manifest_path(&state_dir);
        let mut value = serde_json::to_value(&manifest).unwrap();
        value["state"] = serde_json::json!("future-resume");
        let bytes = serde_json::to_vec(&value).unwrap();
        fs::write(&path, &bytes).unwrap();
        for error in [
            check_existing_manifest(&state_dir).unwrap_err(),
            load_resume_manifest(&config_path, &config, &state_dir).unwrap_err(),
        ] {
            assert_eq!(error.code(), 1);
            let message = error.to_string();
            assert!(message.contains("future-resume"));
            assert!(message.contains(path.to_str().unwrap()));
            assert!(message.contains(&manifest_recovery(&state_dir)));
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(
            sidecar_value(&root.join("project")).unwrap().as_deref(),
            Some("wrapped")
        );
    }

    #[test]
    fn unknown_passdown_states_keep_open_and_closed_projects_on_prep_and_resume() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let (config, config_path, state_dir, manifest) = unknown_state_fixture(&root);
        let path = manifest_store::manifest_path(&state_dir);
        for was_open in [false, true] {
            for state in ["preparing", "ready", "resuming", "failed", "consumed"] {
                let mut value = serde_json::to_value(&manifest).unwrap();
                value["state"] = serde_json::json!(state);
                value["projects"][0]["was_open"] = serde_json::json!(was_open);
                value["projects"][0]["passdown"]["state"] = serde_json::json!("future-wrap");
                let bytes = serde_json::to_vec(&value).unwrap();
                fs::write(&path, &bytes).unwrap();
                for error in [
                    check_existing_manifest(&state_dir).unwrap_err(),
                    load_resume_manifest(&config_path, &config, &state_dir).unwrap_err(),
                ] {
                    assert_eq!(error.code(), 1);
                    let message = error.to_string();
                    assert!(message.contains("future-wrap"));
                    assert!(message.contains("sandbox"));
                    assert!(message.contains(path.to_str().unwrap()));
                    assert!(message.contains(&manifest_recovery(&state_dir)));
                }
                assert_eq!(fs::read(&path).unwrap(), bytes);
                assert_eq!(
                    sidecar_value(&root.join("project")).unwrap().as_deref(),
                    Some("wrapped")
                );
            }
        }
    }

    #[test]
    fn unknown_passdown_sidecar_keeps_project_before_recovery_and_close() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let (_, _, _, mut manifest) = unknown_state_fixture(&root);
        let repository = root.join("project");
        write_sidecar(&repository, "future-wrap").unwrap();
        let PrepStatus::Kept(message) =
            snapshot_project_passdown(&repository, &mut manifest.projects[0]).unwrap_err()
        else {
            panic!("an unknown regular-file state must keep the project untouched");
        };
        assert!(message.contains("future-wrap"));
        assert!(message.contains(sidecar_path(&repository).to_str().unwrap()));
        assert_eq!(
            manifest.projects[0].passdown.state,
            PassdownState::Unknown("future-wrap".into())
        );
        assert_eq!(
            manifest.projects[0].failure.as_deref(),
            Some(message.as_str())
        );
        assert!(sidecar_value(&repository).is_err());
        assert_eq!(fs::read(sidecar_path(&repository)).unwrap(), b"future-wrap");
    }

    // Unix only: a link to a file.
    #[cfg(unix)]
    #[test]
    fn symlinked_passdown_is_a_sidecar_error_without_reading_or_changing_target() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let (_, _, _, mut manifest) = unknown_state_fixture(&root);
        let repository = root.join("project");
        let sidecar = sidecar_path(&repository);
        let target = root.join("target.txt");
        fs::remove_file(&sidecar).unwrap();
        std::os::unix::fs::symlink(&target, &sidecar).unwrap();
        write_passdown(&repository, "## STATE\n").unwrap();

        for value in ["untouched", "pending", "wrapped", "up", "quota-wrapped"] {
            fs::write(&target, value).unwrap();
            let error = sidecar_value(&repository).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains(sidecar.to_str().unwrap()));
            assert!(error.to_string().contains("regular file"));
            assert!(snapshot_passdown_state(&repository).is_err());
            let PrepStatus::SidecarError(message) =
                snapshot_project_passdown(&repository, &mut manifest.projects[0]).unwrap_err()
            else {
                panic!("a symlinked sidecar must be a sidecar error, never an unknown state");
            };
            assert!(message.contains(sidecar.to_str().unwrap()));
            assert_eq!(manifest.projects[0].passdown.state, PassdownState::None);
            assert_eq!(
                manifest.projects[0].failure.as_deref(),
                Some(message.as_str())
            );
            assert!(PrepStatus::SidecarError(message)
                .summary_label()
                .starts_with("FAILED (sidecar)"));
            assert!(!wrap_confirmed(&repository));
            assert!(!quota_wrap_confirmed(&repository));
            assert!(!bring_up_confirmed(&repository));
            assert!(!sidecar_is(&repository, "up"));
            assert!(ensure_pending_sidecar(&repository).is_err());
            assert_eq!(fs::read(&target).unwrap(), value.as_bytes());
            assert!(fs::symlink_metadata(&sidecar)
                .unwrap()
                .file_type()
                .is_symlink());
        }

        // A dangling symlink is an error, not an absent sidecar.
        fs::remove_file(&target).unwrap();
        let error = sidecar_value(&repository).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains(sidecar.to_str().unwrap()));
        assert!(!target.exists());
    }

    #[test]
    fn sidecar_round_trips_and_ensure_pending_never_rewinds_wrapped() {
        let dir = mv_core::test_support::private_tempdir();
        assert_eq!(sidecar_value(dir.path()).unwrap(), None);
        ensure_pending_sidecar(dir.path()).unwrap();
        assert_eq!(
            sidecar_value(dir.path()).unwrap().as_deref(),
            Some("pending")
        );
        write_sidecar(dir.path(), "wrapped").unwrap();
        assert_eq!(
            sidecar_value(dir.path()).unwrap().as_deref(),
            Some("wrapped")
        );
        ensure_pending_sidecar(dir.path()).unwrap();
        assert_eq!(
            sidecar_value(dir.path()).unwrap().as_deref(),
            Some("wrapped"),
            "a repeat down must never rewind a wrapped sidecar back to pending"
        );
    }

    #[test]
    fn down_reports_unknown_and_empty_passdown_values_replaced_with_pending() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        for value in ["quota-wrappe", "", "Wrapped"] {
            write_sidecar(&root, value).unwrap();
            let error = sidecar_value(&root).unwrap_err();
            assert!(error
                .to_string()
                .contains("inspect it, then remove it or restore a known value"));
            assert_eq!(
                snapshot_passdown_state(&root).unwrap(),
                PassdownState::Unknown(value.to_string())
            );
            assert!(!wrap_confirmed(&root));
            assert!(!quota_wrap_confirmed(&root));
            assert!(!bring_up_confirmed(&root));
            let mut output = Vec::new();
            ensure_pending_sidecar_with(&root, &mut output).unwrap();
            assert_eq!(fs::read(sidecar_path(&root)).unwrap(), b"pending");
            assert_eq!(
                String::from_utf8(output).unwrap(),
                format!(
                    "replaced unknown passdown.state value {value:?} with pending at {}\n",
                    sidecar_path(&root).display()
                )
            );
        }
    }

    // Unix only: a link to a file.
    #[cfg(unix)]
    #[test]
    fn write_sidecar_refuses_a_symlinked_sidecar_file_and_leaves_the_target_untouched() {
        let dir = mv_core::test_support::private_tempdir();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "do not touch").unwrap();
        fs::create_dir_all(dir.path().join(".multiverse")).unwrap();
        std::os::unix::fs::symlink(&outside, sidecar_path(dir.path())).unwrap();

        let error = write_sidecar(dir.path(), "pending").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&outside).unwrap(), "do not touch");
    }

    #[test]
    fn write_sidecar_refuses_a_symlinked_multiverse_directory_and_leaves_the_target_untouched() {
        let dir = mv_core::test_support::private_tempdir();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("sentinel.txt"), "do not touch").unwrap();
        mv_core::test_support::link_dir(&outside, &dir.path().join(".multiverse"));

        let error = write_sidecar(dir.path(), "pending").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(
            !outside.join("passdown.state").exists(),
            "the write must never land inside the symlink target"
        );
        assert_eq!(
            fs::read_to_string(outside.join("sentinel.txt")).unwrap(),
            "do not touch"
        );
    }

    #[test]
    fn wrap_confirmed_requires_both_wrapped_and_a_non_empty_passdown() {
        let dir = mv_core::test_support::private_tempdir();
        write_sidecar(dir.path(), "wrapped").unwrap();
        assert!(!wrap_confirmed(dir.path()), "no PASSDOWN.md at all yet");
        fs::create_dir_all(dir.path().join(".multiverse")).unwrap();
        fs::write(dir.path().join(PASSDOWN_FILE), "").unwrap();
        assert!(!wrap_confirmed(dir.path()), "PASSDOWN.md is empty");
        fs::write(dir.path().join(PASSDOWN_FILE), "## STATE\n").unwrap();
        assert!(wrap_confirmed(dir.path()));
        // A quota park is never a fleet wrap: `down` must not close it and
        // `up` must not read it as already wrapped (card `20261130-b-f39dae`).
        write_sidecar(dir.path(), "quota-wrapped").unwrap();
        assert!(!wrap_confirmed(dir.path()), "quota-wrapped is not wrapped");
    }

    #[test]
    fn quota_wrap_confirmed_requires_quota_wrapped_and_a_non_empty_passdown() {
        let dir = mv_core::test_support::private_tempdir();
        write_sidecar(dir.path(), "quota-wrapped").unwrap();
        assert!(!quota_wrap_confirmed(dir.path()), "no PASSDOWN.md yet");
        write_passdown(dir.path(), "## STATE\n").unwrap();
        assert!(quota_wrap_confirmed(dir.path()));
        for other in ["quota-pending", "wrapped", "up"] {
            write_sidecar(dir.path(), other).unwrap();
            assert!(!quota_wrap_confirmed(dir.path()), "{other}");
        }
    }

    /// Proves the polling mechanism itself — design §4's "Poll 5s", at a
    /// poll interval small enough to stay fast: a background writer flips
    /// the sidecar to `wrapped` with a non-empty `PASSDOWN.md` after two
    /// polls find no file, and `wait_until` notices on a later poll,
    /// not only on its very first check.
    #[test]
    fn wait_until_notices_a_later_write_after_several_polls() {
        use std::cell::Cell;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc};

        const EMPTY_POLLS_BEFORE_WRITE: usize = 2;
        let budget = Duration::from_secs(15);
        let dir = mv_core::test_support::private_tempdir();
        let path = dir.path().to_path_buf();
        assert!(!wrap_confirmed(&path));
        let empty_polls = Arc::new(AtomicUsize::new(0));
        let writer_empty_polls = Arc::clone(&empty_polls);
        let observed_write = Cell::new(false);
        let (write_tx, write_rx) = mpsc::channel();
        let writer_path = path.clone();
        let writer = thread::spawn(move || {
            write_rx.recv_timeout(budget).unwrap();
            let polls_before_write = writer_empty_polls.load(Ordering::SeqCst);
            fs::create_dir_all(writer_path.join(".multiverse")).unwrap();
            fs::write(writer_path.join(PASSDOWN_FILE), "## STATE\n").unwrap();
            write_sidecar(&writer_path, "wrapped").unwrap();
            polls_before_write
        });
        let confirmed = wait_until(
            &path,
            |repository| {
                if wrap_confirmed(repository) {
                    observed_write.set(true);
                    true
                } else {
                    let polls = empty_polls.fetch_add(1, Ordering::SeqCst) + 1;
                    if polls == EMPTY_POLLS_BEFORE_WRITE {
                        write_tx.send(()).unwrap();
                    }
                    false
                }
            },
            budget,
            Duration::from_millis(5),
        );
        drop(write_tx);
        let polls_before_write = writer.join().unwrap();
        assert!(
            polls_before_write >= EMPTY_POLLS_BEFORE_WRITE,
            "the writer must wait for at least two empty polls"
        );
        assert!(
            observed_write.get(),
            "a poll must observe the writer's file"
        );
        assert!(confirmed, "wait_until must notice the later write");
    }

    #[test]
    fn wait_until_times_out_when_nothing_ever_changes() {
        let dir = mv_core::test_support::private_tempdir();
        let confirmed = wait_until(
            dir.path(),
            wrap_confirmed,
            Duration::from_millis(20),
            Duration::from_millis(5),
        );
        assert!(!confirmed);
    }

    #[test]
    fn bring_up_confirmed_is_true_once_the_sidecar_is_not_pending_or_wrapped() {
        let dir = mv_core::test_support::private_tempdir();
        fs::create_dir_all(dir.path().join(".multiverse")).unwrap();
        fs::write(dir.path().join(PASSDOWN_FILE), "## STATE\n").unwrap();
        write_sidecar(dir.path(), "pending").unwrap();
        assert!(!bring_up_confirmed(dir.path()));
        write_sidecar(dir.path(), "up").unwrap();
        assert!(bring_up_confirmed(dir.path()));
    }

    #[test]
    fn collect_requested_projects_merges_and_deduplicates_flag_and_positionals() {
        let matches = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "upgrade-prep",
                "--project",
                "hub",
                "--project",
                "alpha",
                "alpha",
                "beta",
            ])
            .unwrap();
        let prep = matches.subcommand_matches("upgrade-prep").unwrap();
        assert_eq!(
            collect_requested_projects(prep),
            vec!["hub", "alpha", "beta"]
        );

        let alias = crate::args::command()
            .try_get_matches_from(["multiverse", "down", "--for-upgrade", "beta", "alpha"])
            .unwrap();
        let down = alias.subcommand_matches("down").unwrap();
        assert_eq!(collect_requested_projects(down), vec!["beta", "alpha"]);
    }

    #[test]
    fn resolve_upgrade_halt_owns_fresh_or_retry_halt_and_preserves_operator_halt() {
        let now = OffsetDateTime::from_unix_timestamp(1_796_413_122).unwrap();

        // Fresh fleet: upgrade-prep owns the halt.
        let unhalted = HaltState {
            halted: false,
            reason: None,
            at: None,
        };
        let fresh = resolve_upgrade_halt(&unhalted, None, "host upgrade", now);
        assert!(fresh.write_halt);
        assert!(fresh.halt_owned_by_prep);
        assert_eq!(
            fresh.halt_reason.as_deref(),
            Some("fleet upgrade-prep: host upgrade")
        );
        assert!(mv_core::id::is_valid_identifier(
            fresh.halt_owner_token.as_deref().unwrap()
        ));

        // Unrelated operator halt: preserved, not owned by prep.
        let operator = HaltState {
            halted: true,
            reason: Some("maintenance".to_string()),
            at: Some("2026-12-04T18:00:00+00:00".to_string()),
        };
        let preserved = resolve_upgrade_halt(&operator, None, "host upgrade", now);
        assert!(!preserved.write_halt);
        assert!(!preserved.halt_owned_by_prep);
        assert_eq!(preserved.halt_reason.as_deref(), Some("maintenance"));
        assert_eq!(preserved.halt_owner_token, None);

        // Retry of an existing upgrade-prep halt: keeps ownership and reuses
        // the prior token from the manifest when present.
        let retry_halt = HaltState {
            halted: true,
            reason: Some("fleet upgrade-prep: host upgrade".to_string()),
            at: Some("2026-12-04T18:00:00+00:00".to_string()),
        };
        let prior = LifecycleManifest::new_preparing(
            "/tmp/state",
            "/tmp/config.toml",
            "2026-12-04T18:00:00+00:00",
            FleetSnapshot {
                max_concurrent: 4,
                seat_caps: BTreeMap::new(),
                halt_reason: Some("fleet upgrade-prep: host upgrade".to_string()),
                halt_owned_by_prep: true,
                halt_owner_token: Some("prep-existing-token".to_string()),
            },
        );
        let retried = resolve_upgrade_halt(&retry_halt, Some(&prior), "host upgrade", now);
        assert!(retried.write_halt);
        assert!(retried.halt_owned_by_prep);
        assert_eq!(
            retried.halt_owner_token.as_deref(),
            Some("prep-existing-token")
        );
    }

    #[test]
    fn compute_deadline_at_handles_zero_and_fractional_timeouts() {
        let now = OffsetDateTime::from_unix_timestamp(1_796_413_122).unwrap();
        assert_eq!(compute_deadline_at(now, Duration::MAX), None);
        let half_sec = compute_deadline_at(now, Duration::from_millis(500)).unwrap();
        let created = mv_core::time::format_seconds_utc(now);
        assert!(
            mv_core::time::parse_flexible(&half_sec).unwrap()
                >= mv_core::time::parse_flexible(&created).unwrap(),
            "deadline {half_sec} must not precede created_at {created}"
        );
    }

    #[test]
    fn wait_wave_wrapped_completes_one_project_while_another_times_out() {
        let dir_a = mv_core::test_support::private_tempdir();
        let dir_b = mv_core::test_support::private_tempdir();
        let waiting = vec![
            (0usize, "stuck".to_string(), dir_a.path().to_path_buf()),
            (1usize, "finishes".to_string(), dir_b.path().to_path_buf()),
        ];
        let mut saw_wrapped = Vec::new();
        let mut saw_ticks = 0usize;
        // Complete from the first pending tick, not a background thread
        // racing an 80ms budget on a loaded runner. A zero test budget
        // makes the final confirmation poll deterministic; production
        // timeouts and polling intervals are unchanged.
        let (wrapped, timed_out) = wait_wave_wrapped(
            &waiting,
            Duration::ZERO,
            Duration::from_millis(10),
            wrap_confirmed,
            |idx, name| saw_wrapped.push((idx, name.to_string())),
            |_elapsed, snapshot| {
                saw_ticks += 1;
                assert_eq!(
                    snapshot,
                    &[
                        (0, "stuck".to_string(), false),
                        (1, "finishes".to_string(), false),
                    ]
                );
                write_passdown(dir_b.path(), "## STATE\n").unwrap();
                write_sidecar(dir_b.path(), "wrapped").unwrap();
            },
        );

        assert_eq!(wrapped, vec![1]);
        assert_eq!(timed_out, vec![0]);
        assert_eq!(saw_wrapped, vec![(1, "finishes".to_string())]);
        assert_eq!(saw_ticks, 1, "progress callback must run while polling");
    }

    #[test]
    fn prep_status_labels_never_contain_safe_to_shut_down() {
        let statuses = [
            PrepStatus::Pending,
            PrepStatus::AlreadyDown,
            PrepStatus::AlreadyQuotaParked,
            PrepStatus::MissingNexus,
            PrepStatus::SidecarError("boom".into()),
            PrepStatus::Unreachable("gone".into()),
            PrepStatus::Waiting,
            PrepStatus::Wrapped,
            PrepStatus::TimedOut("slow".into()),
            PrepStatus::Closed,
            PrepStatus::AlreadyClosed,
            PrepStatus::Kept("busy".into()),
        ];
        for status in &statuses {
            assert!(!status.summary_label().is_empty());
            assert!(!status.summary_label().contains("Safe to shut down"));
        }
    }

    #[test]
    fn write_private_files_never_expose_empty_or_partial_content_under_concurrent_reads() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};

        let dir = mv_core::test_support::private_tempdir();
        let repo = dir.path().to_path_buf();

        let park_a = "pool=claude\nseat=c1\nresets_at=2026-12-06T20:00:00Z\n";
        let park_b = "pool=claude\nseat=c2\nresets_at=2026-12-06T21:00:00Z\n";
        let passdown_a = "## STATE\nfirst snapshot\n";
        let passdown_b = "## STATE\nsecond snapshot\n";

        write_sidecar(&repo, "quota-pending").unwrap();
        write_quota_park(&repo, park_a).unwrap();
        write_passdown(&repo, passdown_a).unwrap();

        let done = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(2));

        let reader_repo = repo.clone();
        let reader_done = Arc::clone(&done);
        let reader_barrier = Arc::clone(&barrier);
        let reader = thread::spawn(move || {
            let mut reads = 0usize;
            reader_barrier.wait();
            while !reader_done.load(Ordering::Acquire) {
                let sidecar = fs::read_to_string(sidecar_path(&reader_repo)).unwrap();
                assert!(
                    sidecar == "quota-pending" || sidecar == "quota-wrapped",
                    "observed truncated/empty sidecar during rewrite: {sidecar:?}"
                );
                let park_raw = fs::read_to_string(reader_repo.join(QUOTA_PARK_FILE)).unwrap();
                assert!(
                    park_raw == park_a || park_raw == park_b,
                    "observed truncated/empty quota-park during rewrite: {park_raw:?}"
                );
                let passdown_raw = fs::read_to_string(reader_repo.join(PASSDOWN_FILE)).unwrap();
                assert!(
                    passdown_raw == passdown_a || passdown_raw == passdown_b,
                    "observed truncated/empty PASSDOWN during rewrite: {passdown_raw:?}"
                );
                let gate = mv_engine::dispatch::read_quota_park(&reader_repo, "demo")
                    .unwrap()
                    .expect("quota-park gate bypassed during concurrent rewrite");
                assert!(
                    gate.state == "quota-pending" || gate.state == "quota-wrapped",
                    "unexpected gate state: {}",
                    gate.state
                );
                assert!(
                    matches!(
                        gate.resets_at.as_deref(),
                        Some("2026-12-06T20:00:00Z" | "2026-12-06T21:00:00Z")
                    ),
                    "quota-park resets_at lost during concurrent rewrite: {:?}",
                    gate.resets_at
                );
                reads += 1;
            }
            reads
        });

        barrier.wait();
        for i in 0..120 {
            if i % 2 == 0 {
                write_sidecar(&repo, "quota-wrapped").unwrap();
                write_quota_park(&repo, park_b).unwrap();
                write_passdown(&repo, passdown_b).unwrap();
            } else {
                write_sidecar(&repo, "quota-pending").unwrap();
                write_quota_park(&repo, park_a).unwrap();
                write_passdown(&repo, passdown_a).unwrap();
            }
        }
        done.store(true, Ordering::Release);
        let reads = reader.join().unwrap();
        assert!(reads > 0, "reader thread must observe concurrent rewrites");

        // Final gate check sees the latest written values.
        write_sidecar(&repo, "quota-wrapped").unwrap();
        write_quota_park(&repo, park_b).unwrap();
        let final_gate = mv_engine::dispatch::read_quota_park(&repo, "demo")
            .unwrap()
            .unwrap();
        assert_eq!(final_gate.state, "quota-wrapped");
        assert_eq!(
            final_gate.resets_at.as_deref(),
            Some("2026-12-06T21:00:00Z")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(repo.join(".multiverse"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
            for rel in [PASSDOWN_STATE_FILE, QUOTA_PARK_FILE, PASSDOWN_FILE] {
                assert_eq!(
                    fs::metadata(repo.join(rel)).unwrap().permissions().mode() & 0o777,
                    0o600,
                    "{rel} must stay mode 0600"
                );
            }
        }
    }

    // Unix only: the wait counts open descriptors.
    #[cfg(unix)]
    #[test]
    fn compare_and_write_sidecar_rechecks_after_waiting_for_lock() {
        use std::sync::mpsc;

        let dir = mv_core::test_support::private_tempdir();
        let repo = dir.path().to_path_buf();
        write_sidecar(&repo, "up").unwrap();
        let expected = sidecar_value(&repo).unwrap();
        let lock_path = private_file_lock_path(&sidecar_path(&repo));
        let held = mv_core::lock::acquire_default(&lock_path, "test").unwrap();

        let (tx, rx) = mpsc::channel();
        let worker_repo = repo.clone();
        let worker = thread::spawn(move || {
            tx.send(()).unwrap();
            compare_and_write_sidecar(&worker_repo, expected.as_deref(), "quota-pending").unwrap()
        });

        rx.recv().unwrap();
        mv_state::worktrees::test_support::wait_for_open_descriptors(&lock_path, 2);
        thread::sleep(Duration::from_millis(100));
        assert!(
            !worker.is_finished(),
            "comparison must wait for the sidecar lock"
        );

        ensure_pending_sidecar(&repo).unwrap();
        drop(held);
        assert!(!worker.join().unwrap());
        assert_eq!(fs::read_to_string(sidecar_path(&repo)).unwrap(), "pending");
    }

    #[test]
    fn compare_and_write_sidecar_preserves_unreadable_or_unknown_state() {
        let dir = mv_core::test_support::private_tempdir();
        write_sidecar(dir.path(), "quota-pending").unwrap();
        for text in [b"future-wrap".as_slice(), b"", b"\xff"] {
            fs::write(sidecar_path(dir.path()), text).unwrap();
            assert!(
                compare_and_write_sidecar(dir.path(), Some("quota-pending"), "quota-wrapped")
                    .is_err()
            );
            assert_eq!(fs::read(sidecar_path(dir.path())).unwrap(), text);
        }
        fs::remove_file(sidecar_path(dir.path())).unwrap();
        fs::create_dir(sidecar_path(dir.path())).unwrap();
        assert!(compare_and_write_sidecar(dir.path(), None, "quota-pending").is_err());
        assert!(sidecar_path(dir.path()).is_dir());
    }

    // Unix only: the wait counts open descriptors.
    #[cfg(unix)]
    #[test]
    fn ensure_pending_sidecar_serializes_behind_lock_and_never_rewinds_wrapped() {
        use std::sync::mpsc;

        let dir = mv_core::test_support::private_tempdir();
        let repo = dir.path().to_path_buf();
        write_sidecar(&repo, "pending").unwrap();

        let lock_path = private_file_lock_path(&sidecar_path(&repo));
        let held = mv_core::lock::acquire_default(&lock_path, "test").unwrap();

        let (tx, rx) = mpsc::channel();
        let worker_repo = repo.clone();
        let worker = thread::spawn(move || {
            tx.send(()).unwrap();
            ensure_pending_sidecar(&worker_repo).unwrap();
        });

        rx.recv().unwrap();
        // Card `20261212-b-dd1ba7`: a positive signal that the worker opened
        // the lock file inside `acquire` (one that skipped the lock never
        // does, and this wait fails), then a short window for it to poll.
        mv_state::worktrees::test_support::wait_for_open_descriptors(&lock_path, 2);
        thread::sleep(Duration::from_millis(100));
        assert!(
            !worker.is_finished(),
            "ensure_pending_sidecar must block while sidecar lock is held"
        );

        // Transition to wrapped while holding the lock, then release.
        write_sidecar(&repo, "wrapped").unwrap();
        drop(held);

        worker.join().unwrap();
        assert_eq!(
            sidecar_value(&repo).unwrap().as_deref(),
            Some("wrapped"),
            "ensure_pending_sidecar must re-read under lock and preserve wrapped"
        );
    }

    // Unix only: a link to a file, and modes.
    #[cfg(unix)]
    #[test]
    fn ensure_pending_sidecar_refuses_symlink_even_when_target_is_wrapped_and_preserves_modes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = mv_core::test_support::private_tempdir();
        let outside = dir.path().join("outside-wrapped.txt");
        fs::write(&outside, "wrapped").unwrap();
        fs::create_dir_all(dir.path().join(".multiverse")).unwrap();
        std::os::unix::fs::symlink(&outside, sidecar_path(dir.path())).unwrap();

        let error = ensure_pending_sidecar(dir.path()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read_to_string(&outside).unwrap(), "wrapped");

        // Fresh directory: rewriting over a wider-mode file tightens to 0600.
        let clean = mv_core::test_support::private_tempdir();
        let quota_path = clean.path().join(QUOTA_PARK_FILE);
        fs::create_dir_all(quota_path.parent().unwrap()).unwrap();
        fs::write(&quota_path, "pool=claude\n").unwrap();
        fs::set_permissions(&quota_path, fs::Permissions::from_mode(0o644)).unwrap();

        write_quota_park(
            clean.path(),
            "pool=claude\nresets_at=2026-12-06T22:00:00Z\n",
        )
        .unwrap();
        assert_eq!(
            fs::metadata(&quota_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(clean.path().join(".multiverse"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    fn test_config() -> Config {
        crate::commands::load_config_str("", Path::new("config.toml")).unwrap()
    }
}
