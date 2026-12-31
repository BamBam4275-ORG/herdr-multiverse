//! `multiverse check`: read-only readiness report (exit 0 ready, 3 needs
//! configuration). An unreadable admission store (`seat-state.json` or
//! `breaker-state.json`) fails closed with exit 1 and an error naming its path.
//!
//! The non-verbose, zero-accounts shape below is pinned byte-for-byte by
//! `conformance/scenarios/check-missing-accounts.json`. Live per-project
//! `slots: N open` counts (card `20260929-b-21b5ee`) are pinned by
//! `conformance/scenarios/check-live-open-slots.json` when a routing log
//! still holds an unrecorded task; a config whose every task is already
//! recorded, or that has no log at all, never asks Herdr and prints 0.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::ArgMatches;
use mv_board::layout::{sanitize_field, sanitize_multiline};
use mv_config::load::{Account, Config, FallbackPolicy as ConfigFallbackPolicy, Project};
use mv_config::roles::Role;
use mv_engine::breaker;
use mv_engine::mv_herdr::argv;
use mv_engine::mv_herdr::error::HerdrError;
use mv_engine::nexus_seed::{
    self, DispatchableRole, SeedContext, SeedPart, SeedRole, SeedStaleness,
};
use mv_engine::runner::{Herdr, ProcessHerdr};
use mv_engine::selector;
#[cfg(test)]
use mv_state::tasks::sweep_tasks;
use mv_state::tasks::{sweep_tasks_checked, LiveAgentStatus, SweepTask};

use super::doctor::{project_path, resolve_config_path, state_dir_from_config};
use super::{is_retired_role_key_error, MIGRATE_FIX_LINE};
use crate::exit::{Failure, NEEDS_CONFIG};

/// One live Herdr agent, narrowed to the fields [`project_open_agents`]
/// needs: the renamed lease, the pane id used when the history row is
/// pane-only, and the cwd used when that lease is gone.
struct LiveAgentRef<'a> {
    name: Option<&'a str>,
    pane: Option<&'a str>,
    cwd: Option<&'a str>,
}

/// Whether any configured project's routing log still holds a task that
/// is not yet RECORDED — the same `needs_live` gate Python's `cmd_check`
/// uses before asking Herdr (`cli.py:10638-10669`). A recorded task
/// cannot still be the live agent behind an open count.
fn needs_live_open_counts(config: &Config) -> Result<bool, mv_state::log::HistoryUnreadable> {
    let mut needed = false;
    for project in config.projects.values() {
        if let Some(path) = project_path(project) {
            needed |= sweep_tasks_checked(path)?.iter().any(|task| !task.recorded);
        }
    }
    Ok(needed)
}

/// Per-project counts of currently open dispatched agents, matching
/// `runner.project_open_agents` (`runner.py:1386-1452`): a named agent is
/// attributed by exact match against that project's routing-log `agent=`
/// field; a pane-only history row is attributed by `pane_id` through the
/// same join [`super::dispatch::occupancy_join_key`] uses (card
/// `20261211-b-28f68b`). An unnamed one (Herdr lease lost) falls back to
/// cwd against each project's `.multiverse/worktrees` tree, then the
/// project root. A name absent from every log is not attributed to any
/// project unless its pane matches a pane-only row.
fn project_open_agents(
    config: &Config,
    agents: &[LiveAgentRef<'_>],
) -> Result<BTreeMap<String, u32>, mv_state::log::HistoryUnreadable> {
    let mut counts: BTreeMap<String, u32> = config
        .projects
        .keys()
        .cloned()
        .map(|name| (name, 0u32))
        .collect();

    let mut logged_keys: BTreeMap<String, String> = BTreeMap::new();
    let mut lane_roots: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut project_roots: Vec<(String, std::path::PathBuf)> = Vec::new();
    for (name, project) in &config.projects {
        let Some(path) = project_path(project) else {
            continue;
        };
        for task in sweep_tasks_checked(path)? {
            if let Some(key) = super::dispatch::occupancy_join_key(&task) {
                logged_keys
                    .entry(key.to_string())
                    .or_insert_with(|| name.clone());
            }
        }
        lane_roots.push((name.clone(), path.join(".multiverse").join("worktrees")));
        project_roots.push((name.clone(), path.to_path_buf()));
    }

    for agent in agents {
        let by_name = agent
            .name
            .filter(|n| !n.is_empty())
            .and_then(|name| logged_keys.get(name));
        let by_pane = agent
            .pane
            .filter(|p| !p.is_empty())
            .and_then(|pane| logged_keys.get(pane));
        if let Some(project) = by_name.or(by_pane) {
            *counts.entry(project.clone()).or_insert(0) += 1;
            continue;
        }
        if agent.name.filter(|n| !n.is_empty()).is_some() {
            continue;
        }
        let Some(cwd) = agent.cwd.map(Path::new) else {
            continue;
        };
        if let Some((project, _)) = lane_roots.iter().find(|(_, root)| cwd.starts_with(root)) {
            *counts.entry(project.clone()).or_insert(0) += 1;
            continue;
        }
        if let Some((project, _)) = project_roots.iter().find(|(_, root)| cwd == root) {
            *counts.entry(project.clone()).or_insert(0) += 1;
        }
    }
    Ok(counts)
}

struct OpenSnapshot {
    counts: BTreeMap<String, u32>,
    by_short: BTreeMap<String, u32>,
    agents: Vec<LiveAgentStatus>,
    live_nexus: BTreeSet<String>,
}

/// Configured projects that currently have a live Nexus pane in `agents` —
/// the same predicate board and workers use
/// ([`super::fleet_facts::is_live_nexus_name`]).
fn live_nexus_projects(config: &Config, agents: &[LiveAgentRef<'_>]) -> BTreeSet<String> {
    config
        .projects
        .iter()
        .filter(|(_, project)| {
            agents.iter().any(|agent| {
                agent.name.is_some_and(|name| {
                    super::fleet_facts::is_live_nexus_name(config, project, name)
                })
            })
        })
        .map(|(name, _)| name.clone())
        .collect()
}

fn any_capped_seat(
    config: &Config,
    state_dir: &Path,
) -> Result<bool, mv_state::breaker_store::StoreError> {
    for name in config.accounts.keys() {
        if mv_engine::seatstate::get_cap(state_dir, name)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

// Calls Herdr's `agent list` once and reduces its JSON payload to the
// shapes callers need: per-project open counts (via
// `project_open_agents`), per-account-short open counts (via
// `seatstate::cap_counts_from_payload`), and pane occupants for awaiting
// tasks, all from the same live snapshot so the counts stay consistent
// with each other.
fn fetch_live_open_counts(config: &Config) -> Result<OpenSnapshot, String> {
    let mut herdr = ProcessHerdr;
    let result = herdr
        .call(&argv::agent_list(), Duration::from_secs(10))
        .map_err(|error| error.to_string())?;
    if !result.ok() {
        return Err(result.message());
    }
    let payload = result
        .payload
        .as_ref()
        .ok_or("missing agent listing payload")?;
    let agents = payload["result"]["agents"]
        .as_array()
        .ok_or("missing agents array")?;
    let refs: Vec<LiveAgentRef<'_>> = agents
        .iter()
        .map(|agent| LiveAgentRef {
            name: agent["name"].as_str().filter(|name| !name.is_empty()),
            pane: agent["pane_id"].as_str().filter(|pane| !pane.is_empty()),
            cwd: agent["foreground_cwd"]
                .as_str()
                .or_else(|| agent["cwd"].as_str()),
        })
        .collect();
    let by_short = mv_engine::seatstate::cap_counts_from_payload_checked(
        config,
        payload,
        mv_core::time::now_utc(),
    )
    .map_err(|error| error.to_string())?
    .ok_or("missing agents array")?
    .into_iter()
    .collect();
    Ok(OpenSnapshot {
        counts: project_open_agents(config, &refs).map_err(|error| error.to_string())?,
        by_short,
        agents: refs
            .iter()
            .filter_map(|agent| {
                Some(LiveAgentStatus {
                    pane_id: agent.pane?.to_string(),
                    name: agent.name.map(str::to_owned),
                    status: None,
                })
            })
            .collect(),
        live_nexus: live_nexus_projects(config, &refs),
    })
}

/// Runs still awaiting an outcome whose own agent is gone. A listed pane
/// may belong to another run; `own_agent` checks its name and `pane_reused`.
fn awaiting_count(tasks: &[SweepTask], live: &[LiveAgentStatus]) -> usize {
    tasks
        .iter()
        .filter(|task| {
            !task.recorded
                && task.file_status.is_none()
                && task.pane.is_some()
                && task.own_agent(live).is_none()
        })
        .count()
}

/// Suffix on the hub project's `check` line so a first-run user can tell
/// `[projects.multiverse]` is the built-in home workspace, not a project
/// they added.
fn hub_project_note(name: &str) -> &'static str {
    if name == mv_state::activity::HUB_PROJECT_NAME {
        "  (built-in home hub: cross-project chat; not a project you added)"
    } else {
        ""
    }
}

/// Every kind of `note:`/`warning:` line `check` prints, for the
/// trailing `see docs/ONBOARDING.md#<anchor>` that [`NoteKind::anchor`]
/// maps it to (card `20261122-b-41530f`). A test reads the real
/// `docs/ONBOARDING.md` and fails if any anchor here is not one of its
/// headings.
///
/// The missing-gitleaks note and the not-inside-a-Herdr-pane warning are
/// linked too (card `20261122-b-4d4e4e`); `conformance/scenarios/
/// check-missing-accounts.json` pins both lines, link included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoteKind {
    ClaudeCommand,
    DockerContext,
    RoutingLogSize,
    IdleSleep,
    TmpScratch,
    Unrecorded,
    Awaiting,
    Prunable,
    StaleSeed,
    Gitleaks,
    OutsidePane,
}

impl NoteKind {
    #[cfg(test)]
    const ALL: [NoteKind; 11] = [
        NoteKind::ClaudeCommand,
        NoteKind::DockerContext,
        NoteKind::RoutingLogSize,
        NoteKind::IdleSleep,
        NoteKind::TmpScratch,
        NoteKind::Unrecorded,
        NoteKind::Awaiting,
        NoteKind::Prunable,
        NoteKind::StaleSeed,
        NoteKind::Gitleaks,
        NoteKind::OutsidePane,
    ];

    /// The `docs/ONBOARDING.md` heading anchor that explains this note.
    fn anchor(self) -> &'static str {
        match self {
            NoteKind::ClaudeCommand => "claude-seats",
            NoteKind::DockerContext => "docker-build-context",
            NoteKind::RoutingLogSize => "routing-log-size",
            NoteKind::IdleSleep => "idle-sleep",
            NoteKind::TmpScratch => "scratch-copies-in-tmp",
            NoteKind::Unrecorded | NoteKind::Awaiting => "unrecorded-and-stranded-lanes",
            NoteKind::Prunable => "prunable-lanes",
            NoteKind::StaleSeed => "stale-nexus-seed",
            NoteKind::Gitleaks => "gitleaks",
            NoteKind::OutsidePane => "outside-a-herdr-pane",
        }
    }
}

/// `line` with its onboarding link appended on the same line — the
/// conformance normalizer drops the host-dependent idle-sleep warning one
/// whole line at a time, so a link on a line of its own would survive it.
fn with_onboarding_link(line: String, kind: NoteKind) -> String {
    format!("{line} \u{2014} see docs/ONBOARDING.md#{}", kind.anchor())
}

/// Operator decision 4 of the dispatch queue (card `20261208-b-b9ced6`):
/// with `[queue] enabled`, queued work starts only when something runs
/// `sweep` or `tasks --reconcile`, so a missing host sweep timer is worth a
/// warning. Never installs anything, never changes the exit code.
fn queue_timer_warning(config: &Config) -> Option<String> {
    if !config.queue.enabled || sweep_timer_installed() {
        return None;
    }
    Some(
        "warning: the dispatch queue is enabled but the host sweep timer is not installed.\n  \
         Queued dispatches start only while a Nexus or something else runs `multiverse sweep`.\n  \
         Install the timer with `multiverse timer install`."
            .to_string(),
    )
}

/// Whether every file `multiverse timer install` writes for the sweep tick
/// is present — the same test `timer status` reports as `installed`. A
/// crontab entry (Linux without `systemd --user`) cannot be seen here and
/// reads as not installed.
fn sweep_timer_installed() -> bool {
    let Some(home) = mv_config::load::resolve_home_dir() else {
        return false;
    };
    if cfg!(windows) {
        let folder = super::timer::task_dir(&home);
        return ["sweep-tick.json", "sweep-tick.xml"]
            .iter()
            .all(|name| folder.join(name).is_file());
    }
    if cfg!(target_os = "macos") {
        return mv_core::path::join(&home, "Library/LaunchAgents")
            .join(format!("{}.plist", super::timer::LAUNCHD_LABEL))
            .is_file();
    }
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let units = mv_core::path::join(&config, "systemd/user");
    ["service", "timer"].iter().all(|extension| {
        units
            .join(format!("{}.{extension}", super::timer::SYSTEMD_UNIT))
            .is_file()
    })
}

/// Cheap, read-only filesystem advisories (`cli.py:10689-10695,10766-10772`).
fn project_advisories(name: &str, root: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    let is_hub = name == mv_state::activity::HUB_PROJECT_NAME;
    if let Ok(log_path) = mv_state::log::routing_log_path(root, is_hub) {
        if let Ok(log) = std::fs::read(log_path) {
            let lines =
                log.split(|byte| *byte == b'\n').count() - usize::from(log.ends_with(b"\n"));
            if lines > 10_000 || log.len() > 2 * 1024 * 1024 {
                notes.push(with_onboarding_link(format!("note: {}'s routing log is {} lines ({:.1} MB). Nothing is wrong and nothing trims it automatically — there is no compaction command, deliberately. Archive or truncate it by hand when you want it smaller; anything already recorded stays true.", sanitize_field(name), super::accounts::with_commas(lines as u64), log.len() as f64 / 1024.0 / 1024.0), NoteKind::RoutingLogSize));
            }
        }
    }
    if root.join("Dockerfile").is_file() {
        let ignore = std::fs::read_to_string(root.join(".dockerignore")).unwrap_or_default();
        let mut excluded = false;
        for pattern in ignore
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            let (negate, pattern) = pattern
                .strip_prefix('!')
                .map_or((false, pattern), |pattern| (true, pattern));
            if matches!(
                pattern.trim_matches('/'),
                ".multiverse"
                    | ".multiverse/**"
                    | "**/.multiverse"
                    | "**/.multiverse/**"
                    | "*"
                    | "**"
            ) {
                excluded = !negate;
            }
        }
        if !excluded {
            notes.push(with_onboarding_link(format!("warning: {} builds a docker image from its root without excluding .multiverse in .dockerignore — every lane's worktree (each with its own node_modules) ships as build context. add .multiverse to {}/.dockerignore.", sanitize_field(name), sanitize_field(&root.display().to_string())), NoteKind::DockerContext));
        }
    }
    notes
}

/// Count the actual prune preview outcomes; never mutate lanes or refs.
fn prunable_count(root: &Path) -> Result<usize, String> {
    use mv_state::worktrees::{BranchOutcome, HerdrLaneObserver, PruneOutcome, Worktrees};
    let worktrees = Worktrees::new(root).map_err(|error| error.to_string())?;
    let regenerable =
        mv_config::roster::lane_setup_regenerable(root).map_err(|error| error.to_string())?;
    let mut observer = HerdrLaneObserver::new(root);
    let lanes = worktrees
        .prune_with_ignored(&mut observer, false, true, true, true, &regenerable)
        .map_err(|error| error.to_string())?;
    let branches = worktrees
        .prune_orphans(true)
        .map_err(|error| error.to_string())?;
    Ok(lanes
        .iter()
        .filter(|outcome| {
            matches!(
                outcome,
                PruneOutcome::WouldRemove { .. } | PruneOutcome::WouldArchive { .. }
            )
        })
        .count()
        + branches
            .iter()
            .filter(|outcome| {
                matches!(
                    outcome,
                    BranchOutcome::Reclaimed { .. } | BranchOutcome::Archived { .. }
                )
            })
            .count())
}

/// Bound the host probe so default `check` cannot hang behind pmset.
fn idle_sleep_warning() -> Option<String> {
    idle_sleep_warning_with_timeout(Duration::from_secs(2))
}

