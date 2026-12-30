//! Per-seat state read/write path, backed by
//! [`mv_state::seatstate_store`]. `cap`/`lend`/`prefer` are all wired
//! here (`accounts limit`/`accounts lend`/`accounts prefer`).
//!
//! Missing seats retain uncapped/lent/not-preferred defaults. Existing
//! unreadable or invalid stores refuse admission, deliberately stricter than
//! Python so damaged bytes cannot remove capacity or lending controls.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use mv_config::load::{Account, Config, SeatProvider};
use mv_config::roles::Role;
use mv_herdr::listing::{parse_herdr_listing, HerdrListing, HerdrRecord, NeedsCwd};
use mv_state::breaker_store::StoreError;
use mv_state::seatstate_store::{self, SeatEntry};

/// Missing `lend` reads as **lent** (`true`) — a store that
/// doesn't mention a seat at all must not block it.
pub fn is_lent(config_dir: &Path, seat: &str) -> Result<bool, StoreError> {
    Ok(entry(config_dir, seat)?.lend.unwrap_or(true))
}

/// `None` means uncapped (fail-open toward availability). A stored `cap`
/// of `0` is treated the same as uncapped — `seatstate.py`'s `set_cap`
/// rejects `cap<1` at the write side, so a `0` on disk can only be a
/// hand-edit, and the read side's job is to stay available, not enforce
/// the write-side invariant.
pub fn get_cap(config_dir: &Path, seat: &str) -> Result<Option<u32>, StoreError> {
    Ok(entry(config_dir, seat)?.cap.filter(|&cap| cap >= 1))
}

/// Missing `prefer` reads as **not preferred**.
pub fn is_preferred(config_dir: &Path, seat: &str) -> Result<bool, StoreError> {
    Ok(entry(config_dir, seat)?.prefer.unwrap_or(false))
}

fn entry(config_dir: &Path, seat: &str) -> Result<SeatEntry, StoreError> {
    Ok(seatstate_store::load(config_dir)?
        .remove(seat)
        .unwrap_or_default())
}

/// `accounts limit <seat> <cap>` / `accounts limit <seat> --off`'s write
/// path. `cap: None` clears the limit (fail-open toward availability, same
/// posture as the read side); `Some(0)` is rejected rather than stored as a
/// no-op uncapped entry, matching `seatstate.py`'s `set_cap`, which never
/// lets a caller write the cap-vs-uncapped distinction ambiguously.
#[derive(Debug, thiserror::Error)]
pub enum SetCapError {
    /// The requested cap was below 1 — `seatstate.py`'s own floor for a
    /// stored cap, kept so the uncapped/capped distinction on disk is
    /// never ambiguous.
    #[error("seat capacity must be at least 1, got {0}")]
    InvalidCap(u32),
    /// The seatstate store could not be read or written.
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// `accounts limit <seat> <cap>` / `accounts limit <seat> --off`'s entry
/// point: validates `cap` (see [`SetCapError::InvalidCap`]) before handing
/// off to the locked write.
pub fn set_cap(config_dir: &Path, seat: &str, cap: Option<u32>) -> Result<(), SetCapError> {
    if let Some(cap) = cap {
        if cap < 1 {
            return Err(SetCapError::InvalidCap(cap));
        }
    }
    seatstate_store::with_locked(config_dir, |map| {
        map.entry(seat.to_owned()).or_default().cap = cap;
        seatstate_store::prune_if_empty(map, seat);
    })?;
    Ok(())
}

/// `accounts lend <seat> on|off`'s write path — a human's own toggle, kept
/// outside config so it needs no edit/reload.
pub fn set_lend(config_dir: &Path, seat: &str, lend: bool) -> Result<(), StoreError> {
    seatstate_store::with_locked(config_dir, |map| {
        map.entry(seat.to_owned()).or_default().lend = Some(lend);
    })?;
    Ok(())
}

/// `accounts prefer <seat> on|off`'s write path — mirrors [`set_lend`]:
/// a human's own toggle, kept outside config so it needs no edit/reload.
pub fn set_prefer(config_dir: &Path, seat: &str, prefer: bool) -> Result<(), StoreError> {
    seatstate_store::with_locked(config_dir, |map| {
        map.entry(seat.to_owned()).or_default().prefer = Some(prefer);
    })?;
    Ok(())
}

/// Cap occupancy shared by accounts, dispatch, council, check and board.
/// Only the newest routed task for each agent (or pane-only key) counts.
/// Working/blocked workers count; unrecorded workers also count during
/// their account's startup grace, even before Herdr lists them. Idle/done
/// workers outside grace, Nexus roles and hand-started panes do not count.
/// Keys are account shorts; recorded account attribution wins, with a
/// short-name fallback for renamed accounts. Malformed listings are unknown.
pub fn cap_counts_from_payload(
    config: &Config,
    payload: &serde_json::Value,
    now: time::OffsetDateTime,
) -> Option<HashMap<String, u32>> {
    match cap_counts_from_payload_checked(config, payload, now) {
        Ok(counts) => counts,
        Err(error) => {
            eprintln!("warning: {error}");
            None
        }
    }
}

/// Admission version of [`cap_counts_from_payload`]: unknown history is an
/// error, while an unavailable live listing remains an unknown count.
pub fn cap_counts_from_payload_checked(
    config: &Config,
    payload: &serde_json::Value,
    now: time::OffsetDateTime,
) -> Result<Option<HashMap<String, u32>>, mv_state::log::HistoryUnreadable> {
    let latest = latest_cap_tasks(config)?;
    let Ok(agents) =
        parse_herdr_listing(&payload.to_string(), HerdrListing::Agents, NeedsCwd::Never)
    else {
        return Ok(None);
    };
    let statuses = agent_status_by_name(&agents);
    let mut counts = working_cap_counts(&statuses, &latest, config);
    for (short, count) in startup_cap_counts(config, &statuses, &latest, now) {
        *counts.entry(short).or_default() += count;
    }
    Ok(Some(counts))
}

/// Cap status used by the accounts display and selector refusal text.
/// A count above the cap does not establish how that state arose.
pub fn cap_status(open: u32, cap: u32) -> String {
    if open > cap {
        format!("{open} counted, cap {cap} (cap is below current count; new dispatch refused)")
    } else {
        format!("at cap: {open}/{cap} open agents")
    }
}

fn is_open_agent_status(status: &str) -> bool {
    matches!(status, "working" | "blocked")
}

fn agent_status_by_name(agents: &[HerdrRecord]) -> HashMap<String, String> {
    let mut statuses = HashMap::new();
    for agent in agents {
        let Some(status) = agent.agent_status.as_deref() else {
            continue;
        };
        if let Some(name) = agent.name.as_deref().filter(|name| !name.is_empty()) {
            statuses.insert(name.to_string(), status.to_string());
        }
        // Pane-only history rows look this map up by `task.pane` when
        // `task.agent` is None (`live_status_for_task`).
        if !agent.pane_id.is_empty() {
            statuses.insert(agent.pane_id.clone(), status.to_string());
        }
    }
    statuses
}

/// Newest routing-log task per occupancy key across configured projects.
pub fn latest_cap_tasks(
    config: &Config,
) -> Result<HashMap<String, mv_state::tasks::SweepTask>, mv_state::log::HistoryUnreadable> {
    let mut latest: HashMap<String, mv_state::tasks::SweepTask> = HashMap::new();
    for project in config.projects.values() {
        let Some(raw) = project.path.value() else {
            continue;
        };
        let root =
            std::fs::canonicalize(raw).map_err(|error| mv_state::log::HistoryUnreadable {
                path: std::path::PathBuf::from(raw),
                reason: format!(
                    "project {:?}: cannot resolve project path: {error}",
                    project.name
                ),
            })?;
        let mut tasks = mv_state::tasks::sweep_tasks_checked(&root).map_err(|mut error| {
            error.reason = format!("project {:?}: {}", project.name, error.reason);
            error
        })?;
        tasks.sort_by_key(|task| task.dispatch_ordinal);
        for task in tasks {
            if let Some(key) = occupancy_join_key(&task) {
                latest.insert(key.to_string(), task);
            }
        }
    }
    Ok(latest)
}

fn strip_instance_suffix<'a>(parts: &'a [&'a str]) -> &'a [&'a str] {
    if parts.len() > 1
        && parts
            .last()
            .is_some_and(|last| !last.is_empty() && last.chars().all(|c| c.is_ascii_digit()))
    {
        &parts[..parts.len() - 1]
    } else {
        parts
    }
}

/// Python `accounts.py:784-804`: today's config account for a routing-log
/// task. Prefer `task.account` when that name still exists; if the seat
/// was renamed (or the recorded name was removed), recover it from the
/// agent name's trailing short via `account_by_short`. A name that is not
/// a configured short, or an agent name too short to parse as
/// `<slug>-<role>-<seat>`, contributes nothing — the fallback is a lookup,
/// not a guess from a trailing segment that happens to match.
pub fn resolve_task_account<'a>(
    task: &mv_state::tasks::SweepTask,
    config: &'a Config,
) -> Option<&'a Account> {
    if let Some(name) = task.account.as_deref() {
        if let Some(account) = config.accounts.get(name) {
            return Some(account);
        }
    }
    let agent = task.agent.as_deref()?;
    let parts: Vec<&str> = agent.split('-').collect();
    let parts = strip_instance_suffix(&parts);
    if parts.len() < 3 {
        return None;
    }
    let short = parts[parts.len() - 1];
    if short.is_empty() {
        return None;
    }
    config
        .accounts
        .values()
        .find(|account| !account.short.is_empty() && account.short == short)
}

/// Routed working/blocked workers, excluding startup grace.
pub fn working_cap_counts(
    statuses: &HashMap<String, String>,
    latest: &HashMap<String, mv_state::tasks::SweepTask>,
    config: &Config,
) -> HashMap<String, u32> {
    let mut counts = HashMap::new();
    for task in latest.values() {
        let Some(status) = live_status_for_task(task, statuses) else {
            continue;
        };
        if !is_open_agent_status(status) {
            continue;
        }
        if is_nexus_role(&task.role) {
            continue;
        }
        let Some(account) = resolve_task_account(task, config) else {
            continue;
        };
        *counts.entry(account.short.clone()).or_insert(0) += 1;
    }
    counts
}

/// Additional unrecorded workers protected by startup grace.
pub fn startup_cap_counts(
    config: &Config,
    statuses: &HashMap<String, String>,
    latest: &HashMap<String, mv_state::tasks::SweepTask>,
    now: time::OffsetDateTime,
) -> HashMap<String, u32> {
    let mut counts = HashMap::new();
    for task in latest.values() {
        if task.recorded {
            continue;
        }
        if is_nexus_role(&task.role) {
            continue;
        }
        let Some(account) = resolve_task_account(task, config) else {
            continue;
        };
        let already_open = live_status_for_task(task, statuses).is_some_and(is_open_agent_status);
        if already_open {
            continue;
        }
        let grace = time::Duration::seconds(account.startup_grace_seconds.unwrap_or(600).into());
        let started_open = match task.started_at {
            Some(started_at) => now - started_at <= grace,
            None => task
                .dispatched_at
                .is_some_and(|dispatched_at| now - dispatched_at <= grace),
        };
        if started_open {
            *counts.entry(account.short.clone()).or_insert(0) += 1;
        }
    }
    counts
}

fn live_status_for_task<'a>(
    task: &mv_state::tasks::SweepTask,
    statuses: &'a HashMap<String, String>,
) -> Option<&'a str> {
    if let Some(agent) = task.agent.as_deref().filter(|name| !name.is_empty()) {
        return statuses.get(agent).map(String::as_str);
    }
    task.pane
        .as_deref()
        .filter(|pane| !pane.is_empty())
        .and_then(|pane| statuses.get(pane))
        .map(String::as_str)
}