/// `idle_sleep_warning`'s body with an injectable timeout: real `check`
/// always goes through the 2s budget above; a test can pass a far smaller
/// one against a slow fake `pmset` to force the timeout branch below on
/// purpose, deterministically, rather than depending on this host's load
/// at the moment it runs (card `20261115-b-2754cc`: under load, a real
/// 2s budget had room to expire anyway, and the prior code treated that
/// the same as "no warning" — silently, not distinctly).
///
/// Every other `run()` error reports the same "unknown" note rather than
/// vanishing (card `20261115-b-c5917b`): `MissingBinary` is not only "the
/// binary genuinely doesn't exist" — `spawn_with_busy_retry` raises it for
/// a plain transient spawn failure too, which a host tight enough on
/// spawnable processes under load can produce for an otherwise-valid
/// `pmset`. Collapsing that into silence made the probe's presence in
/// `check`'s output depend on host contention at the moment it ran.
fn idle_sleep_warning_with_timeout(timeout: Duration) -> Option<String> {
    if !cfg!(target_os = "macos") && std::env::var_os("MULTIVERSE_PMSET_BIN").is_none() {
        return None;
    }
    let command = argv::HerdrCommand {
        argv: vec![
            mv_engine::hostsleep::pmset_binary(),
            "-g".into(),
            "custom".into(),
        ],
        purpose: "read idle-sleep settings".into(),
        stdin: None,
        expects_json: false,
        is_herdr: false,
    };
    let output = match mv_engine::mv_herdr::run::run(&command, Some(timeout)) {
        Ok(output) => output,
        Err(HerdrError::Timeout { timeout_secs, .. }) => {
            return Some(format!(
                "note: this Mac's idle-sleep setting is unknown \u{2014} the pmset \
                 probe did not return within {timeout_secs}s. Run `pmset -g custom` \
                 by hand to check it."
            ));
        }
        Err(error) => {
            return Some(format!(
                "note: this Mac's idle-sleep setting is unknown \u{2014} the pmset \
                 probe failed ({}). Run `pmset -g custom` by hand to check it.",
                sanitize_multiline(&error.to_string())
            ));
        }
    };
    if !output.ok() {
        return None;
    }
    let mut ac = true;
    for line in output.stdout.lines() {
        let line = line.trim();
        if line.ends_with(':') {
            if line.starts_with("Battery Power") {
                ac = false;
            }
            if line.starts_with("AC Power") {
                ac = true;
            }
        }
        let mut words = line.split_whitespace();
        if ac && words.next() == Some("sleep") {
            let minutes = words.next()?.parse::<u32>().ok()?;
            if minutes > 0 {
                return Some(format!("warning: this Mac's AC-power idle-sleep is {minutes} minute(s); background work may pause when the host sleeps. Set AC-power sleep to 0 for an always-on fleet."));
            }
        }
    }
    None
}

/// The newer-release lookup's cache, in the fleet state directory — the one
/// file `check` may write (card `20261124-b-48c1ac`). One line:
/// `<unix seconds>\t<tag>`, `-` for "no release tag", `?` for a failed lookup.
const RELEASE_CHECK_CACHE: &str = "release-check";
/// How long a completed lookup is reused before `check` asks again.
const RELEASE_CHECK_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a failed lookup (offline, timeout, no `git`) is reused, so an
/// offline host pays the timeout at most once an hour rather than per run.
const RELEASE_CHECK_FAILED_TTL: Duration = Duration::from_secs(60 * 60);
/// Budget for the `git ls-remote` lookup itself.
const RELEASE_LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
/// Where the newer-release warning points.
const UPGRADE_DOCS: &str = "docs/install.md#upgrade-to-the-latest-release";

/// What one release-tag lookup found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReleaseLookup {
    /// The highest `vX.Y.Z` release tag, or `None` when there is none.
    Latest(Option<String>),
    /// Offline, timed out, tool missing, or a failing exit — stay quiet.
    Unavailable,
}

/// `X.Y.Z` with every part plain ASCII digits; anything else (a
/// pre-release suffix, a `-source` tag, a fourth part) is not a release.
fn parse_release_version(text: &str) -> Option<(u64, u64, u64)> {
    let mut parts = text.split('.').map(|part| {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            None
        } else {
            part.parse::<u64>().ok()
        }
    });
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

/// The highest `vX.Y.Z` tag in `git ls-remote --tags --refs` output,
/// compared numerically (`v0.1.17` beats `v0.1.9`), the same pick as
/// `docs/install.md`'s no-`gh` lookup.
fn latest_release_tag(ls_remote: &str) -> Option<String> {
    ls_remote
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1)?.strip_prefix("refs/tags/"))
        .filter_map(|tag| Some((parse_release_version(tag.strip_prefix('v')?)?, tag)))
        .max()
        .map(|(_, tag)| tag.to_string())
}

/// The lookup `check` runs: this repository's release tags via `git
/// ls-remote`, never prompting (no askpass, ssh in batch mode).
fn release_lookup_command(git: &str) -> argv::HerdrCommand {
    argv::HerdrCommand {
        argv: vec![
            git.into(),
            "-c".into(),
            "core.askPass=true".into(),
            "-c".into(),
            "core.sshCommand=ssh -o BatchMode=yes".into(),
            "ls-remote".into(),
            "--tags".into(),
            "--refs".into(),
            format!("{}.git", env!("CARGO_PKG_REPOSITORY")),
            "v*".into(),
        ],
        purpose: "look up the latest release tag".into(),
        stdin: None,
        expects_json: false,
        is_herdr: false,
    }
}

/// Runs [`release_lookup_command`]; every failure — missing binary,
/// timeout, non-zero exit — collapses to [`ReleaseLookup::Unavailable`].
fn lookup_latest_release(git: &str, timeout: Duration) -> ReleaseLookup {
    match mv_engine::mv_herdr::run::run(&release_lookup_command(git), Some(timeout)) {
        Ok(output) if output.ok() => ReleaseLookup::Latest(latest_release_tag(&output.stdout)),
        _ => ReleaseLookup::Unavailable,
    }
}

/// A cached lookup still inside its TTL at `now`; `None` when missing,
/// unreadable, malformed, expired, or dated in the future.
fn read_release_cache(path: &Path, now: u64) -> Option<ReleaseLookup> {
    let text = std::fs::read_to_string(path).ok()?;
    let (checked, value) = text.trim_end().split_once('\t')?;
    let age = now.checked_sub(checked.parse::<u64>().ok()?)?;
    let (lookup, ttl) = match value {
        "?" => (ReleaseLookup::Unavailable, RELEASE_CHECK_FAILED_TTL),
        "-" => (ReleaseLookup::Latest(None), RELEASE_CHECK_TTL),
        tag => {
            parse_release_version(tag.strip_prefix('v')?)?;
            (
                ReleaseLookup::Latest(Some(tag.to_string())),
                RELEASE_CHECK_TTL,
            )
        }
    };
    (age < ttl.as_secs()).then_some(lookup)
}

/// Best effort: a state directory that does not exist yet, or cannot be
/// written, only costs the next `check` another lookup.
fn write_release_cache(path: &Path, now: u64, lookup: &ReleaseLookup) {
    let value = match lookup {
        ReleaseLookup::Latest(Some(tag)) => tag.as_str(),
        ReleaseLookup::Latest(None) => "-",
        ReleaseLookup::Unavailable => "?",
    };
    let _ = mv_core::atomic::write_atomic(path, format!("{now}\t{value}\n").as_bytes());
}

/// The newer-release warning for `running`, using the cache under
/// `state_dir` when fresh and `lookup` otherwise. Never a failure: an
/// unavailable lookup or an unparsable version prints nothing.
fn newer_release_warning_at(
    state_dir: &Path,
    running: &str,
    now: u64,
    lookup: impl FnOnce() -> ReleaseLookup,
) -> Option<String> {
    let cache = state_dir.join(RELEASE_CHECK_CACHE);
    let found = read_release_cache(&cache, now).unwrap_or_else(|| {
        let fresh = lookup();
        write_release_cache(&cache, now, &fresh);
        fresh
    });
    let ReleaseLookup::Latest(Some(tag)) = found else {
        return None;
    };
    let latest = parse_release_version(tag.strip_prefix('v')?)?;
    if latest > parse_release_version(running)? {
        Some(format!(
            "warning: multiverse {} is available; this is {}. `herdr plugin update` \
             keeps a pinned tag, so reinstall from the new tag \u{2014} see {UPGRADE_DOCS}",
            sanitize_field(&tag),
            sanitize_field(running)
        ))
    } else {
        None
    }
}

/// Whether to skip the lookup: under `MULTIVERSE_READ_ONLY=1` (every plugin
/// action but `start`), and under `MULTIVERSE_ALLOW_TEMP_PROJECTS=1`, which
/// only an isolated test or rehearsal sandbox sets — the integration tests,
/// conformance, and diff-fuzz harnesses all do, so none reaches the network.
fn release_check_skipped(var: impl Fn(&str) -> Option<String>) -> bool {
    ["MULTIVERSE_READ_ONLY", "MULTIVERSE_ALLOW_TEMP_PROJECTS"]
        .iter()
        .any(|name| var(name).as_deref() == Some("1"))
}

/// `check`'s newer-release warning, from the real `git` lookup.
fn newer_release_warning(state_dir: &Path) -> Option<String> {
    if cfg!(test) || release_check_skipped(|name| std::env::var(name).ok()) {
        return None;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    newer_release_warning_at(state_dir, env!("CARGO_PKG_VERSION"), now, || {
        lookup_latest_release("git", RELEASE_LOOKUP_TIMEOUT)
    })
}

/// `cli.py` `_CHECK_LINE_WIDTH`: clip leading problem lines to one 100-col row.
const CHECK_LINE_WIDTH: usize = 100;
/// `cli.py` `TMP_WARN_KB`: `$TMPDIR` + `/private/tmp` together, in KB.
const TMP_WARN_KB: u64 = 10 * 1024 * 1024;
/// Whole scratch scan budget (`cli.py` `TMP_SCRATCH_TIMEOUT_SECONDS`).
const TMP_SCRATCH_TIMEOUT: Duration = Duration::from_secs(2);
/// Shared top-level names before a `tmp.*` dir counts as a project copy.
const TMP_SIGNATURE_MIN_SHARED: usize = 5;

fn clip_check_line(line: &str) -> String {
    if line.chars().count() <= CHECK_LINE_WIDTH {
        return line.to_string();
    }
    let clipped: String = line.chars().take(CHECK_LINE_WIDTH - 1).collect();
    format!("{clipped}…")
}

fn default_on_exhausted(role: Role) -> ConfigFallbackPolicy {
    match role {
        Role::Nexus => ConfigFallbackPolicy::Warn,
        Role::Seer | Role::Critic => ConfigFallbackPolicy::Queue,
        Role::Council => ConfigFallbackPolicy::Shrink,
        Role::Builder | Role::Artisan => ConfigFallbackPolicy::DegradeOnce,
        Role::Scout | Role::Archivist | Role::Watcher => ConfigFallbackPolicy::Degrade,
    }
}

fn to_selector_policy(policy: ConfigFallbackPolicy) -> selector::FallbackPolicy {
    match policy {
        ConfigFallbackPolicy::Degrade => selector::FallbackPolicy::Degrade,
        ConfigFallbackPolicy::DegradeOnce => selector::FallbackPolicy::DegradeOnce,
        ConfigFallbackPolicy::Queue => selector::FallbackPolicy::Queue,
        ConfigFallbackPolicy::Warn => selector::FallbackPolicy::Warn,
        ConfigFallbackPolicy::Shrink => selector::FallbackPolicy::Degrade,
    }
}

/// Live fence status without persisting a half-open trial (`check` is read-only).
struct CheckBreaker<'a> {
    config_dir: &'a Path,
}

impl selector::BreakerQuery for CheckBreaker<'_> {
    fn status(
        &self,
        pool: &str,
    ) -> Result<selector::BreakerStatus, mv_state::breaker_store::StoreError> {
        let config_dir = self.config_dir;
        let query = breaker::StoreBreakerQuery {
            config_dir,
            clock: breaker::ClockBridge::now(),
            gauge_for_pool: move |pool: &str| {
                mv_state::gauge::load(config_dir)
                    .get(pool)
                    .and_then(breaker::gauge_reading_from_entry)
            },
            is_pane_live: |_pane: &str| true,
        };
        query.status(pool)
    }

    fn claim_trial(
        &self,
        _pool: &str,
        _task_id: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, mv_state::breaker_store::StoreError> {
        Ok(Some(token.unwrap_or("check-readonly").to_string()))
    }
}

/// Convert a still-future `unavailable_until` wall time into a monotonic
/// [`Instant`] the selector can compare against `now`. A past timestamp
/// yields `None` so check 2 does not keep fencing a seat that has already
/// returned.
fn unavailable_until_instant(raw: Option<&str>) -> Option<Instant> {
    let until = raw.and_then(breaker::parse_stored_timestamp)?;
    let now = mv_core::time::now_utc();
    if until <= now {
        return None;
    }
    let secs = u64::try_from((until - now).whole_seconds().max(0)).unwrap_or(0);
    Some(Instant::now() + Duration::from_secs(secs))
}

/// Per-seat normalized gauge display entries keyed by **account name**, never
/// by pool, so sibling accounts that share a pool keep independent views.
#[derive(Default)]
struct SeatGauges(BTreeMap<String, mv_state::gauge::GaugeEntry>);

impl SeatGauges {
    fn get(&self, account_name: &str) -> Option<&mv_state::gauge::GaugeEntry> {
        self.0.get(account_name)
    }

    fn insert(&mut self, account_name: String, entry: mv_state::gauge::GaugeEntry) {
        self.0.insert(account_name, entry);
    }
}

fn check_seat(
    account: &Account,
    config: &Config,
    role: Role,
    state_dir: &Path,
    live_open: Option<&BTreeMap<String, u32>>,
    seat_gauges: &SeatGauges,
    local_liveness_probe: &dyn selector::LocalLivenessProbe,
) -> Result<selector::Seat, mv_state::breaker_store::StoreError> {
    let has_model = config
        .roles
        .get(&role)
        .map(|settings| settings.models.contains_key(&account.kind))
        .unwrap_or(true);
    let cap = mv_engine::seatstate::get_cap(state_dir, &account.name)?;
    let open_count =
        cap.and_then(|_| live_open.map(|counts| counts.get(&account.short).copied().unwrap_or(0)));
    let (quota_primary_percent, quota_secondary_percent) = seat_gauges
        .get(&account.name)
        .map(|entry| {
            super::accounts::fresh_window_percents(
                entry,
                state_dir,
                &account.pool,
                mv_core::time::now_utc(),
            )
        })
        .transpose()?
        .unwrap_or((None, None));
    Ok(selector::Seat {
        name: account.name.clone(),
        vendor: account.vendor.clone(),
        pool: account.pool.clone(),
        kind: account.kind.clone(),
        available: account.available,
        unavailable_reason: account.unavailable_reason.clone(),
        unavailable_until: unavailable_until_instant(account.unavailable_until.as_deref()),
        lent: mv_engine::seatstate::is_lent(state_dir, &account.name)?,
        has_model,
        roles_allowed: account
            .roles_allowed
            .as_ref()
            .map(|roles| roles.iter().map(|r| r.config_key().to_string()).collect()),
        max_brief_chars: account.max_brief_chars.map(|v| v as usize),
        has_command: !account.command.trim().is_empty(),
        cap,
        open_count,
        quota_primary_percent,
        quota_secondary_percent,
        local_alive: (account.vendor == "local")
            .then(|| local_liveness_probe.probe(&account.name, &account.health_url)),
    })
}

// Only called when `roster.toml` locally overrides this role's chain:
// re-reads the raw config TOML for `[projects.<project>.chains.<role>]`
// so the "shadows global" line can show what that config-level chain
// actually was, since the already-parsed `Config.chains` the caller
// otherwise uses only reflects the roster's override, not what it
// shadowed. Any parse failure or missing key means nothing to show, not
// an error: this is advisory-only.
fn shadowed_global_chain(config_path: &Path, project: &str, role: Role) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(config_path).ok()?;
    let doc = text.parse::<toml_edit::DocumentMut>().ok()?;
    let array = doc
        .get("projects")?
        .as_table()?
        .get(project)?
        .as_table()?
        .get("chains")?
        .as_table()?
        .get(role.config_key())?
        .as_array()?;
    let chain: Vec<String> = array
        .iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect();
    (!chain.is_empty()).then_some(chain)
}