/// Count all open sessions, including idle/done ones. Unknown or malformed
/// listing data stays unknown rather than becoming a fabricated zero.
pub fn open_count_from_payload(payload: &serde_json::Value, short: &str) -> Option<u32> {
    let agents = payload.get("result")?.get("agents")?.as_array()?;
    let mut count = 0;
    for agent in agents {
        let name = agent.get("name")?.as_str()?;
        let base = name
            .rsplit_once('-')
            .filter(|(_, suffix)| suffix.parse::<u32>().is_ok())
            .map_or(name, |(base, _)| base);
        if name.ends_with(&format!("-{short}")) || base.ends_with(&format!("-{short}")) {
            count += 1;
        }
    }
    Some(count)
}

/// Count every live agent matching `short`, including idle/done and Nexus
/// panes. Herdr errors fail open to an unknown count. Kept with this
/// `&str -> Option<u32>` signature so existing fn-pointer call sites stay
/// valid; `seat show` uses [`live_seat_open_counts`] (card
/// `20261115-b-4ded07`).
pub fn live_open_count(short: &str) -> Option<u32> {
    let result = mv_herdr::run::run(
        &mv_herdr::argv::agent_list(),
        Some(std::time::Duration::from_secs_f64(
            mv_herdr::argv::LISTING_TIMEOUT_SECONDS,
        )),
    )
    .ok()?;
    if !result.ok() {
        return None;
    }
    open_count_from_payload(result.payload.as_ref()?, short)
}

/// Whether a routing-log `role=` field (current or retired config key)
/// names Nexus — mirrors `commands::dispatch`'s own `is_nexus_role`, so a
/// busy Nexus pane is identified the same way on every surface that reads
/// a seat's open count (card `20261115-b-234610`).
pub fn is_nexus_role(role: &str) -> bool {
    Role::from_any_config_key(role).is_ok_and(|role| role == Role::Nexus)
}

/// Occupancy join key for a routing-log task: agent name when present and
/// non-empty, otherwise pane id. Same order `commands::dispatch`'s
/// `occupancy_join_key` uses; mv-engine cannot call that helper, so this
/// crate keeps a local copy (card `20261211-b-28f68b`).
fn occupancy_join_key(task: &mv_state::tasks::SweepTask) -> Option<&str> {
    task.agent
        .as_deref()
        .filter(|name| !name.is_empty())
        .or_else(|| task.pane.as_deref().filter(|pane| !pane.is_empty()))
}

/// Every occupancy join key whose *newest* routing-log dispatch, across the
/// given project roots, is Nexus-role — the same per-key dedup
/// `commands::dispatch`'s `latest_tasks_by_agent` applies (a name is
/// reissued once its previous occupant is no longer live, so an older
/// dispatch under the same name must never outvote a newer one). A
/// pane-only Nexus (`task.agent` missing) is keyed by `task.pane` so
/// [`seat_open_counts_from_payload`] can still exclude it from worker
/// splits (card `20261211-b-28f68b`). Used by informational pane reports;
/// worker cap consumers use [`cap_counts_from_payload`].
pub fn nexus_agent_names(project_roots: &[PathBuf]) -> HashSet<String> {
    nexus_agent_names_with_notes(project_roots, |note| eprintln!("{note}"))
}

fn nexus_agent_names_with_notes(
    project_roots: &[PathBuf],
    mut note: impl FnMut(&str),
) -> HashSet<String> {
    let mut latest: HashMap<String, (u64, bool)> = HashMap::new();
    for root in project_roots {
        let mut tasks = match mv_state::tasks::sweep_tasks_checked(root) {
            Ok(tasks) => tasks,
            Err(error) => {
                note(&format!("warning: {error}"));
                continue;
            }
        };
        tasks.sort_by_key(|task| task.dispatch_ordinal);
        for task in tasks {
            let Some(key) = occupancy_join_key(&task) else {
                continue;
            };
            latest.insert(
                key.to_string(),
                (task.dispatch_ordinal, is_nexus_role(&task.role)),
            );
        }
    }
    latest
        .into_iter()
        .filter(|(_, (_, nexus))| *nexus)
        .map(|(name, _)| name)
        .collect()
}

/// Informational pane occupancy, including idle/done sessions, split by role.
/// Cap consumers must use [`cap_counts_from_payload`] instead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SeatOpenCounts {
    pub workers: u32,
    pub nexus: u32,
}

/// Role-aware sibling of [`open_count_from_payload`]: same trailing
/// `-<short>` name match, but a matched name *or pane id* present in
/// `nexus_agents` ([`nexus_agent_names`]) counts toward `nexus` rather
/// than `workers`, including a pane-only Nexus keyed by `pane_id`.
/// These are informational pane counts, including idle/done sessions;
/// use [`cap_counts_from_payload`] for worker cap occupancy.
pub fn seat_open_counts_from_payload(
    payload: &serde_json::Value,
    short: &str,
    nexus_agents: &HashSet<String>,
) -> Option<SeatOpenCounts> {
    let agents = payload.get("result")?.get("agents")?.as_array()?;
    let mut counts = SeatOpenCounts::default();
    for agent in agents {
        let name = agent.get("name")?.as_str()?;
        let base = name
            .rsplit_once('-')
            .filter(|(_, suffix)| suffix.parse::<u32>().is_ok())
            .map_or(name, |(base, _)| base);
        if name.ends_with(&format!("-{short}")) || base.ends_with(&format!("-{short}")) {
            let pane = agent
                .get("pane_id")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            if nexus_agents.contains(name) || (!pane.is_empty() && nexus_agents.contains(pane)) {
                counts.nexus += 1;
            } else {
                counts.workers += 1;
            }
        }
    }
    Some(counts)
}

/// Role-aware sibling of [`live_open_count`]: one Herdr probe per call,
/// split by [`seat_open_counts_from_payload`]. Herdr errors fail open to an
/// unknown count, same as [`live_open_count`]. `seat show` reports
/// [`SeatOpenCounts::workers`] (card `20261115-b-4ded07`). This path stays
/// one-shot (Python-parity `seat-show.json` scripts one `agent list`); a
/// missing `agents` array stays unknown, never an empty roster. Dispatch
/// and `accounts` retry through `mv_herdr::run::list_agents`.
pub fn live_seat_open_counts(
    short: &str,
    nexus_agents: &HashSet<String>,
) -> Option<SeatOpenCounts> {
    let result = mv_herdr::run::run(
        &mv_herdr::argv::agent_list(),
        Some(std::time::Duration::from_secs_f64(
            mv_herdr::argv::LISTING_TIMEOUT_SECONDS,
        )),
    )
    .ok()?;
    if !result.ok() {
        return None;
    }
    seat_open_counts_from_payload(result.payload.as_ref()?, short, nexus_agents)
}

/// JSON values are individually escaped before joining with the historical
/// report's separators, preserving quotes and punctuation inside names.
pub fn show_json(
    seat: &str,
    kind: &str,
    model: Option<&str>,
    provider: Option<&SeatProvider>,
    cap: Option<u32>,
    open: Option<u32>,
) -> String {
    let value = serde_json::json!({
        "auth_env_key": provider.and_then(|p| p.auth_env_key.as_deref()),
        "base_url": provider.and_then(|p| p.base_url.as_deref()),
        "cap": cap, "kind": kind, "model": model, "open": open,
        "provider": provider.map(|p| p.name.as_str()), "seat": seat,
    });
    let fields = value
        .as_object()
        .expect("report is an object")
        .iter()
        .map(|(key, value)| {
            format!(
                "{}: {value}",
                serde_json::to_string(key).expect("key serializes")
            )
        })
        .collect::<Vec<_>>();
    format!("{{{}}}", fields.join(", "))
}