/// Non-primary and unresolved chain lines (`cli.py` `_check_chain_rows`).
fn check_chain_rows(
    config: &Config,
    config_path: &Path,
    state_dir: &Path,
    live_open: Option<&BTreeMap<String, u32>>,
    seat_gauges: &SeatGauges,
    local_liveness_probe: &dyn selector::LocalLivenessProbe,
) -> (Vec<String>, bool) {
    let state = match mv_state::seatstate_store::load(state_dir) {
        Ok(state) => state,
        Err(error) => {
            return (
                vec![clip_check_line(&format!(
                    "UNRESOLVED: {}",
                    sanitize_multiline(&error.to_string())
                ))],
                true,
            )
        }
    };
    let breaker = CheckBreaker {
        config_dir: state_dir,
    };
    let now = Instant::now();
    let mut rows = Vec::new();
    let mut unresolved_chain = false;
    for project in config.projects.values() {
        // Its own block names the roster error; rows built from the
        // `config.toml` chains alone would describe routing it does not have.
        if config.blocked_projects.contains_key(&project.name) {
            continue;
        }
        let roster = project_path(project).and_then(|path| {
            mv_config::roster::load_roster(&path.join(".multiverse").join("roster.toml"))
                .ok()
                .flatten()
        });
        let mut roles: Vec<Role> = project.chains.keys().copied().collect();
        roles.sort_by_key(|role| role.config_key());
        for role in roles {
            let chain = &project.chains[&role];
            // `start.rs`'s `launch_project` never runs the dispatch
            // selector for the Nexus pane: `run`'s
            // `config.nexus_account(name)` opens the project's `seat` pin,
            // else whichever account is marked `interactive = true`,
            // outright, ignoring the breaker, seat caps, `lent`,
            // `roles_allowed`, and quota floors `selector::select` enforces
            // for worker dispatch. Running the Nexus chain through that
            // same selector reported `ChainExhaustedError` for a chain
            // `start` would launch without hesitation (card
            // `20261109-b-58959c`), so Nexus resolves the way `start`
            // resolves it: by the presence of an interactive account, not
            // by the worker chain's availability rules.
            let resolved = if role == Role::Nexus {
                if config.nexus_account(&project.name).is_some() {
                    continue;
                }
                unresolved_chain = true;
                "→ UNRESOLVED: no account is marked interactive = true".to_string()
            } else {
                let seats = chain
                    .iter()
                    .filter_map(|name| {
                        config.accounts.get(name).map(|account| {
                            check_seat(
                                account,
                                config,
                                role,
                                state_dir,
                                live_open,
                                seat_gauges,
                                local_liveness_probe,
                            )
                        })
                    })
                    .collect::<Result<Vec<selector::Seat>, _>>();
                let seats = match seats {
                    Ok(seats) => seats,
                    Err(error) => {
                        return (
                            vec![clip_check_line(&format!(
                                "UNRESOLVED: {}",
                                sanitize_multiline(&error.to_string())
                            ))],
                            true,
                        )
                    }
                };
                let seats = selector::reorder_chain_by_preference(&seats, |name| {
                    state
                        .get(name)
                        .is_some_and(|entry| entry.prefer == Some(true))
                });
                let on_exhausted = config
                    .roles
                    .get(&role)
                    .map(|settings| settings.on_exhausted)
                    .unwrap_or_else(|| default_on_exhausted(role));
                let reviewer_floor =
                    (role == Role::Critic).then_some(config.review_policy.min_quota_percent as f64);
                let fleet_floor = (config.dispatch_min_quota_percent > 0)
                    .then_some(config.dispatch_min_quota_percent as f64);
                let params = selector::SelectParams {
                    role: role.config_key(),
                    project: &project.name,
                    reviewer_role: Role::Critic.config_key(),
                    nexus_role: Role::Nexus.config_key(),
                    exclude_vendors: &[],
                    task_len_chars: 0,
                    floors: selector::QuotaFloors {
                        reviewer_min_quota_percent: reviewer_floor,
                        fleet_min_quota_percent: fleet_floor,
                    },
                    policy: to_selector_policy(on_exhausted),
                    task_id: "check",
                    trial_token: None,
                };
                match selector::select(&seats, &params, &breaker, now) {
                    Ok(selection) => {
                        if !selection.is_fallback() {
                            continue;
                        }
                        format!(
                            "→ {} (chain-fallback)",
                            sanitize_field(&selection.seat.name)
                        )
                    }
                    Err(error) => {
                        unresolved_chain = true;
                        if error
                            .skipped
                            .iter()
                            .any(|skip| skip.cause == selector::Cause::AdmissionState)
                        {
                            format!("→ UNRESOLVED: {}", sanitize_multiline(&error.to_string()))
                        } else {
                            "→ UNRESOLVED: ChainExhaustedError".to_string()
                        }
                    }
                }
            };
            let local = if mv_config::roster::is_locally_overridden(roster.as_ref(), role) {
                "  (local)"
            } else {
                ""
            };
            let line = format!(
                "  {}/{}: {}  {resolved}{local}",
                sanitize_field(&project.name),
                role.display_name(),
                sanitize_field(&chain.join(" → "))
            );
            rows.push(clip_check_line(&line));
            if mv_config::roster::is_locally_overridden(roster.as_ref(), role) {
                if let Some(global) = shadowed_global_chain(config_path, &project.name, role) {
                    rows.push(clip_check_line(&format!(
                        "      shadows global: {}",
                        sanitize_field(&global.join(" → "))
                    )));
                }
            }
        }
    }
    (rows, unresolved_chain)
}

fn seed_role(role: Role) -> Option<SeedRole> {
    match role {
        Role::Nexus | Role::Council => None,
        Role::Scout => Some(SeedRole::Scout),
        Role::Builder => Some(SeedRole::Builder),
        Role::Archivist => Some(SeedRole::Archivist),
        Role::Critic => Some(SeedRole::Critic),
        Role::Seer => Some(SeedRole::Seer),
        Role::Artisan => Some(SeedRole::Artisan),
        Role::Watcher => Some(SeedRole::Watcher),
    }
}

/// Seed-time seat: config fields only, matching `start.rs` so staleness
/// compares against the same digest `start` wrote.
fn seed_seat(account: &Account) -> selector::Seat {
    selector::Seat {
        name: account.name.clone(),
        vendor: account.vendor.clone(),
        pool: account.pool.clone(),
        kind: account.kind.clone(),
        available: account.available,
        unavailable_reason: account.unavailable_reason.clone(),
        unavailable_until: None,
        lent: true,
        has_model: true,
        roles_allowed: account
            .roles_allowed
            .as_ref()
            .map(|roles| roles.iter().map(|r| r.config_key().to_string()).collect()),
        max_brief_chars: account.max_brief_chars.map(|v| v as usize),
        has_command: !account.command.trim().is_empty(),
        cap: None,
        open_count: None,
        quota_primary_percent: None,
        quota_secondary_percent: None,
        local_alive: None,
    }
}

struct ClosedBreaker;

impl selector::BreakerQuery for ClosedBreaker {
    fn status(
        &self,
        _pool: &str,
    ) -> Result<selector::BreakerStatus, mv_state::breaker_store::StoreError> {
        Ok(selector::BreakerStatus::CLOSED)
    }

    fn claim_trial(
        &self,
        _pool: &str,
        _task_id: &str,
        _token: Option<&str>,
    ) -> Result<Option<String>, mv_state::breaker_store::StoreError> {
        Ok(None)
    }
}

// Which account each worker role would seed-select right now, for the
// nexus seed preview rather than a live dispatch: uses `ClosedBreaker`
// (always CLOSED, never fences a seat) and `seed_seat` (no live open
// counts or quota gauges), so the answer reflects config/chain shape
// alone, not this moment's fleet load — unlike `check_chain_rows`'s
// `CheckBreaker`, which does read live breaker state.
fn dispatchable_roles(config: &Config, project: &Project) -> Vec<DispatchableRole> {
    let mut rows = Vec::new();
    let now = Instant::now();
    for role in Role::ALL {
        let Some(seed_role) = seed_role(role) else {
            continue;
        };
        let Some(chain) = project.chains.get(&role) else {
            continue;
        };
        let seats: Vec<selector::Seat> = chain
            .iter()
            .filter_map(|name| config.accounts.get(name).map(seed_seat))
            .collect();
        let on_exhausted = config
            .roles
            .get(&role)
            .map(|settings| settings.on_exhausted)
            .unwrap_or_else(|| default_on_exhausted(role));
        let reviewer_floor =
            (role == Role::Critic).then_some(config.review_policy.min_quota_percent as f64);
        let fleet_floor = (config.dispatch_min_quota_percent > 0)
            .then_some(config.dispatch_min_quota_percent as f64);
        let params = selector::SelectParams {
            role: role.config_key(),
            project: &project.name,
            reviewer_role: Role::Critic.config_key(),
            nexus_role: Role::Nexus.config_key(),
            exclude_vendors: &[],
            task_len_chars: 0,
            floors: selector::QuotaFloors {
                reviewer_min_quota_percent: reviewer_floor,
                fleet_min_quota_percent: fleet_floor,
            },
            policy: to_selector_policy(on_exhausted),
            task_id: "seed",
            trial_token: None,
        };
        let account = match selector::select(&seats, &params, &ClosedBreaker, now) {
            Ok(selection) => Ok(selection.seat.name),
            Err(error) => Err(error.to_string()),
        };
        rows.push(DispatchableRole {
            role: seed_role,
            account,
        });
    }
    rows
}

fn seed_review_policy_summary(policy: &mv_config::load::ReviewPolicy) -> String {
    super::review_policy::format_policy(policy)
        .lines()
        .map(|line| format!("- {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn stale_seed_note(
    config: &Config,
    config_path: &Path,
    project: &Project,
    root: &Path,
) -> Option<String> {
    let state_dir = state_dir_from_config(config_path);
    let directives_root = mv_engine::directives::directives_root(&state_dir);
    if project.name == mv_state::activity::HUB_PROJECT_NAME {
        // Match start's home context without changing its rewrite/reload rules.
        let projects: Vec<(String, PathBuf)> = config
            .projects
            .iter()
            .filter(|(name, _)| name.as_str() != mv_state::activity::HUB_PROJECT_NAME)
            .filter_map(|(name, project)| {
                project_path(project).map(|path| (name.clone(), path.to_path_buf()))
            })
            .collect();
        let context = nexus_seed::HomeSeedContext {
            home: root,
            projects: &projects,
            directives_root: &directives_root,
            max_concurrent: config.max_concurrent as usize,
        };
        let seed_path =
            nexus_seed::existing_seed_path(root).unwrap_or_else(|| nexus_seed::seed_path(root));
        return seed_note_result(
            &project.name,
            &seed_path,
            nexus_seed::home_seed_is_stale(&seed_path, &context).map(|stale| {
                stale.filter(|stale| *stale).map(|_| {
                    "its stored home-seed digest is missing or differs from the current home seed"
                        .to_string()
                })
            }),
        );
    }
    with_seed_context(
        config,
        project,
        root,
        &directives_root,
        |seed_path, context| seed_note(&project.name, seed_path, context),
    )
}

/// A project whose seed was written but whose Nexus was never told to read
/// it. The seed itself is current then, so [`seed_note`] has nothing to say.
fn owed_repoint_note(name: &str, root: &Path) -> Option<String> {
    let name = sanitize_field(name);
    match nexus_seed::repoint_is_owed(&nexus_seed::seed_path(root)) {
        Ok(false) => None,
        Ok(true) => Some(format!(
            "note: {name}'s Nexus is still owed a re-point — its seed was written, but no \
             prompt to read it has landed. Run `multiverse start {name} --reseed`, or \
             `multiverse start {name}` if it is not open."
        )),
        Err(error) => Some(format!(
            "warning: {name}: cannot tell whether its Nexus is owed a re-point: {}",
            sanitize_multiline(&error.to_string())
        )),
    }
}

/// Build the same [`SeedContext`] `start` writes a project seed from, and
/// hand it to `action` with the seed's on-disk path.
fn with_seed_context<T>(
    config: &Config,
    project: &Project,
    root: &Path,
    directives_root: &Path,
    action: impl FnOnce(&Path, &SeedContext<'_>) -> T,
) -> T {
    let seed_path =
        nexus_seed::existing_seed_path(root).unwrap_or_else(|| nexus_seed::seed_path(root));
    let handoff = nexus_seed::resolve_handoff(root);
    let role_prompt = mv_engine::prompts::role_prompt("Nexus")
        .ok()
        .map(|prompt| prompt.body());
    let roles = dispatchable_roles(config, project);
    let review_policy = seed_review_policy_summary(&config.review_policy);
    let context = SeedContext {
        project: &project.name,
        repository: root,
        handoff,
        directives_root,
        roles: &roles,
        review_policy: &review_policy,
        max_concurrent: config.max_concurrent as usize,
        dispatch_min_quota_percent: config.dispatch_min_quota_percent.min(100) as u8,
        lend_interactive_to_workers: config.lend_interactive_to_workers,
        role_prompt: role_prompt.as_deref(),
    };
    action(&seed_path, &context)
}

/// "a", "a and b", "a, b and c".
fn join_parts(parts: &[SeedPart]) -> String {
    let names: Vec<&str> = parts.iter().map(|part| part.display()).collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        Some((last, _)) => (*last).to_string(),
        None => String::new(),
    }
}

/// Judged on the parts a `stop` + `start` would rewrite, never on per-run
/// state such as a PASSDOWN sidecar flipping from `pending` to `up`.
fn seed_note(name: &str, seed_path: &Path, context: &SeedContext<'_>) -> Option<String> {
    let reason = nexus_seed::seed_staleness(seed_path, context).map(|staleness| {
        staleness.and_then(|staleness| match staleness {
            SeedStaleness::Current => None,
            SeedStaleness::Changed(parts) => Some(format!(
                "its {} changed since it was written",
                join_parts(&parts)
            )),
            SeedStaleness::Unrecorded => Some(format!(
                "it predates per-part seed digests, so which part changed ({}) \
                 cannot be named",
                join_parts(&SeedPart::ALL)
            )),
        })
    });
    seed_note_result(name, seed_path, reason)
}

fn seed_note_result(
    name: &str,
    seed_path: &Path,
    reason: std::io::Result<Option<String>>,
) -> Option<String> {
    let why = match reason {
        Ok(Some(reason)) => reason,
        Ok(None) => return None,
        Err(error) => {
            return Some(format!(
                "warning: {}: cannot read Nexus seed {}: {}",
                sanitize_field(name),
                sanitize_field(&seed_path.display().to_string()),
                sanitize_multiline(&error.to_string())
            ))
        }
    };
    let name = sanitize_field(name);
    Some(format!(
        "note: {name}'s Nexus seed is stale — {why}. \
         `multiverse stop {name}` then `multiverse start {name}` \
         regenerates it; `start` alone will not, because it is \
         idempotent by label and skips a workspace already open. \
         Nothing does this automatically."
    ))
}

fn tmp_top_level_names(path: &Path) -> BTreeSet<String> {
    std::fs::read_dir(path)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

fn tmp_star_dirs(location: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(location) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("tmp."))
        })
        .collect();
    dirs.sort();
    dirs
}

fn du_size_kb(path: &Path, timeout: Duration) -> Option<u64> {
    if !path.is_dir() {
        return Some(0);
    }
    let command = argv::HerdrCommand {
        argv: vec!["du".into(), "-sk".into(), path.display().to_string()],
        purpose: "size scratch".into(),
        stdin: None,
        expects_json: false,
        is_herdr: false,
    };
    let output = mv_engine::mv_herdr::run::run(&command, Some(timeout)).ok()?;
    let first = output.stdout.split_whitespace().next()?;
    Some(first.parse().unwrap_or(0))
}

fn du_size_kb_many(paths: &[PathBuf], timeout: Duration) -> Option<BTreeMap<PathBuf, u64>> {
    if paths.is_empty() {
        return Some(BTreeMap::new());
    }
    let mut argv = vec!["du".into(), "-sk".into()];
    argv.extend(paths.iter().map(|path| path.display().to_string()));
    let command = argv::HerdrCommand {
        argv,
        purpose: "size scratch copies".into(),
        stdin: None,
        expects_json: false,
        is_herdr: false,
    };
    let output = mv_engine::mv_herdr::run::run(&command, Some(timeout)).ok()?;
    let mut sizes = BTreeMap::new();
    for line in output.stdout.lines() {
        let mut fields = line.splitn(2, char::is_whitespace);
        let Some(kb) = fields.next().and_then(|value| value.parse().ok()) else {
            continue;
        };
        let Some(path) = fields.next().map(str::trim) else {
            continue;
        };
        sizes.insert(PathBuf::from(path), kb);
    }
    for path in paths {
        sizes.entry(path.clone()).or_insert(0);
    }
    Some(sizes)
}