/// Human block used by `seat show`, matching the historical CLI wording.
pub fn show_human(
    seat: &str,
    kind: &str,
    model: Option<&str>,
    provider: Option<&SeatProvider>,
    cap: Option<u32>,
    open: Option<u32>,
) -> String {
    let model = model
        .filter(|model| !model.is_empty())
        .unwrap_or("(none — this seat takes its model from the role)");
    let mut lines = vec![
        format!("seat: {seat}"),
        format!("kind: {kind}"),
        format!("model: {model}"),
    ];
    if let Some(provider) = provider {
        lines.push(format!("provider: {}", provider.name));
        lines.push(format!(
            "base_url: {}",
            provider
                .base_url
                .as_deref()
                .filter(|url| !url.is_empty())
                .unwrap_or("(not set)")
        ));
        lines.push(format!(
            "auth: {}",
            provider
                .auth_env_key
                .as_deref()
                .filter(|key| !key.is_empty())
                .unwrap_or("none")
        ));
    }
    lines.push(format!(
        "cap: {}",
        cap.map_or_else(|| "none (uncapped)".to_owned(), |cap| cap.to_string())
    ));
    lines.push(match (open, cap) {
        (None, _) => "open: ? (Herdr unreachable)".to_owned(),
        (Some(open), Some(cap)) => format!("open: {open}/{cap}"),
        (Some(open), None) => format!("open: {open}"),
    });
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_state::seatstate_store::SeatMap;
    #[cfg(unix)]
    use std::sync::Mutex;

    /// Serializes this module's own `HERDR_BIN_PATH` mutations. No other
    /// test in this crate's test binary sets that env var directly (the
    /// rest only re-export it inside a child wrapper script), so a lock
    /// local to this module is enough — unlike `mv-cli`, which shares one
    /// crate-wide lock across every test module that touches it.
    #[cfg(unix)]
    static HERDR_BIN_PATH_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(unix)]
    fn unique_suffix() -> u128 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        (nanos << 32) | u128::from(count)
    }

    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    fn fake_herdr_script(body: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "mv-engine-seatstate-test-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        crate::usage::test_scripts::write_script(&path, format!("#!/bin/sh\n{body}\n"), 0o755);
        path
    }

    /// Card: `live_open_count`/`live_seat_open_counts` used to pass `None`
    /// for the timeout, inheriting `run()`'s 30s Herdr default for what is
    /// normally a millisecond-scale listing call. A hung Herdr socket
    /// reached this way blocked `accounts`/`board`/`seat show` for up to
    /// 30s before failing open. Both functions now pass an explicit
    /// [`mv_herdr::argv::LISTING_TIMEOUT_SECONDS`] (10s, matching
    /// `dispatch.rs`'s `live_agent_statuses`); this proves that bound is
    /// really applied for one of the two (`live_seat_open_counts` is the
    /// identical one-line fix against the same `agent_list()` call, not
    /// separately proven here). A fake Herdr that sleeps 25s — longer than
    /// the 10s bound, shorter than a reverted fix's full 30s default —
    /// then lists one agent on this seat. Card `20261123-b-c2b3f1`: the
    /// proof is the answer, not the elapsed time (a loaded host can stretch
    /// either): the 10s bound kills the fake before it answers, so the
    /// count is unknown (`None`); a reverted fix waits it out and counts
    /// the agent (`Some(1)`).
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn live_open_count_times_out_well_before_the_30s_default() {
        let _lock = HERDR_BIN_PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let previous = std::env::var("HERDR_BIN_PATH").ok();
        let script = fake_herdr_script(
            "sleep 25\nprintf '%s' '{\"result\": {\"agents\": [{\"name\": \"w-probe-seat\"}]}}'",
        );
        std::env::set_var("HERDR_BIN_PATH", &script);

        let result = live_open_count("probe-seat");

        std::fs::remove_file(&script).ok();
        match previous {
            Some(value) => std::env::set_var("HERDR_BIN_PATH", value),
            None => std::env::remove_var("HERDR_BIN_PATH"),
        }

        assert_eq!(
            result, None,
            "the listing call must give up at its 10s bound, before the fake answers at 25s \
             (a count here means it waited toward the 30s default)"
        );
    }

    #[cfg(unix)]
    struct EnvVarGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    #[cfg(unix)]
    impl EnvVarGuard {
        fn set(entries: &[(&'static str, Option<&str>)]) -> Self {
            let mut saved = Vec::with_capacity(entries.len());
            for &(key, value) in entries {
                saved.push((key, std::env::var(key).ok()));
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
            Self { saved }
        }
    }

    #[cfg(unix)]
    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            for (key, previous) in self.saved.iter().rev() {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    /// Backlog `20261205-b-ea3454`: `live_seat_open_counts` and
    /// `live_open_count` must forward a caller's `HERDR_SOCKET_PATH`
    /// through `mv_herdr::run::run` so counts come from the caller's custom
    /// Herdr socket rather than silently falling back to the default socket.
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn live_seat_open_counts_passes_herdr_socket_path_to_fake_herdr() {
        let _lock = HERDR_BIN_PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = mv_core::test_support::private_tempdir();
        let observed_socket = dir.path().join("observed-socket.txt");
        let custom_socket = dir.path().join("custom-herdr.sock");
        let custom_socket_str = custom_socket.to_string_lossy().into_owned();

        let script = fake_herdr_script(&format!(
            "printf '%s\\n' \"${{HERDR_SOCKET_PATH:-}}\" >> '{}'\n\
             if [ \"${{HERDR_SOCKET_PATH:-}}\" = '{}' ]; then\n\
               printf '%s' '{{\"result\": {{\"agents\": [{{\"name\": \"mv-builder-1-se\"}}, {{\"name\": \"mv-nexus-1-se\"}}]}}}}'\n\
             else\n\
               printf '%s' '{{\"result\": {{\"agents\": []}}}}'\n\
             fi",
            observed_socket.display(),
            custom_socket_str
        ));
        let script_str = script.to_string_lossy().into_owned();
        let _env_guard = EnvVarGuard::set(&[
            ("HERDR_BIN_PATH", Some(&script_str)),
            ("HERDR_SOCKET_PATH", Some(&custom_socket_str)),
        ]);

        let mut nexus_agents = HashSet::new();
        nexus_agents.insert("mv-nexus-1-se".to_string());

        let counts = live_seat_open_counts("se", &nexus_agents);
        let total = live_open_count("se");

        std::fs::remove_file(&script).ok();

        assert_eq!(
            counts,
            Some(SeatOpenCounts {
                workers: 1,
                nexus: 1
            })
        );
        assert_eq!(total, Some(2));

        let recorded = std::fs::read_to_string(&observed_socket).unwrap();
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines, vec![custom_socket_str.as_str(); 2]);
    }

    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    fn counting_fake_herdr(
        dir: &std::path::Path,
        first_body: &str,
        later_body: &str,
    ) -> std::path::PathBuf {
        let counter = dir.join("count");
        let script = dir.join("herdr");
        crate::usage::test_scripts::write_script(
            &script,
            format!(
                "#!/bin/sh\n\
                 n=0\n\
                 if [ -f '{counter}' ]; then n=$(cat '{counter}'); fi\n\
                 n=$((n + 1))\n\
                 printf '%s\\n' \"$n\" > '{counter}'\n\
                 if [ \"$n\" -eq 1 ]; then\n\
                 {first_body}\n\
                 else\n\
                 {later_body}\n\
                 fi\n",
                counter = counter.display(),
            ),
            0o755,
        );
        script
    }

    /// `seat show` is Python-parity (`seat-show.json` scripts one
    /// `agent list`). A failed listing stays unknown after that single
    /// call; dispatch/`accounts` retry through `list_agents` instead.
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn live_seat_open_counts_one_failed_agent_list_stays_unknown() {
        let _lock = HERDR_BIN_PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = mv_core::test_support::private_tempdir();
        let script = counting_fake_herdr(
            dir.path(),
            "exit 1",
            r#"printf '%s' '{"result":{"agents":[{"name":"mv-builder-1-se"}]}}'"#,
        );
        let script_str = script.to_string_lossy().into_owned();
        let _env_guard = EnvVarGuard::set(&[("HERDR_BIN_PATH", Some(&script_str))]);

        let counts = live_seat_open_counts("se", &HashSet::new());
        assert_eq!(counts, None);
        let calls: u32 = std::fs::read_to_string(dir.path().join("count"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(calls, 1);
    }

    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn live_seat_open_counts_missing_agents_array_is_unknown_not_empty() {
        let _lock = HERDR_BIN_PATH_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = mv_core::test_support::private_tempdir();
        let script = counting_fake_herdr(
            dir.path(),
            r#"printf '%s' '{"result":{}}'"#,
            r#"printf '%s' '{"result":{"agents":[]}}'"#,
        );
        let script_str = script.to_string_lossy().into_owned();
        let _env_guard = EnvVarGuard::set(&[("HERDR_BIN_PATH", Some(&script_str))]);

        let counts = live_seat_open_counts("se", &HashSet::new());
        assert_eq!(counts, None);
        let calls: u32 = std::fs::read_to_string(dir.path().join("count"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(calls, 1);
    }

    #[test]
    fn seat_report_json_matches_the_wire_schema_and_escapes_names() {
        assert_eq!(
            show_json("explorer-seat", "codex", None, None, None, None),
            r#"{"auth_env_key": null, "base_url": null, "cap": null, "kind": "codex", "model": null, "open": null, "provider": null, "seat": "explorer-seat"}"#
        );
        let report = show_json(
            "seat\", : name",
            "codex",
            Some("model"),
            None,
            Some(2),
            Some(1),
        );
        let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(parsed["seat"], "seat\", : name");
    }

    #[test]
    fn seat_report_json_populates_and_escapes_provider_metadata() {
        let provider = SeatProvider {
            name: "local\"provider".into(),
            base_url: Some("http://localhost:1234/v1".into()),
            auth_env_key: Some("LOCAL_API_KEY".into()),
        };
        assert_eq!(
            show_json(
                "local",
                "codex",
                Some("model"),
                Some(&provider),
                Some(1),
                Some(0)
            ),
            r#"{"auth_env_key": "LOCAL_API_KEY", "base_url": "http://localhost:1234/v1", "cap": 1, "kind": "codex", "model": "model", "open": 0, "provider": "local\"provider", "seat": "local"}"#
        );
    }

    #[test]
    fn checked_cap_snapshot_never_frees_an_unreadable_project() {
        let root = mv_core::test_support::private_tempdir();
        // The cap reader canonicalizes project roots; on macOS the tempdir
        // sits under the /var -> /private/var symlink.
        let root_path = root.path().canonicalize().unwrap();
        let path = root_path.join(".multiverse").join("routing.log");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let config = mv_config::load::load_config_str(
            &format!(
                "[projects.demo]\npath = {:?}\n",
                root_path.to_string_lossy()
            ),
            &root_path.join("config.toml"),
        )
        .unwrap();
        let payload = serde_json::json!({"result": {"agents": []}});
        assert!(cap_counts_from_payload_checked(
            &config,
            &payload,
            time::OffsetDateTime::UNIX_EPOCH
        )
        .unwrap()
        .unwrap()
        .is_empty());
        std::fs::create_dir(&path).unwrap();
        let error =
            cap_counts_from_payload_checked(&config, &payload, time::OffsetDateTime::UNIX_EPOCH)
                .unwrap_err();
        assert_eq!(error.path, path);
        assert!(error.to_string().contains("demo"));
        assert!(latest_cap_tasks(&config).is_err());
        assert!(
            cap_counts_from_payload(&config, &payload, time::OffsetDateTime::UNIX_EPOCH).is_none()
        );
    }

    #[test]
    fn latest_cap_tasks_refuses_an_unavailable_project_path() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let missing = root.join("unmounted");
        let config = mv_config::load::load_config_str(
            &format!(
                "[projects.unmounted]\npath = {:?}\n",
                missing.to_string_lossy()
            ),
            &root.join("config.toml"),
        )
        .unwrap();
        let error = latest_cap_tasks(&config).unwrap_err();
        assert_eq!(error.path, missing);
        assert!(error.to_string().contains("unmounted"));
        assert!(error.reason.contains("cannot resolve project path"));
    }

    #[test]
    fn nexus_names_skip_unreadable_projects_and_keep_healthy_history() {
        let unreadable = mv_core::test_support::private_tempdir();
        let healthy = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(unreadable.path().join(".multiverse").join("routing.log")).unwrap();
        std::fs::create_dir_all(healthy.path().join(".multiverse")).unwrap();
        std::fs::write(healthy.path().join(".multiverse").join("routing.log"),
            "2026-12-21T00:00:00Z\tevent=dispatch\ttask=20261221-nexus-aaaaaa\trole=nexus\tagent=demo-nexus-sa\n").unwrap();
        let mut notes = Vec::new();
        let names = nexus_agent_names_with_notes(
            &[
                unreadable.path().to_path_buf(),
                healthy.path().to_path_buf(),
            ],
            |note| notes.push(note.to_string()),
        );
        assert_eq!(names, HashSet::from(["demo-nexus-sa".to_string()]));
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("routing history unreadable"));
        assert!(notes[0].contains(unreadable.path().to_str().unwrap()));
    }

    #[test]
    fn cap_snapshot_uses_started_grace_then_expires_and_rejects_malformed_listings() {
        let root = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(root.path().join(".multiverse")).unwrap();
        let log = root.path().join(".multiverse").join("routing.log");
        std::fs::write(&log, "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261218-builder-aaaaaa\trole=builder\taccount=seat\tagent=demo-builder-se\n2020-01-01T00:05:00+00:00\tevent=started\ttask=20261218-builder-aaaaaa\tpane=w1:p1\n").unwrap();
        let config = mv_config::load::load_config_str(&format!(
            "[accounts.seat]\nkind = 'codex'\nshort = 'se'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = '<<PLACEHOLDER: fixture>>'\nstartup_grace_seconds = 60\n[projects.demo]\npath = '{}'\n", root.path().display()
        ), &root.path().join("config.toml")).unwrap();
        let payload = serde_json::json!({"result": {"agents": []}});
        let boundary = time::macros::datetime!(2020-01-01 00:06:00 UTC);
        let count = |payload: &serde_json::Value, now| {
            cap_counts_from_payload(&config, payload, now)
                .map(|map| map.get("se").copied().unwrap_or(0))
        };
        assert_eq!(
            count(&payload, boundary),
            Some(1),
            "started timestamp extends dispatch grace"
        );
        assert_eq!(
            count(&payload, boundary + time::Duration::seconds(1)),
            Some(0)
        );
        assert_eq!(count(&serde_json::json!({"result": {}}), boundary), None);
        let working = serde_json::json!({"result": {"agents": [{"pane_id": "w1:p1", "name": "demo-builder-se", "agent_status": "working"}]}});
        assert_eq!(
            count(&working, boundary),
            Some(1),
            "working plus grace counts once"
        );
        // A recorded result ends startup grace, even while its idle pane remains.
        use std::io::Write;
        writeln!(
            std::fs::OpenOptions::new().append(true).open(log).unwrap(),
            "2020-01-01T00:05:30+00:00\tevent=result\ttask=20261218-builder-aaaaaa\tstatus=done"
        )
        .unwrap();
        assert_eq!(count(&payload, boundary), Some(0));
    }

    #[test]
    fn cap_snapshot_uses_only_the_newest_dispatch_for_a_reissued_name() {
        let root = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(root.path().join(".multiverse")).unwrap();
        let config = mv_config::load::load_config_str(&format!(
            "[accounts.seat]\nkind = 'codex'\nshort = 'se'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = '<<PLACEHOLDER: fixture>>'\n[projects.demo]\npath = '{}'\n", root.path().display()
        ), &root.path().join("config.toml")).unwrap();
        let payload = serde_json::json!({"result": {"agents": [{"pane_id": "w1:p1", "name": "demo-builder-se", "agent_status": "working"}]}});
        for (older, newer, expected) in [("nexus", "builder", 1), ("builder", "nexus", 0)] {
            // Reverse task-id order: append order, not id sorting, decides.
            std::fs::write(root.path().join(".multiverse").join("routing.log"), format!(
                "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261218-builder-bbbbbb\trole={older}\taccount=seat\tagent=demo-builder-se\n2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261218-builder-aaaaaa\trole={newer}\taccount=seat\tagent=demo-builder-se\n"
            )).unwrap();
            let counts = cap_counts_from_payload(
                &config,
                &payload,
                time::macros::datetime!(2020-01-02 00:00:00 UTC),
            )
            .unwrap();
            assert_eq!(counts.get("se").copied().unwrap_or(0), expected);
        }
    }

    #[test]
    fn open_counts_include_done_sessions_and_uniqueness_suffixes() {
        let payload = serde_json::json!({"result": {"agents": [
            {"name": "mv-orch-cx", "agent_status": "done"},
            {"name": "mv-builder-cx-2", "agent_status": "working"},
            {"name": "mv-critic-cxl", "agent_status": "idle"}
        ]}});
        assert_eq!(open_count_from_payload(&payload, "cx"), Some(2));
        assert_eq!(open_count_from_payload(&payload, "cl"), Some(0));
        assert_eq!(open_count_from_payload(&serde_json::json!({}), "cx"), None);
        assert_eq!(
            open_count_from_payload(&serde_json::json!({"result": {"agents": [{}]}}), "cx"),
            None
        );
    }

    #[test]
    fn a_seat_missing_from_the_store_is_lent_uncapped_and_not_preferred() {
        let dir = mv_core::test_support::private_tempdir();
        assert!(is_lent(dir.path(), "claude-1").unwrap());
        assert_eq!(get_cap(dir.path(), "claude-1").unwrap(), None);
        assert!(!is_preferred(dir.path(), "claude-1").unwrap());
    }

    #[test]
    fn an_explicit_lend_false_is_not_lent() {
        let dir = mv_core::test_support::private_tempdir();
        let mut map = SeatMap::new();
        map.insert(
            "claude-1".to_string(),
            SeatEntry {
                lend: Some(false),
                ..Default::default()
            },
        );
        seatstate_store::save(dir.path(), &map).unwrap();
        assert!(!is_lent(dir.path(), "claude-1").unwrap());
    }

    #[test]
    fn a_zero_cap_on_disk_reads_as_uncapped_not_zero_capacity() {
        let dir = mv_core::test_support::private_tempdir();
        // Only reachable by hand-editing the file; `set_cap` rejects
        // cap<1 at the write side (Wave 2, not implemented here).
        std::fs::write(
            seatstate_store::store_path(dir.path()),
            br#"{"claude-1": {"cap": 0}}"#,
        )
        .unwrap();
        assert_eq!(get_cap(dir.path(), "claude-1").unwrap(), None);
    }

    #[test]
    fn cap_lend_prefer_read_back_independently() {
        let dir = mv_core::test_support::private_tempdir();
        let mut map = SeatMap::new();
        map.insert(
            "codex-1".to_string(),
            SeatEntry {
                cap: Some(3),
                lend: None,
                prefer: Some(true),
                ..Default::default()
            },
        );
        seatstate_store::save(dir.path(), &map).unwrap();
        assert_eq!(get_cap(dir.path(), "codex-1").unwrap(), Some(3));
        assert!(is_lent(dir.path(), "codex-1").unwrap());
        assert!(is_preferred(dir.path(), "codex-1").unwrap());
    }

    #[test]
    fn damaged_and_directory_store_refuse_all_admission_reads() {
        for directory in [false, true] {
            let dir = mv_core::test_support::private_tempdir();
            let root = dir.path().canonicalize().unwrap();
            let path = seatstate_store::store_path(&root);
            if directory {
                std::fs::create_dir(&path).unwrap();
            } else {
                std::fs::write(&path, b"{not json").unwrap();
            }
            for error in [
                is_lent(&root, "anything").unwrap_err(),
                get_cap(&root, "anything").unwrap_err(),
                is_preferred(&root, "anything").unwrap_err(),
            ] {
                assert!(error.to_string().contains(&path.display().to_string()));
                assert!(error.to_string().contains("aside to reset"));
            }
        }
    }

    #[test]
    fn set_cap_round_trips_and_clears() {
        let dir = mv_core::test_support::private_tempdir();
        set_cap(dir.path(), "codex-1", Some(1)).unwrap();
        assert_eq!(get_cap(dir.path(), "codex-1").unwrap(), Some(1));
        set_cap(dir.path(), "codex-1", None).unwrap();
        assert_eq!(get_cap(dir.path(), "codex-1").unwrap(), None);
        assert!(!seatstate_store::load(dir.path())
            .unwrap()
            .contains_key("codex-1"));
    }

    #[test]
    fn set_cap_rejects_zero() {
        let dir = mv_core::test_support::private_tempdir();
        assert!(matches!(
            set_cap(dir.path(), "codex-1", Some(0)),
            Err(SetCapError::InvalidCap(0))
        ));
        assert!(seatstate_store::load(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn set_lend_round_trips_without_disturbing_cap() {
        let dir = mv_core::test_support::private_tempdir();
        set_cap(dir.path(), "seat-a", Some(2)).unwrap();
        set_lend(dir.path(), "seat-a", false).unwrap();
        assert!(!is_lent(dir.path(), "seat-a").unwrap());
        assert_eq!(get_cap(dir.path(), "seat-a").unwrap(), Some(2));
        set_lend(dir.path(), "seat-a", true).unwrap();
        assert!(is_lent(dir.path(), "seat-a").unwrap());
    }

    /// Card `20261115-b-234610`, proof: a busy Nexus pane's agent name is
    /// identified off its own routing-log dispatch, the same signal
    /// `commands::dispatch`'s `is_nexus_role` reads.
    #[test]
    fn nexus_agent_names_identifies_a_nexus_role_dispatch() {
        let project = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(project.path().join(".multiverse")).unwrap();
        std::fs::write(
            project.path().join(".multiverse").join("routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-nexus-aaaaaa\t\
             role=nexus\tagent=mv-nexus-1-se\tbranch=main\n",
        )
        .unwrap();
        let names = nexus_agent_names(&[project.path().to_path_buf()]);
        assert!(names.contains("mv-nexus-1-se"));
    }

    #[test]
    fn nexus_agent_names_excludes_a_worker_role_dispatch() {
        let project = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(project.path().join(".multiverse")).unwrap();
        std::fs::write(
            project.path().join(".multiverse").join("routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-builder-aaaaaa\t\
             role=builder\tagent=mv-builder-1-se\tbranch=main\n",
        )
        .unwrap();
        let names = nexus_agent_names(&[project.path().to_path_buf()]);
        assert!(!names.contains("mv-builder-1-se"));
    }

    /// A reissued agent name (the Nexus pane under it ended, and the same
    /// name was later given to a worker dispatch) must read by its *newest*
    /// dispatch only — an older Nexus record must never outvote the
    /// worker dispatch that reused the name.
    #[test]
    fn nexus_agent_names_keeps_only_the_newest_dispatch_for_a_reissued_name() {
        let project = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(project.path().join(".multiverse")).unwrap();
        std::fs::write(
            project.path().join(".multiverse").join("routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-nexus-aaaaaa\t\
             role=nexus\tagent=mv-shared-1-se\tbranch=main\n\
             2020-01-02T00:00:00+00:00\tevent=dispatch\ttask=20250102-builder-bbbbbb\t\
             role=builder\tagent=mv-shared-1-se\tbranch=main\n",
        )
        .unwrap();
        let names = nexus_agent_names(&[project.path().to_path_buf()]);
        assert!(
            !names.contains("mv-shared-1-se"),
            "the later worker dispatch must win over the earlier Nexus one"
        );
    }

    /// Card `20261211-b-28f68b`: a pane-only Nexus (`agent=` missing) is
    /// keyed by `task.pane` so the worker/Nexus split can still exclude it.
    /// Revert check: restore `nexus_agent_names` to skip `task.agent` None
    /// and this set is empty.
    #[test]
    fn nexus_agent_names_identifies_a_pane_only_nexus_role_dispatch() {
        let project = mv_core::test_support::private_tempdir();
        std::fs::create_dir_all(project.path().join(".multiverse")).unwrap();
        std::fs::write(
            project.path().join(".multiverse").join("routing.log"),
            "2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20250101-nexus-aaaaaa\t\
             role=nexus\tbranch=main\n\
             2020-01-01T00:00:00+00:00\tevent=started\ttask=20250101-nexus-aaaaaa\t\
             pane=w1:p9\n",
        )
        .unwrap();
        let names = nexus_agent_names(&[project.path().to_path_buf()]);
        assert!(
            names.contains("w1:p9"),
            "a pane-only Nexus must be keyed by its pane"
        );
    }

    #[test]
    fn seat_open_counts_from_payload_classifies_a_pane_only_nexus_by_pane_id() {
        let payload = serde_json::json!({"result": {"agents": [
            {"name": "mv-nexus-1-se", "pane_id": "w1:p9", "agent_status": "working"},
            {"name": "mv-builder-2-se", "pane_id": "w1:p2", "agent_status": "working"}
        ]}});
        let mut nexus_agents = HashSet::new();
        nexus_agents.insert("w1:p9".to_string());
        let counts = seat_open_counts_from_payload(&payload, "se", &nexus_agents).unwrap();
        assert_eq!(
            counts,
            SeatOpenCounts {
                workers: 1,
                nexus: 1
            }
        );
    }

    #[test]
    fn seat_open_counts_from_payload_splits_worker_and_nexus_panes() {
        let payload = serde_json::json!({"result": {"agents": [
            {"name": "mv-nexus-1-se", "agent_status": "working"},
            {"name": "mv-builder-2-se", "agent_status": "working"},
            {"name": "mv-critic-1-cx", "agent_status": "working"}
        ]}});
        let mut nexus_agents = HashSet::new();
        nexus_agents.insert("mv-nexus-1-se".to_string());
        let counts = seat_open_counts_from_payload(&payload, "se", &nexus_agents).unwrap();
        assert_eq!(
            counts,
            SeatOpenCounts {
                workers: 1,
                nexus: 1
            }
        );
        let other = seat_open_counts_from_payload(&payload, "cx", &nexus_agents).unwrap();
        assert_eq!(
            other,
            SeatOpenCounts {
                workers: 1,
                nexus: 0
            }
        );
    }

    #[test]
    fn set_prefer_round_trips_without_disturbing_cap() {
        let dir = mv_core::test_support::private_tempdir();
        set_cap(dir.path(), "seat-a", Some(2)).unwrap();
        set_prefer(dir.path(), "seat-a", true).unwrap();
        assert!(is_preferred(dir.path(), "seat-a").unwrap());
        assert_eq!(get_cap(dir.path(), "seat-a").unwrap(), Some(2));
        set_prefer(dir.path(), "seat-a", false).unwrap();
        assert!(!is_preferred(dir.path(), "seat-a").unwrap());
    }
}