/// `cli.py` `tmp_scratch_warning`: oversized `$TMPDIR`/`/private/tmp` copies.
fn tmp_scratch_warning_at(
    config: &Config,
    tmpdir: Option<&Path>,
    private_tmp: Option<&Path>,
    warn_kb: u64,
) -> Option<String> {
    let mut locations = Vec::new();
    for location in [tmpdir, private_tmp].into_iter().flatten() {
        if !locations.contains(&location) {
            locations.push(location);
        }
    }
    if locations.is_empty() {
        return None;
    }
    let where_text = locations
        .iter()
        .map(|path| sanitize_field(&path.display().to_string()))
        .collect::<Vec<_>>()
        .join(" and ");
    let deadline = Instant::now() + TMP_SCRATCH_TIMEOUT;
    let mut total_kb = 0u64;
    for location in &locations {
        if !location.is_dir() {
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Some(format!(
                "{where_text} scratch size is unknown (`du` timed out) — check by hand."
            ));
        }
        match du_size_kb(location, remaining.min(TMP_SCRATCH_TIMEOUT)) {
            Some(size) => total_kb += size,
            None => {
                return Some(format!(
                    "{where_text} scratch size is unknown (`du` timed out) — check by hand."
                ));
            }
        }
    }
    if total_kb < warn_kb {
        return None;
    }

    let mut star_dirs = Vec::new();
    for location in &locations {
        star_dirs.extend(tmp_star_dirs(location));
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Some(format!(
            "{where_text} scratch size is unknown (`du` timed out) — check by hand."
        ));
    }
    let star_sizes = match du_size_kb_many(&star_dirs, remaining.min(TMP_SCRATCH_TIMEOUT)) {
        Some(sizes) => sizes,
        None => {
            return Some(format!(
                "{where_text} scratch size is unknown (`du` timed out) — check by hand."
            ));
        }
    };
    let star_size_kb: u64 = star_sizes.values().sum();
    let star_size_text = format!("{:.1} GB", star_size_kb as f64 / (1024.0 * 1024.0));
    let total_gb = total_kb as f64 / (1024.0 * 1024.0);

    let mut groups: BTreeMap<BTreeSet<String>, Vec<PathBuf>> = BTreeMap::new();
    for star_dir in &star_dirs {
        groups
            .entry(tmp_top_level_names(star_dir))
            .or_default()
            .push(star_dir.clone());
    }
    let mut biggest_signature = BTreeSet::new();
    let mut biggest_members: Vec<PathBuf> = Vec::new();
    let mut biggest_group_kb = -1i64;
    for (signature, members) in &groups {
        let group_kb: u64 = members
            .iter()
            .map(|member| star_sizes.get(member).copied().unwrap_or(0))
            .sum();
        if group_kb as i64 > biggest_group_kb {
            biggest_group_kb = group_kb as i64;
            biggest_signature = signature.clone();
            biggest_members = members.clone();
        }
    }

    let mut best_project = None;
    let mut best_overlap = TMP_SIGNATURE_MIN_SHARED.saturating_sub(1);
    for project in config.projects.values() {
        let Some(root) = project_path(project) else {
            continue;
        };
        let overlap = biggest_signature
            .intersection(&tmp_top_level_names(root))
            .count();
        if overlap > best_overlap {
            best_overlap = overlap;
            best_project = Some(project);
        }
    }
    let Some(best_project) = best_project else {
        return Some(format!(
            "{where_text} together hold {total_gb:.1} GB — {} \
             tmp.* dir(s) ({star_size_text}). No configured project's root \
             shares {TMP_SIGNATURE_MIN_SHARED}+ top-level entries with the \
             largest group, so there's no safe marker file for a targeted \
             cleanup command.",
            star_dirs.len()
        ));
    };
    let best_root = project_path(best_project)?;
    let project_names = tmp_top_level_names(best_root);
    let shared: Vec<String> = biggest_signature
        .intersection(&project_names)
        .cloned()
        .collect();
    let mut elsewhere = BTreeSet::new();
    for project in config.projects.values() {
        if project.name == best_project.name {
            continue;
        }
        if let Some(root) = project_path(project) {
            elsewhere.extend(tmp_top_level_names(root));
        }
    }
    let marker = shared
        .iter()
        .find(|name| !elsewhere.contains(*name) && best_root.join(name).is_file());
    let Some(marker) = marker else {
        return Some(format!(
            "{where_text} together hold {total_gb:.1} GB — {} \
             tmp.* dir(s) ({star_size_text}), mostly {} \
             copies ({} of them). No file at \
             {}'s root is unique to it among configured \
             projects, so there's no safe marker for a cleanup command; \
             clear them by hand.",
            star_dirs.len(),
            sanitize_field(&best_project.name),
            biggest_members.len(),
            sanitize_field(&best_project.name)
        ));
    };
    let mut parent_counts: BTreeMap<PathBuf, usize> = BTreeMap::new();
    for member in &biggest_members {
        if let Some(parent) = member.parent() {
            *parent_counts.entry(parent.to_path_buf()).or_insert(0) += 1;
        }
    }
    let target_dir = parent_counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(path, _)| path)
        .unwrap_or_else(|| biggest_members[0].clone());
    // Meant to be pasted into a shell. Both values are quoted, and
    // `-mindepth 1` keeps `target_dir` itself out: it is often a `tmp.*`
    // folder too, when `TMPDIR` came from `mktemp -d`.
    let find_cmd = format!(
        "find {} -mindepth 1 -maxdepth 1 -type d -name 'tmp.*' -mmin +60 -exec sh -c \
         'test -f \"$1/$2\"' _ {{}} {} \\; -exec rm -rf {{}} +",
        argv::posix_quote(&sanitize_field(&target_dir.display().to_string())),
        argv::posix_quote(&sanitize_field(marker))
    );
    Some(format!(
        "{where_text} together hold {total_gb:.1} GB — {} tmp.* \
         dir(s) ({star_size_text}), mostly {} copies \
         ({} of them). Clear stale ones: {find_cmd}",
        star_dirs.len(),
        sanitize_field(&best_project.name),
        biggest_members.len()
    ))
}

/// Looks for what `mktemp -d` leaves behind, with `du`. Windows has neither.
fn tmp_scratch_warning(config: &Config) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    let tmpdir = std::env::var_os("TMPDIR").map(PathBuf::from);
    tmp_scratch_warning_at(
        config,
        tmpdir.as_deref(),
        Some(Path::new("/private/tmp")),
        TMP_WARN_KB,
    )
}

/// Whether `command` (a `[secrets_scan]` scanner — a bare name or an
/// explicit path, same as `gitleaks`/`trufflehog` document themselves)
/// resolves to an existing file: a `PATH` search for a bare name, a plain
/// existence check for anything containing a `/`. A presence check only —
/// `multiverse worktrees <path> --merge <task>` is what actually runs it
/// and refuses on a real spawn failure; this exists only so `check` can
/// warn before a Builder hits that refusal mid-merge.
fn scanner_available(command: &str) -> bool {
    if cfg!(windows) {
        // There a program's name ends in `.exe`, which the config may leave out.
        let paths = std::env::var_os("PATH");
        return super::doctor::command_resolvable(command, paths.as_deref());
    }
    if command.contains('/') {
        return std::fs::metadata(command).is_ok_and(|info| info.is_file());
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(command).is_file()))
}

/// The unrecorded-outcomes note for one project: tasks whose status file
/// is written but whose result was never recorded.
fn unrecorded_note(project: &str, tasks: &[SweepTask]) -> Option<String> {
    let unrecorded = tasks
        .iter()
        .filter(|task| !task.recorded && task.file_status.is_some())
        .count();
    (unrecorded > 0).then(|| {
        let project = sanitize_field(project);
        with_onboarding_link(
            format!("note: {project} has {unrecorded} unrecorded outcome(s) — task(s) that finished after their dispatch gave up. `multiverse tasks {project} --reconcile` records them, or run `multiverse sweep` to reconcile it."),
            NoteKind::Unrecorded,
        )
    })
}

/// Same fix as `start.rs`'s `print_config_load_error` (card
/// `20261102-b-5c41bb`): this file owns only this call site, so it keeps
/// its own copy rather than a cross-file shared helper.
fn print_config_load_error(message: &str) {
    println!("config error: {}", sanitize_multiline(message));
    if is_retired_role_key_error(message) {
        println!("{MIGRATE_FIX_LINE}");
    } else {
        println!("Run `multiverse doctor` for a full readiness check.");
    }
}

/// Read-only per-seat normalized gauge map for `check`, keyed by account name
/// so seats sharing a pool never overwrite each other's view. Built from the
/// same [`super::accounts::read_seat_gauge`] view used by `accounts`, `board`,
/// and `dispatch`. Never spawns a usage provider or writes `gauge-state.json`.
fn check_gauges(
    config: &Config,
    state_dir: &Path,
    stored_gauges: &mv_state::gauge::GaugeMap,
    now: time::OffsetDateTime,
) -> SeatGauges {
    let mut gauges = SeatGauges::default();
    for account in config.accounts.values() {
        if let Some(entry) =
            super::accounts::read_seat_gauge(account, state_dir, stored_gauges, now).display
        {
            gauges.insert(account.name.clone(), entry);
        }
    }
    gauges
}

fn format_usage_provider_diagnostics(
    diagnostics: &[super::doctor::UsageProviderDiagnostic],
) -> Option<String> {
    if diagnostics.is_empty() {
        return None;
    }
    let mut lines = vec!["usage providers:".to_string()];
    for diag in diagnostics {
        let status = if diag.has_issue { "warning" } else { "ok" };
        lines.push(format!(
            "  {} ({}): {status} \u{2014} {}",
            sanitize_field(&diag.account),
            diag.kind,
            sanitize_field(&diag.summary)
        ));
    }
    Some(lines.join("\n"))
}

fn format_check_header(config: &Config, config_path: &Path, state_dir: &Path) -> String {
    format!(
        "config: {}\nstate directory: {}\naccounts: {}   projects: {}   roles: {}   max_concurrent: {}",
        sanitize_field(&config_path.display().to_string()),
        sanitize_field(&state_dir.display().to_string()),
        config.accounts.len(),
        config.projects.len(),
        config.roles.len(),
        config.max_concurrent,
    )
}

fn format_check_review_policy(policy: &mv_config::load::ReviewPolicy) -> String {
    // Sanitize fields before formatting so the policy's own line breaks survive.
    let mut policy = policy.clone();
    policy.require_cross_vendor_for = policy
        .require_cross_vendor_for
        .iter()
        .map(|area| sanitize_field(area))
        .collect();
    policy.rereview = sanitize_field(&policy.rereview);
    policy.effort = sanitize_field(&policy.effort);
    policy.output = sanitize_field(&policy.output);
    super::review_policy::format_policy(&policy)
}

/// Builds and prints the full readiness report (config/state summary,
/// fenced/draining accounts, placeholders, chain rows, per-project
/// scratch/seed advisories), then exits `NEEDS_CONFIG` if anything it
/// found is unresolved, `OK` otherwise. An unreadable admission store
/// returns `Failure::Operation` (exit 1), naming its path before the
/// readiness report is built or printed.
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    if !config_path.is_file() {
        println!(
            "config error: no config file found at {}\nRun `multiverse doctor` for a full readiness check.",
            sanitize_field(&config_path.display().to_string())
        );
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    let config = mv_config::load::load_config(&config_path).map_err(|error| {
        print_config_load_error(&error.to_string());
        if super::doctor::has_raw_usage_providers(&config_path) {
            let state_dir = state_dir_from_config(&config_path);
            let stored_gauges = mv_state::gauge::load(&state_dir);
            let raw_diags =
                super::doctor::diagnose_raw_usage_providers(&config_path, &stored_gauges);
            if let Some(block) = format_usage_provider_diagnostics(&raw_diags) {
                println!("\n{block}");
            }
        }
        Failure::Reported(NEEDS_CONFIG)
    })?;

    let verbose = args.get_flag("verbose");
    let dispatch_only = args.get_flag("dispatch-only");

    // Resolved up front — cheap, a pure path computation — so the first
    // block can name it alongside the config path: otherwise a
    // Herdr-managed install has no `herdr plugin config-dir`-style lookup
    // for the fleet state directory at all (this task's `result.md`: the
    // cutover runbook's gap item 3).
    let state_dir = state_dir_from_config(&config_path);
    mv_state::seatstate_store::load(&state_dir)
        .map_err(|error| Failure::Operation(sanitize_multiline(&error.to_string())))?;
    mv_state::breaker_store::load(&state_dir)
        .map_err(|error| Failure::Operation(sanitize_multiline(&error.to_string())))?;

    let mut blocks: Vec<String> = Vec::new();
    blocks.push(format_check_header(&config, &config_path, &state_dir));

    let mut unresolved = config.accounts.is_empty() || config.projects.is_empty();
    if config.accounts.is_empty() {
        blocks.push(
            "No accounts configured. Add at least one [accounts.<name>] table to the config."
                .to_string(),
        );
    }

    if config.projects.is_empty() {
        blocks.push(
            "No projects configured. Add at least one [projects.<name>] table to the config."
                .into(),
        );
        blocks.push("chains:\n  (no projects configured)".into());
    }
    let stored_gauges = mv_state::gauge::load(&state_dir);
    let now = mv_core::time::now_utc();
    let seat_gauges = check_gauges(&config, &state_dir, &stored_gauges, now);
    // One `agent list` for seat caps, chain select, and per-project open
    // slots — Python's cmd_check uses AccountSelector's cached listing for
    // caps plus a second listing for project_open_agents when a log still
    // holds an unrecorded task. Sharing one listing never exceeds that.
    let history_needs_live = needs_live_open_counts(&config);
    let history_unreadable = history_needs_live.is_err();
    let needs_listing = match history_needs_live {
        Ok(needed) => {
            needed
                || any_capped_seat(&config, &state_dir)
                    .map_err(|error| Failure::Operation(sanitize_multiline(&error.to_string())))?
        }
        Err(error) => {
            blocks.push(sanitize_multiline(&error.to_string()));
            unresolved = true;
            false
        }
    };
    let any_manual_start = config.projects.values().any(|project| !project.autostart);
    let mut live_agents = None;
    let mut live_nexus: Option<BTreeSet<String>> = None;
    let (open_counts, live_by_short) = if history_unreadable {
        (None, None)
    } else if needs_listing {
        match fetch_live_open_counts(&config) {
            Ok(snapshot) => {
                live_agents = Some(snapshot.agents);
                live_nexus = Some(snapshot.live_nexus);
                (Some(snapshot.counts), Some(snapshot.by_short))
            }
            Err(message) => {
                blocks.push(format!(
                    "ERROR: live Herdr state unavailable: {}",
                    sanitize_multiline(&message)
                ));
                unresolved = true;
                (None, None)
            }
        }
    } else {
        if any_manual_start {
            live_nexus = fetch_live_open_counts(&config)
                .ok()
                .map(|snapshot| snapshot.live_nexus);
        }
        (
            Some(
                config
                    .projects
                    .keys()
                    .cloned()
                    .map(|name| (name, 0u32))
                    .collect(),
            ),
            Some(BTreeMap::new()),
        )
    };
    for account in config.accounts.values() {
        let count = mv_engine::seatstate::get_cap(&state_dir, &account.name)
            .map_err(|error| Failure::Operation(sanitize_multiline(&error.to_string())))?
            .and_then(|_| {
                live_by_short
                    .as_ref()
                    .map(|counts| counts.get(&account.short).copied().unwrap_or(0))
            });
        let state = super::accounts::account_state_with_gauge(
            &config,
            &state_dir,
            seat_gauges.get(&account.name),
            account,
            count,
            &selector::HttpLocalLivenessProbe,
        );
        if state.starts_with("FENCED")
            || state.starts_with("DRAINING")
            || state.starts_with("HALF-OPEN")
        {
            blocks.push(format!(
                "{}: {}",
                sanitize_field(&account.name),
                sanitize_field(&state)
            ));
        }
    }
    let usage_diags = super::doctor::diagnose_configured_usage_providers(&config, &stored_gauges);
    if let Some(block) = format_usage_provider_diagnostics(&usage_diags) {
        blocks.push(block);
    }
    let mut placeholders = Vec::new();
    for account in config.accounts.values() {
        if account.config_dir.is_placeholder() {
            placeholders.push(format!(
                "accounts.{}.config_dir = {}",
                sanitize_field(&account.name),
                sanitize_field(account.config_dir.as_raw())
            ));
        }
        if let Some(model) = account
            .model
            .as_deref()
            .filter(|model| mv_config::placeholder::is_placeholder(model))
        {
            placeholders.push(format!(
                "accounts.{}.model = {}",
                sanitize_field(&account.name),
                sanitize_field(model)
            ));
        }
        if account.kind == "claude" && account.command.trim().is_empty() {
            blocks.push(with_onboarding_link(format!("note: account {} is a Claude seat without the required command wrapper. Set accounts.{}.command to the wrapper from docs/install.md before dispatching.", sanitize_field(&account.name), sanitize_field(&account.name)), NoteKind::ClaudeCommand));
        }
    }
    for (role, settings) in &config.roles {
        for (kind, model) in &settings.models {
            if mv_config::placeholder::is_placeholder(model) {
                placeholders.push(format!(
                    "roles.{}.models.{} = {}",
                    role.config_key(),
                    sanitize_field(kind),
                    sanitize_field(model)
                ));
            }
        }
    }
    let (chain_rows, unresolved_chain) = check_chain_rows(
        &config,
        &config_path,
        &state_dir,
        live_by_short.as_ref(),
        &seat_gauges,
        &selector::HttpLocalLivenessProbe,
    );
    if unresolved_chain {
        unresolved = true;
    }
    if !config.projects.is_empty() && !chain_rows.is_empty() {
        let mut block = vec!["chains:".to_string()];
        block.extend(chain_rows);
        blocks.push(block.join("\n"));
    }
    if !placeholders.is_empty() {
        unresolved = true;
        blocks.push(format!("unfilled placeholders ({}):\n  {}\n\nMultiverse will not guess these. Dry-runs work; real dispatch is blocked until they are set.", placeholders.len(), placeholders.join("\n  ")));
    }

    if config.secrets_scan.required && !scanner_available(&config.secrets_scan.gitleaks) {
        blocks.push(with_onboarding_link(
            format!(
                "note: [secrets_scan] requires gitleaks ({}) but it could not be found. \
                 `multiverse worktrees <path> --merge <task>` will refuse with exit code 3 \
                 until it is installed (https://github.com/gitleaks/gitleaks#installing) or \
                 [secrets_scan] required is set to false.",
                sanitize_field(&config.secrets_scan.gitleaks)
            ),
            NoteKind::Gitleaks,
        ));
    }

    let projects: Vec<&Project> = config.projects.values().collect();
    // Per-project open/floor/ceiling reuse the listing fetched above.

    let mut project_lines = vec!["projects:".to_string()];
    if projects.is_empty() {
        project_lines.push("  (none configured)".into());
    }
    for project in &projects {
        let short = match &project.short {
            Some(value) => format!("short={}", sanitize_field(value)),
            None => "short=(none \u{2014} derived slug)".to_string(),
        };
        let ceiling = project.max_slots.unwrap_or(config.max_concurrent);
        let open_display = match &open_counts {
            None => "?".to_string(),
            Some(counts) => counts.get(&project.name).copied().unwrap_or(0).to_string(),
        };
        let dormant_note = if !project.autostart
            && live_nexus
                .as_ref()
                .is_some_and(|live| !live.contains(&project.name))
        {
            "  dormant (manual start)"
        } else {
            ""
        };
        project_lines.push(format!(
            "  {}: {short}  slots: {open_display} open, floor {}, ceiling {ceiling}{dormant_note}{}",
            sanitize_field(&project.name),
            project.min_slots,
            hub_project_note(&project.name)
        ));
        if let Some(path) = config.lane_env_files.get(&project.name) {
            match super::dispatch::validate_lane_env_file(path) {
                Ok(keys) => project_lines.push(format!(
                    "    lane_env_file: {} ({} keys)",
                    sanitize_field(&path.display().to_string()),
                    keys.len()
                )),
                Err(error) => {
                    project_lines.push(format!("    {}", sanitize_multiline(&error.to_string())));
                    unresolved = true;
                }
            }
        }
        if project_path(project).is_none() {
            unresolved = true;
        }
    }
    blocks.push(project_lines.join("\n"));
    for project in &projects {
        if let Some(refusal) = config.blocked_project_refusal(&project.name) {
            blocks.push(format!(
                "{}\n{MIGRATE_FIX_LINE}",
                sanitize_multiline(&refusal)
            ));
            unresolved = true;
        }
        let Some(root) = project_path(project) else {
            continue;
        };
        blocks.extend(project_advisories(&project.name, root));
        let tasks = match sweep_tasks_checked(root) {
            Ok(tasks) => tasks,
            Err(error) => {
                blocks.push(format!(
                    "project {:?}: {}",
                    sanitize_field(&project.name),
                    sanitize_multiline(&error.to_string())
                ));
                unresolved = true;
                continue;
            }
        };
        blocks.extend(unrecorded_note(&project.name, &tasks));
        if let Some(live) = &live_agents {
            let awaiting = awaiting_count(&tasks, live);
            if awaiting > 0 {
                blocks.push(with_onboarding_link(format!("note: {} has {awaiting} task(s) awaiting with no live agent, still inside their {}m lease. `multiverse tasks {} --close-stranded` classifies one right now; left alone, `sweep` records it `failed` once the lease expires.", sanitize_field(&project.name), config.awaiting_lease_minutes, sanitize_field(&project.name)), NoteKind::Awaiting));
            }
        }
    }

    // One file lookup per project, so a plain `check` says it too.
    for project in &projects {
        let note = project_path(project).and_then(|root| owed_repoint_note(&project.name, root));
        blocks.extend(note.map(|note| with_onboarding_link(note, NoteKind::StaleSeed)));
    }

    if verbose {
        for project in &projects {
            let Some(root) = project_path(project) else {
                continue;
            };
            match prunable_count(root) {
                Ok(count) if count > 0 => blocks.push(with_onboarding_link(format!("note: {} has {count} prunable lane(s)/branch(es). Preview with `multiverse worktrees {} --prune`; `multiverse worktrees {} --prune --yes` reclaims, archives, or removes them — nothing does this automatically.", sanitize_field(&project.name), sanitize_field(&root.display().to_string()), sanitize_field(&root.display().to_string())), NoteKind::Prunable)),
                Err(error) => blocks.push(format!("advisory scan: {} worktree pile check unavailable: {}", sanitize_field(&project.name), sanitize_multiline(&error))),
                _ => {},
            }
        }
        for project in &projects {
            let Some(root) = project_path(project) else {
                continue;
            };
            if let Some(note) = stale_seed_note(&config, &config_path, project, root) {
                blocks.push(with_onboarding_link(note, NoteKind::StaleSeed));
            }
        }
        if let Some(warning) = tmp_scratch_warning(&config) {
            blocks.push(with_onboarding_link(
                format!("warning: {warning}"),
                NoteKind::TmpScratch,
            ));
        }
        // Said, because silence here reads as "looked, and all is well".
        if cfg!(windows) {
            blocks.push(
                "advisory scan: idle sleep and leftover temporary copies are not checked on \
                 Windows."
                    .to_string(),
            );
        }
        blocks.push(format!(
            "review policy:\n  {}",
            format_check_review_policy(&config.review_policy).replace('\n', "\n  ")
        ));
    } else if !projects.is_empty() {
        blocks.push("advisory scan: worktree pile check skipped; rerun `multiverse check --verbose` for details.".to_string());
        blocks.push(
            "advisory scans skipped; use `multiverse check --verbose` for details.".to_string(),
        );
    }
    if placeholders.is_empty() {
        blocks.push("no unfilled placeholders.".to_string());
    }

    let inside_pane = std::env::var("HERDR_PANE_ID")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    if !inside_pane {
        if dispatch_only {
            unresolved = true;
        }
        let text = if cfg!(windows) {
            "warning: NOT inside a Herdr pane (HERDR_PANE_ID is unset).\n  \
             On Windows that changes nothing yet: `dispatch` and `multiverse start` are not \
             supported there."
        } else {
            "warning: NOT inside a Herdr pane (HERDR_PANE_ID is unset).\n  \
             `dispatch` would fail here \u{2014} it splits the pane it runs in.\n  \
             `multiverse start` works from anywhere; run dispatches from a project's pane."
        };
        blocks.push(with_onboarding_link(
            text.to_string(),
            NoteKind::OutsidePane,
        ));
    }

    // A warning, never a failure: `unresolved` is untouched.
    blocks.extend(queue_timer_warning(&config));
    if let Some(warning) = idle_sleep_warning() {
        blocks.push(with_onboarding_link(warning, NoteKind::IdleSleep));
    }
    // A warning, never a failure: `unresolved` (and so the exit code) is
    // untouched whatever the lookup finds.
    blocks.extend(newer_release_warning(&state_dir));

    println!("{}", blocks.join("\n\n"));

    if unresolved {
        Err(Failure::Reported(NEEDS_CONFIG))
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../../tests/support/manifest_dir.rs"]
mod manifest_dir;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::load_config_str;
    use std::fs;

    struct ScopedEnvVar {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl ScopedEnvVar {
        // Callers hold the crate-wide herdr_env lock through HerdrEnvGuard.
        fn set(key: &'static str, value: &Path) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn check_admission_errors_name_each_store_and_exit_one() {
        let _herdr = crate::commands::worktrees::herdr_env::HerdrEnvGuard::unreachable();
        for filename in ["breaker-state.json", "seat-state.json"] {
            for directory in [false, true] {
                let dir = mv_core::test_support::private_tempdir();
                let root = crate::commands::canonical(dir.path()).unwrap();
                let config_dir = root.join("config");
                let state_dir = root.join("state");
                let home = root.join("home");
                let project = root.join("project");
                for path in [&config_dir, &state_dir, &home, &project] {
                    fs::create_dir(path).unwrap();
                }
                let _config_env = ScopedEnvVar::set("HERDR_PLUGIN_CONFIG_DIR", &config_dir);
                let _state_env = ScopedEnvVar::set("HERDR_PLUGIN_STATE_DIR", &state_dir);
                let _legacy_state_env = ScopedEnvVar::set("MULTIVERSE_STATE_DIR", &state_dir);
                let _home_env = ScopedEnvVar::set("HOME", &home);
                let config_path = config_dir.join("config.toml");
                fs::write(
                    &config_path,
                    format!("[projects.demo]\npath = {:?}\n", project.to_string_lossy()),
                )
                .unwrap();
                let path = state_dir.join(filename);
                if directory {
                    fs::create_dir(&path).unwrap();
                } else {
                    fs::write(&path, b"{not json").unwrap();
                }
                let matches = crate::args::command()
                    .try_get_matches_from([
                        "multiverse",
                        "--config",
                        config_path.to_str().unwrap(),
                        "check",
                    ])
                    .unwrap();
                let failure = run(matches.subcommand_matches("check").unwrap()).unwrap_err();
                assert_eq!(failure.code(), 1, "{failure}");
                assert!(
                    failure.to_string().contains(&path.display().to_string()),
                    "{failure}"
                );
                assert!(failure.to_string().contains("aside to reset"), "{failure}");
                if directory {
                    assert!(path.is_dir());
                } else {
                    assert_eq!(fs::read(&path).unwrap(), b"{not json");
                }
            }
        }
    }

    // Unix only: Windows takes no control character in a file name.
    #[cfg(unix)]
    #[test]
    fn check_plain_advisories_sanitize_project_names_and_paths() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().join("project\x1b[31m\r\nVisiblePath");
        fs::create_dir_all(root.join(".multiverse")).unwrap();
        fs::write(root.join("Dockerfile"), "FROM scratch\n").unwrap();
        fs::write(root.join(".multiverse/routing.log"), "\n".repeat(10_001)).unwrap();
        let notes = project_advisories("project\x1b[31m\r\nVisibleName", &root);
        assert_eq!(notes.len(), 2);
        assert!(
            notes.iter().all(|line| !line.chars().any(char::is_control)),
            "{notes:?}"
        );
        let output = notes.join("\n");
        assert!(output.contains("project\\nVisibleName"), "{output}");
        assert!(output.contains("project\\nVisiblePath"), "{output}");
        let diagnostics =
            format_usage_provider_diagnostics(&[super::super::doctor::UsageProviderDiagnostic {
                account: "seat\x1b[31m\r\nVisibleSeat".to_string(),
                kind: "file",
                summary: "path\x1b[31m\r\nVisibleSummary".to_string(),
                fixes: Vec::new(),
                has_issue: true,
            }])
            .unwrap();
        assert!(!diagnostics.chars().any(|ch| ch.is_control() && ch != '\n'));
        assert!(diagnostics.contains("seat\\nVisibleSeat"), "{diagnostics}");
        assert!(
            diagnostics.contains("path\\nVisibleSummary"),
            "{diagnostics}"
        );
    }

    #[test]
    fn check_plain_report_sanitizes_project_account_and_config_path() {
        let dir = mv_core::test_support::private_tempdir();
        let mut config = chained_config(dir.path(), "scout = [\"seat\"]");
        let project_name = "p\x1b[31m\r\nProject";
        let account_name = "a\x1b[31m\r\nAccount";
        let config_path = dir.path().join("config\x1b[31m\r\nVisibleConfig");
        let state_dir = dir.path().join("state\x1b[31m\r\nVisibleState");
        let mut primary = config.accounts.remove("seat").unwrap();
        let mut fallback = primary.clone();
        primary.name = "primary".to_string();
        primary.available = false;
        fallback.name = account_name.to_string();
        config.accounts.insert(primary.name.clone(), primary);
        config.accounts.insert(fallback.name.clone(), fallback);
        let mut project = config.projects.remove("sandbox").unwrap();
        project.name = project_name.to_string();
        project.chains.insert(
            Role::Scout,
            vec!["primary".to_string(), account_name.to_string()],
        );
        config.projects.insert(project.name.clone(), project);

        let header = format_check_header(&config, &config_path, &state_dir);
        let (rows, unresolved) = check_chain_rows(
            &config,
            &config_path,
            dir.path(),
            None,
            &SeatGauges::default(),
            &selector::HttpLocalLivenessProbe,
        );
        assert!(!unresolved, "{rows:?}");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(!rows[0].chars().any(char::is_control), "{rows:?}");
        assert!(rows[0].contains("p\\nProject/Scout:"), "{rows:?}");
        assert!(rows[0].contains("primary → a\\nAccount"), "{rows:?}");
        assert!(
            rows[0].contains("→ a\\nAccount (chain-fallback)"),
            "{rows:?}"
        );
        let output = format!("{header}\n\nchains:\n{}", rows.join("\n"));
        assert!(
            !output.chars().any(|ch| ch.is_control() && ch != '\n'),
            "{output:?}"
        );
        assert!(
            output.contains("config\\nVisibleConfig\nstate directory:"),
            "{output}"
        );
        assert!(
            output.contains("state\\nVisibleState\naccounts:"),
            "{output}"
        );
        assert_eq!(config.projects[project_name].name, project_name);
        assert_eq!(config.accounts[account_name].name, account_name);
    }

    #[test]
    fn check_plain_review_policy_sanitizes_fields_and_keeps_report_lines() {
        let mut policy = mv_config::load::ReviewPolicy::default();
        let expected_lines = super::super::review_policy::format_policy(&policy)
            .lines()
            .count()
            + 1; // The unknown risk area adds a warning.
        let area = "risk\x1b[31m\r\nVisibleArea";
        policy.require_cross_vendor_for = vec![area.to_string()];
        policy.rereview = "diff\x1b[31m\r\nVisibleRereview".to_string();
        policy.effort = "medium\x1b[31m\r\nVisibleEffort".to_string();
        policy.output = "terse\x1b[31m\r\nVisibleOutput".to_string();
        let output = format_check_review_policy(&policy);
        assert!(
            !output.chars().any(|ch| ch.is_control() && ch != '\n'),
            "{output:?}"
        );
        assert_eq!(output.lines().count(), expected_lines, "{output}");
        for field in [
            "risk\\nVisibleArea",
            "diff\\nVisibleRereview",
            "medium\\nVisibleEffort",
            "terse\\nVisibleOutput",
        ] {
            assert!(output.contains(field), "{output}");
        }
        assert_eq!(policy.require_cross_vendor_for, vec![area.to_string()]);
    }

    fn write_unrecorded(root: &Path, agent: &str) {
        let state = root.join(".multiverse");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("routing.log"),
            format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\t\
                 project=sandbox\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\t\
                 reason=\tagent={agent}\tbranch=main\n\
                 2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-builder-aaaaaa\t\
                 pane=w1:p1\n"
            ),
        )
        .unwrap();
    }

    /// Card `20261230-b-65abb9`: the same pane id with a different
    /// occupant is awaiting, but the run's own live agent is not.
    #[test]
    fn awaiting_count_matches_the_agent_name_as_well_as_the_pane() {
        let dir = mv_core::test_support::private_tempdir();
        write_unrecorded(dir.path(), "sandbox-buil-st");
        let tasks = sweep_tasks(dir.path());
        assert_eq!(tasks.len(), 1);
        let mut live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: Some("other-buil-st".into()),
            status: None,
        }];
        assert_eq!(awaiting_count(&tasks, &live), 1);
        live[0].name = Some("sandbox-buil-st".into());
        assert_eq!(awaiting_count(&tasks, &live), 0);
        assert_eq!(awaiting_count(&tasks, &[]), 1);
    }

    #[test]
    fn awaiting_count_excludes_a_later_run_in_a_reused_pane() {
        use std::io::Write;

        let dir = mv_core::test_support::private_tempdir();
        write_unrecorded(dir.path(), "sandbox-buil-st");
        let mut log = fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(".multiverse/routing.log"))
            .unwrap();
        writeln!(
            log,
            "2020-01-01T00:10:00+00:00\tevent=dispatch\ttask=20250101-builder-bbbbbb\t\
             project=sandbox\trole=builder\tagent=sandbox-buil-st\n\
             2020-01-01T00:10:01+00:00\tevent=started\ttask=20250101-builder-bbbbbb\t\
             pane=w1:p1"
        )
        .unwrap();
        let tasks = sweep_tasks(dir.path());
        assert_eq!(tasks.len(), 2);
        assert_eq!(tasks.iter().filter(|task| task.pane_reused).count(), 1);
        let live = [LiveAgentStatus {
            pane_id: "w1:p1".into(),
            name: Some("sandbox-buil-st".into()),
            status: None,
        }];
        assert_eq!(awaiting_count(&tasks, &live), 1);
    }

    #[test]
    fn awaiting_count_excludes_recorded_terminal_and_unstarted_runs() {
        let dir = mv_core::test_support::private_tempdir();
        write_unrecorded(dir.path(), "sandbox-buil-st");
        let mut tasks = sweep_tasks(dir.path());
        tasks[0].recorded = true;
        assert_eq!(awaiting_count(&tasks, &[]), 0);
        tasks[0].recorded = false;
        tasks[0].file_status = Some(mv_state::tasks::TaskStatus::Done);
        assert_eq!(awaiting_count(&tasks, &[]), 0);
        tasks[0].file_status = None;
        tasks[0].pane = None;
        assert_eq!(awaiting_count(&tasks, &[]), 0);
    }

    fn two_project_config(sandbox: &Path, other: &Path) -> Config {
        let toml = format!(
            "[accounts.seat]\n\
             kind = \"codex\"\n\
             short = \"st\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:t\"\n\n\
             [projects.sandbox]\npath = '{}'\n\n\
             [projects.other]\npath = '{}'\n",
            sandbox.display(),
            other.display(),
        );
        load_config_str(&toml, Path::new("config.toml")).unwrap()
    }

    fn chained_config(sandbox: &Path, chains: &str) -> Config {
        let toml = format!(
            "[accounts.seat]\n\
             kind = \"codex\"\n\
             short = \"st\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:t\"\n\n\
             [projects.sandbox]\npath = '{}'\n\n\
             [projects.sandbox.chains]\n{chains}\n",
            sandbox.display(),
        );
        load_config_str(&toml, Path::new("config.toml")).unwrap()
    }

    fn sandbox_seed_note(config: &Config, sandbox: &Path, directives: &Path) -> Option<String> {
        let project = &config.projects["sandbox"];
        with_seed_context(config, project, sandbox, directives, |path, context| {
            seed_note("sandbox", path, context)
        })
    }

    fn with_fresh_hub_seed(action: impl FnOnce(&mut Config, &Path, &Path)) {
        let _herdr = crate::commands::worktrees::herdr_env::HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let home = root.join("home");
        let sandbox = root.join("sandbox");
        let config_dir = root.join("config");
        let state_dir = root.join("state");
        for path in [&home, &sandbox, &config_dir, &state_dir] {
            fs::create_dir(path).unwrap();
        }
        let _home_env = ScopedEnvVar::set("HOME", &home);
        let _config_env = ScopedEnvVar::set("HERDR_PLUGIN_CONFIG_DIR", &config_dir);
        let _state_env = ScopedEnvVar::set("HERDR_PLUGIN_STATE_DIR", &state_dir);
        let _legacy_state_env = ScopedEnvVar::set("MULTIVERSE_STATE_DIR", &state_dir);
        let config_path = config_dir.join("config.toml");
        let mut config = load_config_str(
            &format!(
                "[projects.multiverse]\npath = {:?}\n\n\
                 [projects.sandbox]\npath = {:?}\n",
                home.to_str().unwrap(),
                sandbox.to_str().unwrap(),
            ),
            &config_path,
        )
        .unwrap();
        let projects = [("sandbox".into(), sandbox)];
        let directives_root = mv_engine::directives::directives_root(&state_dir);
        let context = nexus_seed::HomeSeedContext {
            home: &home,
            projects: &projects,
            directives_root: &directives_root,
            max_concurrent: config.max_concurrent as usize,
        };
        nexus_seed::write_home_seed(&nexus_seed::seed_path(&home), &context).unwrap();
        action(&mut config, &config_path, &home);
    }

    /// Card `20261230-b-b789bd`: before the fix, `stale_seed_note` sends
    /// this fresh home seed to `seed_staleness`, which returns Unrecorded
    /// because home seeds have no per-part marker. The None assertion fails.
    #[test]
    fn hub_seed_note_is_quiet_for_a_fresh_home_seed() {
        with_fresh_hub_seed(|config, config_path, home| {
            let project = &config.projects[mv_state::activity::HUB_PROJECT_NAME];
            assert_eq!(stale_seed_note(config, config_path, project, home), None);
        });
    }

    #[test]
    fn hub_seed_note_reports_changed_home_rules_and_project_list() {
        with_fresh_hub_seed(|config, config_path, home| {
            config.max_concurrent += 1;
            let project = &config.projects[mv_state::activity::HUB_PROJECT_NAME];
            let note = stale_seed_note(config, config_path, project, home).unwrap();
            assert!(note.contains("Nexus seed is stale"), "{note}");
            assert!(note.contains("stored home-seed digest"), "{note}");
            assert!(!note.contains("per-part"), "{note}");
            config.max_concurrent -= 1;
            assert_eq!(stale_seed_note(config, config_path, project, home), None);

            config.projects.remove("sandbox");
            let project = &config.projects[mv_state::activity::HUB_PROJECT_NAME];
            assert!(stale_seed_note(config, config_path, project, home).is_some());
        });
    }

    #[test]
    fn hub_seed_note_describes_older_seeds_without_claiming_per_part_history() {
        with_fresh_hub_seed(|config, config_path, home| {
            let project = &config.projects[mv_state::activity::HUB_PROJECT_NAME];
            for old_seed in [
                "# Home Nexus\nolder instructions without a digest\n",
                "# Home Nexus\n<!-- multiverse:seed-digest 0123456789abcdef -->\nold\n",
            ] {
                fs::write(nexus_seed::seed_path(home), old_seed).unwrap();
                let note = stale_seed_note(config, config_path, project, home).unwrap();
                assert!(
                    note.contains("stored home-seed digest is missing or differs"),
                    "{note}"
                );
                assert!(!note.contains("predates per-part"), "{note}");
                assert!(note.contains("multiverse stop multiverse"), "{note}");
                assert!(note.contains("multiverse start multiverse"), "{note}");
                assert_eq!(
                    fs::read_to_string(nexus_seed::seed_path(home)).unwrap(),
                    old_seed
                );
            }
        });
    }

    /// Card `20261122-b-be706e`: a seed written while `passdown.state`
    /// read `pending` is not stale once the Nexus flips it to `up`; a
    /// changed dispatch table still is, and the note says so by name.
    #[test]
    fn seed_note_ignores_a_passdown_flip_but_names_a_changed_dispatch_table() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let directives = dir.path().join("directives");
        let state = sandbox.join(".multiverse");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&directives).unwrap();
        fs::write(
            state.join("PASSDOWN.md"),
            "## BRING-UP\nnothing to restart\n",
        )
        .unwrap();
        fs::write(state.join("passdown.state"), "pending\n").unwrap();

        let config = chained_config(&sandbox, "builder = [\"seat\"]");
        let project = &config.projects["sandbox"];
        with_seed_context(&config, project, &sandbox, &directives, |path, context| {
            nexus_seed::write_seed(path, context)
        })
        .unwrap();
        let seed = fs::read_to_string(nexus_seed::seed_path(&sandbox)).unwrap();
        assert!(seed.contains("A pending PASSDOWN is at"), "{seed}");
        assert_eq!(sandbox_seed_note(&config, &sandbox, &directives), None);

        fs::write(state.join("passdown.state"), "up\n").unwrap();
        assert_eq!(sandbox_seed_note(&config, &sandbox, &directives), None);

        let changed = chained_config(&sandbox, "builder = [\"seat\"]\nscout = [\"seat\"]");
        let note = sandbox_seed_note(&changed, &sandbox, &directives).unwrap();
        assert!(
            note.contains("Nexus seed is stale — its dispatch table changed"),
            "{note}"
        );
        assert!(!note.contains("role prompt"), "{note}");
    }

    #[test]
    fn seed_note_names_an_unrecorded_seed_without_guessing_a_part() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(sandbox.join(".multiverse")).unwrap();
        fs::write(
            nexus_seed::seed_path(&sandbox),
            "# Nexus — sandbox\n<!-- multiverse:seed-digest 0123456789abcdef -->\nold\n",
        )
        .unwrap();
        let config = chained_config(&sandbox, "builder = [\"seat\"]");
        let note = sandbox_seed_note(&config, &sandbox, dir.path()).unwrap();
        assert!(note.contains("Nexus seed is stale — it predates"), "{note}");
        assert!(
            note.contains("(dispatch table, role prompt, review policy and fleet rules)"),
            "{note}"
        );
    }

    /// GitHub's heading anchors for `markdown`: lowercase, drop every
    /// character but letters, digits, `-`, `_` and spaces, turn spaces
    /// into `-`, and suffix repeats `-1`, `-2`, ... Lines inside fenced
    /// code blocks are skipped (a TOML `# comment` is not a heading).
    fn heading_anchors(markdown: &str) -> BTreeSet<String> {
        let mut anchors = BTreeSet::new();
        let mut seen = BTreeMap::<String, usize>::new();
        let mut fenced = false;
        for line in markdown.lines() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("```") {
                fenced = !fenced;
                continue;
            }
            if fenced {
                continue;
            }
            let hashes = trimmed.chars().take_while(|c| *c == '#').count();
            if !(1..=6).contains(&hashes) || !trimmed[hashes..].starts_with(' ') {
                continue;
            }
            let slug: String = trimmed[hashes..]
                .trim()
                .to_lowercase()
                .chars()
                .filter(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | ' '))
                .map(|c| if c == ' ' { '-' } else { c })
                .collect();
            let count = seen.entry(slug.clone()).or_insert(0);
            anchors.insert(if *count == 0 {
                slug.clone()
            } else {
                format!("{slug}-{count}")
            });
            *count += 1;
        }
        anchors
    }

    fn onboarding_anchors() -> BTreeSet<String> {
        let path =
            manifest_dir::resolve(env!("CARGO_MANIFEST_DIR")).join("../../docs/ONBOARDING.md");
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        heading_anchors(&text)
    }

    /// Card `20261122-b-41530f`: every link `check` prints must land on a
    /// real heading. Revert check: misspell any arm of `NoteKind::anchor`
    /// (e.g. `"claude-seat"`) and this fails naming it.
    #[test]
    fn every_note_kind_links_to_a_real_onboarding_heading() {
        let anchors = onboarding_anchors();
        let missing: Vec<_> = NoteKind::ALL
            .iter()
            .filter(|kind| !anchors.contains(kind.anchor()))
            .map(|kind| format!("{kind:?} -> #{}", kind.anchor()))
            .collect();
        assert!(
            missing.is_empty(),
            "anchors missing from docs/ONBOARDING.md: {missing:?}\nheadings: {anchors:?}"
        );
    }

    /// The slugger finds the gitleaks and outside-a-Herdr-pane headings,
    /// and must reject a misspelling rather than accept anything.
    #[test]
    fn onboarding_anchor_check_rejects_a_misspelt_anchor() {
        let anchors = onboarding_anchors();
        assert!(anchors.contains("gitleaks"), "{anchors:?}");
        assert!(anchors.contains("outside-a-herdr-pane"), "{anchors:?}");
        assert!(!anchors.contains("unrecorded-and-stranded-lane"));
        assert!(!anchors.contains("Stale-Nexus-Seed"));
        let sample = heading_anchors(
            "## Day-one cheat sheet\n```toml\n# not a heading\n```\n### A, b\n### A, b\n",
        );
        let expected: BTreeSet<String> = ["day-one-cheat-sheet", "a-b", "a-b-1"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(sample, expected);
    }

    #[test]
    fn unrecorded_note_on_an_unrecorded_lane_links_to_onboarding() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        write_unrecorded(&sandbox, "sandbox-buil-st");
        let task_dir = sandbox.join(".multiverse/tasks/20250101-builder-aaaaaa");
        fs::create_dir_all(&task_dir).unwrap();
        fs::write(task_dir.join("status"), "done\n").unwrap();
        let note = unrecorded_note("sandbox", &sweep_tasks(&sandbox)).expect("one unrecorded lane");
        assert!(
            note.starts_with("note: sandbox has 1 unrecorded outcome(s)"),
            "{note}"
        );
        assert!(
            note.ends_with(" \u{2014} see docs/ONBOARDING.md#unrecorded-and-stranded-lanes"),
            "{note}"
        );
        fs::remove_file(task_dir.join("status")).unwrap();
        assert_eq!(unrecorded_note("sandbox", &sweep_tasks(&sandbox)), None);
    }

    #[test]
    fn open_count_readers_report_unreadable_history() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().join("sandbox");
        let other = dir.path().join("other");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&other).unwrap();
        let log = root.join(".multiverse/routing.log");
        fs::create_dir_all(&log).unwrap();
        let config = two_project_config(&root, &other);
        assert_eq!(needs_live_open_counts(&config).unwrap_err().path, log);
        assert_eq!(project_open_agents(&config, &[]).unwrap_err().path, log);
    }

    #[test]
    fn needs_live_is_false_when_no_task_log_exists() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let other = dir.path().join("other");
        fs::create_dir_all(&sandbox).unwrap();
        fs::create_dir_all(&other).unwrap();
        let config = two_project_config(&sandbox, &other);
        assert!(!needs_live_open_counts(&config).unwrap());
    }

    #[test]
    fn needs_live_is_true_when_a_task_is_unrecorded() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let other = dir.path().join("other");
        fs::create_dir_all(&sandbox).unwrap();
        fs::create_dir_all(&other).unwrap();
        write_unrecorded(&sandbox, "sandbox-buil-st");
        let config = two_project_config(&sandbox, &other);
        assert!(needs_live_open_counts(&config).unwrap());
    }

    #[test]
    fn project_open_agents_attributes_a_named_live_agent_from_the_routing_log() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let other = dir.path().join("other");
        fs::create_dir_all(&sandbox).unwrap();
        fs::create_dir_all(&other).unwrap();
        write_unrecorded(&sandbox, "sandbox-buil-st");
        let config = two_project_config(&sandbox, &other);
        let agents = [LiveAgentRef {
            name: Some("sandbox-buil-st"),
            pane: None,
            cwd: None,
        }];
        let counts = project_open_agents(&config, &agents).unwrap();
        assert_eq!(counts.get("sandbox").copied(), Some(1));
        assert_eq!(counts.get("other").copied(), Some(0));
    }

    #[test]
    fn project_open_agents_ignores_a_live_name_absent_from_every_log() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let other = dir.path().join("other");
        fs::create_dir_all(&sandbox).unwrap();
        fs::create_dir_all(&other).unwrap();
        write_unrecorded(&sandbox, "sandbox-buil-st");
        let config = two_project_config(&sandbox, &other);
        let agents = [LiveAgentRef {
            name: Some("hand-renamed"),
            pane: None,
            cwd: Some(sandbox.to_str().unwrap()),
        }];
        let counts = project_open_agents(&config, &agents).unwrap();
        assert_eq!(counts.get("sandbox").copied(), Some(0));
    }

    #[test]
    fn project_open_agents_attributes_an_unnamed_agent_by_project_root_cwd() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let other = dir.path().join("other");
        fs::create_dir_all(&sandbox).unwrap();
        fs::create_dir_all(&other).unwrap();
        let config = two_project_config(&sandbox, &other);
        let cwd = sandbox.to_str().unwrap().to_string();
        let agents = [LiveAgentRef {
            name: None,
            pane: None,
            cwd: Some(&cwd),
        }];
        let counts = project_open_agents(&config, &agents).unwrap();
        assert_eq!(counts.get("sandbox").copied(), Some(1));
        assert_eq!(counts.get("other").copied(), Some(0));
    }

    /// Card `20261211-b-28f68b`: a named live pane whose history row has
    /// no `agent=` is attributed by `pane_id`, the same occupancy join
    /// dispatch uses. Revert check: restore `project_open_agents` to index
    /// only `task.agent` and this count is 0.
    #[test]
    fn project_open_agents_attributes_a_named_live_pane_from_a_pane_only_history_row() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let other = dir.path().join("other");
        fs::create_dir_all(&sandbox).unwrap();
        fs::create_dir_all(&other).unwrap();
        let state = sandbox.join(".multiverse");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\t\
             project=sandbox\trole=builder\taccount=seat\tpool=p\toutcome=chain-primary\t\
             reason=\tbranch=main\n\
             2020-01-01T00:05:00+00:00\tevent=started\ttask=20250101-builder-aaaaaa\t\
             pane=w1:p9\n",
        )
        .unwrap();
        let config = two_project_config(&sandbox, &other);
        let agents = [LiveAgentRef {
            name: Some("sandbox-buil-st"),
            pane: Some("w1:p9"),
            cwd: None,
        }];
        let counts = project_open_agents(&config, &agents).unwrap();
        assert_eq!(counts.get("sandbox").copied(), Some(1));
        assert_eq!(counts.get("other").copied(), Some(0));
    }

    #[test]
    fn clip_check_line_keeps_short_lines_and_ellipsis_long_ones() {
        assert_eq!(clip_check_line("short"), "short");
        let long = "x".repeat(120);
        let clipped = clip_check_line(&long);
        assert_eq!(clipped.chars().count(), CHECK_LINE_WIDTH);
        assert!(clipped.ends_with('…'));
    }

    #[test]
    fn check_chain_rows_marks_a_claude_seat_without_command_unresolved() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "[accounts.primary]\n\
             kind = \"claude\"\n\
             short = \"pr\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"claude:primary\"\n\n\
             [roles.scout]\n\
             [roles.scout.models]\n\
             claude = \"m\"\n\n\
             [projects.sandbox]\npath = '{}'\n\
             [projects.sandbox.chains]\n\
             scout = [\"primary\"]\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        let gauges = SeatGauges::default();
        let (rows, unresolved) = check_chain_rows(
            &config,
            Path::new("config.toml"),
            dir.path(),
            None,
            &gauges,
            &selector::HttpLocalLivenessProbe,
        );
        assert!(unresolved);
        assert!(
            rows.iter()
                .any(|row| row.contains("UNRESOLVED: ChainExhaustedError")),
            "{rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("sandbox/Scout:") && row.contains("primary")),
            "{rows:?}"
        );
    }

    #[test]
    fn check_chain_rows_marks_an_at_cap_seat_unresolved() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "[accounts.primary]\n\
             kind = \"codex\"\n\
             short = \"pr\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:primary\"\n\n\
             [roles.scout]\n\
             [roles.scout.models]\n\
             codex = \"m\"\n\n\
             [projects.sandbox]\npath = '{}'\n\
             [projects.sandbox.chains]\n\
             scout = [\"primary\"]\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        mv_engine::seatstate::set_cap(dir.path(), "primary", Some(1)).unwrap();
        let mut live = BTreeMap::new();
        live.insert("pr".to_string(), 1);
        let gauges = SeatGauges::default();
        let (rows, unresolved) = check_chain_rows(
            &config,
            Path::new("config.toml"),
            dir.path(),
            Some(&live),
            &gauges,
            &selector::HttpLocalLivenessProbe,
        );
        assert!(unresolved, "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| row.contains("UNRESOLVED: ChainExhaustedError")),
            "{rows:?}"
        );
    }

    /// Card `20261109-b-58959c`: an interactive-only Nexus seat at its own
    /// cap is exactly what `start` launches without hesitation (`start.rs`'s
    /// `seat_account` is picked by the `seat` pin or `account.interactive`
    /// alone, never by cap, breaker, `lent`, or `roles_allowed`), so `check` must not route
    /// it through the worker-dispatch selector and report a false
    /// `ChainExhaustedError`. This fails on main (`unresolved` is `true`
    /// there) and passes once Nexus resolves the way `start` resolves it.
    #[test]
    fn check_chain_rows_resolves_an_interactive_nexus_seat_despite_being_at_cap() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "[accounts.nexus-seat]\n\
             kind = \"claude\"\n\
             short = \"pc\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"claude:nexus-seat\"\n\
             command = \"claude-interactive\"\n\
             interactive = true\n\n\
             [projects.sandbox]\npath = '{}'\n\
             [projects.sandbox.chains]\n\
             nexus = [\"nexus-seat\"]\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        mv_engine::seatstate::set_cap(dir.path(), "nexus-seat", Some(1)).unwrap();
        let mut live = BTreeMap::new();
        live.insert("pc".to_string(), 1);
        let gauges = SeatGauges::default();
        let (rows, unresolved) = check_chain_rows(
            &config,
            Path::new("config.toml"),
            dir.path(),
            Some(&live),
            &gauges,
            &selector::HttpLocalLivenessProbe,
        );
        assert!(!unresolved, "{rows:?}");
        assert!(rows.is_empty(), "{rows:?}");
    }

    #[test]
    fn check_chain_rows_marks_nexus_unresolved_without_an_interactive_account() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "[accounts.primary]\n\
             kind = \"codex\"\n\
             short = \"pr\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:primary\"\n\n\
             [projects.sandbox]\npath = '{}'\n\
             [projects.sandbox.chains]\n\
             nexus = [\"primary\"]\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        let gauges = SeatGauges::default();
        let (rows, unresolved) = check_chain_rows(
            &config,
            Path::new("config.toml"),
            dir.path(),
            None,
            &gauges,
            &selector::HttpLocalLivenessProbe,
        );
        assert!(unresolved, "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| row.contains("UNRESOLVED: no account is marked interactive = true")),
            "{rows:?}"
        );
    }

    #[test]
    fn check_chain_rows_stays_quiet_when_a_capped_seat_is_under_cap() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "[accounts.primary]\n\
             kind = \"codex\"\n\
             short = \"pr\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:primary\"\n\n\
             [roles.scout]\n\
             [roles.scout.models]\n\
             codex = \"m\"\n\n\
             [projects.sandbox]\npath = '{}'\n\
             [projects.sandbox.chains]\n\
             scout = [\"primary\"]\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        mv_engine::seatstate::set_cap(dir.path(), "primary", Some(1)).unwrap();
        let mut live = BTreeMap::new();
        live.insert("pr".to_string(), 0);
        let gauges = SeatGauges::default();
        let (rows, unresolved) = check_chain_rows(
            &config,
            Path::new("config.toml"),
            dir.path(),
            Some(&live),
            &gauges,
            &selector::HttpLocalLivenessProbe,
        );
        assert!(!unresolved, "{rows:?}");
        assert!(
            rows.is_empty(),
            "primary-quiet chain should omit the row: {rows:?}"
        );
    }

    #[test]
    fn check_chain_rows_marks_a_quota_drained_seat_unresolved() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "dispatch_min_quota_percent = 20\n\
             [accounts.primary]\n\
             kind = \"codex\"\n\
             short = \"pr\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:primary\"\n\n\
             [roles.scout]\n\
             [roles.scout.models]\n\
             codex = \"m\"\n\n\
             [projects.sandbox]\npath = '{}'\n\
             [projects.sandbox.chains]\n\
             scout = [\"primary\"]\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        let mut gauges = SeatGauges::default();
        gauges.insert(
            "primary".to_string(),
            mv_state::gauge::GaugeEntry {
                percent_left: Some(5.0),
                ..Default::default()
            },
        );
        let (rows, unresolved) = check_chain_rows(
            &config,
            Path::new("config.toml"),
            dir.path(),
            None,
            &gauges,
            &selector::HttpLocalLivenessProbe,
        );
        assert!(unresolved, "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| row.contains("UNRESOLVED: ChainExhaustedError")),
            "{rows:?}"
        );
    }

    /// A scripted [`selector::LocalLivenessProbe`] — card `20261106-b-255666`
    /// tests never make a real GET, mirroring how `Scripted` stands in for
    /// Herdr elsewhere in this crate.
    struct FakeLocalProbe(Result<(), String>);

    impl selector::LocalLivenessProbe for FakeLocalProbe {
        fn probe(&self, _account_name: &str, _url: &str) -> Result<(), String> {
            self.0.clone()
        }
    }

    #[test]
    fn check_chain_rows_marks_a_dead_local_seat_unresolved() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "[accounts.primary]\n\
             kind = \"local\"\n\
             vendor = \"local\"\n\
             short = \"pr\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"local:primary\"\n\
             health_url = \"http://127.0.0.1:1234/v1/models\"\n\n\
             [roles.scout]\n\
             [roles.scout.models]\n\
             local = \"m\"\n\n\
             [projects.sandbox]\npath = '{}'\n\
             [projects.sandbox.chains]\n\
             scout = [\"primary\"]\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        let gauges = SeatGauges::default();
        let probe = FakeLocalProbe(Err(
            "local seat health check failed at http://127.0.0.1:1234/v1/models (timed out)"
                .to_string(),
        ));
        let (rows, unresolved) = check_chain_rows(
            &config,
            Path::new("config.toml"),
            dir.path(),
            None,
            &gauges,
            &probe,
        );
        assert!(unresolved, "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| row.contains("UNRESOLVED: ChainExhaustedError")),
            "{rows:?}"
        );
    }

    #[test]
    fn check_chain_rows_falls_back_past_a_dead_local_seat_to_a_live_one() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "[accounts.primary]\n\
             kind = \"local\"\n\
             vendor = \"local\"\n\
             short = \"pr\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"local:primary\"\n\
             health_url = \"http://127.0.0.1:1234/v1/models\"\n\n\
             [accounts.fallback]\n\
             kind = \"codex\"\n\
             short = \"fb\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:fallback\"\n\n\
             [roles.scout]\n\
             [roles.scout.models]\n\
             local = \"m\"\n\
             codex = \"m\"\n\n\
             [projects.sandbox]\npath = '{}'\n\
             [projects.sandbox.chains]\n\
             scout = [\"primary\", \"fallback\"]\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        let gauges = SeatGauges::default();
        let probe = FakeLocalProbe(Err(
            "local seat health check failed at http://127.0.0.1:1234/v1/models (timed out)"
                .to_string(),
        ));
        let (rows, unresolved) = check_chain_rows(
            &config,
            Path::new("config.toml"),
            dir.path(),
            None,
            &gauges,
            &probe,
        );
        assert!(!unresolved, "{rows:?}");
        assert!(
            rows.iter()
                .any(|row| row.contains("→ fallback (chain-fallback)")),
            "{rows:?}"
        );
    }

    #[test]
    fn check_chain_rows_stays_quiet_when_the_local_seat_is_actually_alive() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "[accounts.primary]\n\
             kind = \"local\"\n\
             vendor = \"local\"\n\
             short = \"pr\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"local:primary\"\n\
             health_url = \"http://127.0.0.1:1234/v1/models\"\n\n\
             [roles.scout]\n\
             [roles.scout.models]\n\
             local = \"m\"\n\n\
             [projects.sandbox]\npath = '{}'\n\
             [projects.sandbox.chains]\n\
             scout = [\"primary\"]\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        let gauges = SeatGauges::default();
        let probe = FakeLocalProbe(Ok(()));
        let (rows, unresolved) = check_chain_rows(
            &config,
            Path::new("config.toml"),
            dir.path(),
            None,
            &gauges,
            &probe,
        );
        assert!(!unresolved, "{rows:?}");
        assert!(rows.is_empty(), "{rows:?}");
    }

    // Unix only: `du` and `find` are Unix programs.
    #[cfg(unix)]
    #[test]
    fn tmp_scratch_warning_names_a_project_copy_above_the_threshold() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let tmpdir = dir.path().join("tmp dir");
        let private_tmp = dir.path().join("private");
        fs::create_dir_all(&sandbox).unwrap();
        fs::create_dir_all(&tmpdir).unwrap();
        fs::create_dir_all(&private_tmp).unwrap();
        for name in ["CHARTER.md", "README.md", "Cargo.toml", "src", "docs"] {
            let path = sandbox.join(name);
            if name.contains('.') {
                fs::write(&path, "marker\n").unwrap();
            } else {
                fs::create_dir(&path).unwrap();
            }
        }
        let leak = tmpdir.join("tmp.AAAAAA");
        fs::create_dir(&leak).unwrap();
        for name in ["CHARTER.md", "README.md", "Cargo.toml", "src", "docs"] {
            let path = leak.join(name);
            if name.contains('.') {
                fs::write(&path, "copy\n").unwrap();
            } else {
                fs::create_dir(&path).unwrap();
            }
        }
        let toml = format!(
            "[accounts.seat]\n\
             kind = \"codex\"\n\
             short = \"st\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"codex:t\"\n\n\
             [projects.sandbox]\npath = '{}'\n",
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        let message = tmp_scratch_warning_at(&config, Some(&tmpdir), Some(&private_tmp), 0)
            .expect("threshold 0 fires");
        assert!(message.contains("sandbox copies (1 of them)"), "{message}");
        assert!(message.contains("_ {} 'CHARTER.md' \\;"), "{message}");
        // Unquoted, the space would hand `find` two other folders to clear.
        assert!(
            message.contains(&format!(
                "find '{}' -mindepth 1 -maxdepth 1 -type d ",
                tmpdir.display()
            )),
            "{message}"
        );
    }

    #[test]
    fn scanner_available_resolves_a_bare_command_against_path() {
        // Read-only: never mutates the real `PATH`, so this is safe under
        // parallel test execution. `sh` is the one binary every POSIX host
        // this suite runs on is guaranteed to have (this crate's own fake
        // scanners/herdr scripts all shebang `#!/bin/sh`). Windows has `cmd`.
        assert!(scanner_available(if cfg!(windows) { "cmd" } else { "sh" }));
        assert!(!scanner_available(
            "mv-cli-test-definitely-not-a-real-binary-xyz"
        ));
    }

    #[test]
    fn scanner_available_checks_an_explicit_path_directly() {
        let dir = mv_core::test_support::private_tempdir();
        let present = dir
            .path()
            .join(format!("gitleaks{}", std::env::consts::EXE_SUFFIX));
        fs::write(&present, "#!/bin/sh\nexit 0\n").unwrap();
        assert!(scanner_available(present.to_str().unwrap()));
        let missing = dir.path().join("does-not-exist/gitleaks");
        assert!(!scanner_available(missing.to_str().unwrap()));
    }

    /// Serializes this file's own `MULTIVERSE_PMSET_BIN` mutation against
    /// every other test in the crate that mutates process-wide env vars,
    /// reusing `worktrees::herdr_env`'s lock rather than a second one —
    /// two independent locks guarding two different env vars would not
    /// stop a `HerdrEnvGuard` test and this one from interleaving their
    /// `std::env` calls on the same thread-shared process state.
    struct PmsetBinGuard {
        previous: Option<String>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl PmsetBinGuard {
        fn set(path: &Path) -> Self {
            let held = crate::commands::worktrees::herdr_env::lock();
            let previous = std::env::var("MULTIVERSE_PMSET_BIN").ok();
            std::env::set_var("MULTIVERSE_PMSET_BIN", path);
            Self {
                previous,
                _lock: held,
            }
        }
    }

    impl Drop for PmsetBinGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("MULTIVERSE_PMSET_BIN", value),
                None => std::env::remove_var("MULTIVERSE_PMSET_BIN"),
            }
        }
    }

    /// Card `20261115-b-2754cc`: fails on main, where a timed-out pmset
    /// probe is swallowed the same as "no warning" (`.ok()?` on the `run`
    /// result). A 2-second sleep against a 5ms budget forces the timeout
    /// branch regardless of host scheduling noise — the gap between them
    /// is large enough that no plausible load on this machine closes it —
    /// so this does not reproduce the flake by waiting on real load, the
    /// way the original report did.
    // Unix only: the slow program is a shell script.
    #[cfg(unix)]
    #[test]
    fn idle_sleep_warning_reports_unknown_instead_of_dropping_on_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let dir = mv_core::test_support::private_tempdir();
        let script = dir.path().join("fake-pmset-slow");
        fs::write(&script, "#!/bin/sh\nsleep 2\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let _guard = PmsetBinGuard::set(&script);

        let warning = idle_sleep_warning_with_timeout(Duration::from_millis(5))
            .expect("a timed-out probe must report unknown, not vanish");
        assert!(warning.contains("unknown"), "{warning}");
        assert!(!warning.contains("AC-power idle-sleep is"), "{warning}");
    }

    /// Card `20261115-b-c5917b`: `Timeout` was the only `run()` error
    /// `idle_sleep_warning_with_timeout` reported distinctly — every other
    /// variant (e.g. `MissingBinary`, which `spawn_with_busy_retry` also
    /// raises for a plain transient spawn failure, not just a genuinely
    /// absent binary) still hit the `Err(_) => None` catch-all and vanished
    /// the same way a timed-out probe used to. A host tight enough on
    /// spawnable processes to make `fork`/`posix_spawn` fail transiently
    /// hits exactly that path, which is what made
    /// `setup_and_records::check_reports_oversized_logs_docker_context_and_idle_sleep_without_writes`
    /// flake under load: nothing about that test's own probe sleeps, so
    /// only a non-`Timeout` spawn error could have dropped its "idle-sleep"
    /// text. A nonexistent binary path forces `MissingBinary` deterministically,
    /// without waiting on real host contention.
    #[test]
    fn idle_sleep_warning_reports_unknown_instead_of_dropping_on_a_non_timeout_probe_failure() {
        let missing = Path::new("/no/such/pmset-binary-c5917b");
        let _guard = PmsetBinGuard::set(missing);

        let warning = idle_sleep_warning_with_timeout(Duration::from_secs(2))
            .expect("a probe that fails to spawn must report unknown, not vanish");
        assert!(warning.contains("idle-sleep"), "{warning}");
        assert!(!warning.contains("AC-power idle-sleep is"), "{warning}");
    }

    #[test]
    fn check_notes_a_missing_required_gitleaks() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        fs::create_dir_all(&sandbox).unwrap();
        let toml = format!(
            "[secrets_scan]\n\
             gitleaks = '{}'\n\n\
             [projects.sandbox]\npath = '{}'\n",
            dir.path().join("no-such-gitleaks-binary").display(),
            sandbox.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        assert!(config.secrets_scan.required);
        assert!(!scanner_available(&config.secrets_scan.gitleaks));
    }

    #[test]
    fn hub_project_note_names_the_built_in_home_hub_only() {
        assert!(hub_project_note("multiverse").contains("built-in home hub"));
        assert!(hub_project_note("multiverse").contains("not a project you added"));
        assert_eq!(hub_project_note("sandbox"), "");
        assert_eq!(hub_project_note("webapp"), "");
    }

    /// Card `20261124-b-48c1ac`: a lookup closure that must not run —
    /// proof the cached answer was used instead.
    fn no_lookup() -> ReleaseLookup {
        panic!("the cache was fresh; the lookup must not run")
    }

    fn latest(tag: &str) -> ReleaseLookup {
        ReleaseLookup::Latest(Some(tag.to_string()))
    }

    const NOW: u64 = 1_800_000_000;

    #[test]
    fn a_newer_release_tag_warns_and_points_at_the_upgrade_docs() {
        let dir = mv_core::test_support::private_tempdir();
        let warning = newer_release_warning_at(dir.path(), "0.1.18", NOW, || latest("v0.1.19"))
            .expect("v0.1.19 is newer than 0.1.18");
        assert!(warning.starts_with("warning: "), "{warning}");
        assert!(warning.contains("v0.1.19"), "{warning}");
        assert!(warning.contains("0.1.18"), "{warning}");
        assert!(
            warning.ends_with("see docs/install.md#upgrade-to-the-latest-release"),
            "{warning}"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(RELEASE_CHECK_CACHE)).unwrap(),
            format!("{NOW}\tv0.1.19\n")
        );
    }

    /// Numeric, not lexical: `0.1.10` is newer than `0.1.9`, and a major
    /// or minor bump outranks any patch number.
    #[test]
    fn release_versions_compare_numerically() {
        for (tag, running) in [
            ("v0.1.10", "0.1.9"),
            ("v0.2.0", "0.1.99"),
            ("v1.0.0", "0.9.9"),
        ] {
            let dir = mv_core::test_support::private_tempdir();
            assert!(
                newer_release_warning_at(dir.path(), running, NOW, || latest(tag)).is_some(),
                "{tag} vs {running}"
            );
        }
    }

    /// Revert check: change `latest > running` in `newer_release_warning_at`
    /// to `>=` and this fails.
    #[test]
    fn the_same_release_tag_prints_nothing() {
        let dir = mv_core::test_support::private_tempdir();
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.18", NOW, || latest("v0.1.18")),
            None
        );
    }

    /// Revert check: change `latest > running` to `!=` (or drop the
    /// comparison and warn on any tag) and this fails.
    #[test]
    fn an_older_release_tag_prints_nothing() {
        let dir = mv_core::test_support::private_tempdir();
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.18", NOW, || latest("v0.1.17")),
            None
        );
        let dir = mv_core::test_support::private_tempdir();
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.10", NOW, || latest("v0.1.9")),
            None
        );
    }

    #[test]
    fn no_release_tag_or_an_unparsable_running_version_prints_nothing() {
        let dir = mv_core::test_support::private_tempdir();
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.18", NOW, || ReleaseLookup::Latest(None)),
            None
        );
        let dir = mv_core::test_support::private_tempdir();
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.18-dev", NOW, || latest("v0.1.19")),
            None
        );
    }

    /// Offline/error: no warning, and the failure is cached for its shorter
    /// TTL so an offline host does not pay the timeout on every run.
    #[test]
    fn an_unavailable_lookup_prints_nothing_and_is_cached_for_an_hour() {
        let dir = mv_core::test_support::private_tempdir();
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.18", NOW, || ReleaseLookup::Unavailable),
            None
        );
        assert_eq!(
            fs::read_to_string(dir.path().join(RELEASE_CHECK_CACHE)).unwrap(),
            format!("{NOW}\t?\n")
        );
        let within = NOW + RELEASE_CHECK_FAILED_TTL.as_secs() - 1;
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.18", within, no_lookup),
            None
        );
        let after = NOW + RELEASE_CHECK_FAILED_TTL.as_secs();
        assert!(
            newer_release_warning_at(dir.path(), "0.1.18", after, || latest("v0.1.19")).is_some()
        );
    }

    /// Cached: a fresh entry answers without a lookup (and still compares
    /// against the running version, so upgrading clears the warning); an
    /// expired, future-dated, or malformed one is looked up again.
    #[test]
    fn a_fresh_cached_tag_is_reused_without_a_lookup() {
        let dir = mv_core::test_support::private_tempdir();
        let cache = dir.path().join(RELEASE_CHECK_CACHE);
        fs::write(&cache, format!("{NOW}\tv0.1.19\n")).unwrap();
        let within = NOW + RELEASE_CHECK_TTL.as_secs() - 1;
        let warning = newer_release_warning_at(dir.path(), "0.1.18", within, no_lookup)
            .expect("the cached v0.1.19 is newer");
        assert!(warning.contains("v0.1.19"), "{warning}");
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.19", within, no_lookup),
            None
        );

        let after = NOW + RELEASE_CHECK_TTL.as_secs();
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.18", after, || latest("v0.1.18")),
            None,
            "an expired entry must be looked up again"
        );
        assert_eq!(
            fs::read_to_string(&cache).unwrap(),
            format!("{after}\tv0.1.18\n")
        );

        for stale in [
            format!("{}\tv0.1.19\n", NOW + 60),
            "garbage".to_string(),
            format!("{NOW}\tv0.1\n"),
        ] {
            fs::write(&cache, stale.as_bytes()).unwrap();
            assert_eq!(
                newer_release_warning_at(dir.path(), "0.1.18", NOW, || latest("v0.1.18")),
                None,
                "{stale:?} must not be trusted"
            );
        }

        fs::write(&cache, format!("{NOW}\t-\n")).unwrap();
        assert_eq!(
            newer_release_warning_at(dir.path(), "0.1.18", NOW, no_lookup),
            None
        );
    }

    /// A state directory that does not exist yet must not turn the
    /// warning into a failure; the cache write is simply skipped.
    #[test]
    fn a_missing_state_dir_still_warns_without_a_cache() {
        let dir = mv_core::test_support::private_tempdir();
        let missing = dir.path().join("not-created");
        assert!(newer_release_warning_at(&missing, "0.1.18", NOW, || latest("v0.1.19")).is_some());
        assert!(!missing.exists());
    }

    #[test]
    fn latest_release_tag_picks_the_highest_plain_release() {
        let output = "aaa\trefs/tags/v0.1.9\n\
                      bbb\trefs/tags/v0.1.17\n\
                      ccc\trefs/tags/v0.1.18-source\n\
                      ddd\trefs/tags/v0.2.0-rc1\n\
                      eee\trefs/tags/v0.1.16\n\
                      fff\trefs/tags/nightly\n";
        assert_eq!(latest_release_tag(output).as_deref(), Some("v0.1.17"));
        assert_eq!(latest_release_tag(""), None);
        assert_eq!(latest_release_tag("aaa\trefs/tags/v0.1.18-source\n"), None);
    }

    /// The real lookup path, against fakes only: a missing tool and a
    /// timeout both fail soft, and a working `git` stand-in's output is
    /// parsed. Never the network — `git` itself is not run.
    // Unix only: the `git` stand-ins are shell scripts.
    #[cfg(unix)]
    #[test]
    fn lookup_latest_release_fails_soft_and_parses_a_fake_git() {
        use std::os::unix::fs::PermissionsExt;
        let dir = mv_core::test_support::private_tempdir();
        let missing = dir.path().join("no-such-git");
        assert_eq!(
            lookup_latest_release(missing.to_str().unwrap(), Duration::from_secs(2)),
            ReleaseLookup::Unavailable
        );

        let slow = dir.path().join("fake-git-slow");
        fs::write(&slow, "#!/bin/sh\nsleep 2\n").unwrap();
        fs::set_permissions(&slow, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            lookup_latest_release(slow.to_str().unwrap(), Duration::from_millis(5)),
            ReleaseLookup::Unavailable
        );

        let failing = dir.path().join("fake-git-offline");
        fs::write(
            &failing,
            "#!/bin/sh\necho 'fatal: unable to access' >&2\nexit 128\n",
        )
        .unwrap();
        fs::set_permissions(&failing, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            lookup_latest_release(failing.to_str().unwrap(), Duration::from_secs(2)),
            ReleaseLookup::Unavailable
        );

        let fake = dir.path().join("fake-git");
        fs::write(
            &fake,
            "#!/bin/sh\nprintf 'aaa\\trefs/tags/v0.1.9\\nbbb\\trefs/tags/v0.1.17\\n'\n",
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            lookup_latest_release(fake.to_str().unwrap(), Duration::from_secs(2)),
            latest("v0.1.17")
        );
    }

    #[test]
    fn release_lookup_asks_this_repository_for_release_tags_without_prompting() {
        let argv = release_lookup_command("git").argv;
        assert_eq!(argv[0], "git");
        assert!(argv.contains(&"core.askPass=true".to_string()), "{argv:?}");
        assert!(argv.contains(&"ls-remote".to_string()), "{argv:?}");
        assert!(
            argv.contains(&format!("{}.git", env!("CARGO_PKG_REPOSITORY"))),
            "{argv:?}"
        );
        assert_eq!(argv.last().map(String::as_str), Some("v*"));
    }

    #[test]
    fn release_check_is_skipped_read_only_and_in_test_sandboxes() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        assert!(!release_check_skipped(env(&[])));
        assert!(release_check_skipped(env(&[("MULTIVERSE_READ_ONLY", "1")])));
        assert!(release_check_skipped(env(&[(
            "MULTIVERSE_ALLOW_TEMP_PROJECTS",
            "1"
        )])));
        assert!(!release_check_skipped(env(&[(
            "MULTIVERSE_READ_ONLY",
            "0"
        )])));
    }

    /// The warning's link must land on a real `docs/install.md` heading.
    #[test]
    fn the_upgrade_link_names_a_real_install_heading() {
        let path = manifest_dir::resolve(env!("CARGO_MANIFEST_DIR")).join("../../docs/install.md");
        let anchors = heading_anchors(&fs::read_to_string(&path).unwrap());
        let (file, anchor) = UPGRADE_DOCS.split_once('#').unwrap();
        assert_eq!(file, "docs/install.md");
        assert!(anchors.contains(anchor), "{anchor} not in {anchors:?}");
    }

    /// Backlog `20261206-b-b8f7f3`: `check_gauges` uses
    /// `accounts::read_seat_gauge` so an `antigravity` seat with a configured
    /// `[accounts.<name>.usage]` provider keeps its stored provider gauge
    /// rather than letting `antigravity_gauge` overwrite or remove it.
    #[test]
    fn check_gauges_matches_read_seat_gauge_for_antigravity_provider_seat() {
        let dir = mv_core::test_support::private_tempdir();
        let state_dir = dir.path();
        let now = mv_core::time::now_utc();
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(2));
        let observed = mv_core::time::format_seconds_utc(now);

        let toml = r#"
[accounts.ag]
kind = "antigravity"
short = "ag"
config_dir_var = "ANTIGRAVITY_HOME"
config_dir = "/tmp"
pool = "antigravity:main"

[accounts.ag.usage]
kind = "command"
argv = ["/nonexistent-sentinel-must-not-run"]

[accounts.ag.usage.map]
pct_left = "/left"
scale = "percent"
"#;
        let config = load_config_str(toml, Path::new("config.toml")).unwrap();
        let account = &config.accounts["ag"];

        let mut stored = mv_state::gauge::GaugeMap::new();
        stored.insert(
            "antigravity:main".to_string(),
            mv_state::gauge::GaugeEntry {
                vendor: Some("antigravity".to_string()),
                percent_left: Some(5.0),
                observed_at: Some(observed),
                resets_at: Some(reset.clone()),
                window_minutes: Some(300),
                ..Default::default()
            },
        );

        // Case 1: no builtin antigravity.json — old code removed the pool entry!
        let from_check = check_gauges(&config, state_dir, &stored, now);
        let from_accounts =
            super::super::accounts::read_seat_gauge(account, state_dir, &stored, now).display;
        assert_eq!(from_check.get("ag"), from_accounts.as_ref());
        assert_eq!(from_check.get("ag").and_then(|e| e.percent_left), Some(5.0));

        // Case 2: conflicting fresh builtin antigravity.json (90% left) —
        // provider seat must still read the stored 5% gauge, matching accounts.
        let ag_path = state_dir.join(mv_engine::usage::ANTIGRAVITY_USAGE_RELATIVE);
        fs::create_dir_all(ag_path.parent().unwrap()).unwrap();
        fs::write(
            &ag_path,
            format!(r#"{{"models":[{{"left_pct":90,"reset_utc":"{reset}"}}]}}"#),
        )
        .unwrap();
        let from_check_with_file = check_gauges(&config, state_dir, &stored, now);
        let from_accounts_with_file =
            super::super::accounts::read_seat_gauge(account, state_dir, &stored, now).display;
        assert_eq!(
            from_check_with_file.get("ag"),
            from_accounts_with_file.as_ref()
        );
        assert_eq!(
            from_check_with_file.get("ag").and_then(|e| e.percent_left),
            Some(5.0)
        );
    }

    /// Backlog `20261206-b-485d35` (Critic `20261206-critic-f36f6f` F1):
    /// two accounts sharing one pool (one with a configured command provider
    /// reading a stored fresh 5% gauge, one builtin reading 90%) keep
    /// independent per-seat views in both name orders so neither overwrites
    /// the other in `check_gauges` or `check_chain_rows`.
    #[test]
    fn check_gauges_and_chain_rows_keep_per_seat_views_on_shared_pool_in_both_orders() {
        let now = mv_core::time::now_utc();
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(2));
        let observed = mv_core::time::format_seconds_utc(now);

        for (provider_name, builtin_name) in [("ag_a", "ag_z"), ("ag_z", "ag_a")] {
            let dir = mv_core::test_support::private_tempdir();
            let state_dir = dir.path();
            let sandbox = dir.path().join("sandbox");
            fs::create_dir_all(&sandbox).unwrap();

            let toml = format!(
                "dispatch_min_quota_percent = 20\n\n\
                 [accounts.{provider_name}]\n\
                 kind = \"antigravity\"\n\
                 short = \"ap\"\n\
                 config_dir_var = \"ANTIGRAVITY_HOME\"\n\
                 config_dir = \"/tmp\"\n\
                 pool = \"antigravity:main\"\n\n\
                 [accounts.{provider_name}.usage]\n\
                 kind = \"command\"\n\
                 argv = [\"/nonexistent-sentinel-must-not-run\"]\n\n\
                 [accounts.{provider_name}.usage.map]\n\
                 pct_left = \"/left\"\n\
                 scale = \"percent\"\n\n\
                 [accounts.{builtin_name}]\n\
                 kind = \"antigravity\"\n\
                 short = \"ab\"\n\
                 config_dir_var = \"ANTIGRAVITY_HOME\"\n\
                 config_dir = \"/tmp\"\n\
                 pool = \"antigravity:main\"\n\n\
                 [projects.sandbox]\n\
                 path = {:?}\n\n\
                 [projects.sandbox.chains]\n\
                 scout = [{provider_name:?}]\n\
                 builder = [{builtin_name:?}]\n",
                sandbox.to_str().unwrap(),
            );
            let config = load_config_str(&toml, Path::new("config.toml")).unwrap();

            let mut stored = mv_state::gauge::GaugeMap::new();
            stored.insert(
                "antigravity:main".to_string(),
                mv_state::gauge::GaugeEntry {
                    vendor: Some("antigravity".to_string()),
                    percent_left: Some(5.0),
                    observed_at: Some(observed.clone()),
                    resets_at: Some(reset.clone()),
                    window_minutes: Some(300),
                    ..Default::default()
                },
            );
            let ag_path = state_dir.join(mv_engine::usage::ANTIGRAVITY_USAGE_RELATIVE);
            fs::create_dir_all(ag_path.parent().unwrap()).unwrap();
            fs::write(
                &ag_path,
                format!(r#"{{"models":[{{"left_pct":90,"reset_utc":"{reset}"}}]}}"#),
            )
            .unwrap();

            let seat_gauges = check_gauges(&config, state_dir, &stored, now);
            assert_eq!(
                seat_gauges.get(provider_name).and_then(|e| e.percent_left),
                Some(5.0),
                "provider seat {provider_name} must keep its 5% reading when builtin is {builtin_name}"
            );
            assert_eq!(
                seat_gauges.get(builtin_name).and_then(|e| e.percent_left),
                Some(90.0),
                "builtin seat {builtin_name} must keep its 90% reading when provider is {provider_name}"
            );

            let (rows, unresolved) = check_chain_rows(
                &config,
                Path::new("config.toml"),
                state_dir,
                None,
                &seat_gauges,
                &selector::HttpLocalLivenessProbe,
            );
            assert!(
                unresolved,
                "provider-only scout chain must be unresolved ({provider_name}/{builtin_name}): {rows:?}"
            );
            assert!(
                rows.iter().any(|row| {
                    row.contains("sandbox/Scout:")
                        && row.contains("UNRESOLVED: ChainExhaustedError")
                }),
                "scout chain must be unresolved ({provider_name}/{builtin_name}): {rows:?}"
            );
            assert!(
                !rows.iter().any(|row| row.contains("sandbox/Builder:")),
                "builtin-only builder chain must stay resolved ({provider_name}/{builtin_name}): {rows:?}"
            );
        }
    }

    fn named(name: &str) -> LiveAgentRef<'_> {
        LiveAgentRef {
            name: Some(name),
            pane: None,
            cwd: None,
        }
    }

    /// Same `demo` / `demo-nexu-cx` fixture as the board and workers
    /// surface tests for card `20261207-b-245feb` item (a).
    #[test]
    fn live_nexus_projects_marks_demo_the_same_way_as_board_and_workers() {
        let config = load_config_str(
            "\
[accounts.seat]
kind = \"codex\"
short = \"cx\"
config_dir_var = \"CODEX_HOME\"
config_dir = \"/tmp\"
pool = \"codex:t\"
interactive = true

[projects.demo]
path = \"/tmp\"
autostart = false
",
            Path::new("config.toml"),
        )
        .unwrap();
        let live = live_nexus_projects(&config, &[named("demo-nexu-cx")]);
        assert!(
            live.contains("demo"),
            "live nexu pane must list demo: {live:?}"
        );

        let idle = live_nexus_projects(&config, &[]);
        assert!(
            idle.is_empty(),
            "no live pane must leave demo out: {idle:?}"
        );
    }
}
