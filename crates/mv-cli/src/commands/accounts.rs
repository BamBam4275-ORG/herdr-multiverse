//! `multiverse accounts`: configured seats, pool breakers, and passive usage.
//! Listing is read-only; trip/reset use the engine's locked breaker store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use mv_board::layout::sanitize_field;
use mv_config::load::{self, Account, Config};
use mv_engine::mv_herdr::envelope::AgentState;
use mv_engine::{breaker, limits, seatstate, selector, usage};
use mv_state::gauge::{GaugeEntry, GaugeMap};
use mv_state::nudge_memory;
use mv_state::tasks::{sweep_tasks_checked, SUPERSEDED_MERGED, SUPERSEDED_REDISPATCHED};

use super::doctor::{project_path, state_dir_from_config};
use super::workers::GrantReservations;
use crate::exit::Failure;

/// Everything the `accounts` subcommands need from configured seats, pool
/// breakers, and usage state. [`LiveConfig`] is the real implementation;
/// `#[cfg(test)]`'s `Unconfigured` stands in for "no accounts configured".
pub trait AccountsSource {
    fn list(&self) -> Result<Vec<String>, Failure>;
    fn trip(
        &self,
        pool: &str,
        kind: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<String>, Failure>;
    fn reset(&self, pool: &str) -> Result<Vec<String>, Failure>;
    fn limit(&self, seat: &str, cap: Option<u32>) -> Result<(), Failure>;
    /// `json`: emit a single already-serialized JSON line instead of the
    /// human lines below — same convention `commands::presence`/`health`
    /// use for their own `--json` flag, so callers' `for line in ... {
    /// println!("{line}") }` loop stays unchanged either way.
    fn usage(&self, detail: Option<&str>, json: bool) -> Result<Vec<String>, Failure>;
    fn lend(&self, seat: &str, lend: bool) -> Result<(), Failure>;
    fn prefer(&self, seats: &[String], clear: bool) -> Result<(), Failure>;
    /// `accounts statusline --install|--uninstall ACCOUNT`: set or remove
    /// the usage statusLine in a claude seat's `settings.json`, returning
    /// the diff and an outcome line. `dry_run` writes nothing.
    fn statusline(&self, request: &StatusLineRequest<'_>) -> Result<Vec<String>, Failure>;
}

/// One `accounts statusline` install or uninstall, as parsed from the
/// command line.
pub struct StatusLineRequest<'a> {
    pub account: &'a str,
    pub uninstall: bool,
    pub dry_run: bool,
    pub force: bool,
}

#[cfg(test)]
struct Unconfigured;

fn unconfigured() -> Failure {
    Failure::Config("no accounts configured; run `multiverse doctor`".to_owned())
}

#[cfg(test)]
impl AccountsSource for Unconfigured {
    fn list(&self) -> Result<Vec<String>, Failure> {
        Err(unconfigured())
    }
    fn trip(
        &self,
        _pool: &str,
        _kind: Option<&str>,
        _until: Option<&str>,
    ) -> Result<Vec<String>, Failure> {
        Err(unconfigured())
    }
    fn reset(&self, _pool: &str) -> Result<Vec<String>, Failure> {
        Err(unconfigured())
    }
    fn limit(&self, _seat: &str, _cap: Option<u32>) -> Result<(), Failure> {
        Err(unconfigured())
    }
    fn usage(&self, _detail: Option<&str>, _json: bool) -> Result<Vec<String>, Failure> {
        Err(unconfigured())
    }
    fn lend(&self, _seat: &str, _lend: bool) -> Result<(), Failure> {
        Err(unconfigured())
    }
    fn prefer(&self, _seats: &[String], _clear: bool) -> Result<(), Failure> {
        Err(unconfigured())
    }
    fn statusline(&self, _request: &StatusLineRequest<'_>) -> Result<Vec<String>, Failure> {
        Err(unconfigured())
    }
}

struct LiveConfig {
    config: Config,
    state_dir: PathBuf,
}

impl LiveConfig {
    fn load(args: &ArgMatches) -> Result<Self, Failure> {
        let path =
            load::resolve_config_path_from_env(args.get_one::<String>("config").map(Path::new))
                .map_err(|error| Failure::Config(error.to_string()))?;
        super::doctor::check_state_dir(&path)?;
        let config =
            load::load_config(&path).map_err(|error| Failure::Config(error.to_string()))?;
        if config.accounts.is_empty() {
            return Err(unconfigured());
        }
        Ok(Self {
            config,
            state_dir: state_dir_from_config(&path),
        })
    }

    fn pool_vendor(&self, pool: &str, resetting: bool) -> Result<&str, Failure> {
        self.config
            .accounts
            .values()
            .find(|account| account.pool == pool)
            .map(|account| account.vendor.as_str())
            .ok_or_else(|| {
                if let Some(account) = self.config.accounts.get(pool) {
                    let tail = if resetting { "; nothing was reset" } else { "" };
                    Failure::AccountSelection(format!(
                        "{pool:?} is an account, not a pool — it uses pool {:?}. Try that instead{tail}.", account.pool
                    ))
                } else {
                    let pools = self.config.accounts.values().map(|a| a.pool.as_str()).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>().join(", ");
                    Failure::AccountSelection(format!("no configured account uses pool {pool:?}; configured pools: {pools}"))
                }
            })
    }

    /// Resolves a `seat` argument by its config name or its `short` code,
    /// the same lookup `commands::seat`'s `show` uses. An unknown name is
    /// a needs-config exit (`AccountSelection`), matching `usage_detail`'s
    /// identical "name not in config" lookup below — Scout finding
    /// `20261117-scout-9077fc`#3.
    fn seat_name(&self, seat: &str) -> Result<&str, Failure> {
        self.config
            .accounts
            .get(seat)
            .or_else(|| {
                self.config
                    .accounts
                    .values()
                    .find(|account| account.short == seat)
            })
            .map(|account| account.name.as_str())
            .ok_or_else(|| Failure::AccountSelection(format!("unknown seat {seat:?}")))
    }

    /// `accounts usage --detail ACCOUNT` (`cli.py:9316-9358`): lookup by
    /// configured name, grok-only tables, unknown name is needs-config.
    /// `json`: [`render_usage_detail_json`] instead of the human tables
    /// below.
    fn usage_detail(&self, name: &str, json: bool) -> Result<Vec<String>, Failure> {
        let account = self.config.accounts.get(name).ok_or_else(|| {
            let known = if self.config.accounts.is_empty() {
                "(none configured)".to_owned()
            } else {
                let mut names: Vec<_> = self.config.accounts.keys().cloned().collect();
                names.sort();
                names.join(", ")
            };
            Failure::Config(format!(
                "unknown account {name:?}; configured accounts: {known}"
            ))
        })?;
        if json {
            return Ok(vec![render_usage_detail_json(account)]);
        }
        if account.vendor != "grok" {
            return Ok(vec![format!(
                "{} is a {:?} seat — only grok has a per-day/per-project detail source today \
                 (card 20260930-b-57dbff).",
                sanitize_field(&account.name),
                sanitize_field(&account.vendor)
            )]);
        }
        let Some(home) = account.config_dir.value() else {
            return Ok(vec![format!(
                "{}: no grok sessions found in the last {}d.",
                sanitize_field(&account.name),
                mv_engine::grok_usage::WINDOW_DAYS
            )]);
        };
        let Some(detail) = mv_engine::grok_usage::detail(Path::new(home)) else {
            return Ok(vec![format!(
                "{}: no grok sessions found in the last {}d.",
                sanitize_field(&account.name),
                mv_engine::grok_usage::WINDOW_DAYS
            )]);
        };
        let mut lines = vec![
            format!(
                "{} — grok usage detail (ESTIMATE; grok keeps no real token counter, card 20260930-b-57dbff)",
                sanitize_field(&account.name)
            ),
            String::new(),
            "By day (UTC):".to_owned(),
            format!("  {:<12} {:>8} {:>14}", "DATE", "SESSIONS", "EST TOKENS"),
        ];
        for day in &detail.by_day {
            lines.push(format!(
                "  {:<12} {:>8} {:>14}",
                sanitize_field(&day.day),
                day.sessions,
                with_commas(day.estimated_tokens)
            ));
        }
        lines.push(String::new());
        lines.push(format!(
            "By project (last {}d):",
            mv_engine::grok_usage::WINDOW_DAYS
        ));
        if detail.by_project.is_empty() {
            lines.push("  (no session named a /Code/<project>/ cwd)".to_owned());
        } else {
            lines.push(format!(
                "  {:<24} {:>8} {:>14}",
                "PROJECT", "SESSIONS", "EST TOKENS"
            ));
            for project in &detail.by_project {
                lines.push(format!(
                    "  {:<24} {:>8} {:>14}",
                    sanitize_field(&project.project),
                    project.sessions,
                    with_commas(project.estimated_tokens)
                ));
            }
        }
        Ok(lines)
    }
}

/// Structured per-pool gauge attached to each `accounts usage --json` row
/// (consumed by StatusWidget).
struct UsageGaugeJson {
    percent_left: f64,
    label: Option<String>,
    resets_at: Option<String>,
    observed_at: Option<String>,
    stale: bool,
}

/// One account's row in the bare `accounts usage` listing (no `--detail`)
/// — computed once, rendered as text or `--json`, mirroring
/// `mv_engine::health::PaneProblem`'s shared-compute, dual-render split.
struct UsageRow {
    account: String,
    pool: String,
    gauge: Option<UsageGaugeJson>,
    /// The joined gauge/grok pieces shown after the account name, or
    /// `None` for "unknown" (no usage source produced anything).
    usage: Option<String>,
    /// [`grok_breaker_suffix`]'s own text with its leading `" · "`
    /// stripped, or `None` when there is none.
    status: Option<String>,
    /// The WARN line's trailing message (session-volume warning), if any.
    warn: Option<String>,
    grants: GrantReservations,
    /// `mv_engine::usage::usage_provider_source`: `builtin:<vendor>` or
    /// `provider:<kind>`.
    source: String,
    /// [`SeatGaugeView::provider_error`]: the configured provider's stored
    /// failure kind, or `None` when it last succeeded or none is configured.
    last_error: Option<&'static str>,
}

/// One seat's read-only normalized gauge view, shared by `accounts`,
/// `accounts usage`, `board`, and `dispatch`. Never spawns a usage provider,
/// `curl`, or `grok`, and never writes `gauge-state.json`.
pub(crate) struct SeatGaugeView {
    /// Entry suitable for human display and active quota checks.
    pub(crate) display: Option<GaugeEntry>,
    /// Raw entry preserving stale observations for machine views
    /// (`accounts usage --json`) that report `stale: true`.
    pub(crate) raw: Option<GaugeEntry>,
    /// The stored `last_error` kind (`timeout`, `http_status`, `parse`,
    /// `auth_missing`, `spawn`) of the seat's configured
    /// `[accounts.<name>.usage]` provider's most recent failed refresh, so
    /// `accounts usage` and the board can flag an `unknown` or stale
    /// percent. Always `None` for a builtin-source seat. Read from
    /// `gauge-state.json` only; never triggers a refresh.
    pub(crate) provider_error: Option<&'static str>,
}

/// Whether `entry` has at least one fresh window (primary or secondary) under
/// [`gauge_is_stale`].
pub(crate) fn entry_has_fresh_window(entry: &GaugeEntry, now: time::OffsetDateTime) -> bool {
    let primary_fresh = entry.percent_left.is_some() && !entry_is_stale(entry, now);
    let secondary_fresh = entry.percent_left_secondary.is_some()
        && !{
            let resets_at = entry
                .resets_at_secondary
                .as_deref()
                .and_then(breaker::parse_stored_timestamp);
            let observed_at =
                limits::secondary_observed_at(entry).and_then(breaker::parse_stored_timestamp);
            gauge_is_stale(resets_at, observed_at, entry.window_minutes_secondary, now)
        };
    primary_fresh || secondary_fresh
}

/// Fresh, post-manual-reset `(primary, secondary)` percents left for `entry`,
/// applying the exact same staleness and manual-reset tombstone checks as
/// [`draining_detail`]. Used by dispatch seat selection so floor checks agree
/// with `accounts` and `board`.
pub(crate) fn fresh_window_percents(
    entry: &GaugeEntry,
    state_dir: &Path,
    pool: &str,
    now: time::OffsetDateTime,
) -> Result<(Option<f64>, Option<f64>), mv_state::breaker_store::StoreError> {
    let reset_at = manual_reset_at(state_dir, pool)?;
    let observed_at = entry
        .observed_at
        .as_deref()
        .and_then(breaker::parse_stored_timestamp);
    let observed_at_secondary =
        limits::secondary_observed_at(entry).and_then(breaker::parse_stored_timestamp);
    let resets_at = entry
        .resets_at
        .as_deref()
        .and_then(breaker::parse_stored_timestamp);
    let resets_at_secondary = entry
        .resets_at_secondary
        .as_deref()
        .and_then(breaker::parse_stored_timestamp);
    let primary = (!gauge_reading_is_before_reset(observed_at, reset_at)
        && !gauge_is_stale(resets_at, observed_at, entry.window_minutes, now))
    .then_some(entry.percent_left)
    .flatten();
    let secondary = (!gauge_reading_is_before_reset(observed_at_secondary, reset_at)
        && !gauge_is_stale(
            resets_at_secondary,
            observed_at_secondary,
            entry.window_minutes_secondary,
            now,
        ))
    .then_some(entry.percent_left_secondary)
    .flatten();
    Ok((primary, secondary))
}

/// Read one seat's normalized gauge without side effects.
///
/// - Seats with `[accounts.<name>.usage]` read only their normalized pool
///   entry from `stored_gauges` (`gauge-state.json`). Providers refresh only
///   on write paths (`status --write`, `sweep --tick`, and non-dry-run
///   `dispatch` seat selection).
/// - Unconfigured seats read their builtin passive source merged with
///   `stored_gauges` without ever spawning `grok` or writing
///   `gauge-state.json`.
pub(crate) fn read_seat_gauge(
    account: &Account,
    state_dir: &Path,
    stored_gauges: &GaugeMap,
    now: time::OffsetDateTime,
) -> SeatGaugeView {
    if account.usage.is_some() {
        let stored = stored_gauges.get(&account.pool).cloned();
        let display = stored
            .as_ref()
            .filter(|entry| entry_has_fresh_window(entry, now))
            .cloned();
        let provider_error = stored
            .as_ref()
            .and_then(mv_engine::usage::usage_provider_last_error);
        return SeatGaugeView {
            display,
            raw: stored,
            provider_error,
        };
    }
    if account.kind == "antigravity" {
        if let Some(g) = usage::antigravity_gauge(state_dir, now) {
            return SeatGaugeView {
                display: Some(g.clone()),
                raw: Some(g),
                provider_error: None,
            };
        }
        let stored = stored_gauges.get(&account.pool).cloned();
        let display = stored
            .as_ref()
            .filter(|entry| !entry_is_stale(entry, now))
            .cloned();
        return SeatGaugeView {
            display,
            raw: stored,
            provider_error: None,
        };
    }
    if account.kind == "grok" || account.vendor == "grok" {
        let stored = stored_gauges.get(&account.pool).cloned();
        let path = usage::grok_usage_path(state_dir, account.usage_file.as_deref().map(Path::new));
        let reading =
            usage::read_grok_usage_raw_with(|| None, &path, now, mv_core::time::local_datetime);
        if let Some(reading) = reading {
            if !reading.is_stale(now) {
                let merged = limits::grok_seat_gauge(&reading, stored.as_ref()).or(stored);
                let display = merged
                    .as_ref()
                    .filter(|entry| !entry_is_stale(entry, now))
                    .cloned();
                return SeatGaugeView {
                    display,
                    raw: merged,
                    provider_error: None,
                };
            }
            if let Some(entry) = stored.as_ref().filter(|entry| !entry_is_stale(entry, now)) {
                return SeatGaugeView {
                    display: Some(entry.clone()),
                    raw: Some(entry.clone()),
                    provider_error: None,
                };
            }
            let stale = limits::grok_seat_gauge(&reading, stored.as_ref())
                .or(stored)
                .or_else(|| Some(reading.into_gauge_entry()));
            return SeatGaugeView {
                display: None,
                raw: stale,
                provider_error: None,
            };
        }
        let display = stored
            .as_ref()
            .filter(|entry| !entry_is_stale(entry, now))
            .cloned();
        return SeatGaugeView {
            display,
            raw: stored,
            provider_error: None,
        };
    }
    if account.kind == "claude" || account.vendor == "claude" {
        let stored = stored_gauges
            .get(&account.pool)
            .cloned()
            .filter(|entry| claude_gauge_matches_account(account, entry));
        let statusline_or_stored = |stored: Option<GaugeEntry>| {
            if account.kind != "claude" {
                return stored;
            }
            match usage::read_claude_usage_sidecar(state_dir, &account.pool) {
                Some(reading) => {
                    limits::claude_statusline_gauge(&reading, stored.as_ref()).or(stored)
                }
                None => stored,
            }
        };
        let reading =
            read_claude_seat_usage_raw(state_dir, account.usage_file.as_deref().map(Path::new));
        if let Some(reading) = reading {
            if !entry_is_stale(&reading, now) {
                let merged = merge_claude_seat_gauge(&reading, stored.as_ref()).or(stored);
                let display = merged
                    .as_ref()
                    .filter(|entry| !entry_is_stale(entry, now))
                    .cloned();
                return SeatGaugeView {
                    display,
                    raw: merged,
                    provider_error: None,
                };
            }
            let fallback = statusline_or_stored(stored);
            if let Some(entry) = fallback
                .as_ref()
                .filter(|entry| !entry_is_stale(entry, now))
            {
                return SeatGaugeView {
                    display: Some(entry.clone()),
                    raw: Some(entry.clone()),
                    provider_error: None,
                };
            }
            return SeatGaugeView {
                display: None,
                raw: Some(reading),
                provider_error: None,
            };
        }
        let g = statusline_or_stored(stored);
        return SeatGaugeView {
            display: g.clone(),
            raw: g,
            provider_error: None,
        };
    }
    if account.kind == "codex" || matches!(account.vendor.as_str(), "codex" | "chatgpt") {
        let stored = stored_gauges.get(&account.pool).cloned();
        let rollout = account
            .config_dir
            .value()
            .and_then(|dir| limits::read_codex_usage_with_observed(Path::new(dir)))
            .map(|(reading, observed_at)| GaugeEntry {
                vendor: Some("codex".into()),
                percent_left: Some(reading.primary_percent_left),
                percent_left_secondary: reading.secondary_percent_left,
                label: Some("primary window".into()),
                label_secondary: reading
                    .secondary_percent_left
                    .map(|_| "secondary window".into()),
                resets_at: reading.resets_at,
                resets_at_secondary: reading.resets_at_secondary,
                observed_at,
                ..Default::default()
            });
        let entry = match (rollout, stored) {
            (Some(rollout), Some(stored)) => {
                let stored_at = stored
                    .observed_at
                    .as_deref()
                    .and_then(breaker::parse_stored_timestamp);
                let rollout_at = rollout
                    .observed_at
                    .as_deref()
                    .and_then(breaker::parse_stored_timestamp);
                if stored_at > rollout_at {
                    Some(stored)
                } else {
                    Some(rollout)
                }
            }
            (Some(rollout), None) => Some(rollout),
            (None, stored) => stored,
        };
        return SeatGaugeView {
            display: entry.clone(),
            raw: entry,
            provider_error: None,
        };
    }
    let stored = stored_gauges.get(&account.pool).cloned();
    SeatGaugeView {
        display: stored.clone(),
        raw: stored,
        provider_error: None,
    }
}

impl LiveConfig {
    /// The structured form of [`AccountsSource::usage`]'s bare (no
    /// `--detail`) listing — computed once from the shared read-only
    /// [`read_seat_gauge`] view so `accounts`, `accounts usage`, `board`, and
    /// `dispatch` agree and reads never spawn a provider or write
    /// `gauge-state.json`.
    fn usage_rows(&self, grants: &GrantReservations) -> Vec<UsageRow> {
        let mut accounts: Vec<_> = self.config.accounts.values().collect();
        accounts.sort_by(|a, b| a.name.cmp(&b.name));
        let stored_gauges = mv_state::gauge::load(&self.state_dir);
        let now = mv_core::time::now_utc();
        accounts
            .into_iter()
            .map(|account| {
                let view = read_seat_gauge(account, &self.state_dir, &stored_gauges, now);
                let last_error = view.provider_error;
                let (gauge, json_gauge) = (view.display, view.raw);
                let grok_summary = (account.vendor == "grok")
                    .then(|| account.config_dir.value())
                    .flatten()
                    .and_then(|home| mv_engine::grok_usage::summarize(Path::new(home)));
                let status = if account.vendor == "grok" {
                    grok_breaker_suffix(&self.state_dir, &account.pool)
                        .strip_prefix(" · ")
                        .map(str::to_owned)
                } else {
                    None
                };

                let mut pieces = Vec::new();
                if let Some(gauge) = gauge.as_ref() {
                    if account.usage.is_none() && account.vendor == "claude" {
                        if let Some(piece) = format_claude_usage_piece(gauge) {
                            pieces.push(piece);
                        }
                    } else if let Some(left) = gauge.percent_left {
                        let mut piece = format!("{}% left", display_percent(left));
                        if let Some(resets) = gauge.resets_at.as_deref().and_then(format_resets_utc)
                        {
                            piece.push_str(&format!(" · resets {resets}"));
                        }
                        if let Some(label) = gauge.label.as_ref().filter(|label| !label.is_empty())
                        {
                            piece.push_str(&format!(" · {label}"));
                        }
                        pieces.push(piece);
                    }
                }
                if let Some(summary) = grok_summary.as_ref() {
                    pieces.push(format_grok_usage_summary(summary));
                }

                let usage = (!pieces.is_empty()).then(|| pieces.join(" · "));
                let warn = grok_summary.as_ref().and_then(|summary| {
                    (summary.last_24h.sessions > u64::from(account.usage_warn_sessions_per_day))
                        .then(|| {
                            format!(
                                "{} sessions in 24h exceeds usage_warn_sessions_per_day={}",
                                summary.last_24h.sessions, account.usage_warn_sessions_per_day
                            )
                        })
                });
                let gauge_json = json_gauge.as_ref().and_then(|entry| {
                    let percent_left = entry.percent_left?;
                    Some(UsageGaugeJson {
                        percent_left,
                        label: entry.label.clone(),
                        resets_at: entry.resets_at.clone(),
                        observed_at: entry.observed_at.clone(),
                        stale: entry_is_stale(entry, now),
                    })
                });

                UsageRow {
                    account: account.name.clone(),
                    pool: account.pool.clone(),
                    gauge: gauge_json,
                    usage,
                    status,
                    warn,
                    grants: grants.for_seat(Some(&account.name)),
                    source: mv_engine::usage::usage_provider_source(account),
                    last_error,
                }
            })
            .collect()
    }
}

/// [`UsageRow`] rendered as `accounts usage`'s historical plain-text
/// table, with separate detail for seat-targeted grants. Without grants or
/// a stored provider error it remains byte-identical to the pre-`--json`
/// output; a failed configured provider appends `· provider error: <kind>`.
fn render_usage_text(rows: &[UsageRow]) -> Vec<String> {
    let mut lines = vec![format!("{:<18} USAGE", "ACCOUNT")];
    for row in rows {
        let provider = row
            .last_error
            .map(|kind| format!(" · provider error: {kind}"))
            .unwrap_or_default();
        let status = row
            .status
            .as_deref()
            .map(|status| format!(" · {}", sanitize_field(status)))
            .unwrap_or_default();
        let suffix = format!("{provider}{status}");
        match &row.usage {
            Some(usage) => lines.push(format!(
                "{:<18} {}{suffix}",
                sanitize_field(&row.account),
                sanitize_field(usage)
            )),
            None => lines.push(format!(
                "{:<18} unknown{suffix}",
                sanitize_field(&row.account)
            )),
        }
        for detail in row.grants.text_lines() {
            lines.push(format!("{:<18} {detail}", ""));
        }
        if let Some(warn) = &row.warn {
            lines.push(format!("{:<18} WARN: {}", "", sanitize_field(warn)));
        }
    }
    lines
}

fn render_usage_gauge_json(gauge: &UsageGaugeJson) -> String {
    let pct = if gauge.percent_left.is_finite() {
        display_percent(gauge.percent_left)
    } else {
        "null".to_owned()
    };
    format!(
        "{{\"label\": {}, \"observed_at\": {}, \"percent_left\": {}, \"resets_at\": {}, \"stale\": {}}}",
        gauge
            .label
            .as_deref()
            .map_or_else(|| "null".to_owned(), super::workers::json_escape),
        gauge
            .observed_at
            .as_deref()
            .map_or_else(|| "null".to_owned(), super::workers::json_escape),
        pct,
        gauge
            .resets_at
            .as_deref()
            .map_or_else(|| "null".to_owned(), super::workers::json_escape),
        gauge.stale,
    )
}

/// [`UsageRow`] rendered as one line of JSON: an array of objects,
/// alphabetical keys, matching `mv_engine::health::problems_json`'s own
/// shape convention (one object per listed row, `null` for "no data", and
/// a structured `gauge` object per pool for StatusWidget). `source` and
/// `last_error` mirror `status --json`'s per-seat usage fields.
fn render_usage_json(rows: &[UsageRow]) -> String {
    let items: Vec<String> = rows
        .iter()
        .map(|row| {
            format!(
                "{{\"account\": {}, \"gauge\": {}, \"grants\": {}, \"last_error\": {}, \"pool\": {}, \"source\": {}, \"status\": {}, \"usage\": {}, \"warn\": {}}}",
                super::workers::json_escape(&row.account),
                row.gauge
                    .as_ref()
                    .map_or_else(|| "null".to_owned(), render_usage_gauge_json),
                row.grants.json(),
                row.last_error
                    .map_or_else(|| "null".to_owned(), super::workers::json_escape),
                super::workers::json_escape(&row.pool),
                super::workers::json_escape(&row.source),
                row.status
                    .as_deref()
                    .map_or_else(|| "null".to_owned(), super::workers::json_escape),
                row.usage
                    .as_deref()
                    .map_or_else(|| "null".to_owned(), super::workers::json_escape),
                row.warn
                    .as_deref()
                    .map_or_else(|| "null".to_owned(), super::workers::json_escape),
            )
        })
        .collect();
    format!("[{}]", items.join(", "))
}

/// `accounts usage --detail ACCOUNT --json`: one JSON object with the
/// per-day/per-project tables as typed arrays straight from
/// `mv_engine::grok_usage::UsageDetail` (field names unchanged: `day`/
/// `sessions`/`estimated_tokens`, `project`/`sessions`/`estimated_tokens`)
/// — `by_day`/`by_project` are `null` together with a `reason` naming why
/// (`"unsupported_vendor"` or `"no_sessions"`), never a partial pair.
fn render_usage_detail_json(account: &Account) -> String {
    let no_detail = |reason: &str| {
        format!(
            "{{\"account\": {}, \"by_day\": null, \"by_project\": null, \"reason\": {}, \"vendor\": {}}}",
            super::workers::json_escape(&account.name),
            super::workers::json_escape(reason),
            super::workers::json_escape(&account.vendor),
        )
    };
    if account.vendor != "grok" {
        return no_detail("unsupported_vendor");
    }
    let detail = account
        .config_dir
        .value()
        .and_then(|home| mv_engine::grok_usage::detail(Path::new(home)));
    let Some(detail) = detail else {
        return no_detail("no_sessions");
    };
    let by_day: Vec<String> = detail
        .by_day
        .iter()
        .map(|day| {
            format!(
                "{{\"day\": {}, \"estimated_tokens\": {}, \"sessions\": {}}}",
                super::workers::json_escape(&day.day),
                day.estimated_tokens,
                day.sessions
            )
        })
        .collect();
    let by_project: Vec<String> = detail
        .by_project
        .iter()
        .map(|project| {
            format!(
                "{{\"estimated_tokens\": {}, \"project\": {}, \"sessions\": {}}}",
                project.estimated_tokens,
                super::workers::json_escape(&project.project),
                project.sessions
            )
        })
        .collect();
    format!(
        "{{\"account\": {}, \"by_day\": [{}], \"by_project\": [{}], \"reason\": null, \"vendor\": {}}}",
        super::workers::json_escape(&account.name),
        by_day.join(", "),
        by_project.join(", "),
        super::workers::json_escape(&account.vendor),
    )
}

/// Every configured project's resolved path — [`seatstate::
/// nexus_agent_names`]'s own fleet scope, matching `commands::dispatch`'s
/// `is_nexus_role` exclusion (card `20261115-b-234610`): a project still on
/// a `<<PLACEHOLDER: ...>>` path contributes no routing log.
fn project_roots(config: &Config) -> Vec<PathBuf> {
    config
        .projects
        .values()
        .filter_map(|project| project_path(project).map(Path::to_path_buf))
        .collect()
}

/// Fail-open `herdr agent list` for [`LiveConfig::list`], using the shared
/// retried listing helper. Returns the payload when the last attempt
/// produced a usable `agents` array, or the last attempt's failure kind and
/// diagnostic so every capped seat resolves to unknown (never 0) with the
/// cause named. Card `20261209-b-648fa2`.
fn fetch_live_agent_list_payload(
) -> Result<serde_json::Value, mv_engine::mv_herdr::run::AgentListFailure> {
    let result = mv_engine::mv_herdr::run::list_agents_detailed()?;
    result
        .payload
        .ok_or(mv_engine::mv_herdr::run::AgentListError::Protocol.into())
}

fn herdr_unreachable_label(kind: Option<&mv_engine::mv_herdr::run::AgentListFailure>) -> String {
    match kind {
        Some(kind) => format!("Herdr unreachable: {kind}"),
        None => "Herdr unreachable".to_owned(),
    }
}

impl AccountsSource for LiveConfig {
    fn list(&self) -> Result<Vec<String>, Failure> {
        let grants =
            GrantReservations::load(&self.state_dir, mv_core::time::now_utc().unix_timestamp())?;
        let mut lines = vec![format!(
            "{:<18} {:<16} {:<12} CONFIG DIR",
            "ACCOUNT", "POOL", "STATE"
        )];
        lines.extend(super::board_data::admission_degraded_lines(&self.state_dir));
        let mut accounts: Vec<_> = self.config.accounts.values().collect();
        accounts.sort_by(|a, b| a.name.cmp(&b.name));

        let mut by_vendor: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for account in &accounts {
            by_vendor
                .entry(account.vendor.as_str())
                .or_default()
                .push(account.name.as_str());
        }
        // Python's `cmd_accounts` plain listing builds one `AccountSelector`
        // for the whole render with `read_only=_read_only_mode(args)`, and
        // every breaker check it makes — this account's own pool and each
        // same-vendor sibling's — persists the gauge-reopen/gauge-exhausted
        // corrections through that one flag. There is no `--read-only` flag
        // on `accounts` itself (only on report commands like `tasks`), so
        // `MULTIVERSE_READ_ONLY` is the only gate, same as `usage` below.
        let read_only = std::env::var("MULTIVERSE_READ_ONLY").is_ok_and(|value| value == "1");
        let stored_gauges = mv_state::gauge::load(&self.state_dir);
        let now = mv_core::time::now_utc();
        let mut seat_gauges: BTreeMap<String, GaugeEntry> = BTreeMap::new();
        for account in &accounts {
            if let Some(entry) =
                read_seat_gauge(account, &self.state_dir, &stored_gauges, now).display
            {
                seat_gauges.insert(account.name.clone(), entry);
            }
        }
        // Nexus panes are displayed separately as informational occupancy.
        // Worker caps use the shared routed-task snapshot below.
        let nexus_agents = seatstate::nexus_agent_names(&project_roots(&self.config));
        // Sweep's cap/resume escalation (`breaker::write_evidence`, called
        // from `sweep_nudges.rs`) writes into whichever project it was
        // sweeping, so a pool's evidence can land under any configured
        // project — the same scope `nexus_agents` above already reads.
        let project_root_bufs = project_roots(&self.config);
        let evidence_roots: Vec<&Path> = project_root_bufs.iter().map(PathBuf::as_path).collect();
        let fleet_prefer = selector::load_fleet_prefer(&self.state_dir);

        // Backlog `20261206-b-210f69`: resolve seat caps once and fetch
        // Herdr's `agent list` at most once per `accounts` invocation, sharing
        // that snapshot across every main row and same-vendor sibling row
        // instead of calling `live_seat_open_counts` per row (up to C^2 calls
        // for C capped seats of one vendor). Uncapped fleets still make zero
        // Herdr calls; an unreachable or malformed listing leaves every capped
        // seat's count `None` (unknown, never 0).
        let caps: BTreeMap<&str, Option<u32>> = accounts
            .iter()
            .map(|account| {
                (
                    account.name.as_str(),
                    seatstate::get_cap(&self.state_dir, &account.name)
                        .ok()
                        .flatten(),
                )
            })
            .collect();
        let live_agent_listing = caps
            .values()
            .any(Option::is_some)
            .then(fetch_live_agent_list_payload);
        let listing_error = live_agent_listing
            .as_ref()
            .and_then(|result| result.as_ref().err())
            .cloned();
        let live_agent_payload = live_agent_listing.and_then(Result::ok);
        let cap_counts = live_agent_payload
            .as_ref()
            .and_then(|payload| seatstate::cap_counts_from_payload(&self.config, payload, now));
        let live_counts: BTreeMap<&str, Option<seatstate::SeatOpenCounts>> = accounts
            .iter()
            .filter_map(|account| {
                caps.get(account.name.as_str()).copied().flatten()?;
                let counts = cap_counts.as_ref().map(|map| seatstate::SeatOpenCounts {
                    workers: map.get(&account.short).copied().unwrap_or(0),
                    nexus: live_agent_payload
                        .as_ref()
                        .and_then(|payload| {
                            seatstate::seat_open_counts_from_payload(
                                payload,
                                &account.short,
                                &nexus_agents,
                            )
                        })
                        .map_or(0, |counts| counts.nexus),
                });
                Some((account.name.as_str(), counts))
            })
            .collect();

        for account in accounts {
            if !read_only {
                if let Err(error) = breaker::pool_status_persisting(&self.state_dir, &account.pool)
                {
                    lines.push(super::board_data::admission_degraded_line(&error));
                }
            }
            let cap = caps.get(account.name.as_str()).copied().flatten();
            let counts = live_counts.get(account.name.as_str()).copied().flatten();
            let live_open_count = counts.map(|c| c.workers);
            let mut state = account_state_with_gauge(
                &self.config,
                &self.state_dir,
                seat_gauges.get(&account.name),
                account,
                live_open_count,
                &selector::HttpLocalLivenessProbe,
            );
            if live_open_count.is_none() {
                if let Some(kind) = &listing_error {
                    if state == "open: unknown (Herdr unreachable)" {
                        state = format!("open: unknown (Herdr unreachable: {kind})");
                    }
                }
            }
            let marker = if account.config_dir.is_placeholder() {
                "  ← placeholder"
            } else {
                ""
            };
            lines.push(format!(
                "{:<18} {:<16} {:<12} {}={}{marker}",
                sanitize_field(&account.name),
                sanitize_field(&account.pool),
                sanitize_field(&state),
                sanitize_field(&account.config_dir_var),
                sanitize_field(account.config_dir.as_raw())
            ));

            for detail in grants.for_seat(Some(&account.name)).text_lines() {
                lines.push(format!("{:<18} {detail}", ""));
            }

            // Evidence only, never an automatic trip (card
            // `20261118-b-75220a` step 1) — an operator decides by hand.
            if let Some(evidence) = breaker::recent_evidence(&evidence_roots, &account.pool, now) {
                lines.push(format!(
                    "{:<18} ⚠ {} sweep escalation(s) since {}, latest: {}",
                    "",
                    evidence.count,
                    mv_core::time::format_seconds_utc(evidence.earliest_at),
                    sanitize_field(&evidence.latest_path.display().to_string()),
                ));
            }

            if let Some(entry) = seat_gauges.get(&account.name) {
                for detail in quota_lines(entry) {
                    lines.push(format!("{:<18} ⛁ quota: {}", "", sanitize_field(&detail)));
                }
            }
            if let Some(cap) = cap {
                match counts {
                    // Card `20261115-b-234610`: a seat with its own
                    // `nexus_slots` shows the worker/Nexus split rather
                    // than one merged count — `nexus_slots = 0` (the
                    // default) keeps this line exactly as it always read.
                    Some(seatstate::SeatOpenCounts { workers, nexus })
                        if account.nexus_slots > 0 =>
                    {
                        lines.push(format!(
                            "{:<18} ⛁ open: workers {}, nexus {nexus}/{} (not counted)",
                            "",
                            cap_count_detail(workers, cap),
                            account.nexus_slots
                        ));
                    }
                    Some(seatstate::SeatOpenCounts { workers, .. }) => lines.push(format!(
                        "{:<18} ⛁ open: {}",
                        "",
                        cap_count_detail(workers, cap)
                    )),
                    None => lines.push(format!(
                        "{:<18} ⛁ open: unknown (cap: {cap}; {})",
                        "",
                        sanitize_field(&herdr_unreachable_label(listing_error.as_ref()))
                    )),
                }
            }
            if fleet_prefer.len() > 1 {
                if let Some(rank) = fleet_prefer.iter().position(|name| name == &account.name) {
                    lines.push(format!(
                        "{:<18} ⛁ prefer: #{} in fleet preference ({}; \
                         `accounts prefer --clear` to drop this)",
                        "",
                        rank + 1,
                        sanitize_field(&fleet_prefer.join(" → ")),
                    ));
                }
            } else if seatstate::is_preferred(&self.state_dir, &account.name).unwrap_or(false) {
                lines.push(format!(
                    "{:<18} ⛁ prefer: ahead of its same-kind siblings \
                     (`accounts prefer --clear` to drop this)",
                    ""
                ));
            }

            let mut siblings: Vec<&str> = by_vendor
                .get(account.vendor.as_str())
                .into_iter()
                .flatten()
                .copied()
                .filter(|name| {
                    *name != account.name && self.config.accounts[*name].pool != account.pool
                })
                .collect();
            siblings.sort_unstable();
            for sibling_name in siblings {
                let sibling = &self.config.accounts[sibling_name];
                if !read_only {
                    if let Err(error) =
                        breaker::pool_status_persisting(&self.state_dir, &sibling.pool)
                    {
                        lines.push(super::board_data::admission_degraded_line(&error));
                    }
                }
                let sibling_live_open_count = live_counts
                    .get(sibling.name.as_str())
                    .copied()
                    .flatten()
                    .map(|c| c.workers);
                let mut sibling_state = account_state_with_gauge(
                    &self.config,
                    &self.state_dir,
                    seat_gauges.get(&sibling.name),
                    sibling,
                    sibling_live_open_count,
                    &selector::HttpLocalLivenessProbe,
                );
                if sibling_live_open_count.is_none() {
                    if let Some(kind) = &listing_error {
                        if sibling_state == "open: unknown (Herdr unreachable)" {
                            sibling_state = format!("open: unknown (Herdr unreachable: {kind})");
                        }
                    }
                }
                lines.push(format!(
                    "{:<18} ↳ same vendor ({}): {} on {} — {}",
                    "",
                    sanitize_field(&account.vendor),
                    sanitize_field(sibling_name),
                    sanitize_field(&sibling.pool),
                    sanitize_field(&sibling_state)
                ));
            }
        }
        lines.extend(grants.for_seat(None).text_lines());
        Ok(lines)
    }

    fn trip(
        &self,
        pool: &str,
        kind: Option<&str>,
        until: Option<&str>,
    ) -> Result<Vec<String>, Failure> {
        let status = breaker::manual_trip(
            &self.state_dir,
            pool,
            self.pool_vendor(pool, false)?,
            kind,
            until,
        )
        .map_err(|error| Failure::Operation(error.to_string()))?;
        Ok(trip_confirmation(
            pool,
            kind.unwrap_or("rolling"),
            until,
            &status,
        ))
    }

    fn reset(&self, pool: &str) -> Result<Vec<String>, Failure> {
        self.pool_vendor(pool, true)?;
        let status = breaker::pool_status(&self.state_dir, pool)
            .map_err(|error| Failure::Operation(error.to_string()))?;
        // Card `20261103-b-09f3fc` / Python `cli.py` cmd_accounts reset:
        // snapshot stranded panes fail-open *before* the breaker closes.
        // An unreachable Herdr (or a forbidden real-binary fallback) means
        // nothing is snapshotted, matching `listing.ok` being false.
        let exempted = snapshot_stranded_panes(&self.config, pool)?;
        breaker::manual_reset(&self.state_dir, pool)
            .map_err(|error| Failure::Operation(error.to_string()))?;
        let mut lines = reset_confirmation(pool, &status);
        if !exempted.is_empty() {
            lines.push(format!(
                "reset {}: {} still-stranded pane(s) exempted from \
                 re-tripping until they show new text: {}.",
                sanitize_field(pool),
                exempted.len(),
                sanitize_field(&exempted.join(", ")),
            ));
        }
        Ok(lines)
    }

    /// `json`: [`render_usage_json`] instead of [`render_usage_text`],
    /// both built from the same [`LiveConfig::usage_rows`] computation.
    fn usage(&self, detail: Option<&str>, json: bool) -> Result<Vec<String>, Failure> {
        if let Some(name) = detail {
            return self.usage_detail(name, json);
        }
        let grants =
            GrantReservations::load(&self.state_dir, mv_core::time::now_utc().unix_timestamp())?;
        let rows = self.usage_rows(&grants);
        Ok(if json {
            vec![render_usage_json(&rows)]
        } else {
            render_usage_text(&rows)
        })
    }

    fn limit(&self, seat: &str, cap: Option<u32>) -> Result<(), Failure> {
        let name = self.seat_name(seat)?;
        seatstate::set_cap(&self.state_dir, name, cap)
            .map_err(|error| Failure::Operation(error.to_string()))?;
        match cap {
            Some(cap) => println!(
                "{}: capped at {cap} open agent{} fleet-wide.",
                sanitize_field(name),
                if cap == 1 { "" } else { "s" }
            ),
            None => println!("{}: uncapped.", sanitize_field(name)),
        }
        Ok(())
    }
    fn lend(&self, seat: &str, lend: bool) -> Result<(), Failure> {
        let name = self.seat_name(seat)?;
        seatstate::set_lend(&self.state_dir, name, lend)
            .map_err(|error| Failure::Operation(error.to_string()))?;
        if lend {
            println!("{}: lent — back in its chains.", sanitize_field(name));
        } else {
            println!(
                "{}: not lent — pulled from every chain until turned back on.",
                sanitize_field(name)
            );
        }
        Ok(())
    }
    /// `--clear` names no seat (`args::command`'s "prefer" subcommand
    /// makes `seat` `required_unless_present("clear")`), so clearing
    /// drops both the ordered fleet preference (`fleet-prefer.json`) and
    /// every configured seat's `seat-state.json` flag.
    fn prefer(&self, seats: &[String], clear: bool) -> Result<(), Failure> {
        // Refuse before changing the ordered preference if seat flags cannot
        // be read; the locked writers below recheck under their own lock.
        mv_state::seatstate_store::load(&self.state_dir)
            .map_err(|error| Failure::Operation(error.to_string()))?;
        if clear {
            selector::clear_fleet_prefer(&self.state_dir).map_err(Failure::Operation)?;
            for account in self.config.accounts.values() {
                seatstate::set_prefer(&self.state_dir, &account.name, false)
                    .map_err(|error| Failure::Operation(error.to_string()))?;
            }
            println!("cleared every seat preference — chains follow config order again.");
            return Ok(());
        }
        if seats.is_empty() {
            return Err(Failure::Operation(
                "accounts prefer requires a seat or --clear".to_owned(),
            ));
        }
        let mut resolved = Vec::with_capacity(seats.len());
        let mut seen = std::collections::HashSet::new();
        for seat in seats {
            let name = self.seat_name(seat)?.to_owned();
            if seen.insert(name.clone()) {
                resolved.push(name);
            }
        }
        selector::save_fleet_prefer(&self.state_dir, &resolved).map_err(Failure::Operation)?;
        if resolved.len() == 1 {
            let name = &resolved[0];
            let kind = &self.config.accounts[name].kind;
            for other in self.config.accounts.values() {
                if other.name != *name && other.kind == *kind {
                    seatstate::set_prefer(&self.state_dir, &other.name, false)
                        .map_err(|error| Failure::Operation(error.to_string()))?;
                }
            }
            seatstate::set_prefer(&self.state_dir, name, true)
                .map_err(|error| Failure::Operation(error.to_string()))?;
            println!(
                "{}: ahead of every same-kind sibling in its chains now.",
                sanitize_field(name)
            );
        } else {
            let preferred_set: std::collections::HashSet<&str> =
                resolved.iter().map(String::as_str).collect();
            for account in self.config.accounts.values() {
                seatstate::set_prefer(
                    &self.state_dir,
                    &account.name,
                    preferred_set.contains(account.name.as_str()),
                )
                .map_err(|error| Failure::Operation(error.to_string()))?;
            }
            println!(
                "fleet seat preference set: {} (chains try these first when eligible; \
                 `accounts prefer --clear` to drop).",
                sanitize_field(&resolved.join(" → "))
            );
        }
        Ok(())
    }

    /// Card `20261203-b-fb7134`: the usage statusLine lives in the seat's
    /// own `<config_dir>/settings.json`, so each Claude account reports its
    /// own pool. Only the `statusLine` key changes (see
    /// [`mv_engine::usage::set_claude_statusline`] and
    /// [`mv_engine::usage::remove_claude_statusline`]). A
    /// symlinked `settings.json` is written through to its target.
    fn statusline(&self, request: &StatusLineRequest<'_>) -> Result<Vec<String>, Failure> {
        let name = self.seat_name(request.account)?;
        let account = &self.config.accounts[name];
        if account.kind != "claude" {
            return Err(Failure::AccountSelection(format!(
                "{name} is a kind = {:?} seat; the usage statusLine is for kind = \"claude\" seats only",
                account.kind
            )));
        }
        let Some(config_dir) = account.config_dir.value() else {
            return Err(Failure::Config(format!(
                "{name}'s config_dir is still a placeholder; set it before installing a statusLine"
            )));
        };
        let config_dir = Path::new(config_dir);
        if !config_dir.is_dir() {
            return Err(Failure::Config(format!(
                "{name}'s config_dir {} is not a directory",
                config_dir.display()
            )));
        }
        let path = config_dir.join(CLAUDE_SETTINGS_FILE);
        let target = if path.is_symlink() {
            super::canonical(&path).map_err(|error| {
                Failure::Operation(format!("cannot resolve {}: {error}", path.display()))
            })?
        } else {
            path.clone()
        };
        let before = match std::fs::read_to_string(&target) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(Failure::Operation(format!(
                    "cannot read {}: {error}",
                    target.display()
                )))
            }
        };
        let after = if request.uninstall {
            mv_engine::usage::remove_claude_statusline(before.as_deref(), request.force)
        } else {
            let state_dir = std::path::absolute(&self.state_dir).map_err(|error| {
                Failure::Operation(format!(
                    "cannot resolve the state dir {}: {error}",
                    self.state_dir.display()
                ))
            })?;
            let command = statusline_command(&account.pool, &state_dir);
            mv_engine::usage::set_claude_statusline(before.as_deref(), &command, request.force)
        }
        .map_err(|message| Failure::Operation(format!("{}: {message}", path.display())))?;
        let Some(after) = after else {
            let outcome = if request.uninstall {
                "has no usage statusLine; nothing to remove"
            } else {
                "already has this usage statusLine; nothing to change"
            };
            return Ok(vec![format!(
                "{}: {} {outcome}.",
                sanitize_field(name),
                sanitize_field(&path.display().to_string())
            )]);
        };
        let mut lines = settings_diff(&path, before.as_deref(), &after);
        if request.dry_run {
            lines.push(format!(
                "dry run: {} not written.",
                sanitize_field(&path.display().to_string())
            ));
            return Ok(lines);
        }
        mv_core::atomic::write_atomic(&target, after.as_bytes()).map_err(|error| {
            Failure::Operation(format!("cannot write {}: {error}", target.display()))
        })?;
        lines.push(if request.uninstall {
            format!(
                "{}: removed the usage statusLine from {}.",
                sanitize_field(name),
                sanitize_field(&path.display().to_string())
            )
        } else {
            format!(
                "{}: installed the usage statusLine in {} (pool {}).",
                sanitize_field(name),
                sanitize_field(&path.display().to_string()),
                sanitize_field(&account.pool)
            )
        });
        Ok(lines)
    }
}

// --- Claude Home seat-usage file (card `20261204-b-f8e69e`) -----------

/// Default location of Home's Claude seat-usage file, relative to the fleet
/// state dir. Overridden by `[accounts.<name>].usage_file`.
const CLAUDE_SEAT_USAGE_RELATIVE: &str = "home/.multiverse/seat-usage/claude.json";

/// Weekly window duration in minutes (7 days), matching `quota_lines` and
/// `selector::QuotaSnapshot::headroom` pacing.
const WEEKLY_WINDOW_MINUTES: u32 = 10_080;

/// Supported major version of Home's `seat-usage/claude.json` provider schema
/// (card `20261204-b-6550ff`). Files without a `version` field remain accepted
/// as pre-v1; unknown major versions return `None` ("unknown"), never an error.
const CLAUDE_SEAT_USAGE_MAJOR_VERSION: u64 = 1;

/// Resolve the Claude seat-usage file path: explicit per-account
/// `usage_file` first, else `<state_dir>/home/.multiverse/seat-usage/claude.json`.
pub(crate) fn claude_seat_usage_path(state_dir: &Path, configured: Option<&Path>) -> PathBuf {
    match configured {
        Some(path) => path.to_path_buf(),
        None => mv_core::path::join(state_dir, CLAUDE_SEAT_USAGE_RELATIVE),
    }
}

fn parse_schema_major_version(value: &super::board_data::Json) -> Option<u64> {
    if let Some(major) = value.as_u64() {
        return Some(major);
    }
    let raw = value.as_str()?.trim();
    let raw = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    let core = raw.split(['-', '+']).next()?;
    if core.is_empty() {
        return None;
    }
    let mut parts = core.split('.');
    let major_str = parts.next()?;
    if major_str.is_empty() || !major_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if parts.any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    major_str.parse::<u64>().ok()
}

fn parse_headroom_object(value: &super::board_data::Json) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    let Some(entries) = value.as_object() else {
        return out;
    };
    for (window, item) in entries {
        if window == "source" {
            continue;
        }
        let number = item.as_f64().or_else(|| {
            item.get("headroom")
                .or_else(|| item.get("remaining"))
                .or_else(|| item.get("left"))
                .or_else(|| item.get("percent_left"))
                .and_then(super::board_data::Json::as_f64)
        });
        if let Some(n) = number {
            out.insert(window.clone(), n);
        }
    }
    out
}

fn parse_projected_field(
    value: &super::board_data::Json,
) -> (Option<time::OffsetDateTime>, Option<time::OffsetDateTime>) {
    if value.is_null() {
        return (None, None);
    }
    if let Some(raw) = value.as_str() {
        return (parse_iso_utc(raw), None);
    }
    if value.as_object().is_some() {
        let primary = value
            .get("weekly")
            .or_else(|| value.get("7d"))
            .and_then(super::board_data::Json::as_str)
            .and_then(parse_iso_utc);
        let secondary = value
            .get("five_hour")
            .or_else(|| value.get("5h"))
            .and_then(super::board_data::Json::as_str)
            .and_then(parse_iso_utc);
        return (primary, secondary);
    }
    (None, None)
}

fn parse_claude_v1_metadata(
    root: &super::board_data::Json,
    per_account: &[super::board_data::Json],
    account_room_flags: &[bool],
) -> selector::GaugeV1Metadata {
    use super::board_data::Json;

    let mut meta = selector::GaugeV1Metadata::default();
    let projection = root.get("projection");

    // 1. Summary headroom per window (falling back to min per-account headroom).
    if let Some(headroom) = root.get("headroom") {
        meta.headroom = parse_headroom_object(headroom);
    }
    if meta.headroom.is_empty() {
        for entry in per_account {
            if let Some(headroom) = entry.get("headroom") {
                for (window, value) in parse_headroom_object(headroom) {
                    meta.headroom
                        .entry(window)
                        .and_modify(|current| *current = current.min(value))
                        .or_insert(value);
                }
            }
        }
    }

    // 2. rate_per_hour (scalar or per-window object, top-level, projection, or per-account).
    if let Some(rate_val) = root
        .get("rate_per_hour")
        .or_else(|| projection.and_then(|p| p.get("rate_per_hour")))
    {
        if let Some(rate) = rate_val.as_f64().filter(|r| *r >= 0.0) {
            meta.rate_per_hour = Some(rate);
        } else if let Some(entries) = rate_val.as_object() {
            for (window, item) in entries {
                if window == "source" {
                    continue;
                }
                if let Some(rate) = item.as_f64().filter(|r| *r >= 0.0) {
                    meta.rate_per_hour_windows.insert(window.clone(), rate);
                }
            }
        }
    } else {
        for entry in per_account {
            if let Some(rate) = entry
                .get("rate_per_hour")
                .and_then(Json::as_f64)
                .filter(|r| *r >= 0.0)
            {
                meta.rate_per_hour = Some(meta.rate_per_hour.map_or(rate, |cur| cur.max(rate)));
            }
        }
    }

    // 3. projected_threshold_at (top-level / projection, else earliest per-account).
    let (proj_primary, proj_secondary) = if let Some(value) = root
        .get("projected_threshold_at")
        .or_else(|| projection.and_then(|p| p.get("projected_threshold_at")))
    {
        parse_projected_field(value)
    } else {
        let mut primary: Option<time::OffsetDateTime> = None;
        let mut secondary: Option<time::OffsetDateTime> = None;
        for entry in per_account {
            if let Some(value) = entry.get("projected_threshold_at") {
                let (p, s) = parse_projected_field(value);
                if let Some(ts) = p {
                    primary = Some(primary.map_or(ts, |cur| cur.min(ts)));
                }
                if let Some(ts) = s {
                    secondary = Some(secondary.map_or(ts, |cur| cur.min(ts)));
                }
            }
        }
        (primary, secondary)
    };
    meta.projected_threshold_at = proj_primary.map(mv_core::time::format_seconds_utc);
    meta.projected_threshold_at_secondary = proj_secondary.map(mv_core::time::format_seconds_utc);

    // 4. Projection warnings.
    if let Some(warnings) = root
        .get("projection_warnings")
        .or_else(|| root.get("warnings"))
        .or_else(|| projection.and_then(|p| p.get("warnings")))
        .and_then(Json::as_array)
    {
        for item in warnings {
            let text = item.as_str().or_else(|| {
                item.get("message")
                    .or_else(|| item.get("warning"))
                    .or_else(|| item.get("code"))
                    .and_then(Json::as_str)
            });
            if let Some(text) = text.map(str::trim).filter(|s| !s.is_empty()) {
                meta.projection_warnings.push(text.to_owned());
            }
        }
    }

    // 5. rate_limited_until (top-level, else earliest across all eligible accounts).
    let rate_limited = match root.get("rate_limited_until") {
        Some(value) if value.is_null() => None,
        Some(value) => value.as_str().and_then(parse_iso_utc),
        None => {
            let with_room_indices: Vec<usize> = account_room_flags
                .iter()
                .enumerate()
                .filter_map(|(idx, has_room)| has_room.then_some(idx))
                .collect();
            let scope: Vec<usize> = if with_room_indices.is_empty() {
                (0..per_account.len()).collect()
            } else {
                with_room_indices
            };
            if scope.is_empty() {
                None
            } else {
                let parsed: Option<Vec<time::OffsetDateTime>> = scope
                    .into_iter()
                    .map(|idx| {
                        per_account[idx]
                            .get("rate_limited_until")
                            .and_then(Json::as_str)
                            .and_then(parse_iso_utc)
                    })
                    .collect();
                parsed.and_then(|mut times| times.drain(..).min())
            }
        }
    };
    meta.rate_limited_until = rate_limited.map(mv_core::time::format_seconds_utc);

    // 6. in_flight (top-level, else sum of per-account counts).
    meta.in_flight = match root.get("in_flight") {
        Some(value) if value.is_null() => None,
        Some(value) => value.as_u64(),
        None => {
            let mut found = false;
            let mut total: u64 = 0;
            for entry in per_account {
                if let Some(count) = entry.get("in_flight").and_then(Json::as_u64) {
                    found = true;
                    total = total.saturating_add(count);
                }
            }
            found.then_some(total)
        }
    };

    meta
}

fn parse_iso_utc(raw: &str) -> Option<time::OffsetDateTime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(parsed) = breaker::parse_stored_timestamp(trimmed) {
        return Some(parsed.to_offset(time::UtcOffset::UTC));
    }
    let utc_min = time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]Z");
    if let Ok(naive) = time::PrimitiveDateTime::parse(trimmed, &utc_min) {
        return Some(naive.assume_utc());
    }
    let offset_min = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute][offset_hour sign:mandatory]:[offset_minute]"
    );
    time::OffsetDateTime::parse(trimmed, &offset_min)
        .ok()
        .map(|instant| instant.to_offset(time::UtcOffset::UTC))
}

/// Defensively parse Home's `seat-usage/claude.json` into a normalized
/// [`GaugeEntry`] without filtering on staleness (callers apply
/// [`entry_is_stale`] so `accounts usage --json` can still report
/// `stale: true`). Unknown major schema versions return `None` ("unknown"),
/// staleness prefers `observed_at` over `checked_utc`, and the `source` field
/// is intentionally ignored and never copied into the returned gauge.
fn parse_claude_seat_usage(text: &str) -> Option<GaugeEntry> {
    use super::board_data::{Json, JsonParser};

    let root = JsonParser::parse(text)?;
    let _ = root.as_object()?;
    if let Some(version) = root.get("version") {
        if parse_schema_major_version(version) != Some(CLAUDE_SEAT_USAGE_MAJOR_VERSION) {
            return None;
        }
    }
    if let Some(seat) = root.get("seat") {
        if seat.as_str() != Some("claude") {
            return None;
        }
    }
    let state = root.get("state")?.as_str()?;
    let (exhausted, state_rate_limited) = match state {
        "available" => (false, false),
        "exhausted" => (true, false),
        "rate_limited" => (false, true),
        "unavailable" => return None,
        _ => return None,
    };
    let observed_at = match root.get("observed_at") {
        None => None,
        Some(value) if value.is_null() => None,
        Some(value) => Some(parse_iso_utc(value.as_str()?)?),
    };
    let checked_at = match root.get("checked_utc") {
        None => None,
        Some(value) if value.is_null() => None,
        Some(value) => Some(parse_iso_utc(value.as_str()?)?),
    };
    let observation_at = observed_at.or(checked_at)?;
    let reference_now = checked_at.unwrap_or(observation_at);
    let accounts = root.get("accounts").and_then(Json::as_u64)?;
    let with_room = root.get("with_room").and_then(Json::as_u64)?;
    if accounts == 0 || with_room > accounts {
        return None;
    }
    let next_capacity_at = match root.get("next_capacity_at") {
        None => None,
        Some(value) if value.is_null() => None,
        Some(value) => Some(parse_iso_utc(value.as_str()?)?),
    };
    let per_account = root.get("per_account")?.as_array()?;

    let mut worst: Option<(f64, f64, f64)> = None;
    let mut weekly_resets = Vec::new();
    let mut weekly_used_values = Vec::with_capacity(per_account.len());
    let mut account_room_flags = Vec::with_capacity(per_account.len());
    for entry in per_account {
        let _ = entry.as_object()?;
        let weekly_used = entry.get("weekly_used").and_then(Json::as_f64)?;
        let threshold = entry.get("threshold").and_then(Json::as_f64)?;
        if !(0.0..=1.0).contains(&weekly_used) || !(threshold > 0.0 && threshold <= 1.0) {
            return None;
        }
        weekly_used_values.push(weekly_used);
        if let Some(five_hour) = entry.get("five_hour_used") {
            if !five_hour.is_null() {
                let value = five_hour.as_f64()?;
                if !(0.0..=1.0).contains(&value) {
                    return None;
                }
            }
        }
        if let Some(raw_reset) = entry.get("weekly_resets") {
            if !raw_reset.is_null() {
                weekly_resets.push(parse_iso_utc(raw_reset.as_str()?)?);
            }
        }
        account_room_flags.push(weekly_used < threshold);
        let ratio = weekly_used / threshold;
        let is_worse = worst.is_none_or(|(best_ratio, best_used, _)| {
            ratio > best_ratio || (ratio == best_ratio && weekly_used > best_used)
        });
        if is_worse {
            worst = Some((ratio, weekly_used, threshold));
        }
    }

    let v1_meta = parse_claude_v1_metadata(&root, per_account, &account_room_flags);

    let weekly_left_piece = gateway_weekly_left_piece(&weekly_used_values);
    let (percent_left, label) = match worst {
        Some((ratio, weekly_used, threshold)) => {
            let worst_used = (ratio * 100.0).clamp(0.0, 100.0).round();
            // Availability is a pool property: one nearly full account must
            // not impose the selector's hard ceiling on the whole gateway.
            let left = if exhausted {
                0.0
            } else {
                100.0 * with_room as f64 / accounts as f64
            };
            let used_pct = (weekly_used * 100.0).round() as u64;
            let threshold_pct = (threshold * 100.0).round() as u64;
            (
                Some(left),
                format!(
                    "pacing: {with_room}/{accounts} seats with room before reset{weekly_left_piece} · worst {}% used ({used_pct}%/{threshold_pct}% weekly)",
                    display_percent(worst_used),
                ),
            )
        }
        None if exhausted && with_room == 0 => (
            Some(0.0),
            format!("pacing: {with_room}/{accounts} seats with room · weekly limit"),
        ),
        None if state_rate_limited && v1_meta.rate_limited_until.is_some() => (
            None,
            format!("pacing: {with_room}/{accounts} seats with room · rate limited"),
        ),
        None => return None,
    };

    let reset_at = weekly_resets
        .iter()
        .copied()
        .filter(|instant| *instant > reference_now)
        .min()
        .or_else(|| weekly_resets.into_iter().min())
        .or(next_capacity_at);

    let mut gauge = GaugeEntry {
        vendor: Some("claude".to_owned()),
        percent_left,
        label: Some(label),
        resets_at: reset_at.map(mv_core::time::format_seconds_utc),
        observed_at: Some(mv_core::time::format_seconds_utc(observation_at)),
        window_minutes: Some(WEEKLY_WINDOW_MINUTES),
        ..Default::default()
    };
    selector::apply_gauge_v1_metadata(&mut gauge, &v1_meta);
    Some(gauge)
}

fn read_claude_seat_usage_raw(state_dir: &Path, configured: Option<&Path>) -> Option<GaugeEntry> {
    // A kind/vendor match alone never opts a subscription into the gateway.
    let path = claude_seat_usage_path(state_dir, Some(configured?));
    let text = std::fs::read_to_string(path).ok()?;
    parse_claude_seat_usage(&text)
}

/// Mean of `(1 - weekly_used)` across counted seats, as ` · ~R% weekly left`.
fn gateway_weekly_left_piece(weekly_used: &[f64]) -> String {
    match mean_weekly_left_percent(weekly_used) {
        Some(left) => format!(" · ~{left}% weekly left"),
        None => String::new(),
    }
}

fn mean_weekly_left_percent(weekly_used: &[f64]) -> Option<u64> {
    if weekly_used.is_empty() {
        return None;
    }
    let n = weekly_used.len() as f64;
    let mean_left = weekly_used.iter().map(|used| 1.0 - *used).sum::<f64>() / n;
    Some((mean_left * 100.0).clamp(0.0, 100.0).round() as u64)
}

/// Current (`pacing:`) and pre-wording (`pool …`) gateway summaries.
pub(crate) fn claude_label_is_gateway_summary(label: &str) -> bool {
    label.starts_with("pacing:") || label.starts_with("pool ")
}

fn claude_label_is_gateway_pool(label: &str) -> bool {
    claude_label_is_gateway_summary(label)
        || label.contains(" with room · ")
        || label.contains(" seats with room")
}

/// Discard gateway gauges left on an independent subscription by older
/// releases. The summary shape identifies both legacy and current pool
/// readings; a newer gateway observation must not mask its own sidecar.
pub(crate) fn claude_gauge_matches_account(account: &Account, entry: &GaugeEntry) -> bool {
    account.usage_file.is_some()
        || !entry
            .label
            .as_deref()
            .is_some_and(claude_label_is_gateway_pool)
}

fn merge_claude_seat_gauge(
    reading: &GaugeEntry,
    previous: Option<&GaugeEntry>,
) -> Option<GaugeEntry> {
    let observed_at = reading
        .observed_at
        .as_deref()
        .and_then(breaker::parse_stored_timestamp)?;
    if previous.is_some_and(|entry| {
        entry
            .observed_at
            .as_deref()
            .into_iter()
            .chain(limits::secondary_observed_at(entry))
            .filter_map(breaker::parse_stored_timestamp)
            .any(|stored_at| stored_at > observed_at)
    }) {
        return None;
    }
    let mut entry = previous.cloned().unwrap_or_default();
    entry.vendor = Some("claude".to_owned());
    entry.percent_left = reading.percent_left;
    entry.label = reading.label.clone();
    entry.resets_at = reading.resets_at.clone();
    entry.window_minutes = reading.window_minutes;
    entry.percent_left_secondary = None;
    entry.label_secondary = None;
    entry.resets_at_secondary = None;
    entry.window_minutes_secondary = None;
    entry.extra.remove("observed_at_secondary");
    selector::copy_gauge_v1_metadata(reading, &mut entry);
    entry.observed_at = reading.observed_at.clone();
    Some(entry)
}

// --- Claude usage statusLine (card `20261203-b-fb7134`) -----------------

/// The Claude Code settings file, directly inside a seat's `config_dir`,
/// whose `statusLine` key the install edits.
const CLAUDE_SETTINGS_FILE: &str = "settings.json";

/// Bound on how much statusLine stdin `--emit` reads. Real payloads are a
/// few kilobytes.
const STATUSLINE_STDIN_LIMIT: u64 = 1 << 20;

/// `accounts statusline --emit POOL [--state-dir DIR]`: the command Claude
/// Code runs for the status bar. It reads stdin, writes the pool's
/// sidecar, and prints one line. It always exits 0 with some line, even
/// on a panic, because a failing statusLine command blanks the user's
/// status bar. A missing or relative `--state-dir` writes nothing. A
/// relative path would resolve against whatever directory Claude Code was
/// started in.
fn emit_statusline(pool: &str, state_dir: Option<&Path>) {
    use std::io::{Read, Write};
    std::panic::set_hook(Box::new(|_| {}));
    let state_dir = state_dir.filter(|dir| dir.is_absolute());
    let line = std::panic::catch_unwind(|| {
        let mut stdin = String::new();
        let _ = std::io::stdin()
            .lock()
            .take(STATUSLINE_STDIN_LIMIT)
            .read_to_string(&mut stdin);
        mv_engine::usage::claude_statusline_emit(
            &stdin,
            pool,
            state_dir,
            mv_core::time::now_utc(),
            mv_core::time::local_datetime,
        )
    })
    .unwrap_or_else(|_| mv_engine::usage::CLAUDE_STATUSLINE_FALLBACK.to_owned());
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// How a command run later, outside the fleet's environment — the Claude
/// Code status line, the `timer` job — re-invokes this binary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SelfInvocation {
    /// `MULTIVERSE_INVOCATION`, trimmed: a shell command, which the plugin
    /// wrapper sets to its single-quoted script-derived `bin/multiverse`.
    Shell(String),
    /// This binary's path as the OS reports it, never canonicalized. Run
    /// through a `PATH` symlink, it stays that symlink, so a job written
    /// today follows the link when it is relinked to a newer release
    /// instead of pinning today's versioned plugin checkout (which an
    /// upgrade replaces). Linux's `current_exe` reads `/proc/self/exe`,
    /// which the kernel has already resolved.
    Exe(PathBuf),
}

impl SelfInvocation {
    /// `MULTIVERSE_INVOCATION` first, then `current_exe()`.
    pub(crate) fn from_process() -> Option<Self> {
        Self::resolve(
            std::env::var("MULTIVERSE_INVOCATION").ok().as_deref(),
            std::env::current_exe().ok(),
        )
    }

    /// [`Self::from_process`] over explicit inputs. A blank invocation is
    /// unset.
    pub(crate) fn resolve(invocation: Option<&str>, current_exe: Option<PathBuf>) -> Option<Self> {
        invocation
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| Self::Shell(value.to_owned()))
            .or_else(|| current_exe.map(Self::Exe))
    }

    /// As one shell command: the invocation verbatim, or the quoted path.
    pub(crate) fn shell_command(&self) -> String {
        match self {
            Self::Shell(command) => command.clone(),
            Self::Exe(exe) => shell_word(&exe.to_string_lossy()),
        }
    }
}

/// The shell command the install writes: the plugin wrapper's
/// script-derived `MULTIVERSE_INVOCATION` when set, else this binary's own
/// path, then `--emit` for `pool` with the absolute state dir baked in,
/// because Claude Code runs the command without the fleet's environment.
fn statusline_command(pool: &str, state_dir: &Path) -> String {
    let invocation = SelfInvocation::from_process()
        .map(|invocation| invocation.shell_command())
        .unwrap_or_else(|| "multiverse".to_owned());
    format!(
        "{invocation}{}{} --state-dir {}",
        mv_engine::usage::CLAUDE_STATUSLINE_EMIT_MARKER,
        shell_word(pool),
        shell_word(&state_dir.to_string_lossy())
    )
}

fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// A unified-style diff of one contiguous change from `before` (`None`
/// for a new file) to `after`, with up to two lines of context.
fn settings_diff(path: &Path, before: Option<&str>, after: &str) -> Vec<String> {
    const CONTEXT: usize = 2;
    let old: Vec<&str> = before
        .map(|text| text.lines().collect())
        .unwrap_or_default();
    let new: Vec<&str> = after.lines().collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let lead = prefix.saturating_sub(CONTEXT);
    let trail = CONTEXT.min(suffix);
    let old_end = old.len() - suffix + trail;
    let new_end = new.len() - suffix + trail;
    let mut lines = vec![
        match before {
            Some(_) => format!("--- {}", sanitize_field(&path.display().to_string())),
            None => "--- /dev/null".to_owned(),
        },
        format!("+++ {}", sanitize_field(&path.display().to_string())),
        format!(
            "@@ -{},{} +{},{} @@",
            lead + 1,
            old_end - lead,
            lead + 1,
            new_end - lead
        ),
    ];
    lines.extend(
        old[lead..prefix]
            .iter()
            .map(|line| format!(" {}", sanitize_field(line))),
    );
    lines.extend(
        old[prefix..old.len() - suffix]
            .iter()
            .map(|line| format!("-{}", sanitize_field(line))),
    );
    lines.extend(
        new[prefix..new.len() - suffix]
            .iter()
            .map(|line| format!("+{}", sanitize_field(line))),
    );
    lines.extend(
        old[old.len() - suffix..old_end]
            .iter()
            .map(|line| format!(" {}", sanitize_field(line))),
    );
    lines
}

fn cap_count_detail(open: u32, cap: u32) -> String {
    if open > cap {
        seatstate::cap_status(open, cap)
    } else {
        format!("{open}/{cap}")
    }
}

/// One seat's STATE column, mirroring `accounts.py`'s `_account_state` in
/// the same precedence order: a config-level `available = false` is
/// absolute and checked first, then a still-future `unavailable_until`,
/// then the `lend` toggle (a human's own switch, checked ahead of the
/// breaker so a seat pulled from chains reads as "lent off", never as a
/// stale-looking "FENCED"), then the pool breaker (half-open, then open),
/// then the open-agent cap (`AccountSelector._availability` check 5), then
/// — only once nothing above said otherwise — whether the pool's own
/// last-read usage gauge has drained to or past `[dispatch_min_quota_
/// percent]`.
///
/// Card `20261105-fixer-9d070c`: the cap check takes `live_open_count`
/// already resolved by the caller — via [`seatstate::live_open_count`],
/// the same reader the adjacent "⛁ open: N/cap" line
/// (`LiveConfig::list`)/`review_policy::reviewer_seat_display` already call
/// for their own display — rather than making its own second `agent list`
/// round trip: Python's own `AccountSelector._open_counts` caches this
/// fleet-wide per listing, and a second independent live call here would
/// not only double this surface's own Herdr traffic but also desync this
/// function's own call count from Python's for a conformance scenario
/// scripting a fixed `agent list` reply. `None` reads as "not capped" when
/// [`seatstate::get_cap`] also says so, and as "capped but Herdr
/// unreachable" when it does not. Unknown counts display as unknown;
/// dispatch warns and allows the seat while retaining the fleet-wide limit.
///
/// Card `20261106-b-255666`: the local-liveness gap this doc used to admit
/// (Python's `_availability` check 6, `accounts.py:1114-1123`) is closed —
/// a `vendor = "local"` seat is probed via `local_liveness_probe`
/// (verbatim Python wording from `_probe_ollama_liveness`, no caching,
/// matching that function's own no-cache behavior) right where check 6
/// sits in `_availability`'s precedence: after the cap check, before the
/// DRAINING gauge read (which `_availability` never reaches for a seat
/// check 6 already failed).
///
/// Gauge-staleness and manual-reset-tombstone gating on the DRAINING check
/// (`limits.gauge_is_stale` / `_manual_reset_at`) are applied in
/// [`draining_detail`].
///
/// `pub(crate)`: also the base `review_policy.rs`'s `reviewer_seat_display`
/// builds on for its fleet-wide "reviewer seats:" line — the one other
/// surface that needs to agree with `multiverse accounts` about what
/// "fenced"/"draining"/"lent off" mean for the exact same seat.
#[allow(clippy::too_many_arguments)]
pub(crate) fn account_state(
    config: &Config,
    state_dir: &Path,
    gauges: &GaugeMap,
    account: &Account,
    live_open_count: Option<u32>,
    local_liveness_probe: &dyn selector::LocalLivenessProbe,
) -> String {
    account_state_with_gauge(
        config,
        state_dir,
        gauges.get(&account.pool),
        account,
        live_open_count,
        local_liveness_probe,
    )
}

/// Same as [`account_state`], but accepts the seat's already-resolved
/// [`read_seat_gauge`] display entry so callers with per-account views never
/// overwrite siblings that share a pool.
#[allow(clippy::too_many_arguments)]
pub(crate) fn account_state_with_gauge(
    config: &Config,
    state_dir: &Path,
    gauge: Option<&GaugeEntry>,
    account: &Account,
    live_open_count: Option<u32>,
    local_liveness_probe: &dyn selector::LocalLivenessProbe,
) -> String {
    let seat = match mv_state::seatstate_store::load(state_dir) {
        Ok(map) => map.get(&account.name).cloned().unwrap_or_default(),
        Err(error) => return super::board_data::admission_degraded_line(&error),
    };
    let status = match breaker::pool_status(state_dir, &account.pool) {
        Ok(status) => status,
        Err(error) => return super::board_data::admission_degraded_line(&error),
    };
    if !account.available {
        return "unavailable".to_owned();
    }
    if let Some(until) = account
        .unavailable_until
        .as_deref()
        .and_then(breaker::parse_stored_timestamp)
    {
        if mv_core::time::now_utc() < until {
            return format!(
                "unavailable until {}",
                mv_core::time::format_seconds_utc(until)
            );
        }
    }
    if !seat.lend.unwrap_or(true) {
        return "lent off — not in chains right now (`accounts lend` to change it)".to_owned();
    }
    if status.half_open {
        return format!(
            "HALF-OPEN (trial: {})",
            status.trial_task_id.as_deref().unwrap_or("unclaimed")
        );
    }
    if status.open {
        let label = if status.manual {
            "FENCED (manual) — "
        } else {
            "FENCED — "
        };
        return format!("{label}{}", breaker::describe(&account.pool, &status));
    }
    if let Some(cap) = seat.cap.filter(|cap| *cap >= 1) {
        match live_open_count {
            None => {
                return "open: unknown (Herdr unreachable)".to_owned();
            }
            Some(open) if open >= cap => {
                return seatstate::cap_status(open, cap);
            }
            Some(_) => {}
        }
    }
    if account.vendor == "local" {
        if let Err(reason) = local_liveness_probe.probe(&account.name, &account.health_url) {
            return reason;
        }
    }
    if config.dispatch_min_quota_percent > 0 {
        let reset_at = match manual_reset_at(state_dir, &account.pool) {
            Ok(reset_at) => reset_at,
            Err(error) => return super::board_data::admission_degraded_line(&error),
        };
        if let Some(detail) = draining_detail(
            gauge,
            config.dispatch_min_quota_percent as f64,
            mv_core::time::now_utc(),
            reset_at,
        ) {
            return format!("DRAINING — {detail}");
        }
    }
    "available".to_owned()
}

/// `accounts.py::_manual_reset_at`: the latest manual-reset tombstone for
/// `pool`, if any. A persisted gauge observed before this reset is no
/// longer evidence of draining (card `20261022-b-632789`) — a manual reset
/// closes the breaker but does not erase the last gauge snapshot, so
/// without this a seat a human just reset could read DRAINING again off a
/// reading from before the reset.
fn manual_reset_at(
    state_dir: &Path,
    pool: &str,
) -> Result<Option<time::OffsetDateTime>, mv_state::breaker_store::StoreError> {
    let map = mv_state::breaker_store::load(state_dir)?;
    Ok(map
        .get(pool)
        .filter(|entry| entry.close_reason.as_deref() == Some("manual reset"))
        .and_then(|entry| entry.closed_at.as_deref())
        .and_then(breaker::parse_stored_timestamp))
}

/// `limits.gauge_reading_is_before_reset`: whether a gauge observed at
/// `observed_at` predates `reset_at`. Missing either timestamp cannot
/// establish the ordering and so preserves the existing fail-open
/// behavior (never treats an unknown ordering as "before the reset").
fn gauge_reading_is_before_reset(
    observed_at: Option<time::OffsetDateTime>,
    reset_at: Option<time::OffsetDateTime>,
) -> bool {
    matches!((observed_at, reset_at), (Some(observed_at), Some(reset_at)) if observed_at <= reset_at)
}

// Keep accounts and board quota decisions on the breaker's freshness rule.
pub(crate) use mv_engine::breaker::gauge_is_stale;

fn entry_is_stale(entry: &GaugeEntry, now: time::OffsetDateTime) -> bool {
    let resets_at = entry
        .resets_at
        .as_deref()
        .and_then(breaker::parse_stored_timestamp);
    let observed_at = entry
        .observed_at
        .as_deref()
        .and_then(breaker::parse_stored_timestamp);
    gauge_is_stale(resets_at, observed_at, entry.window_minutes, now)
}

fn display_percent(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// `cli.py` `_format_claude_usage_piece`: invert "% left" to "% used" at
/// render time, plus an optional UTC reset clock and label.
fn format_claude_usage_piece(gauge: &GaugeEntry) -> Option<String> {
    let left = gauge.percent_left?;
    if let Some(summary) = gauge
        .label
        .as_deref()
        .filter(|label| claude_label_is_gateway_summary(label))
    {
        let mut piece = summary.to_owned();
        if let Some(resets) = gauge.resets_at.as_deref().and_then(format_resets_utc) {
            piece.push_str(&format!(" · resets {resets}"));
        }
        return Some(piece);
    }
    let mut piece = format!("{}% used", display_percent(100.0 - left));
    if let Some(resets) = gauge.resets_at.as_deref().and_then(format_resets_utc) {
        piece.push_str(&format!(" · resets {resets}"));
    }
    if let Some(label) = gauge.label.as_ref().filter(|label| !label.is_empty()) {
        piece.push_str(&format!(" · {label}"));
    }
    Some(piece)
}

fn format_resets_utc(raw: &str) -> Option<String> {
    let parsed =
        time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339).ok()?;
    let utc = parsed.to_offset(time::UtcOffset::UTC);
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}Z",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute()
    ))
}

/// `cli.py` `_format_grok_usage_summary`.
fn format_grok_usage_summary(summary: &mv_engine::grok_usage::UsageSummary) -> String {
    let day = &summary.last_24h;
    let session_word = if day.sessions == 1 {
        "session"
    } else {
        "sessions"
    };
    let mut parts = vec![format!(
        "24h: {} {session_word}, ~{} tokens (estimate)",
        day.sessions,
        with_commas(day.estimated_tokens)
    )];
    if !day.top_projects.is_empty() {
        let top = day
            .top_projects
            .iter()
            .map(|(project, count)| format!("{project} ({count})"))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!("top: {top}"));
    }
    let week = &summary.last_7d;
    let week_word = if week.sessions == 1 {
        "session"
    } else {
        "sessions"
    };
    parts.push(format!(
        "7d: {} {week_word}, ~{} tokens (estimate)",
        week.sessions,
        with_commas(week.estimated_tokens)
    ));
    parts.join(" · ")
}

/// `cli.py` `_grok_breaker_suffix`: `" · FENCED — ..."` on the usage line.
///
/// Scout `67a619`#5: the manual-fence/no-automatic-reset case names the
/// pool and gives the same fix instruction `breaker::describe` gives in
/// the plain `accounts` listing, rather than diverging from it.
fn grok_breaker_suffix(state_dir: &Path, pool: &str) -> String {
    let status = match breaker::pool_status(state_dir, pool) {
        Ok(status) => status,
        Err(error) => return format!(" · {}", super::board_data::admission_degraded_line(&error)),
    };
    if !status.open {
        return String::new();
    }
    let label = if status.manual {
        "FENCED (manual)"
    } else {
        "FENCED"
    };
    let mut detail = match status.reset_at {
        Some(reset) if reset.year() == breaker::NO_AUTOMATIC_RESET_YEAR => {
            format!(
                "breaker open for pool '{pool}': no automatic reset — a human has to \
                 resolve this and run `accounts reset`"
            )
        }
        Some(reset) => format!(
            "breaker open, resets {}",
            reset
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| reset.to_string())
        ),
        None => "breaker open, reset time unknown".to_owned(),
    };
    if status.gauge_would_reopen {
        detail.push_str("; gauge shows open; manual fence held");
    }
    format!(" · {label} — {detail}")
}

pub(super) fn with_commas(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Whichever window (or both) of `entry` sits at or below `floor_percent`,
/// formatted the same way `accounts.py`'s `draining_detail` names it — the
/// secondary-only case names only the secondary number, never the healthy
/// primary one. `None` when neither window is known or drained.
///
/// Card `20261105-fixer-9d070c`: a reading from before `manual_reset_at`
/// (the pool's own last manual-reset tombstone) is discarded per window —
/// `gauge_reading_is_before_reset` — and each window is then checked
/// against [`gauge_is_stale`] on its own observation/reset clocks before its percentage
/// is trusted, mirroring `accounts.py`'s `is_draining`: a primary window
/// stale from its own reset must not hide a still-live, still-critical
/// secondary one, and vice versa.
fn draining_detail(
    entry: Option<&GaugeEntry>,
    floor_percent: f64,
    now: time::OffsetDateTime,
    manual_reset_at: Option<time::OffsetDateTime>,
) -> Option<String> {
    let entry = entry?;
    let observed_at = entry
        .observed_at
        .as_deref()
        .and_then(breaker::parse_stored_timestamp);
    let observed_at_secondary =
        limits::secondary_observed_at(entry).and_then(breaker::parse_stored_timestamp);
    let resets_at = entry
        .resets_at
        .as_deref()
        .and_then(breaker::parse_stored_timestamp);
    let resets_at_secondary = entry
        .resets_at_secondary
        .as_deref()
        .and_then(breaker::parse_stored_timestamp);
    let primary = (!gauge_reading_is_before_reset(observed_at, manual_reset_at)
        && !gauge_is_stale(resets_at, observed_at, entry.window_minutes, now))
    .then_some(entry.percent_left)
    .flatten()
    .filter(|p| *p <= floor_percent);
    let secondary = (!gauge_reading_is_before_reset(observed_at_secondary, manual_reset_at)
        && !gauge_is_stale(
            resets_at_secondary,
            observed_at_secondary,
            entry.window_minutes_secondary,
            now,
        ))
    .then_some(entry.percent_left_secondary)
    .flatten()
    .filter(|p| *p <= floor_percent);
    match (primary, secondary) {
        (None, None) => None,
        (Some(primary), None) => Some(gateway_or_percent_left_detail(
            entry,
            primary,
            floor_percent,
        )),
        (None, Some(secondary)) => Some(format!("{secondary}% left (floor {floor_percent}%)")),
        (Some(primary), Some(secondary)) => Some(format!(
            "{primary}% left · {secondary}% left (floor {floor_percent}%)"
        )),
    }
}

/// Gateway pool gauges are a pacing verdict (`with_room / accounts`), not
/// remaining quota. Other providers keep `{percent}% left (floor N%)`.
fn gateway_or_percent_left_detail(entry: &GaugeEntry, percent: f64, floor_percent: f64) -> String {
    if let Some(label) = entry
        .label
        .as_deref()
        .filter(|label| label.starts_with("pacing:"))
    {
        let pacing = match label.split_once(" · ") {
            Some((head, _)) => head,
            None => label,
        };
        format!("{pacing} (floor {floor_percent}%)")
    } else {
        format!("{percent}% left (floor {floor_percent}%)")
    }
}

/// Every active quota window on `entry`, rendered the way `accounts.py`'s
/// `_gauge_quota_lines` labels them — `5h`/`weekly` for the two
/// `window_minutes` values this fleet actually uses, else the gauge's own
/// `label`, else a bare `quota`/`secondary` fallback — one line per window.
/// The window label is shown once: when it already is the prefix, it is
/// not repeated after the reset clock. A genuinely different secondary
/// window (Claude session + weekly) stays on its own line. No staleness
/// marker: this is the raw last-read number, unlike [`draining_detail`]'s
/// own DRAINING comparison, which gates on [`gauge_is_stale`] before
/// trusting it as current evidence.
fn quota_lines(entry: &GaugeEntry) -> Vec<String> {
    fn window_label(minutes: Option<u32>, label: Option<&str>, secondary: bool) -> String {
        match minutes {
            Some(300) => "5h".to_owned(),
            Some(10080) => "weekly".to_owned(),
            _ => label
                .map(str::to_owned)
                .unwrap_or_else(|| if secondary { "secondary" } else { "quota" }.to_owned()),
        }
    }
    // Trailing ` · <gauge label>` only when it adds something the prefix
    // did not already say (card `20261204-b-059b35`).
    fn trailing_label(prefix: &str, gauge_label: Option<&str>) -> String {
        match gauge_label.filter(|label| !label.is_empty() && *label != prefix) {
            Some(gauge_label) => format!(" · {gauge_label}"),
            None => String::new(),
        }
    }
    let mut lines = Vec::new();
    if let Some(percent) = entry.percent_left {
        let label = window_label(entry.window_minutes, entry.label.as_deref(), false);
        let gateway_summary = entry
            .label
            .as_deref()
            .filter(|text| claude_label_is_gateway_summary(text));
        let mut detail = match gateway_summary {
            Some(summary) => summary.to_owned(),
            None => format!("{}% left", display_percent(percent)),
        };
        if let Some(resets) = entry.resets_at.as_deref().and_then(format_resets_utc) {
            detail.push_str(&format!(" · resets {resets}"));
        }
        if gateway_summary.is_none() {
            detail.push_str(&trailing_label(&label, entry.label.as_deref()));
        }
        lines.push(format!("{label}: {detail}"));
    }
    if let Some(percent) = entry.percent_left_secondary {
        let label = window_label(
            entry.window_minutes_secondary,
            entry.label_secondary.as_deref(),
            true,
        );
        let mut detail = format!("{}% left", display_percent(percent));
        if let Some(resets) = entry
            .resets_at_secondary
            .as_deref()
            .and_then(format_resets_utc)
        {
            detail.push_str(&format!(" · resets {resets}"));
        }
        detail.push_str(&trailing_label(&label, entry.label_secondary.as_deref()));
        lines.push(format!("{label}: {detail}"));
    }
    lines
}

/// Python `cli.py` cmd_accounts trip (~9113-9141): confirmation lines a
/// human operator sees on stdout. `--until` only announces the override
/// when `--kind` is not rolling (the default), matching
/// `kind is not limits.LimitKind.ROLLING`.
fn trip_confirmation(
    pool: &str,
    kind: &str,
    until: Option<&str>,
    status: &breaker::BreakerStatus,
) -> Vec<String> {
    let pool = sanitize_field(pool);
    let kind_text = sanitize_field(kind);
    let mut lines = Vec::new();
    if let Some(until) = until {
        if kind != "rolling" {
            lines.push(format!(
                "--until {} overrides --kind {kind_text}'s cooldown; the explicit time was used.",
                sanitize_field(until)
            ));
        }
    }
    let no_automatic_reset = status
        .reset_at
        .is_some_and(|reset| reset.year() == breaker::NO_AUTOMATIC_RESET_YEAR);
    if no_automatic_reset {
        lines.push(format!(
            "tripped {pool}: no automatic reset (kind={kind_text}) — a \
             human has to resolve this and run `accounts reset`"
        ));
    } else if let Some(reset_at) = status.reset_at {
        lines.push(format!(
            "tripped {pool}: resets {}",
            mv_core::time::format_seconds_utc(reset_at)
        ));
    }
    lines.push(format!(
        "{pool}: this is a MANUAL fence — a later gauge reading \
         showing quota back will not reopen it; only `multiverse \
         accounts reset {pool}` (or this trip's own --until \
         passing) lifts it."
    ));
    lines
}

/// Python `cli.py` cmd_accounts reset (~9191-9199): one line saying
/// whether a breaker actually closed.
fn reset_confirmation(pool: &str, status: &breaker::BreakerStatus) -> Vec<String> {
    let pool = sanitize_field(pool);
    if status.open {
        let reset_at = status
            .reset_at
            .map(mv_core::time::format_seconds_utc)
            .unwrap_or_else(|| "unknown".to_owned());
        vec![format!(
            "reset {pool}: closed an open breaker (was resetting at {reset_at})."
        )]
    } else {
        vec![format!("reset {pool}: nothing to close (no open breaker).")]
    }
}

/// Fail-open `herdr agent list` before a reset, then snapshot every pane
/// still parked on `pool` into stranded-trip memory (card
/// `20261103-b-ffa660` / Python `stranded_panes_for_pool` +
/// `record_stranded_banner_at_reset`). An unreachable Herdr is the same
/// no-op Python takes when `listing.ok` is false. Returns
/// `{project}:{pane}` labels, sorted, for the exemption line.
fn snapshot_stranded_panes(config: &Config, pool: &str) -> Result<Vec<String>, Failure> {
    // Validate the whole snapshot before recording any exemptions or resetting
    // the breaker. An unreadable project cannot safely look empty.
    let mut histories = Vec::new();
    for name in &config.project_order {
        let Some(project) = config.projects.get(name) else {
            continue;
        };
        let Some(raw) = project.path.value() else {
            continue;
        };
        let root = Path::new(raw);
        let tasks = sweep_tasks_checked(root)
            .map_err(|error| Failure::Operation(format!("project {:?}: {error}", project.name)))?;
        histories.push((project, root, tasks));
    }
    let Ok(listing) = mv_engine::mv_herdr::run::run(
        &mv_engine::mv_herdr::argv::agent_list(),
        Some(std::time::Duration::from_secs_f64(
            mv_engine::mv_herdr::argv::LISTING_TIMEOUT_SECONDS,
        )),
    ) else {
        return Ok(Vec::new());
    };
    if !listing.ok() {
        return Ok(Vec::new());
    }
    let Some(agents) = listing
        .payload
        .as_ref()
        .and_then(|payload| payload.get("result"))
        .and_then(|result| result.get("agents"))
        .and_then(|agents| agents.as_array())
    else {
        return Ok(Vec::new());
    };

    let mut live_panes: Vec<String> = Vec::new();
    let mut pane_status: BTreeMap<String, AgentState> = BTreeMap::new();
    for agent in agents {
        let Some(pane_id) = agent.get("pane_id").and_then(|v| v.as_str()) else {
            continue;
        };
        live_panes.push(pane_id.to_owned());
        if let Some(status) = agent
            .get("agent_status")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<AgentState>().ok())
        {
            pane_status.insert(pane_id.to_owned(), status);
        }
    }

    let mut exempted: Vec<String> = Vec::new();
    for (project, root, tasks) in histories {
        for task in tasks {
            let Some(account_name) = task.account.as_deref() else {
                continue;
            };
            let Some(account) = config.accounts.get(account_name) else {
                continue;
            };
            if account.pool != pool {
                continue;
            }
            let Some(pane) = task.pane.as_deref() else {
                continue;
            };
            if task.agent.is_none() {
                continue;
            }
            if task.recorded {
                let Some(state) = task.outcome_state.as_deref() else {
                    continue;
                };
                if state != SUPERSEDED_REDISPATCHED && state != SUPERSEDED_MERGED {
                    continue;
                }
            }
            if pane_status.get(pane) == Some(&AgentState::Working) {
                continue;
            }
            let read = mv_engine::mv_herdr::run::run(
                &mv_engine::mv_herdr::argv::agent_read(pane, Some("visible"), None),
                None,
            );
            let text = match read {
                Ok(result) if result.ok() => result.stdout,
                _ => continue,
            };
            if text.is_empty() {
                continue;
            }
            nudge_memory::record_stranded_banner_at_reset(
                root,
                pane,
                &text,
                Some(live_panes.as_slice()),
            );
            exempted.push(format!("{}:{pane}", project.name));
        }
    }
    exempted.sort();
    Ok(exempted)
}

/// `accounts lend <seat> <state>`'s `state` positional: validated here,
/// before the source is consulted, since it is pure CLI input shape, not
/// business logic.
fn parse_lend_state(raw: &str) -> Result<bool, Failure> {
    match raw {
        "on" => Ok(true),
        "off" => Ok(false),
        other => Err(Failure::Operation(format!(
            "lend state must be \"on\" or \"off\", not {other:?}"
        ))),
    }
}

/// `commands::run`'s `accounts` match arm: loads the real [`LiveConfig`]
/// and dispatches the requested subcommand (or the plain listing) through
/// [`run_with`].
pub fn run(args: &ArgMatches) -> Result<(), Failure> {
    // The statusLine command must work, and exit 0, without loading config:
    // Claude Code runs it outside the fleet's environment.
    if let Some(("statusline", sub)) = args.subcommand() {
        if let Some(pool) = sub.get_one::<String>("emit") {
            emit_statusline(pool, sub.get_one::<String>("state-dir").map(Path::new));
            return Ok(());
        }
        // [`statusline_command`] is a line for a Unix shell.
        if sub.contains_id("install") {
            super::refuse_on_windows("accounts statusline --install")?;
        }
    }
    run_with(args, &LiveConfig::load(args)?)
}

fn run_with(args: &ArgMatches, source: &dyn AccountsSource) -> Result<(), Failure> {
    let Some((name, sub)) = args.subcommand() else {
        for line in source.list()? {
            println!("{line}");
        }
        return Ok(());
    };
    match name {
        "trip" => {
            let pool = sub.get_one::<String>("pool").expect("pool is required");
            for line in source.trip(
                pool,
                sub.get_one::<String>("kind").map(String::as_str),
                sub.get_one::<String>("until").map(String::as_str),
            )? {
                println!("{line}");
            }
            Ok(())
        }
        "reset" => {
            let pool = sub.get_one::<String>("pool").expect("pool is required");
            for line in source.reset(pool)? {
                println!("{line}");
            }
            Ok(())
        }
        "limit" => {
            let seat = sub.get_one::<String>("seat").expect("seat is required");
            let cap = (!sub.get_flag("off")).then(|| {
                *sub.get_one::<u32>("cap")
                    .expect("cap is required unless --off")
            });
            source.limit(seat, cap)
        }
        "usage" => {
            for line in source.usage(
                sub.get_one::<String>("detail").map(String::as_str),
                sub.get_flag("json"),
            )? {
                println!("{line}");
            }
            Ok(())
        }
        "lend" => {
            let seat = sub.get_one::<String>("seat").expect("seat is required");
            let state = sub.get_one::<String>("state").expect("state is required");
            let lend = parse_lend_state(state)?;
            source.lend(seat, lend)
        }
        "prefer" => {
            let seats: Vec<String> = sub
                .get_many::<String>("seat")
                .map(|values| values.cloned().collect())
                .unwrap_or_default();
            source.prefer(&seats, sub.get_flag("clear"))
        }
        "statusline" => {
            let (account, uninstall) = match sub.get_one::<String>("install") {
                Some(account) => (account, false),
                None => (
                    sub.get_one::<String>("uninstall")
                        .expect("clap requires --install or --uninstall"),
                    true,
                ),
            };
            for line in source.statusline(&StatusLineRequest {
                account,
                uninstall,
                dry_run: sub.get_flag("dry-run"),
                force: sub.get_flag("force"),
            })? {
                println!("{line}");
            }
            Ok(())
        }
        _ => unreachable!("clap only accepts accounts' own subcommands"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args;
    use crate::commands::worktrees::herdr_env::HerdrEnvGuard;
    use std::cell::RefCell;

    #[test]
    fn accounts_listing_sanitizes_names_paths_and_siblings() {
        let _herdr = HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let mut live = two_seat_live_config(dir.path());
        let accounts = std::mem::take(&mut live.config.accounts);
        for (_, mut account) in accounts {
            account.name.push_str("\x1b[31m\r\nVisibleSeat");
            account.pool.push_str("\x1b[31m\r\nVisiblePool");
            account.config_dir_var.push_str("\x1b[31m\r\nVisibleVar");
            account.config_dir = mv_config::placeholder::MaybePlaceholder::parse(
                "<<PLACEHOLDER: /seat\x1b[31m\r\nVisiblePath>>",
            );
            account.vendor = "codex".to_string();
            account.available = false;
            live.config.accounts.insert(account.name.clone(), account);
        }
        let lines = live.list().unwrap();
        assert!(
            lines.iter().all(|line| !line.chars().any(char::is_control)),
            "{lines:?}"
        );
        let output = lines.join("\n");
        for field in ["VisibleSeat", "VisiblePool", "VisibleVar", "VisiblePath"] {
            assert!(output.contains(field), "{output}");
        }
        assert!(output.contains("\\nVisibleSeat"), "{output}");
        assert!(output.contains("same vendor (codex)"), "{output}");
        let usage = live.usage(None, false).unwrap();
        assert!(usage.iter().all(|line| !line.chars().any(char::is_control)));
        let json = live.usage(None, true).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&json[0]).unwrap();
        for row in raw.as_array().unwrap() {
            assert!(row["account"].as_str().unwrap().contains('\x1b'));
            assert!(row["pool"].as_str().unwrap().contains('\r'));
        }
    }

    type TripCall = (String, Option<String>, Option<String>);

    /// The status line and the `timer` job share one resolution:
    /// `MULTIVERSE_INVOCATION` verbatim first, then this binary's path as
    /// reported (quoted), never canonicalized.
    #[test]
    fn self_invocation_prefers_the_wrapper_invocation_then_this_binary() {
        let exe = PathBuf::from("/home/me/.local/bin/multi verse");
        let wrapper = SelfInvocation::resolve(Some(" '/plug/bin/multiverse' "), Some(exe.clone()));
        assert_eq!(
            wrapper,
            Some(SelfInvocation::Shell("'/plug/bin/multiverse'".into()))
        );
        assert_eq!(wrapper.unwrap().shell_command(), "'/plug/bin/multiverse'");
        let own = SelfInvocation::resolve(Some(""), Some(exe.clone())).unwrap();
        assert_eq!(own, SelfInvocation::Exe(exe));
        assert_eq!(own.shell_command(), "'/home/me/.local/bin/multi verse'");
        assert_eq!(SelfInvocation::resolve(None, None), None);
    }

    #[derive(Default)]
    struct Fake {
        tripped: RefCell<Option<TripCall>>,
        reset: RefCell<Option<String>>,
        limited: RefCell<Option<(String, Option<u32>)>>,
        lent: RefCell<Option<(String, bool)>>,
        preferred: RefCell<Option<(Vec<String>, bool)>>,
        statusline: RefCell<Option<(String, bool, bool, bool)>>,
    }

    impl AccountsSource for Fake {
        fn list(&self) -> Result<Vec<String>, Failure> {
            Ok(vec!["seat-a: AVAILABLE".into()])
        }
        fn trip(
            &self,
            pool: &str,
            kind: Option<&str>,
            until: Option<&str>,
        ) -> Result<Vec<String>, Failure> {
            *self.tripped.borrow_mut() = Some((
                pool.into(),
                kind.map(str::to_owned),
                until.map(str::to_owned),
            ));
            Ok(Vec::new())
        }
        fn reset(&self, pool: &str) -> Result<Vec<String>, Failure> {
            *self.reset.borrow_mut() = Some(pool.into());
            Ok(Vec::new())
        }
        fn limit(&self, seat: &str, cap: Option<u32>) -> Result<(), Failure> {
            *self.limited.borrow_mut() = Some((seat.into(), cap));
            Ok(())
        }
        fn usage(&self, _detail: Option<&str>, _json: bool) -> Result<Vec<String>, Failure> {
            Ok(vec!["seat-a: 42% used".into()])
        }
        fn lend(&self, seat: &str, lend: bool) -> Result<(), Failure> {
            *self.lent.borrow_mut() = Some((seat.into(), lend));
            Ok(())
        }
        fn prefer(&self, seats: &[String], clear: bool) -> Result<(), Failure> {
            *self.preferred.borrow_mut() = Some((seats.to_vec(), clear));
            Ok(())
        }
        fn statusline(&self, request: &StatusLineRequest<'_>) -> Result<Vec<String>, Failure> {
            *self.statusline.borrow_mut() = Some((
                request.account.to_owned(),
                request.uninstall,
                request.dry_run,
                request.force,
            ));
            Ok(Vec::new())
        }
    }

    fn matches(argv: &[&str]) -> clap::ArgMatches {
        let m = args::command()
            .try_get_matches_from(std::iter::once("multiverse").chain(argv.iter().copied()))
            .unwrap();
        m.subcommand_matches("accounts").unwrap().clone()
    }

    #[test]
    fn unconfigured_bare_accounts_needs_config() {
        let err = run_with(&matches(&["accounts"]), &Unconfigured).unwrap_err();
        assert_eq!(err.code(), 3);
    }

    #[test]
    fn bare_accounts_lists_seats() {
        assert!(run_with(&matches(&["accounts"]), &Fake::default()).is_ok());
    }

    #[test]
    fn trip_reaches_the_source_with_kind_and_until() {
        let fake = Fake::default();
        run_with(
            &matches(&[
                "accounts",
                "trip",
                "chatgpt",
                "--kind",
                "weekly",
                "--until",
                "2030-01-01T00:00:00Z",
            ]),
            &fake,
        )
        .unwrap();
        assert_eq!(
            fake.tripped.borrow().as_ref().unwrap(),
            &(
                "chatgpt".to_owned(),
                Some("weekly".to_owned()),
                Some("2030-01-01T00:00:00Z".to_owned())
            )
        );
    }

    #[test]
    fn reset_reaches_the_source() {
        let fake = Fake::default();
        run_with(&matches(&["accounts", "reset", "chatgpt"]), &fake).unwrap();
        assert_eq!(fake.reset.borrow().as_deref(), Some("chatgpt"));
    }

    #[test]
    fn limit_off_clears_the_cap() {
        let fake = Fake::default();
        run_with(&matches(&["accounts", "limit", "scout-1", "--off"]), &fake).unwrap();
        assert_eq!(
            fake.limited.borrow().as_ref().unwrap(),
            &("scout-1".to_owned(), None)
        );
    }

    #[test]
    fn limit_with_a_value_sets_the_cap() {
        let fake = Fake::default();
        run_with(&matches(&["accounts", "limit", "scout-1", "3"]), &fake).unwrap();
        assert_eq!(
            fake.limited.borrow().as_ref().unwrap(),
            &("scout-1".to_owned(), Some(3))
        );
    }

    #[test]
    fn lend_accepts_on_and_off_and_rejects_anything_else() {
        let fake = Fake::default();
        run_with(&matches(&["accounts", "lend", "scout-1", "on"]), &fake).unwrap();
        assert_eq!(
            fake.lent.borrow().as_ref().unwrap(),
            &("scout-1".to_owned(), true)
        );
        run_with(&matches(&["accounts", "lend", "scout-1", "off"]), &fake).unwrap();
        assert_eq!(
            fake.lent.borrow().as_ref().unwrap(),
            &("scout-1".to_owned(), false)
        );
        let err = run_with(&matches(&["accounts", "lend", "scout-1", "maybe"]), &fake).unwrap_err();
        assert_eq!(err.code(), 1);
    }

    #[test]
    fn prefer_clear_and_seat_both_reach_the_source() {
        let fake = Fake::default();
        run_with(&matches(&["accounts", "prefer", "scout-1"]), &fake).unwrap();
        assert_eq!(
            fake.preferred.borrow().as_ref().unwrap(),
            &(vec!["scout-1".to_owned()], false)
        );
        run_with(
            &matches(&["accounts", "prefer", "scout-2", "scout-1"]),
            &fake,
        )
        .unwrap();
        assert_eq!(
            fake.preferred.borrow().as_ref().unwrap(),
            &(vec!["scout-2".to_owned(), "scout-1".to_owned()], false)
        );
        run_with(&matches(&["accounts", "prefer", "--clear"]), &fake).unwrap();
        assert_eq!(fake.preferred.borrow().as_ref().unwrap(), &(vec![], true));
    }

    #[test]
    fn statusline_install_and_uninstall_reach_the_source() {
        let fake = Fake::default();
        run_with(
            &matches(&["accounts", "statusline", "--install", "seat", "--dry-run"]),
            &fake,
        )
        .unwrap();
        assert_eq!(
            fake.statusline.borrow().as_ref().unwrap(),
            &("seat".to_owned(), false, true, false)
        );
        run_with(
            &matches(&["accounts", "statusline", "--uninstall", "seat", "--force"]),
            &fake,
        )
        .unwrap();
        assert_eq!(
            fake.statusline.borrow().as_ref().unwrap(),
            &("seat".to_owned(), true, false, true)
        );
    }

    #[test]
    fn usage_prints_each_line() {
        assert!(run_with(&matches(&["accounts", "usage"]), &Fake::default()).is_ok());
        assert!(run_with(
            &matches(&["accounts", "usage", "--detail", "grok"]),
            &Fake::default()
        )
        .is_ok());
    }

    #[test]
    fn pool_arguments_refuse_account_names_with_a_pool_hint() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        for reset in [false, true] {
            let error = if reset {
                live.reset("codex-a")
            } else {
                live.trip("codex-a", None, None)
            }
            .unwrap_err();
            assert_eq!(error.code(), 3);
            assert!(error.to_string().contains("is an account, not a pool"));
            assert!(error.to_string().contains("codex:solo"));
        }
        assert!(!dir.path().join("breaker-state.json").exists());
    }

    #[test]
    fn usage_header_and_unknown_match_the_python_oracle() {
        // `conformance/diff_fuzz.py` seed 9000: Python prints
        // `ACCOUNT            USAGE` then `<name>              unknown`.
        let dir = mv_core::test_support::private_tempdir();
        let live = two_seat_live_config(dir.path());
        let lines = live.usage(None, false).unwrap();
        assert_eq!(lines[0], format!("{:<18} USAGE", "ACCOUNT"));
        assert!(
            lines.iter().any(|line| line.ends_with(" unknown")),
            "missing-source seats print 'unknown', not 'usage unknown': {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.contains("usage unknown")),
            "{lines:?}"
        );
    }

    #[test]
    fn usage_reads_persisted_vendor_gauges_without_probing() {
        let _held = crate::commands::worktrees::herdr_env::lock();
        let dir = mv_core::test_support::private_tempdir();
        let mut live = two_seat_live_config(dir.path());
        live.config.accounts.get_mut("scout-2").unwrap().vendor = "grok".into();
        let pool = live.config.accounts["scout-2"].pool.clone();
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.insert(
                pool,
                GaugeEntry {
                    percent_left: Some(42.0),
                    label: Some("daily window".into()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        assert!(live
            .usage(None, false)
            .unwrap()
            .iter()
            .any(|line| line.contains("42% left · daily window")));
    }

    /// Row #41 remainder: Claude inverts the gauge to "% used" at render
    /// time (`cli.py` `_format_claude_usage_piece`).
    #[test]
    fn usage_formats_claude_as_percent_used() {
        let dir = mv_core::test_support::private_tempdir();
        let mut live = two_seat_live_config(dir.path());
        live.config.accounts.get_mut("scout-1").unwrap().vendor = "claude".into();
        let pool = live.config.accounts["scout-1"].pool.clone();
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.insert(
                pool,
                GaugeEntry {
                    percent_left: Some(42.0),
                    resets_at: Some("2026-11-05T12:00:00Z".into()),
                    label: Some("session".into()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let lines = live.usage(None, false).unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("58% used") && line.contains("resets 2026-11-05T12:00Z")),
            "{lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.contains("42% left")),
            "{lines:?}"
        );
    }

    /// Row #41 remainder: Grok session ESTIMATE plus WARN when the 24h
    /// count exceeds `usage_warn_sessions_per_day`.
    #[test]
    fn usage_appends_grok_session_estimate_and_warn() {
        let dir = mv_core::test_support::private_tempdir();
        let grok_home = dir.path().join("grok");
        let session = mv_engine::grok_usage::session_dir(&grok_home, "/home/dev/Code/demo", "s1");
        std::fs::create_dir_all(&session).unwrap();
        let created = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        std::fs::write(
            session.join("summary.json"),
            format!(r#"{{"cwd":"/home/dev/Code/demo","created_at":"{created}"}}"#),
        )
        .unwrap();
        std::fs::write(
            session.join("events.jsonl"),
            "{\"type\":\"loop_started\"}\n",
        )
        .unwrap();
        std::fs::write(session.join("chat_history.jsonl"), "xxxxxxxx").unwrap();

        let mut live = two_seat_live_config(dir.path());
        let account = live.config.accounts.get_mut("scout-2").unwrap();
        account.vendor = "grok".into();
        account.config_dir = mv_config::placeholder::MaybePlaceholder::parse(
            grok_home.to_string_lossy().into_owned(),
        );
        account.usage_warn_sessions_per_day = 0;
        let lines = live.usage(None, false).unwrap();
        assert!(
            lines.iter().any(|line| {
                line.contains("24h: 1 session") && line.contains("tokens (estimate)")
            }),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(
                |line| line.contains("WARN:") && line.contains("usage_warn_sessions_per_day=0")
            ),
            "{lines:?}"
        );
    }

    /// Scout `67a619`#5: the Grok open-breaker suffix uses FENCED / FENCED
    /// (manual), but for the no-automatic-reset case must still name the
    /// pool and give the same fix instruction `breaker::describe`'s
    /// pool-prefixed listing text gives — not diverge from it.
    #[test]
    fn usage_grok_fenced_suffix_names_manual_fence() {
        let dir = mv_core::test_support::private_tempdir();
        let mut live = two_seat_live_config(dir.path());
        live.config.accounts.get_mut("scout-2").unwrap().vendor = "grok".into();
        let pool = live.config.accounts["scout-2"].pool.clone();
        breaker::manual_trip(dir.path(), &pool, "grok", Some("budget"), None).unwrap();
        let lines = live.usage(None, false).unwrap();
        let line = lines
            .iter()
            .find(|line| line.starts_with("scout-2 "))
            .cloned()
            .unwrap();
        assert!(line.contains("FENCED (manual)"), "{line}");
        assert!(
            line.contains(&format!(
                "breaker open for pool '{pool}': no automatic reset"
            )),
            "{line}"
        );
        assert!(line.contains("run `accounts reset`"), "{line}");
    }

    #[test]
    fn usage_detail_unknown_account_is_needs_config() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_seat_live_config(dir.path());
        let err = live.usage(Some("no-such-account"), false).unwrap_err();
        assert_eq!(err.code(), 3);
        assert!(err.to_string().contains("unknown account"));
    }

    #[test]
    fn usage_detail_refuses_a_non_grok_account() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_seat_live_config(dir.path());
        let lines = live.usage(Some("scout-1"), false).unwrap();
        assert!(lines.iter().any(|l| l.contains("only grok")), "{lines:?}");
    }

    fn json_escape(value: &str) -> String {
        crate::commands::workers::json_escape(value)
    }

    /// Proof for Scout finding `20261117-scout-c950ad`#4: bare `accounts
    /// usage --json` carries the same per-account data the text table
    /// does — one object per row, every documented key present, `null`
    /// where the text shows "unknown"/no suffix/no WARN line.
    #[test]
    fn usage_json_includes_every_key_and_matches_the_text_row() {
        let dir = mv_core::test_support::private_tempdir();
        let mut live = two_seat_live_config(dir.path());
        live.config.accounts.get_mut("scout-1").unwrap().vendor = "claude".into();
        let pool = live.config.accounts["scout-1"].pool.clone();
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.insert(
                pool,
                GaugeEntry {
                    percent_left: Some(42.0),
                    resets_at: Some("2026-11-05T12:00:00Z".into()),
                    label: Some("session".into()),
                    ..Default::default()
                },
            );
        })
        .unwrap();

        let lines = live.usage(None, true).unwrap();
        assert_eq!(
            lines.len(),
            1,
            "--json must print exactly one line: {lines:?}"
        );
        let json = &lines[0];
        assert!(
            !json.contains('\n'),
            "json output must be a single line: {json}"
        );
        let value: serde_json::Value = serde_json::from_str(json).expect("valid json");
        let rows = value.as_array().expect("top-level array");
        assert_eq!(rows.len(), 2, "{json}");

        let scout1 = rows
            .iter()
            .find(|row| row["account"] == "scout-1")
            .expect("scout-1 row");
        for key in ["account", "status", "usage", "warn"] {
            assert!(scout1.get(key).is_some(), "missing key {key:?}: {json}");
        }
        assert!(
            scout1["usage"]
                .as_str()
                .is_some_and(|usage| usage.contains("58% used")),
            "{json}"
        );
        assert_eq!(scout1["status"], serde_json::Value::Null);
        assert_eq!(scout1["warn"], serde_json::Value::Null);

        let scout2 = rows
            .iter()
            .find(|row| row["account"] == "scout-2")
            .expect("scout-2 row");
        assert_eq!(scout2["usage"], serde_json::Value::Null, "{json}");
        assert_eq!(scout2["status"], serde_json::Value::Null);
        assert_eq!(scout2["warn"], serde_json::Value::Null);
    }

    /// Same fixture `usage_grok_fenced_suffix_names_manual_fence` text
    /// checks, through `--json`'s `status` field instead of the suffix
    /// appended to the text line.
    #[test]
    fn usage_json_reports_the_fenced_status_separately_from_usage() {
        let dir = mv_core::test_support::private_tempdir();
        let mut live = two_seat_live_config(dir.path());
        live.config.accounts.get_mut("scout-2").unwrap().vendor = "grok".into();
        let pool = live.config.accounts["scout-2"].pool.clone();
        breaker::manual_trip(dir.path(), &pool, "grok", Some("budget"), None).unwrap();
        let lines = live.usage(None, true).unwrap();
        let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        let scout2 = value
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["account"] == "scout-2")
            .expect("scout-2 row");
        let status = scout2["status"].as_str().expect("status present");
        assert!(status.contains("FENCED (manual)"), "{status}");
        assert!(
            status.contains(&format!(
                "breaker open for pool '{pool}': no automatic reset"
            )),
            "{status}"
        );
        assert!(
            !status.starts_with(" ·"),
            "leading separator must be stripped: {status:?}"
        );
    }

    /// Card `20261206-b-cf7898`: a configured provider's stored `last_error`
    /// reaches `accounts usage` (a `provider error: <kind>` marker in text,
    /// `source`/`last_error` in `--json`) through [`read_seat_gauge`], with no
    /// marker once the error clears, no marker on a builtin seat, and no
    /// provider spawn or `gauge-state.json` write on either read.
    // Unix only: the provider is a shell script.
    #[cfg(unix)]
    #[test]
    fn usage_surfaces_a_stored_provider_error_without_spawning_or_writing() {
        use std::os::unix::fs::PermissionsExt;

        let state = mv_core::test_support::private_tempdir();
        let sentinel = state.path().join("provider-ran");
        let provider = state.path().join("fake-provider");
        std::fs::write(
            &provider,
            format!(
                "#!/bin/sh\necho ran > '{}'\nprintf '%s\\n' '{{\"left\":11}}'\n",
                sentinel.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
        let content = format!(
            r#"
[accounts.provider-seat]
kind = "claude"
vendor = "claude"
pool = "claude:provider"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: path>>"

[accounts.provider-seat.usage]
kind = "command"
argv = ["{}"]
min_interval_s = 0

[accounts.provider-seat.usage.map]
pct_left = "/left"
scale = "percent"

[accounts.codex-seat]
kind = "codex"
vendor = "codex"
pool = "codex:seat"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
"#,
            provider.display()
        );
        let live = LiveConfig {
            config: crate::commands::load_config_str(&content, Path::new("config.toml")).unwrap(),
            state_dir: state.path().to_path_buf(),
        };

        // A failed refresh keeps the old (now stale) percent and records
        // only the error kind and source.
        let now = mv_core::time::now_utc();
        mv_state::gauge::with_locked(state.path(), |map| {
            let mut entry = GaugeEntry {
                vendor: Some("claude".into()),
                percent_left: Some(30.0),
                window_minutes: Some(300),
                observed_at: Some(mv_core::time::format_seconds_utc(
                    now - time::Duration::days(2),
                )),
                ..Default::default()
            };
            entry.extra.insert("last_error".into(), "timeout".into());
            entry
                .extra
                .insert("source".into(), "provider:command".into());
            map.insert("claude:provider".into(), entry);
        })
        .unwrap();
        let store = mv_state::gauge::store_path(state.path());
        let before = std::fs::read(&store).unwrap();

        let text = live.usage(None, false).unwrap();
        assert!(
            text.contains(&format!(
                "{:<18} unknown · provider error: timeout",
                "provider-seat"
            )),
            "{text:?}"
        );
        assert!(
            text.iter()
                .any(|line| line.starts_with("codex-seat ") && !line.contains("provider error")),
            "{text:?}"
        );
        let json: serde_json::Value =
            serde_json::from_str(&live.usage(None, true).unwrap()[0]).unwrap();
        let row = |name: &str| {
            json.as_array()
                .unwrap()
                .iter()
                .find(|row| row["account"] == name)
                .cloned()
                .unwrap()
        };
        assert_eq!(row("provider-seat")["last_error"], "timeout", "{json}");
        assert_eq!(row("provider-seat")["source"], "provider:command", "{json}");
        assert_eq!(row("provider-seat")["gauge"]["stale"], true, "{json}");
        assert_eq!(row("codex-seat")["last_error"], serde_json::Value::Null);
        assert_eq!(row("codex-seat")["source"], "builtin:codex");
        assert_eq!(std::fs::read(&store).unwrap(), before);

        // The next successful refresh clears `last_error`: no marker.
        mv_state::gauge::with_locked(state.path(), |map| {
            map.get_mut("claude:provider")
                .unwrap()
                .extra
                .remove("last_error");
        })
        .unwrap();
        let before_cleared = std::fs::read(&store).unwrap();
        let text = live.usage(None, false).unwrap();
        assert!(
            !text.iter().any(|line| line.contains("provider error")),
            "{text:?}"
        );
        let json: serde_json::Value =
            serde_json::from_str(&live.usage(None, true).unwrap()[0]).unwrap();
        let provider_row = json
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["account"] == "provider-seat")
            .unwrap();
        assert_eq!(provider_row["last_error"], serde_json::Value::Null);
        assert_eq!(provider_row["source"], "provider:command");

        assert!(
            !sentinel.exists(),
            "accounts usage must never spawn a provider"
        );
        assert_eq!(std::fs::read(&store).unwrap(), before_cleared);
    }

    /// `accounts usage --detail ACCOUNT --json` for a non-grok seat: no
    /// table source exists, so `by_day`/`by_project` stay `null` together
    /// with a `reason` naming why — never a partial pair.
    #[test]
    fn usage_detail_json_reports_unsupported_vendor_for_a_non_grok_account() {
        let dir = mv_core::test_support::private_tempdir();
        let mut live = two_seat_live_config(dir.path());
        live.config.accounts.get_mut("scout-1").unwrap().vendor = "claude".into();
        let lines = live.usage(Some("scout-1"), true).unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["account"], "scout-1");
        assert_eq!(value["vendor"], "claude");
        assert_eq!(value["by_day"], serde_json::Value::Null);
        assert_eq!(value["by_project"], serde_json::Value::Null);
        assert_eq!(value["reason"], "unsupported_vendor");
    }

    /// A grok seat with no sessions in the window: still `null`/`null`,
    /// with `reason` naming the other "no table" case.
    #[test]
    fn usage_detail_json_reports_no_sessions_for_a_grok_account_with_none() {
        let dir = mv_core::test_support::private_tempdir();
        let mut live = two_seat_live_config(dir.path());
        live.config.accounts.get_mut("scout-2").unwrap().vendor = "grok".into();
        let lines = live.usage(Some("scout-2"), true).unwrap();
        let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["account"], "scout-2");
        assert_eq!(value["vendor"], "grok");
        assert_eq!(value["by_day"], serde_json::Value::Null);
        assert_eq!(value["by_project"], serde_json::Value::Null);
        assert_eq!(value["reason"], "no_sessions");
    }

    /// Same grok-session fixture `usage_appends_grok_session_estimate_and_
    /// warn` builds for the text table, read back through `--detail
    /// --json`'s typed `by_day`/`by_project` arrays — field names taken
    /// straight from `mv_engine::grok_usage::{DailyUsage,ProjectUsage}`.
    #[test]
    fn usage_detail_json_reports_day_and_project_tables_for_a_grok_account() {
        let dir = mv_core::test_support::private_tempdir();
        let grok_home = dir.path().join("grok");
        let session = mv_engine::grok_usage::session_dir(&grok_home, "/home/dev/Code/demo", "s1");
        std::fs::create_dir_all(&session).unwrap();
        let created = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        std::fs::write(
            session.join("summary.json"),
            format!(r#"{{"cwd":"/home/dev/Code/demo","created_at":"{created}"}}"#),
        )
        .unwrap();
        std::fs::write(
            session.join("events.jsonl"),
            "{\"type\":\"loop_started\"}\n",
        )
        .unwrap();
        std::fs::write(session.join("chat_history.jsonl"), "xxxxxxxx").unwrap();

        let mut live = two_seat_live_config(dir.path());
        let account = live.config.accounts.get_mut("scout-2").unwrap();
        account.vendor = "grok".into();
        account.config_dir = mv_config::placeholder::MaybePlaceholder::parse(
            grok_home.to_string_lossy().into_owned(),
        );

        let lines = live.usage(Some("scout-2"), true).unwrap();
        let value: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(value["reason"], serde_json::Value::Null);
        let by_day = value["by_day"].as_array().expect("by_day array");
        assert_eq!(by_day.len(), 1, "{by_day:?}");
        for key in ["day", "estimated_tokens", "sessions"] {
            assert!(by_day[0].get(key).is_some(), "missing by_day key {key:?}");
        }
        assert_eq!(by_day[0]["sessions"], 1);
        let by_project = value["by_project"].as_array().expect("by_project array");
        assert_eq!(by_project.len(), 1, "{by_project:?}");
        for key in ["estimated_tokens", "project", "sessions"] {
            assert!(
                by_project[0].get(key).is_some(),
                "missing by_project key {key:?}"
            );
        }
        assert_eq!(by_project[0]["project"], "demo");
    }

    #[test]
    fn usage_json_escapes_quotes_and_backslashes() {
        assert_eq!(json_escape("a\"b\\c"), "\"a\\\"b\\\\c\"");
    }

    /// Scout finding `20261117-scout-9077fc`#3: `limit`/`lend`/`prefer`'s
    /// shared `seat_name` lookup used to map an unknown seat to
    /// `Failure::Operation` (exit 1), unlike `usage_detail`'s identical
    /// "name not in config" lookup in this same file, which already used
    /// `Failure::Config`/`AccountSelection` (exit 3). Revert-checked: this
    /// failed (`code 1`) while `seat_name`'s mapping was still `Operation`.
    #[test]
    fn limit_with_an_unknown_seat_is_account_selection_not_operation() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_seat_live_config(dir.path());
        let err = live.limit("ghost-seat", None).unwrap_err();
        assert_eq!(err.code(), 3);
        assert!(err.to_string().contains("unknown seat"));
    }

    #[test]
    fn grant_reservations_are_seat_targeted_and_do_not_change_account_caps_or_usage() {
        let _guard = HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let live = two_seat_live_config(dir.path());
        seatstate::set_cap(dir.path(), "scout-1", Some(2)).unwrap();
        let before_list = live.list().unwrap();
        let before_json: serde_json::Value =
            serde_json::from_str(&live.usage(None, true).unwrap()[0]).unwrap();
        let now = mv_core::time::now_utc().unix_timestamp();
        mv_state::grant_store::with_locked(dir.path(), |store| {
            for (id, seat, expiry) in [
                ("grant-seat", Some("scout-1"), now + 3600),
                ("grant-any", None, now + 3600),
                // Already past, not `now`: the reports re-read the wall clock,
                // which can step back. `grant_store` tests the exact boundary.
                ("grant-expired", Some("scout-2"), now - 30),
            ] {
                store.create(
                    mv_state::grant_store::NewGrant {
                        id: id.into(),
                        project: "sandbox".into(),
                        lanes: 4,
                        expires_at: expiry,
                        seat: seat.map(str::to_owned),
                        role: None,
                        operator: "private-operator".into(),
                        reason: "private-reason".into(),
                        card: None,
                        brief: None,
                    },
                    now - 60,
                )?;
            }
            Ok(())
        })
        .unwrap();
        let path = mv_state::grant_store::store_path(dir.path());
        let bytes = std::fs::read(&path).unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let listing = live.list().unwrap();
        for line in before_list {
            assert!(
                listing.contains(&line),
                "changed existing account line: {line}"
            );
        }
        assert_eq!(
            listing
                .iter()
                .filter(|line| line.contains("grant grant-seat:"))
                .count(),
            1
        );
        assert_eq!(
            listing
                .iter()
                .filter(|line| line.contains("grant grant-any:"))
                .count(),
            1
        );
        assert!(!listing.iter().any(|line| line.contains("grant-expired")));
        let seat_grant_index = listing
            .iter()
            .position(|line| line.contains("grant grant-seat:"))
            .unwrap();
        let other_seat_index = listing
            .iter()
            .position(|line| line.starts_with("scout-2"))
            .unwrap();
        assert!(seat_grant_index < other_seat_index);
        let json = live.usage(None, true).unwrap().remove(0);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        for (index, before) in before_json.as_array().unwrap().iter().enumerate() {
            for key in ["account", "gauge", "pool", "status", "usage", "warn"] {
                assert_eq!(value[index][key], before[key], "changed {key}");
            }
        }
        assert_eq!(value[0]["grants"]["reserved_lanes"], 4);
        assert_eq!(value[0]["grants"]["reservations"][0]["id"], "grant-seat");
        assert_eq!(value[1]["grants"]["reserved_lanes"], 0);
        assert_eq!(value[1]["grants"]["reservations"], serde_json::json!([]));
        assert!(!json.contains("private-"));
        assert!(!json.contains("grant-any"));
        let usage = live.usage(None, false).unwrap();
        assert!(usage.iter().any(|line| line.contains("grant grant-seat:")));
        assert!(!usage.iter().any(|line| line.contains("grant-expired")));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&path).unwrap().modified().unwrap(),
            modified
        );
    }

    #[test]
    fn grant_reservations_corruption_is_not_silently_hidden_by_accounts() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_seat_live_config(dir.path());
        std::fs::write(mv_state::grant_store::store_path(dir.path()), "{broken").unwrap();
        for result in [live.list(), live.usage(None, true), live.usage(None, false)] {
            let error = result.unwrap_err();
            assert_eq!(error.code(), 1);
            assert!(error.to_string().contains("cannot read grant reservations"));
        }
    }

    fn two_seat_live_config(state_dir: &Path) -> LiveConfig {
        let content = r#"
[accounts.scout-1]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: path>>"

[accounts.scout-2]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
short = "s2"
"#;
        let config = crate::commands::load_config_str(content, Path::new("config.toml"))
            .expect("valid fixture");
        LiveConfig {
            config,
            state_dir: state_dir.to_path_buf(),
        }
    }

    /// One `kind = "claude"` seat (pool `claude:seat`) whose `config_dir`
    /// is `claude_home`, plus a `kind = "codex"` seat. When `used` is
    /// given, the pool's statusLine sidecar holds a synthetic reading at
    /// `observed_at`: `used`% of the weekly window, resetting in two days,
    /// and 20% of the five-hour window.
    fn claude_statusline_live_config(
        state_dir: &Path,
        claude_home: &Path,
        used: Option<f64>,
        observed_at: time::OffsetDateTime,
    ) -> LiveConfig {
        if let Some(used) = used {
            let window = |used_percentage, resets_at: time::OffsetDateTime| {
                mv_engine::usage::ClaudeRateWindow {
                    used_percentage,
                    resets_at: Some(resets_at.unix_timestamp()),
                }
            };
            mv_engine::usage::write_claude_usage_sidecar(
                state_dir,
                &mv_engine::usage::ClaudeStatusLineUsage {
                    pool: "claude:seat".into(),
                    observed_at: mv_core::time::format_seconds_utc(observed_at),
                    seven_day: Some(window(used, observed_at + time::Duration::days(2))),
                    five_hour: Some(window(20.0, observed_at + time::Duration::hours(2))),
                },
            )
            .unwrap();
        }
        let content = format!(
            r#"
[accounts.claude-seat]
kind = "claude"
short = "cs"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{}'
pool = "claude:seat"

[accounts.codex-seat]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = '{}'
pool = "codex:seat"
"#,
            claude_home.display(),
            claude_home.display(),
        );
        LiveConfig {
            config: crate::commands::load_config_str(&content, Path::new("config.toml"))
                .expect("valid fixture"),
            state_dir: state_dir.to_path_buf(),
        }
    }

    /// Card `20261203-b-fb7134`: a claude seat with no pane and no stored
    /// gauge shows the weekly `% used` from its pool's statusLine sidecar,
    /// `accounts usage` reads a Claude seat's statusLine sidecar without a
    /// live pane, formats the weekly reset clock in UTC, and never writes
    /// `gauge-state.json`.
    #[test]
    fn claude_seat_usage_reads_the_statusline_sidecar_without_writing_gauge_state() {
        let state = mv_core::test_support::private_tempdir();
        let home = mv_core::test_support::private_tempdir();
        let observed = time::macros::datetime!(2026-12-03 09:00:00 UTC);
        let live = claude_statusline_live_config(state.path(), home.path(), Some(42.0), observed);
        let lines = live.usage(None, false).unwrap();
        assert!(
            lines.iter().any(|line| line.starts_with("claude-seat")
                && line.contains("42% used · resets 2026-12-05T09:00Z · weekly limit")),
            "{lines:?}"
        );
        assert!(
            !mv_state::gauge::store_path(state.path()).exists(),
            "accounts usage must never write gauge-state.json"
        );
        let view = read_seat_gauge(
            &live.config.accounts["claude-seat"],
            state.path(),
            &GaugeMap::new(),
            observed,
        );
        let entry = view.display.expect("sidecar gauge view");
        assert_eq!(entry.percent_left, Some(58.0));
        assert_eq!(
            entry.resets_at.as_deref(),
            Some("2026-12-05T09:00:00+00:00")
        );
        assert_eq!(entry.percent_left_secondary, Some(80.0));
        assert_eq!(
            entry.resets_at_secondary.as_deref(),
            Some("2026-12-03T11:00:00+00:00")
        );
        assert_eq!(
            entry.observed_at.as_deref(),
            Some("2026-12-03T09:00:00+00:00")
        );
    }

    #[test]
    fn claude_seat_with_no_or_a_malformed_sidecar_shows_no_gauge_and_no_error() {
        let state = mv_core::test_support::private_tempdir();
        let home = mv_core::test_support::private_tempdir();
        let live = claude_statusline_live_config(
            state.path(),
            home.path(),
            None,
            mv_core::time::now_utc(),
        );
        let unknown = |live: &LiveConfig| {
            let lines = live.usage(None, false).unwrap();
            assert!(
                lines
                    .iter()
                    .any(|line| line.starts_with("claude-seat") && line.ends_with("unknown")),
                "{lines:?}"
            );
            assert!(live.list().is_ok());
            assert!(!mv_state::gauge::load(state.path()).contains_key("claude:seat"));
        };
        unknown(&live);
        let path = mv_engine::usage::claude_usage_sidecar_path(state.path(), "claude:seat");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ truncated").unwrap();
        unknown(&live);
    }

    fn antigravity_live_config(state_dir: &Path, payload: Option<&str>) -> LiveConfig {
        if let Some(payload) = payload {
            let path = usage::antigravity_usage_path(state_dir);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, payload).unwrap();
        }
        let content = r#"
[accounts.agy]
kind = "antigravity"
config_dir_var = "ANTIGRAVITY_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "antigravity"
vendor = "antigravity"
"#;
        LiveConfig {
            config: crate::commands::load_config_str(content, Path::new("config.toml"))
                .expect("valid fixture"),
            state_dir: state_dir.to_path_buf(),
        }
    }

    fn antigravity_payload(models: &str) -> String {
        format!(
            r#"{{"seat":"antigravity","plan":"Pro","prompt_credits":500,"flow_credits":100,"models":{models}}}"#
        )
    }

    /// Card `20261204-b-3dbed8`: `accounts usage` reads Home's
    /// antigravity.json as the gauge (lowest left_pct, that model's
    /// reset, window label "model quota"). A missing file is `unknown`,
    /// never an error.
    #[test]
    fn antigravity_usage_reads_the_seat_usage_file_as_model_quota() {
        let state = mv_core::test_support::private_tempdir();
        let reset = mv_core::time::now_utc() + time::Duration::hours(2);
        let reset_utc = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
            reset.year(),
            u8::from(reset.month()),
            reset.day(),
            reset.hour(),
            reset.minute(),
            reset.second()
        );
        let payload = antigravity_payload(&format!(
            r#"[{{"model":"Gemini 4 Neon (High)","left_pct":89,"reset_utc":"{reset_utc}"}},{{"model":"Gemini 4 Flash","left_pct":12,"reset_utc":"{reset_utc}"}}]"#
        ));
        let live = antigravity_live_config(state.path(), Some(&payload));
        let lines = live.usage(None, false).unwrap();
        assert!(
            lines.iter().any(|line| line.starts_with("agy")
                && line.contains("12% left")
                && line.contains("model quota")),
            "{lines:?}"
        );
        let json = live.usage(None, true).unwrap();
        assert!(
            json.iter()
                .any(|line| line.contains("12% left") && line.contains("model quota")),
            "{json:?}"
        );
        let listing = live.list().unwrap();
        let quota = listing
            .iter()
            .find(|line| line.contains("⛁ quota:"))
            .cloned()
            .expect("quota line");
        assert!(quota.contains("model quota: 12% left"), "{listing:?}");
        assert_eq!(
            quota.matches("model quota").count(),
            1,
            "window label must appear once: {quota}"
        );
    }

    #[test]
    fn antigravity_usage_with_a_missing_or_stale_file_is_unknown_not_an_error() {
        let state = mv_core::test_support::private_tempdir();
        let live = antigravity_live_config(state.path(), None);
        let lines = live.usage(None, false).unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("agy") && line.ends_with("unknown")),
            "{lines:?}"
        );
        assert!(live.list().is_ok());
        let path = usage::antigravity_usage_path(state.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ truncated").unwrap();
        let lines = live.usage(None, false).unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("agy") && line.ends_with("unknown")),
            "{lines:?}"
        );
    }

    fn grok_live_config(
        state_dir: &Path,
        usage_file: Option<&Path>,
        payload: Option<&str>,
    ) -> LiveConfig {
        if let Some(payload) = payload {
            let path = usage_file
                .map(Path::to_path_buf)
                .unwrap_or_else(|| usage::grok_usage_path(state_dir, None));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, payload).unwrap();
        }
        let extra = usage_file
            .map(|path| format!("usage_file = {:?}\n", path.display().to_string()))
            .unwrap_or_default();
        let content = format!(
            r#"
dispatch_min_quota_percent = 10

[accounts.grok-seat]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "grok:seat"
vendor = "grok"
{extra}"#
        );
        LiveConfig {
            config: crate::commands::load_config_str(&content, Path::new("config.toml"))
                .expect("valid fixture"),
            state_dir: state_dir.to_path_buf(),
        }
    }

    #[test]
    fn grok_usage_reads_seat_usage_file_for_accounts_and_json() {
        // The probe test overrides MULTIVERSE_GROK_BIN and MULTIVERSE_READ_ONLY;
        // keep this file-backed reading isolated from its fake live response.
        let _held = crate::commands::worktrees::herdr_env::lock();
        let state = mv_core::test_support::private_tempdir();
        let now = mv_core::time::now_utc();
        let observed = now - time::Duration::minutes(5);
        let reset = now + time::Duration::hours(26);
        let observed_utc = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}Z",
            observed.year(),
            u8::from(observed.month()),
            observed.day(),
            observed.hour(),
            observed.minute()
        );
        let reset_utc = mv_core::time::format_seconds_utc(reset);
        let reset_short = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}Z",
            reset.year(),
            u8::from(reset.month()),
            reset.day(),
            reset.hour(),
            reset.minute()
        );
        let payload = format!(
            r#"{{"seat":"grok","plan":"SuperGrok Plus","used_pct":14,"left_pct":86,"resets_at":"{reset_utc}","checked_utc":"{observed_utc}"}}"#
        );
        let live = grok_live_config(state.path(), None, Some(&payload));

        let expected_piece = format!("86% left · resets {reset_short} · weekly limit");
        let listing_piece = format!("weekly limit: 86% left · resets {reset_short}");
        let listing = live.list().unwrap();
        let quota = listing
            .iter()
            .find(|line| line.contains("⛁ quota:"))
            .cloned()
            .expect("quota line");
        assert!(quota.contains(&listing_piece), "{listing:?}");
        assert_eq!(
            quota.matches("weekly limit").count(),
            1,
            "window label must appear once: {quota}"
        );

        let usage_lines = live.usage(None, false).unwrap();
        assert!(
            usage_lines
                .iter()
                .any(|line| line.starts_with("grok-seat") && line.contains(&expected_piece)),
            "{usage_lines:?}"
        );

        let json_lines = live.usage(None, true).unwrap();
        assert_eq!(json_lines.len(), 1, "{json_lines:?}");
        assert!(!json_lines[0].contains('\n'));
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let row = &parsed.as_array().unwrap()[0];
        assert_eq!(row["account"], "grok-seat");
        assert_eq!(row["pool"], "grok:seat");
        assert_eq!(row["usage"], expected_piece);
        assert_eq!(row["gauge"]["percent_left"], 86);
        assert_eq!(row["gauge"]["label"], "weekly limit");
        assert_eq!(row["gauge"]["resets_at"], reset_utc);
        assert_eq!(row["gauge"]["stale"], false);
        assert!(row["gauge"]["observed_at"].is_string());

        assert!(
            !mv_state::gauge::store_path(state.path()).exists(),
            "accounts / accounts usage must never write gauge-state.json"
        );
    }

    #[test]
    fn grok_usage_honors_usage_file_knob_and_staleness() {
        let _held = crate::commands::worktrees::herdr_env::lock();
        let state = mv_core::test_support::private_tempdir();
        let custom = state.path().join("custom-grok.json");
        let now = mv_core::time::now_utc();
        let stale_obs = mv_core::time::format_seconds_utc(now - time::Duration::hours(7));
        let future_reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(24));
        let stale_payload = format!(
            r#"{{"seat":"grok","left_pct":1,"resets_at":"{future_reset}","checked_utc":"{stale_obs}"}}"#
        );
        let live = grok_live_config(state.path(), Some(&custom), Some(&stale_payload));

        let listing = live.list().unwrap();
        assert!(
            !listing.iter().any(|line| line.contains("⛁ quota:")),
            "stale grok reading must not print a quota line: {listing:?}"
        );
        assert!(
            listing
                .iter()
                .any(|line| line.starts_with("grok-seat") && line.contains("available")),
            "stale grok reading must not drain the seat: {listing:?}"
        );

        let usage_lines = live.usage(None, false).unwrap();
        assert!(
            usage_lines
                .iter()
                .any(|line| line.starts_with("grok-seat") && line.ends_with("unknown")),
            "{usage_lines:?}"
        );

        let json_lines = live.usage(None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let row = &parsed.as_array().unwrap()[0];
        assert_eq!(row["usage"], serde_json::Value::Null);
        assert_eq!(row["gauge"]["percent_left"], 1);
        assert_eq!(row["gauge"]["label"], "weekly limit");
        assert_eq!(row["gauge"]["stale"], true);
    }

    #[cfg(unix)]
    struct ScopedEnvVar {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    #[cfg(unix)]
    impl ScopedEnvVar {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    #[cfg(unix)]
    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// Card `20261204-b-a2324e` (R2): read paths (`accounts`, `accounts usage
    /// --json`, and `MULTIVERSE_READ_ONLY=1 accounts usage`) must never spawn
    /// `MULTIVERSE_GROK_BIN` (`grok usage --json`) and instead read stored
    /// gauges / seat-usage files, while plain `accounts usage` (write path,
    /// without `MULTIVERSE_READ_ONLY=1`) still spawns it and records the gauge.
    // Unix only: the stand-in for `grok` is a shell script.
    #[cfg(unix)]
    #[test]
    fn grok_usage_read_paths_never_spawn_grok_bin_while_plain_usage_does() {
        use std::os::unix::fs::PermissionsExt;

        let state = mv_core::test_support::private_tempdir();
        let now = mv_core::time::now_utc();
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(24));
        let stored_obs = mv_core::time::format_seconds_utc(now - time::Duration::minutes(10));
        let sentinel = state.path().join("grok-invoked");
        let script = state.path().join("fake-grok");
        let live_payload = format!(r#"{{"left_pct":91,"resets_at":"{reset}"}}"#);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 'invoked\\n' > '{}'\nprintf '%s\\n' '{}'\n",
                sentinel.display(),
                live_payload.replace('\'', "'\\''"),
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        mv_state::gauge::with_locked(state.path(), |map| {
            map.insert(
                "grok:seat".to_owned(),
                GaugeEntry {
                    vendor: Some("grok".to_owned()),
                    percent_left: Some(77.0),
                    label: Some("weekly limit".to_owned()),
                    resets_at: Some(reset.clone()),
                    observed_at: Some(stored_obs.clone()),
                    ..Default::default()
                },
            );
        })
        .unwrap();

        let live = grok_live_config(state.path(), None, None);

        let _held = crate::commands::worktrees::herdr_env::lock();
        let _grok = ScopedEnvVar::set(usage::GROK_BIN_ENV, &script);
        let _ro_clear = ScopedEnvVar::remove("MULTIVERSE_READ_ONLY");

        // Read path 1: bare `accounts` listing.
        let listing = live.list().unwrap();
        assert!(
            listing.iter().any(|line| line.contains("77% left")),
            "accounts listing should render stored gauge: {listing:?}"
        );
        assert!(
            !sentinel.exists(),
            "`accounts` listing must never spawn MULTIVERSE_GROK_BIN"
        );

        // Read path 2: `accounts usage --json` (even without MULTIVERSE_READ_ONLY).
        let json_lines = live.usage(None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let row = &parsed.as_array().unwrap()[0];
        assert_eq!(row["gauge"]["percent_left"], 77);
        assert_eq!(row["gauge"]["stale"], false);
        assert!(
            !sentinel.exists(),
            "`accounts usage --json` must never spawn MULTIVERSE_GROK_BIN"
        );

        // Read path 3: `MULTIVERSE_READ_ONLY=1 accounts usage`.
        {
            let _ro = ScopedEnvVar::set("MULTIVERSE_READ_ONLY", "1");
            let ro_usage = live.usage(None, false).unwrap();
            assert!(
                ro_usage
                    .iter()
                    .any(|line| line.starts_with("grok-seat") && line.contains("77% left")),
                "read-only `accounts usage` should use stored gauge: {ro_usage:?}"
            );
            assert!(
                !sentinel.exists(),
                "read-only `accounts usage` must never spawn MULTIVERSE_GROK_BIN"
            );
        }

        // Slice 5c: plain `accounts usage` without MULTIVERSE_READ_ONLY=1 is
        // also a read path — it must never spawn `grok` or write gauge-state.json.
        let plain_usage = live.usage(None, false).unwrap();
        assert!(
            !sentinel.exists(),
            "plain `accounts usage` must never spawn MULTIVERSE_GROK_BIN"
        );
        assert!(
            plain_usage
                .iter()
                .any(|line| line.starts_with("grok-seat") && line.contains("77% left")),
            "plain `accounts usage` should read stored gauge: {plain_usage:?}"
        );
        let stored = &mv_state::gauge::load(state.path())["grok:seat"];
        assert_eq!(stored.percent_left, Some(77.0));
    }

    fn claude_seat_usage_live_config(state_dir: &Path, payload: Option<&str>) -> LiveConfig {
        if let Some(payload) = payload {
            let path = claude_seat_usage_path(state_dir, None);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, payload).unwrap();
        }
        let content = r#"
dispatch_min_quota_percent = 10

[accounts.claude-seat]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: path>>"
pool = "claude:seat"
vendor = "claude"
"#;
        let mut config = crate::commands::load_config_str(content, Path::new("config.toml"))
            .expect("valid fixture");
        config.accounts.get_mut("claude-seat").unwrap().usage_file = Some(
            claude_seat_usage_path(state_dir, None)
                .to_str()
                .unwrap()
                .to_owned(),
        );
        LiveConfig {
            config,
            state_dir: state_dir.to_path_buf(),
        }
    }

    fn utc_minute_stamp(instant: time::OffsetDateTime) -> String {
        let utc = instant.to_offset(time::UtcOffset::UTC);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}Z",
            utc.year(),
            u8::from(utc.month()),
            utc.day(),
            utc.hour(),
            utc.minute()
        )
    }

    fn gateway_pacing_label(
        with_room: u64,
        accounts: u64,
        weekly_used: &[f64],
        worst_used: &str,
        used_pct: u64,
        threshold_pct: u64,
    ) -> String {
        let weekly_left = mean_weekly_left_percent(weekly_used).unwrap();
        format!(
            "pacing: {with_room}/{accounts} seats with room before reset · ~{weekly_left}% weekly left · worst {worst_used}% used ({used_pct}%/{threshold_pct}% weekly)"
        )
    }

    /// Card `20261204-b-f8e69e`: Home's `seat-usage/claude.json` feeds
    /// `accounts`, `accounts usage` (text and `--json`), persists into
    /// `gauge-state.json` for selector pacing, and never leaks `source`.
    #[test]
    fn claude_seat_usage_reads_fixture_for_accounts_usage_json_and_selector() {
        let state = mv_core::test_support::private_tempdir();
        let now = mv_core::time::now_utc();
        let checked = now - time::Duration::minutes(5);
        let checked_min = utc_minute_stamp(checked);
        let checked_rfc3339 = mv_core::time::format_seconds_utc(
            parse_iso_utc(&checked_min).expect("minute stamp parses"),
        );
        let reset_early = now + time::Duration::hours(36);
        let reset_late = now + time::Duration::hours(72);
        let reset_early_rfc3339 = mv_core::time::format_seconds_utc(reset_early);
        let reset_early_short = utc_minute_stamp(reset_early);
        let reset_late_rfc3339 = mv_core::time::format_seconds_utc(reset_late);
        let secret_source = "https://internal.example.invalid/claude-probe";
        let payload = format!(
            r#"{{"seat":"claude","source":"{secret_source}","state":"available","accounts":2,"with_room":2,"next_capacity_at":null,"per_account":[{{"account":"account 1","five_hour_used":0.33,"weekly_used":0.43,"threshold":0.6,"weekly_resets":"{reset_early_rfc3339}"}},{{"account":"account 2","five_hour_used":0.10,"weekly_used":0.20,"threshold":0.6,"weekly_resets":"{reset_late_rfc3339}"}}],"checked_utc":"{checked_min}"}}"#
        );
        let live = claude_seat_usage_live_config(state.path(), Some(&payload));

        let expected_label = gateway_pacing_label(2, 2, &[0.43, 0.20], "72", 43, 60);
        let expected_usage = format!("{expected_label} · resets {reset_early_short}");
        let listing_piece = format!("weekly: {expected_label} · resets {reset_early_short}");

        let listing = live.list().unwrap();
        let quota = listing
            .iter()
            .find(|line| line.contains("⛁ quota:"))
            .cloned()
            .expect("quota line");
        assert!(quota.contains(&listing_piece), "{listing:?}");

        let usage_lines = live.usage(None, false).unwrap();
        assert!(
            usage_lines
                .iter()
                .any(|line| line.starts_with("claude-seat") && line.contains(&expected_usage)),
            "{usage_lines:?}"
        );

        let json_lines = live.usage(None, true).unwrap();
        assert_eq!(json_lines.len(), 1, "{json_lines:?}");
        assert!(!json_lines[0].contains('\n'));
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let row = &parsed.as_array().unwrap()[0];
        assert_eq!(row["account"], "claude-seat");
        assert_eq!(row["pool"], "claude:seat");
        assert_eq!(row["usage"], expected_usage);
        assert_eq!(row["gauge"]["percent_left"], 100);
        assert_eq!(row["gauge"]["label"], expected_label);
        assert_eq!(row["gauge"]["resets_at"], reset_early_rfc3339);
        assert_eq!(row["gauge"]["observed_at"], checked_rfc3339);
        assert_eq!(row["gauge"]["stale"], false);

        // `source` must never leak into any output, and read paths never write gauge-state.json.
        assert!(
            !mv_state::gauge::store_path(state.path()).exists(),
            "accounts / accounts usage must never write gauge-state.json"
        );
        for text in listing
            .iter()
            .chain(usage_lines.iter())
            .chain(json_lines.iter())
        {
            assert!(
                !text.contains("internal.example.invalid") && !text.contains("claude-probe"),
                "source leaked into output: {text}"
            );
        }

        // The shared read-only gauge view feeds quota-aware selector pacing directly.
        let policy = mv_config::load::DispatchQuota {
            enabled: true,
            ..Default::default()
        };
        let mut snapshot = selector::QuotaSnapshot::load(policy, state.path()).unwrap();
        let entry = read_seat_gauge(
            &live.config.accounts["claude-seat"],
            state.path(),
            &snapshot.gauges,
            now,
        )
        .display
        .expect("read_seat_gauge sees claude usage_file");
        snapshot.gauges.insert("claude:seat".to_owned(), entry);
        let headroom = snapshot
            .headroom("claude:seat")
            .expect("selector pacing sees normalized claude gauge");
        assert_eq!(headroom.used_percent, 0.0);
        assert!(headroom.pace.is_some(), "weekly window enables pacing");
    }

    #[test]
    fn claude_seat_usage_shows_worst_ratio_separately_from_pool_capacity() {
        let state = mv_core::test_support::private_tempdir();
        let now = mv_core::time::now_utc();
        let checked = utc_minute_stamp(now - time::Duration::minutes(2));
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(24));
        // Account 1 is 48%/60% (ratio 0.80 -> 20% left); Account 2 is 50%/80%
        // (ratio 0.625 -> 37.5% left). Worst relative to threshold is Account 1.
        let mixed = format!(
            r#"{{"seat":"claude","source":"https://internal.example.invalid/mixed","state":"available","accounts":2,"with_room":2,"next_capacity_at":null,"per_account":[{{"account":"account 1","five_hour_used":0.1,"weekly_used":0.48,"threshold":0.6,"weekly_resets":"{reset}"}},{{"account":"account 2","five_hour_used":0.2,"weekly_used":0.50,"threshold":0.8,"weekly_resets":"{reset}"}}],"checked_utc":"{checked}"}}"#
        );
        let live = claude_seat_usage_live_config(state.path(), Some(&mixed));
        let json_lines = live.usage(None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let row = &parsed.as_array().unwrap()[0];
        assert_eq!(row["gauge"]["percent_left"], 100);
        assert_eq!(
            row["gauge"]["label"],
            gateway_pacing_label(2, 2, &[0.48, 0.50], "80", 48, 60)
        );

        // Exhausted seat with `with_room: 0` uses `next_capacity_at` fallback
        // and reports DRAINING without writing `gauge-state.json`.
        let exhausted_state = mv_core::test_support::private_tempdir();
        let next_cap = mv_core::time::format_seconds_utc(now + time::Duration::hours(12));
        let exhausted = format!(
            r#"{{"seat":"claude","source":"https://internal.example.invalid/exh","state":"exhausted","accounts":2,"with_room":0,"next_capacity_at":"{next_cap}","per_account":[{{"account":"account 1","five_hour_used":0.5,"weekly_used":0.62,"threshold":0.6,"weekly_resets":null}}],"checked_utc":"{checked}"}}"#
        );
        let live = claude_seat_usage_live_config(exhausted_state.path(), Some(&exhausted));
        let listing = live.list().unwrap();
        assert!(
            listing.iter().any(|line| line.starts_with("claude-seat")
                && line
                    .contains("DRAINING — pacing: 0/2 seats with room before reset (floor 10%)")),
            "exhausted seat should read DRAINING as pacing, not remaining: {listing:?}"
        );
        assert!(
            listing.iter().all(|line| !line.contains("0% left")),
            "gateway listing must not print availability as remaining: {listing:?}"
        );
        assert!(
            !mv_state::gauge::store_path(exhausted_state.path()).exists(),
            "accounts listing must never write gauge-state.json"
        );
        let json_lines = live.usage(None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let row = &parsed.as_array().unwrap()[0];
        assert_eq!(row["gauge"]["percent_left"], 0);
        assert_eq!(row["gauge"]["resets_at"], next_cap);
        assert_eq!(
            row["gauge"]["label"],
            gateway_pacing_label(0, 2, &[0.62], "100", 62, 60)
        );

        // Low pool availability (5/100 = 5% left <= 10% floor) drains the
        // seat independently of the worst single account's weekly ratio.
        let draining_state = mv_core::test_support::private_tempdir();
        let draining = format!(
            r#"{{"seat":"claude","source":"https://internal.example.invalid/low","state":"available","accounts":100,"with_room":5,"next_capacity_at":null,"per_account":[{{"account":"account 1","five_hour_used":0.2,"weekly_used":0.57,"threshold":0.6,"weekly_resets":"{reset}"}}],"checked_utc":"{checked}"}}"#
        );
        let live = claude_seat_usage_live_config(draining_state.path(), Some(&draining));
        let listing = live.list().unwrap();
        assert!(
            listing
                .iter()
                .any(|line| line.starts_with("claude-seat") && line.contains("DRAINING")),
            "low-headroom seat should drain: {listing:?}"
        );
    }

    #[test]
    fn claude_pool_availability_preserves_fractional_math_and_exhaustion() {
        for (accounts, with_room, state, expected) in [
            (5, 3, "available", 60.0),
            (3, 1, "available", 100.0 / 3.0),
            (5, 0, "available", 0.0),
            (5, 3, "exhausted", 0.0),
        ] {
            let payload = format!(
                r#"{{"seat":"claude","state":"{state}","accounts":{accounts},"with_room":{with_room},"observed_at":"2026-12-05T12:00:00Z","per_account":[{{"weekly_used":0.57,"threshold":0.6}}]}}"#
            );
            let gauge = parse_claude_seat_usage(&payload).unwrap();
            assert_eq!(gauge.percent_left, Some(expected));
            let label = gauge.label.unwrap();
            assert!(label.contains("worst 95% used"), "{label}");
            assert!(label.starts_with("pacing:"), "{label}");
            assert!(!label.contains("0% left"), "{label}");
        }
    }

    /// Card `20261209-b-ea0246`: `percent_left` is the share of seats the
    /// gateway says have room. Human text must name that as pacing, and
    /// show mean weekly remaining separately.
    #[test]
    fn claude_gateway_pool_label_reads_as_pacing_not_remaining() {
        let state = mv_core::test_support::private_tempdir();
        let now = mv_core::time::now_utc();
        let checked = utc_minute_stamp(now - time::Duration::minutes(2));
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(48));
        let used = [0.40, 0.42, 0.44, 0.44];
        let payload = format!(
            r#"{{"seat":"claude","source":"https://internal.example.invalid/pacing","state":"available","accounts":4,"with_room":0,"next_capacity_at":null,"per_account":[{{"account":"account 1","weekly_used":0.40,"threshold":0.6,"weekly_resets":"{reset}"}},{{"account":"account 2","weekly_used":0.42,"threshold":0.6,"weekly_resets":"{reset}"}},{{"account":"account 3","weekly_used":0.44,"threshold":0.6,"weekly_resets":"{reset}"}},{{"account":"account 4","weekly_used":0.44,"threshold":0.6,"weekly_resets":"{reset}"}}],"checked_utc":"{checked}"}}"#
        );
        let live = claude_seat_usage_live_config(state.path(), Some(&payload));
        let expected_label = gateway_pacing_label(0, 4, &used, "73", 44, 60);

        let parsed = parse_claude_seat_usage(&payload).unwrap();
        assert_eq!(parsed.percent_left, Some(0.0));
        assert_eq!(mean_weekly_left_percent(&used), Some(58));
        assert_eq!(parsed.label.as_deref(), Some(expected_label.as_str()));
        assert!(
            expected_label.contains("~58% weekly left"),
            "{expected_label}"
        );
        assert!(!expected_label.contains("0% left"), "{expected_label}");

        let listing = live.list().unwrap();
        assert!(
            listing.iter().any(|line| line.starts_with("claude-seat")
                && line
                    .contains("DRAINING — pacing: 0/4 seats with room before reset (floor 10%)")),
            "gateway DRAINING must read as pacing: {listing:?}"
        );
        assert!(
            listing.iter().all(|line| !line.contains("0% left")),
            "gateway listing must not print availability as remaining: {listing:?}"
        );
        let quota = listing
            .iter()
            .find(|line| line.contains("⛁ quota:"))
            .cloned()
            .expect("quota line");
        assert!(quota.contains(&expected_label), "{listing:?}");
        assert!(quota.contains("weekly: pacing:"), "{quota}");
        assert!(!quota.contains("0% left"), "{quota}");

        let json_lines = live.usage(None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let row = &parsed.as_array().unwrap()[0];
        assert_eq!(row["gauge"]["percent_left"], 0);
        assert_eq!(row["gauge"]["label"], expected_label);

        let exhausted = parse_claude_seat_usage(
            r#"{"seat":"claude","state":"exhausted","accounts":4,"with_room":0,"observed_at":"2026-12-05T12:00:00Z","per_account":[]}"#,
        )
        .unwrap();
        assert_eq!(exhausted.percent_left, Some(0.0));
        assert_eq!(
            exhausted.label.as_deref(),
            Some("pacing: 0/4 seats with room · weekly limit")
        );

        let rate_limited = parse_claude_seat_usage(
            r#"{"seat":"claude","state":"rate_limited","accounts":4,"with_room":0,"observed_at":"2026-12-05T12:00:00Z","rate_limited_until":"2026-12-05T13:00:00Z","per_account":[]}"#,
        )
        .unwrap();
        assert_eq!(rate_limited.percent_left, None);
        assert_eq!(
            rate_limited.label.as_deref(),
            Some("pacing: 0/4 seats with room · rate limited")
        );
    }

    #[test]
    fn gateway_pool_label_parsers_keep_legacy_and_pacing_forms() {
        assert!(claude_label_is_gateway_summary(
            "pool 0% left · 0/5 with room · worst 73% used (44%/60% weekly)"
        ));
        assert!(claude_label_is_gateway_summary(
            "pacing: 0/4 seats with room before reset · ~58% weekly left · worst 73% used (44%/60% weekly)"
        ));
        assert!(claude_label_is_gateway_pool(
            "3/5 with room · 57%/60% weekly"
        ));
        assert!(claude_label_is_gateway_pool(
            "pacing: 0/4 seats with room · rate limited"
        ));
        assert!(!claude_label_is_gateway_summary("session"));
        assert!(!claude_label_is_gateway_pool("session"));
        assert!(!claude_label_is_gateway_pool("weekly limit"));
    }

    #[test]
    fn claude_seat_usage_missing_malformed_or_unavailable_is_unknown_with_no_error() {
        let assert_unknown = |state_dir: &Path, payload: Option<&str>| {
            let live = claude_seat_usage_live_config(state_dir, payload);
            let usage_lines = live.usage(None, false).unwrap();
            assert!(
                usage_lines
                    .iter()
                    .any(|line| line.starts_with("claude-seat") && line.ends_with("unknown")),
                "{usage_lines:?}"
            );
            let json_lines = live.usage(None, true).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
            let row = &parsed.as_array().unwrap()[0];
            assert_eq!(row["usage"], serde_json::Value::Null);
            assert_eq!(row["gauge"], serde_json::Value::Null);
            assert!(!json_lines[0].contains("internal.example.invalid"));
            assert!(live.list().is_ok());
        };

        let missing = mv_core::test_support::private_tempdir();
        assert_unknown(missing.path(), None);

        let now = mv_core::time::now_utc();
        let checked = utc_minute_stamp(now - time::Duration::minutes(3));
        for bad in [
            "{ truncated".to_owned(),
            format!(
                r#"{{"seat":"claude","source":"https://internal.example.invalid/unavail","state":"unavailable","accounts":1,"with_room":0,"next_capacity_at":null,"per_account":[],"checked_utc":"{checked}"}}"#
            ),
            format!(
                r#"{{"seat":"claude","source":"https://internal.example.invalid/bad-range","state":"available","accounts":1,"with_room":1,"next_capacity_at":null,"per_account":[{{"account":"account 1","weekly_used":1.5,"threshold":0.6}}],"checked_utc":"{checked}"}}"#
            ),
            format!(
                r#"{{"seat":"claude","source":"https://internal.example.invalid/zero-thresh","state":"available","accounts":1,"with_room":1,"next_capacity_at":null,"per_account":[{{"account":"account 1","weekly_used":0.4,"threshold":0}}],"checked_utc":"{checked}"}}"#
            ),
            format!(
                r#"{{"seat":"claude","source":"https://internal.example.invalid/bad-count","state":"available","accounts":1,"with_room":2,"next_capacity_at":null,"per_account":[{{"account":"account 1","weekly_used":0.4,"threshold":0.6}}],"checked_utc":"{checked}"}}"#
            ),
        ] {
            let dir = mv_core::test_support::private_tempdir();
            assert_unknown(dir.path(), Some(&bad));
        }
    }

    #[test]
    fn claude_seat_usage_stale_checked_utc_is_marked_stale_and_never_leaks_source() {
        let state = mv_core::test_support::private_tempdir();
        let now = mv_core::time::now_utc();
        let stale_checked = utc_minute_stamp(now - time::Duration::hours(7));
        let future_reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(24));
        let payload = format!(
            r#"{{"seat":"claude","source":"https://internal.example.invalid/stale-secret","state":"available","accounts":1,"with_room":1,"next_capacity_at":null,"per_account":[{{"account":"account 1","five_hour_used":0.2,"weekly_used":0.59,"threshold":0.6,"weekly_resets":"{future_reset}"}}],"checked_utc":"{stale_checked}"}}"#
        );
        let live = claude_seat_usage_live_config(state.path(), Some(&payload));

        let listing = live.list().unwrap();
        assert!(
            !listing.iter().any(|line| line.contains("⛁ quota:")),
            "stale claude reading must not print a quota line: {listing:?}"
        );
        assert!(
            listing
                .iter()
                .any(|line| line.starts_with("claude-seat") && line.contains("available")),
            "stale claude reading must not drain the seat: {listing:?}"
        );

        let usage_lines = live.usage(None, false).unwrap();
        assert!(
            usage_lines
                .iter()
                .any(|line| line.starts_with("claude-seat") && line.ends_with("unknown")),
            "{usage_lines:?}"
        );

        let json_lines = live.usage(None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let row = &parsed.as_array().unwrap()[0];
        assert_eq!(row["usage"], serde_json::Value::Null);
        assert_eq!(row["gauge"]["percent_left"], 100);
        assert_eq!(
            row["gauge"]["label"],
            gateway_pacing_label(1, 1, &[0.59], "98", 59, 60)
        );
        assert_eq!(row["gauge"]["stale"], true);

        for text in listing
            .iter()
            .chain(usage_lines.iter())
            .chain(json_lines.iter())
        {
            assert!(
                !text.contains("internal.example.invalid") && !text.contains("stale-secret"),
                "source leaked into stale output: {text}"
            );
        }
    }

    /// Card `20261204-b-6550ff`: provider schema v1 version guard accepts
    /// major version 1 (and pre-v1 files without `version`) and treats any
    /// unknown major version as `unknown`, never as a misparse or error.
    #[test]
    fn claude_seat_usage_version_guard_accepts_v1_and_treats_unknown_major_as_unknown() {
        let now = mv_core::time::now_utc();
        let observed = mv_core::time::format_seconds_utc(now - time::Duration::minutes(3));
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(36));

        for accepted_version in [
            r#""version":1,"#,
            r#""version":"1","#,
            r#""version":"1.2","#,
            r#""version":"v1.0.3","#,
            "",
        ] {
            let payload = format!(
                r#"{{{accepted_version}"seat":"claude","source":"https://provider.example.invalid/v1","state":"available","accounts":1,"with_room":1,"next_capacity_at":null,"per_account":[{{"account":"account 1","weekly_used":0.30,"threshold":0.6,"weekly_resets":"{reset}"}}],"observed_at":"{observed}"}}"#
            );
            let parsed = parse_claude_seat_usage(&payload)
                .unwrap_or_else(|| panic!("expected accepted version {accepted_version:?}"));
            assert_eq!(parsed.percent_left, Some(100.0));
            if accepted_version.is_empty() {
                assert!(
                    parsed.extra.is_empty(),
                    "legacy file without v1 fields must keep extra empty: {:?}",
                    parsed.extra
                );
            }
        }

        for unknown_payload in [
            format!(
                r#"{{"version":2,"seat":"claude","source":"https://provider.example.invalid/v2","state":"available","accounts":1,"with_room":1,"per_account":[{{"account":"account 1","weekly_used":0.3,"threshold":0.6}}],"observed_at":"{observed}"}}"#
            ),
            r#"{"version":"2.0","seat":"claude","source":"https://provider.example.invalid/v2","future_shape":{"windows":[]}}"#.to_owned(),
            format!(
                r#"{{"version":"v2","seat":"claude","state":"available","accounts":1,"with_room":1,"per_account":[{{"account":"account 1","weekly_used":0.3,"threshold":0.6}}],"observed_at":"{observed}"}}"#
            ),
            format!(
                r#"{{"version":0,"seat":"claude","state":"available","accounts":1,"with_room":1,"per_account":[{{"account":"account 1","weekly_used":0.3,"threshold":0.6}}],"observed_at":"{observed}"}}"#
            ),
            format!(
                r#"{{"version":"0.9","seat":"claude","state":"available","accounts":1,"with_room":1,"per_account":[{{"account":"account 1","weekly_used":0.3,"threshold":0.6}}],"observed_at":"{observed}"}}"#
            ),
            format!(
                r#"{{"version":"not-a-version","seat":"claude","state":"available","accounts":1,"with_room":1,"per_account":[{{"account":"account 1","weekly_used":0.3,"threshold":0.6}}],"observed_at":"{observed}"}}"#
            ),
            format!(
                r#"{{"version":null,"seat":"claude","state":"available","accounts":1,"with_room":1,"per_account":[{{"account":"account 1","weekly_used":0.3,"threshold":0.6}}],"observed_at":"{observed}"}}"#
            ),
        ] {
            let state = mv_core::test_support::private_tempdir();
            let live = claude_seat_usage_live_config(state.path(), Some(&unknown_payload));
            let usage_lines = live.usage(None, false).unwrap();
            assert!(
                usage_lines
                    .iter()
                    .any(|line| line.starts_with("claude-seat") && line.ends_with("unknown")),
                "unknown major version must render unknown, not error: {usage_lines:?}"
            );
            let json_lines = live.usage(None, true).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
            assert_eq!(parsed[0]["usage"], serde_json::Value::Null);
            assert_eq!(parsed[0]["gauge"], serde_json::Value::Null);
            assert!(!json_lines[0].contains("provider.example.invalid"));
            assert!(live.list().is_ok());
        }
    }

    /// Card `20261204-b-6550ff`: staleness uses `observed_at` when present
    /// (even when `checked_utc` is recent), falling back to `checked_utc`
    /// when `observed_at` is absent or null.
    #[test]
    fn claude_seat_usage_observed_at_drives_staleness_with_checked_utc_fallback() {
        let now = mv_core::time::now_utc();
        let fresh_checked = utc_minute_stamp(now - time::Duration::minutes(2));
        let stale_obs = mv_core::time::format_seconds_utc(now - time::Duration::hours(7));
        let fresh_obs = mv_core::time::format_seconds_utc(now - time::Duration::minutes(4));
        let future_reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(36));

        // 1. Stale `observed_at` with fresh `checked_utc` => STALE.
        let stale_state = mv_core::test_support::private_tempdir();
        let stale_payload = format!(
            r#"{{"version":1,"seat":"claude","source":"https://provider.example.invalid/stale","state":"available","accounts":1,"with_room":1,"next_capacity_at":null,"per_account":[{{"account":"account 1","weekly_used":0.59,"threshold":0.6,"weekly_resets":"{future_reset}"}}],"observed_at":"{stale_obs}","checked_utc":"{fresh_checked}"}}"#
        );
        let live = claude_seat_usage_live_config(stale_state.path(), Some(&stale_payload));
        let listing = live.list().unwrap();
        assert!(
            !listing.iter().any(|line| line.contains("⛁ quota:")),
            "stale observed_at must omit quota line even when checked_utc is fresh: {listing:?}"
        );
        assert!(
            listing
                .iter()
                .any(|line| line.starts_with("claude-seat") && line.contains("available")),
            "stale observed_at must not drain the seat: {listing:?}"
        );
        let json_lines = live.usage(None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(parsed[0]["usage"], serde_json::Value::Null);
        assert_eq!(parsed[0]["gauge"]["observed_at"], stale_obs);
        assert_eq!(parsed[0]["gauge"]["stale"], true);
        assert!(
            mv_state::gauge::load(stale_state.path()).is_empty(),
            "stale reading must not persist to gauge-state.json"
        );

        // 2. Fresh `observed_at` without `checked_utc` => FRESH.
        let fresh_state = mv_core::test_support::private_tempdir();
        let fresh_payload = format!(
            r#"{{"version":1,"seat":"claude","state":"available","accounts":1,"with_room":1,"per_account":[{{"account":"account 1","weekly_used":0.30,"threshold":0.6,"weekly_resets":"{future_reset}"}}],"observed_at":"{fresh_obs}"}}"#
        );
        let live = claude_seat_usage_live_config(fresh_state.path(), Some(&fresh_payload));
        let json_lines = live.usage(None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        assert_eq!(parsed[0]["gauge"]["observed_at"], fresh_obs);
        assert_eq!(parsed[0]["gauge"]["stale"], false);
        assert_eq!(parsed[0]["gauge"]["percent_left"], 100);

        // 3. `observed_at: null` falls back to `checked_utc`.
        let fallback_state = mv_core::test_support::private_tempdir();
        let fallback_payload = format!(
            r#"{{"version":1,"seat":"claude","state":"available","accounts":1,"with_room":1,"per_account":[{{"account":"account 1","weekly_used":0.30,"threshold":0.6,"weekly_resets":"{future_reset}"}}],"observed_at":null,"checked_utc":"{fresh_checked}"}}"#
        );
        let live = claude_seat_usage_live_config(fallback_state.path(), Some(&fallback_payload));
        let json_lines = live.usage(None, true).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_lines[0]).unwrap();
        let expected_checked = mv_core::time::format_seconds_utc(
            parse_iso_utc(&fresh_checked).expect("checked_utc parses"),
        );
        assert_eq!(parsed[0]["gauge"]["observed_at"], expected_checked);
        assert_eq!(parsed[0]["gauge"]["stale"], false);
    }

    /// Card `20261204-b-6550ff`: provider schema v1 fields (`headroom`,
    /// `rate_per_hour`, `projected_threshold_at`, projection warnings,
    /// `rate_limited_until`, `in_flight`) persist into `gauge-state.json`
    /// for selector pacing, clear when a newer reading drops them, and
    /// never leak `source`.
    #[test]
    fn claude_seat_usage_v1_fields_persist_for_selector_and_clear_on_refresh() {
        let state = mv_core::test_support::private_tempdir();
        let now = mv_core::time::now_utc();
        let observed = mv_core::time::format_seconds_utc(now - time::Duration::minutes(5));
        let reset = mv_core::time::format_seconds_utc(now + time::Duration::hours(48));
        let projected = mv_core::time::format_seconds_utc(now + time::Duration::hours(12));
        let rate_limited_until =
            mv_core::time::format_seconds_utc(now + time::Duration::minutes(20));
        let secret_source = "https://provider.example.invalid/private-usage-endpoint";
        let payload = format!(
            r#"{{
                "version": 1,
                "seat": "claude",
                "source": "{secret_source}",
                "state": "available",
                "accounts": 2,
                "with_room": 2,
                "observed_at": "{observed}",
                "checked_utc": "{observed}",
                "headroom": {{"weekly": 0.27, "five_hour": 0.72}},
                "rate_per_hour": 0.04,
                "projected_threshold_at": "{projected}",
                "warnings": ["weekly projected to reach threshold before reset"],
                "rate_limited_until": "{rate_limited_until}",
                "in_flight": 2,
                "per_account": [
                    {{
                        "account": "account 1",
                        "five_hour_used": 0.28,
                        "weekly_used": 0.33,
                        "threshold": 0.6,
                        "weekly_resets": "{reset}",
                        "headroom": {{"weekly": 0.27, "five_hour": 0.72}},
                        "rate_per_hour": 0.04,
                        "projected_threshold_at": "{projected}",
                        "rate_limited_until": "{rate_limited_until}",
                        "in_flight": 1
                    }},
                    {{
                        "account": "account 2",
                        "five_hour_used": 0.12,
                        "weekly_used": 0.21,
                        "threshold": 0.6,
                        "weekly_resets": "{reset}",
                        "headroom": {{"weekly": 0.39, "five_hour": 0.88}},
                        "in_flight": 1
                    }}
                ]
            }}"#
        );
        let live = claude_seat_usage_live_config(state.path(), Some(&payload));
        let usage_lines = live.usage(None, false).unwrap();
        let json_lines = live.usage(None, true).unwrap();
        let listing = live.list().unwrap();

        assert!(
            !mv_state::gauge::store_path(state.path()).exists(),
            "accounts / accounts usage must never write gauge-state.json"
        );
        for text in listing
            .iter()
            .chain(usage_lines.iter())
            .chain(json_lines.iter())
        {
            assert!(
                !text.contains("provider.example.invalid")
                    && !text.contains("private-usage-endpoint"),
                "source leaked: {text}"
            );
        }

        let gauge = read_seat_gauge(
            &live.config.accounts["claude-seat"],
            state.path(),
            &GaugeMap::new(),
            now,
        )
        .display
        .expect("normalized gauge");
        assert_eq!(
            gauge.extra[selector::GAUGE_EXTRA_PROJECTED_THRESHOLD_AT],
            projected
        );
        assert_eq!(
            gauge.extra[selector::GAUGE_EXTRA_RATE_LIMITED_UNTIL],
            rate_limited_until
        );
        assert_eq!(gauge.extra[selector::GAUGE_EXTRA_RATE_PER_HOUR], 0.04);
        assert_eq!(gauge.extra[selector::GAUGE_EXTRA_IN_FLIGHT], 2);
        assert_eq!(gauge.extra[selector::GAUGE_EXTRA_HEADROOM]["weekly"], 0.27);
        assert_eq!(
            gauge.extra[selector::GAUGE_EXTRA_PROJECTION_WARNINGS][0],
            "weekly projected to reach threshold before reset"
        );

        let mut snapshot =
            selector::QuotaSnapshot::load(mv_config::load::DispatchQuota::default(), state.path())
                .unwrap();
        snapshot.gauges.insert("claude:seat".to_owned(), gauge);
        assert!(snapshot.rate_limited_until("claude:seat").is_some());
        assert!(snapshot
            .headroom("claude:seat")
            .unwrap()
            .projected_threshold_at
            .is_some());
        assert_eq!(snapshot.effective_cap("claude:seat", None), Some(0));

        // A newer reading with cleared v1 fields removes stale projection/rate-limit keys.
        let newer_obs = mv_core::time::format_seconds_utc(now - time::Duration::minutes(1));
        let cleared_payload = format!(
            r#"{{"version":1,"seat":"claude","state":"available","accounts":2,"with_room":2,"observed_at":"{newer_obs}","projected_threshold_at":null,"rate_limited_until":null,"per_account":[{{"account":"account 1","weekly_used":0.33,"threshold":0.6,"weekly_resets":"{reset}"}}]}}"#
        );
        std::fs::write(claude_seat_usage_path(state.path(), None), cleared_payload).unwrap();
        live.usage(None, false).unwrap();

        let refreshed = read_seat_gauge(
            &live.config.accounts["claude-seat"],
            state.path(),
            &snapshot.gauges,
            now,
        )
        .display
        .expect("refreshed normalized gauge");
        assert!(
            !refreshed
                .extra
                .contains_key(selector::GAUGE_EXTRA_PROJECTED_THRESHOLD_AT)
                && !refreshed
                    .extra
                    .contains_key(selector::GAUGE_EXTRA_RATE_LIMITED_UNTIL),
            "cleared reading must remove stale v1 keys: {:?}",
            refreshed.extra
        );
        let mut snapshot2 =
            selector::QuotaSnapshot::load(mv_config::load::DispatchQuota::default(), state.path())
                .unwrap();
        snapshot2.gauges.insert("claude:seat".to_owned(), refreshed);
        assert!(snapshot2.rate_limited_until("claude:seat").is_none());
        assert!(snapshot2
            .headroom("claude:seat")
            .unwrap()
            .projected_threshold_at
            .is_none());
        assert_eq!(snapshot2.effective_cap("claude:seat", None), None);

        // Per-account fallback: when top-level rate_limited_until is absent,
        // rate-limiting only 1 of 2 open accounts leaves the pool open, while
        // rate-limiting both picks the earliest expiry.
        let later_rl = mv_core::time::format_seconds_utc(now + time::Duration::minutes(40));
        let partial_rl = format!(
            r#"{{"version":1,"seat":"claude","state":"available","accounts":2,"with_room":2,"observed_at":"{newer_obs}","per_account":[{{"account":"account 1","weekly_used":0.30,"threshold":0.6,"weekly_resets":"{reset}","rate_limited_until":"{rate_limited_until}"}},{{"account":"account 2","weekly_used":0.20,"threshold":0.6,"weekly_resets":"{reset}","rate_limited_until":null}}]}}"#
        );
        let parsed_partial = parse_claude_seat_usage(&partial_rl).unwrap();
        assert!(!parsed_partial
            .extra
            .contains_key(selector::GAUGE_EXTRA_RATE_LIMITED_UNTIL));

        let both_rl = format!(
            r#"{{"version":1,"seat":"claude","state":"available","accounts":2,"with_room":2,"observed_at":"{newer_obs}","per_account":[{{"account":"account 1","weekly_used":0.30,"threshold":0.6,"weekly_resets":"{reset}","rate_limited_until":"{later_rl}"}},{{"account":"account 2","weekly_used":0.20,"threshold":0.6,"weekly_resets":"{reset}","rate_limited_until":"{rate_limited_until}"}}]}}"#
        );
        let parsed_both = parse_claude_seat_usage(&both_rl).unwrap();
        assert_eq!(
            parsed_both.extra[selector::GAUGE_EXTRA_RATE_LIMITED_UNTIL],
            rate_limited_until
        );
    }

    /// The bare listing feeds the same reading into DRAINING, and the
    /// sidecar's `observed_at` is the gauge's: a 99%-used reading from
    /// minutes ago drains the seat; the same reading from seven hours ago
    /// is past the six-hour staleness rule and does not.
    #[test]
    fn statusline_observed_at_drives_draining_through_the_staleness_rule() {
        let now = mv_core::time::now_utc();
        let state_of = |observed_at| {
            let state = mv_core::test_support::private_tempdir();
            let home = mv_core::test_support::private_tempdir();
            let live =
                claude_statusline_live_config(state.path(), home.path(), Some(99.0), observed_at);
            let lines = live.list().unwrap();
            lines
                .iter()
                .find(|line| line.starts_with("claude-seat"))
                .cloned()
                .unwrap()
        };
        let fresh = state_of(now - time::Duration::minutes(5));
        assert!(fresh.contains("DRAINING"), "{fresh}");
        let stale = state_of(now - time::Duration::hours(7));
        assert!(!stale.contains("DRAINING"), "{stale}");
        assert!(stale.contains("available"), "{stale}");
    }

    fn statusline_request(
        account: &str,
        uninstall: bool,
        dry_run: bool,
        force: bool,
    ) -> StatusLineRequest<'_> {
        StatusLineRequest {
            account,
            uninstall,
            dry_run,
            force,
        }
    }

    const SEAT_SETTINGS: &str =
        "{\n  \"theme\": \"dark\",\n  \"permissions\": {\n    \"allow\": [\"Bash(ls)\"]\n  }\n}\n";

    /// Card `20261203-b-fb7134`: the install adds only `statusLine`, keeps
    /// every other key byte for byte, and bakes in the pool and the
    /// absolute state dir; the uninstall restores the original bytes.
    #[test]
    fn statusline_install_adds_only_the_key_and_uninstall_restores_the_file() {
        let state = mv_core::test_support::private_tempdir();
        let home = mv_core::test_support::private_tempdir();
        let settings = home.path().join("settings.json");
        std::fs::write(&settings, SEAT_SETTINGS).unwrap();
        let live = claude_statusline_live_config(
            state.path(),
            home.path(),
            None,
            mv_core::time::now_utc(),
        );

        let lines = live
            .statusline(&statusline_request("cs", false, false, false))
            .unwrap();
        assert!(
            lines.iter().any(|line| line == "+  \"statusLine\": {"),
            "{lines:?}"
        );
        assert!(
            lines
                .last()
                .unwrap()
                .contains("installed the usage statusLine"),
            "{lines:?}"
        );
        let text = std::fs::read_to_string(&settings).unwrap();
        assert!(
            text.starts_with("{\n  \"theme\": \"dark\",\n  \"permissions\": {\n    \"allow\": [\"Bash(ls)\"]\n  },\n  \"statusLine\": {\n    \"type\": \"command\",\n"),
            "{text}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["theme"], "dark");
        let command = parsed["statusLine"]["command"].as_str().unwrap();
        assert!(
            command.ends_with(&format!(
                " accounts statusline --emit 'claude:seat' --state-dir '{}'",
                state.path().display()
            )),
            "{command}"
        );

        // Installing again changes nothing.
        let again = live
            .statusline(&statusline_request("claude-seat", false, false, false))
            .unwrap();
        assert!(again[0].contains("nothing to change"), "{again:?}");
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), text);

        live.statusline(&statusline_request("claude-seat", true, false, false))
            .unwrap();
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), SEAT_SETTINGS);
        let none = live
            .statusline(&statusline_request("claude-seat", true, false, false))
            .unwrap();
        assert!(none[0].contains("nothing to remove"), "{none:?}");
    }

    #[test]
    fn statusline_dry_run_prints_a_diff_and_writes_nothing() {
        let state = mv_core::test_support::private_tempdir();
        let home = mv_core::test_support::private_tempdir();
        let live = claude_statusline_live_config(
            state.path(),
            home.path(),
            None,
            mv_core::time::now_utc(),
        );
        let settings = home.path().join("settings.json");

        // No settings.json yet: the diff is a new file, and none appears.
        let lines = live
            .statusline(&statusline_request("claude-seat", false, true, false))
            .unwrap();
        assert_eq!(lines[0], "--- /dev/null");
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("+    \"command\": ")),
            "{lines:?}"
        );
        assert!(lines.last().unwrap().starts_with("dry run:"), "{lines:?}");
        assert!(!settings.exists());

        std::fs::write(&settings, SEAT_SETTINGS).unwrap();
        let lines = live
            .statusline(&statusline_request("claude-seat", false, true, false))
            .unwrap();
        assert_eq!(lines[0], format!("--- {}", settings.display()));
        assert!(
            lines.contains(&"+  \"statusLine\": {".to_owned()),
            "{lines:?}"
        );
        assert!(lines.contains(&"+  },".to_owned()), "{lines:?}");
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), SEAT_SETTINGS);

        // Uninstall's dry run leaves an installed key in place too.
        live.statusline(&statusline_request("claude-seat", false, false, false))
            .unwrap();
        let installed = std::fs::read_to_string(&settings).unwrap();
        let lines = live
            .statusline(&statusline_request("claude-seat", true, true, false))
            .unwrap();
        assert!(
            lines.iter().any(|line| line == "-  \"statusLine\": {"),
            "{lines:?}"
        );
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), installed);
    }

    #[test]
    fn statusline_refuses_a_foreign_status_line_unless_forced() {
        let state = mv_core::test_support::private_tempdir();
        let home = mv_core::test_support::private_tempdir();
        let settings = home.path().join("settings.json");
        let foreign =
            "{\n  \"statusLine\": {\"type\": \"command\", \"command\": \"~/bin/my-line\"},\n  \"theme\": \"dark\"\n}\n";
        std::fs::write(&settings, foreign).unwrap();
        let live = claude_statusline_live_config(
            state.path(),
            home.path(),
            None,
            mv_core::time::now_utc(),
        );

        for uninstall in [false, true] {
            let error = live
                .statusline(&statusline_request("claude-seat", uninstall, false, false))
                .unwrap_err();
            assert!(error.to_string().contains("--force"), "{error}");
            assert_eq!(std::fs::read_to_string(&settings).unwrap(), foreign);
        }

        live.statusline(&statusline_request("claude-seat", false, false, true))
            .unwrap();
        let text = std::fs::read_to_string(&settings).unwrap();
        assert!(!text.contains("my-line"), "{text}");
        assert!(text.ends_with("  },\n  \"theme\": \"dark\"\n}\n"), "{text}");
    }

    #[test]
    fn statusline_install_refuses_a_non_claude_seat_and_an_unknown_one() {
        let state = mv_core::test_support::private_tempdir();
        let home = mv_core::test_support::private_tempdir();
        let live = claude_statusline_live_config(
            state.path(),
            home.path(),
            None,
            mv_core::time::now_utc(),
        );
        let error = live
            .statusline(&statusline_request("codex-seat", false, true, false))
            .unwrap_err();
        assert!(error.to_string().contains("kind = \"claude\""), "{error}");
        assert!(live
            .statusline(&statusline_request("no-such-seat", false, true, false))
            .is_err());
        assert!(!home.path().join("settings.json").exists());
    }

    /// Backlog `20261206-b-696f73`: each `accounts statusline` seat refusal
    /// exits with an exact code and leading text — 3 for a seat selection
    /// or seat config question, 1 for a file the command cannot change —
    /// for install and uninstall alike, writing nothing.
    #[test]
    fn statusline_seat_refusals_carry_their_exact_exit_codes() {
        let state = mv_core::test_support::private_tempdir();
        let home = mv_core::test_support::private_tempdir();
        let settings = home.path().join("settings.json");
        let mut live = claude_statusline_live_config(
            state.path(),
            home.path(),
            None,
            mv_core::time::now_utc(),
        );
        for uninstall in [false, true] {
            let cases = [
                ("no-such-seat", 3, "unknown seat \"no-such-seat\""),
                (
                    "codex-seat",
                    3,
                    "codex-seat is a kind = \"codex\" seat; the usage statusLine is for \
                     kind = \"claude\" seats only",
                ),
            ];
            for (seat, code, prefix) in cases {
                let error = live
                    .statusline(&statusline_request(seat, uninstall, false, false))
                    .unwrap_err();
                assert_eq!(error.code(), code, "{error}");
                assert!(error.to_string().starts_with(prefix), "{error}");
            }
        }

        // A foreign statusLine without --force: the file is refused (1).
        let foreign = "{\n  \"statusLine\": {\"type\": \"command\", \"command\": \"~/bin/x\"}\n}\n";
        std::fs::write(&settings, foreign).unwrap();
        for uninstall in [false, true] {
            let error = live
                .statusline(&statusline_request("cs", uninstall, false, false))
                .unwrap_err();
            assert_eq!(error.code(), 1, "{error}");
            assert!(
                error
                    .to_string()
                    .starts_with(&format!("{}: ", settings.display())),
                "{error}"
            );
        }
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), foreign);

        // `config_dir` names something other than a directory (3).
        let not_a_dir = home.path().join("plain-file");
        std::fs::write(&not_a_dir, "").unwrap();
        live.config
            .accounts
            .get_mut("claude-seat")
            .unwrap()
            .config_dir =
            mv_config::placeholder::MaybePlaceholder::parse(not_a_dir.to_str().unwrap());
        let error = live
            .statusline(&statusline_request("claude-seat", false, false, false))
            .unwrap_err();
        assert_eq!(error.code(), 3, "{error}");
        assert_eq!(
            error.to_string(),
            format!(
                "config error: claude-seat's config_dir {} is not a directory",
                not_a_dir.display()
            )
        );

        // `config_dir` is still a template placeholder (3).
        live.config
            .accounts
            .get_mut("claude-seat")
            .unwrap()
            .config_dir =
            mv_config::placeholder::MaybePlaceholder::parse("<<PLACEHOLDER: config dir>>");
        let error = live
            .statusline(&statusline_request("cs", true, false, false))
            .unwrap_err();
        assert_eq!(error.code(), 3, "{error}");
        assert!(
            error
                .to_string()
                .starts_with("config error: claude-seat's config_dir is still a placeholder"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), foreign);
    }

    /// `LiveConfig::prefer` used to always return `unconfigured()`
    /// (card `20261102-b-2f8d8e`) even with seats configured; this
    /// exercises the real write path through `seatstate::set_prefer`.
    #[test]
    fn live_config_prefer_sets_and_clears_every_configured_seat() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_seat_live_config(dir.path());

        live.prefer(&["scout-1".to_owned()], false).unwrap();
        assert!(seatstate::is_preferred(dir.path(), "scout-1").unwrap());
        assert!(!seatstate::is_preferred(dir.path(), "scout-2").unwrap());
        assert_eq!(selector::load_fleet_prefer(dir.path()), vec!["scout-1"]);

        live.prefer(&["scout-2".to_owned()], false).unwrap();
        assert!(seatstate::is_preferred(dir.path(), "scout-2").unwrap());
        // Setting one seat's preference does not disturb another's —
        // only `--clear` unprefers every seat at once.
        assert!(seatstate::is_preferred(dir.path(), "scout-1").unwrap());
        assert_eq!(selector::load_fleet_prefer(dir.path()), vec!["scout-2"]);

        live.prefer(&[], true).unwrap();
        assert!(!seatstate::is_preferred(dir.path(), "scout-1").unwrap());
        assert!(!seatstate::is_preferred(dir.path(), "scout-2").unwrap());
        assert!(selector::load_fleet_prefer(dir.path()).is_empty());
    }

    #[test]
    fn prefer_replaces_only_same_kind_siblings() {
        let dir = mv_core::test_support::private_tempdir();
        let mut live = two_codex_pools_live_config(dir.path());
        let mut claude = live.config.accounts["codex-a"].clone();
        claude.name = "claude".into();
        claude.kind = "claude".into();
        live.config.accounts.insert(claude.name.clone(), claude);
        live.prefer(&["claude".to_owned()], false).unwrap();
        live.prefer(&["codex-a".to_owned()], false).unwrap();
        live.prefer(&["codex-b".to_owned()], false).unwrap();
        assert!(!seatstate::is_preferred(dir.path(), "codex-a").unwrap());
        assert!(seatstate::is_preferred(dir.path(), "codex-b").unwrap());
        assert!(seatstate::is_preferred(dir.path(), "claude").unwrap());
    }

    #[test]
    fn live_config_prefer_without_a_seat_or_clear_is_refused() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_seat_live_config(dir.path());
        assert!(live.prefer(&[], false).is_err());
    }

    // -- card 20261102-b-70e8c1: open-count, quota, same-vendor, lend-state --

    fn two_codex_pools_live_config(state_dir: &Path) -> LiveConfig {
        let content = r#"
[accounts.codex-a]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:solo"
short = "ca"

[accounts.codex-b]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:other"
short = "cb"
"#;
        let config = crate::commands::load_config_str(content, Path::new("config.toml"))
            .expect("valid fixture");
        LiveConfig {
            config,
            state_dir: state_dir.to_path_buf(),
        }
    }

    #[test]
    fn accounts_lists_damaged_and_directory_admission_stores_as_degraded() {
        let _guard = HerdrEnvGuard::unreachable();
        for filename in ["breaker-state.json", "seat-state.json"] {
            for directory in [false, true] {
                let dir = mv_core::test_support::private_tempdir();
                let root = crate::commands::canonical(dir.path()).unwrap();
                let path = root.join(filename);
                if directory {
                    std::fs::create_dir(&path).unwrap();
                } else {
                    std::fs::write(&path, b"{not json").unwrap();
                }
                let live = two_codex_pools_live_config(&root);
                let lines = live.list().unwrap();
                let note = lines
                    .iter()
                    .find(|line| line.starts_with("degraded:"))
                    .expect("visible degradation");
                assert!(note.contains(&path.display().to_string()), "{lines:?}");
                assert!(note.contains("aside to reset"), "{lines:?}");
                assert_eq!(*note, mv_board::layout::sanitize_field(note));
                assert!(
                    lines
                        .iter()
                        .filter(|line| line.starts_with("codex-"))
                        .all(|line| line.contains("degraded:")),
                    "{lines:?}"
                );
                if directory {
                    assert!(path.is_dir());
                } else {
                    assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
                }
            }
        }
    }

    #[test]
    fn prefer_preserves_ordered_preference_when_seat_state_is_damaged() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let live = two_codex_pools_live_config(&root);
        selector::save_fleet_prefer(&root, &["codex-a".into()]).unwrap();
        let ordered = std::fs::read(selector::fleet_prefer_path(&root)).unwrap();
        let path = mv_state::seatstate_store::store_path(&root);
        std::fs::write(&path, b"{not json").unwrap();
        for clear in [false, true] {
            let error = live.prefer(&["codex-b".into()], clear).unwrap_err();
            assert_eq!(error.code(), 1);
            assert!(error.to_string().contains(&path.display().to_string()));
            assert_eq!(
                std::fs::read(selector::fleet_prefer_path(&root)).unwrap(),
                ordered
            );
            assert_eq!(std::fs::read(&path).unwrap(), b"{not json");
        }
    }

    #[test]
    fn accounts_missing_admission_stores_keep_available_defaults() {
        let _guard = HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let lines = two_codex_pools_live_config(dir.path()).list().unwrap();
        assert!(
            !lines.iter().any(|line| line.contains("degraded:")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("codex-a") && line.contains("available")),
            "{lines:?}"
        );
    }

    #[test]
    fn same_vendor_siblings_on_a_different_pool_get_their_own_line() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        let lines = live.list().unwrap();
        assert!(lines.iter().any(|l| l.starts_with("codex-a ")));
        assert!(lines
            .iter()
            .any(|l| l.contains("↳ same vendor (codex): codex-b on codex:other — available")));
        assert!(lines
            .iter()
            .any(|l| l.contains("↳ same vendor (codex): codex-a on codex:solo — available")));
    }

    /// Card `<this task>` (scout2-gaps.md row #27): the default `accounts`
    /// listing — not just a fresh pure read — must persist the same two
    /// gauge-driven breaker corrections Python's `breaker.read_status(...,
    /// read_only=False)` does, via `AccountSelector`'s listing-wide
    /// `breaker_view`. Before this, `list()` only ever called the pure
    /// `breaker::pool_status`, so a reopened/auto-tripped pool never left a
    /// trace on `breaker-state.json` for anything else that reads the store
    /// directly (`check`, a later listing after the gauge reading itself
    /// goes stale) to see.
    #[test]
    fn bare_accounts_listing_persists_a_gauge_reopened_automatic_fence() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        let now = time::OffsetDateTime::now_utc();
        mv_state::breaker_store::with_locked(dir.path(), |map| {
            map.insert(
                "codex:solo".to_owned(),
                mv_state::breaker_store::BreakerEntry {
                    tripped_at: Some(mv_core::time::format_seconds_utc(
                        now - time::Duration::hours(2),
                    )),
                    reset_at: Some(mv_core::time::format_seconds_utc(
                        now + time::Duration::hours(3),
                    )),
                    vendor: Some("codex".to_owned()),
                    kind: Some("rolling".to_owned()),
                    caller: Some("runner".to_owned()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.insert(
                "codex:solo".to_owned(),
                GaugeEntry {
                    vendor: Some("codex".to_owned()),
                    percent_left: Some(50.0),
                    observed_at: Some(mv_core::time::format_seconds_utc(
                        now - time::Duration::minutes(5),
                    )),
                    ..Default::default()
                },
            );
        })
        .unwrap();

        let lines = live.list().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("codex-a ") && l.contains("available")),
            "a fresh positive gauge reading must reopen the fence for this listing: {lines:?}"
        );

        let stored = mv_state::breaker_store::load(dir.path()).unwrap();
        let entry = &stored["codex:solo"];
        assert_eq!(
            entry.open,
            Some(false),
            "the listing must persist the reopen, not just compute it for this one read"
        );
        assert_eq!(
            entry.close_reason.as_deref(),
            Some("gauge shows window open")
        );
    }

    /// Companion to the test above: `MULTIVERSE_READ_ONLY=1` is the one gate
    /// Python's `cmd_accounts` checks before its listing persists anything
    /// (`accounts` has no `--read-only` flag of its own) — the listing must
    /// still show the reopened state, but must leave the store untouched.
    #[test]
    fn read_only_accounts_listing_computes_but_does_not_persist_the_reopen() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        let now = time::OffsetDateTime::now_utc();
        let original = mv_state::breaker_store::BreakerEntry {
            tripped_at: Some(mv_core::time::format_seconds_utc(
                now - time::Duration::hours(2),
            )),
            reset_at: Some(mv_core::time::format_seconds_utc(
                now + time::Duration::hours(3),
            )),
            vendor: Some("codex".to_owned()),
            kind: Some("rolling".to_owned()),
            caller: Some("runner".to_owned()),
            ..Default::default()
        };
        mv_state::breaker_store::with_locked(dir.path(), |map| {
            map.insert("codex:solo".to_owned(), original.clone());
        })
        .unwrap();
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.insert(
                "codex:solo".to_owned(),
                GaugeEntry {
                    vendor: Some("codex".to_owned()),
                    percent_left: Some(50.0),
                    observed_at: Some(mv_core::time::format_seconds_utc(
                        now - time::Duration::minutes(5),
                    )),
                    ..Default::default()
                },
            );
        })
        .unwrap();

        // Serialized against every other `MULTIVERSE_READ_ONLY` reader in
        // this binary the same way `HerdrEnvGuard` serializes
        // `HERDR_BIN_PATH` — `cargo test`'s default threaded runner shares
        // one process, so an unguarded env var here would race them.
        let _held = crate::commands::worktrees::herdr_env::lock();
        std::env::set_var("MULTIVERSE_READ_ONLY", "1");
        let result = live.list();
        std::env::remove_var("MULTIVERSE_READ_ONLY");
        let lines = result.unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("codex-a ") && l.contains("available")),
            "read-only still computes the live-correct answer for this one read: {lines:?}"
        );

        assert_eq!(
            mv_state::breaker_store::load(dir.path()).unwrap()["codex:solo"],
            original,
            "read-only must leave the store exactly as it found it"
        );
    }

    #[test]
    fn a_recorded_gauge_reading_prints_its_own_quota_line() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.insert(
                "codex:solo".to_owned(),
                GaugeEntry {
                    percent_left: Some(42.0),
                    window_minutes: Some(300),
                    ..Default::default()
                },
            );
        })
        .unwrap();

        let lines = live.list().unwrap();
        assert!(lines
            .iter()
            .any(|l| l.trim_start() == "⛁ quota: 5h: 42% left"));
    }

    /// Card `20261204-b-059b35`: the listing prefix already names the
    /// window, so Grok/Antigravity/Claude must not repeat that same
    /// string after the reset clock. A Claude session + weekly pair is
    /// two lines. A derived `5h`/`weekly` prefix still appends a
    /// genuinely different gauge label.
    #[test]
    fn quota_lines_show_each_window_label_once() {
        assert_eq!(
            quota_lines(&GaugeEntry {
                percent_left: Some(45.0),
                label: Some("weekly limit".into()),
                resets_at: Some("2026-12-06T22:03:00Z".into()),
                ..Default::default()
            }),
            vec!["weekly limit: 45% left · resets 2026-12-06T22:03Z".to_owned()]
        );
        assert_eq!(
            quota_lines(&GaugeEntry {
                percent_left: Some(87.0),
                label: Some("model quota".into()),
                resets_at: Some("2026-12-05T12:00:00Z".into()),
                ..Default::default()
            }),
            vec!["model quota: 87% left · resets 2026-12-05T12:00Z".to_owned()]
        );
        assert_eq!(
            quota_lines(&GaugeEntry {
                percent_left: Some(58.0),
                label: Some("weekly limit".into()),
                resets_at: Some("2026-12-05T09:00:00Z".into()),
                percent_left_secondary: Some(80.0),
                label_secondary: Some("session limit".into()),
                resets_at_secondary: Some("2026-12-03T11:00:00Z".into()),
                ..Default::default()
            }),
            vec![
                "weekly limit: 58% left · resets 2026-12-05T09:00Z".to_owned(),
                "session limit: 80% left · resets 2026-12-03T11:00Z".to_owned(),
            ]
        );
        assert_eq!(
            quota_lines(&GaugeEntry {
                percent_left: Some(42.0),
                window_minutes: Some(300),
                label: Some("session limit".into()),
                ..Default::default()
            }),
            vec!["5h: 42% left · session limit".to_owned()]
        );
        let gateway_label = "pacing: 0/4 seats with room before reset · ~58% weekly left · worst 73% used (44%/60% weekly)";
        assert_eq!(
            quota_lines(&GaugeEntry {
                percent_left: Some(0.0),
                window_minutes: Some(10_080),
                label: Some(gateway_label.into()),
                resets_at: Some("2026-12-12T14:00:00Z".into()),
                ..Default::default()
            }),
            vec![format!(
                "weekly: {gateway_label} · resets 2026-12-12T14:00Z"
            )]
        );
    }

    #[test]
    fn gateway_draining_detail_reads_as_pacing_not_remaining() {
        let now = time::macros::datetime!(2026-12-09 22:00:00 UTC);
        let entry = GaugeEntry {
            percent_left: Some(0.0),
            label: Some(
                "pacing: 0/4 seats with room before reset · ~58% weekly left · worst 73% used (44%/60% weekly)"
                    .into(),
            ),
            observed_at: Some("2026-12-09T21:50:00Z".into()),
            resets_at: Some("2026-12-12T14:00:00Z".into()),
            window_minutes: Some(10_080),
            ..Default::default()
        };
        assert_eq!(
            draining_detail(Some(&entry), 5.0, now, None),
            Some("pacing: 0/4 seats with room before reset (floor 5%)".to_owned())
        );
        let grok = GaugeEntry {
            percent_left: Some(1.0),
            label: Some("weekly limit".into()),
            observed_at: Some("2026-12-09T21:50:00Z".into()),
            resets_at: Some("2026-12-13T22:03:00Z".into()),
            window_minutes: Some(10_080),
            ..Default::default()
        };
        assert_eq!(
            draining_detail(Some(&grok), 10.0, now, None),
            Some("1% left (floor 10%)".to_owned())
        );
    }

    #[test]
    fn banners_age_each_window_independently_for_draining() {
        let dir = mv_core::test_support::private_tempdir();
        let old = time::macros::datetime!(2026-12-04 00:00:00 UTC);
        let now = old + time::Duration::hours(7);
        let reading = mv_engine::usage::ClaudeStatusLineUsage {
            pool: "claude:seat".into(),
            observed_at: mv_core::time::format_seconds_utc(old),
            seven_day: Some(mv_engine::usage::ClaudeRateWindow {
                used_percentage: 20.0,
                resets_at: None,
            }),
            five_hour: Some(mv_engine::usage::ClaudeRateWindow {
                used_percentage: 99.0,
                resets_at: None,
            }),
        };
        limits::record_claude_statusline(dir.path(), "claude:seat", &reading);
        let weekly = limits::read_gauge("You've used 42% of your weekly limit", "claude").unwrap();
        limits::record_gauge(dir.path(), "claude:seat", &weekly, now);
        let gauges = mv_state::gauge::load(dir.path());
        let entry = gauges.get("claude:seat");
        assert_eq!(draining_detail(entry, 10.0, now, None), None);
        assert_eq!(
            draining_detail(entry, 10.0, now, Some(now - time::Duration::hours(1))),
            None,
            "a banner cannot revive a secondary reading from before a manual reset"
        );

        let later = now + time::Duration::hours(7);
        let session =
            limits::read_gauge("You've used 99% of your session limit", "claude").unwrap();
        limits::record_gauge(dir.path(), "claude:seat", &session, later);
        let gauges = mv_state::gauge::load(dir.path());
        let entry = gauges.get("claude:seat");
        assert!(
            entry_is_stale(entry.unwrap(), later),
            "the weekly window stays old"
        );
        assert_eq!(
            draining_detail(entry, 10.0, later, Some(now + time::Duration::hours(1))),
            Some("1% left (floor 10%)".to_owned()),
            "a fresh session still drains when the weekly window predates a manual reset"
        );
    }

    /// Card `20261105-fixer-9d070c`: before this task, `draining_detail`
    /// trusted a gauge's raw percentage with no staleness check at all — a
    /// reading from well before the pool's own window last reset could
    /// still read DRAINING here, long after the vendor itself has moved on
    /// to a fresh window. `limits.gauge_is_stale`'s port fixes this: a
    /// `resets_at` already in the past (relative to `now`) makes the
    /// reading too old to trust.
    #[test]
    fn draining_ignores_a_gauge_whose_own_window_has_already_reset() {
        let dir = mv_core::test_support::private_tempdir();
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.insert(
                "codex:solo".to_owned(),
                GaugeEntry {
                    percent_left: Some(1.0),
                    observed_at: Some("2020-01-01T00:00:00Z".to_owned()),
                    resets_at: Some("2020-01-01T05:00:00Z".to_owned()),
                    window_minutes: Some(300),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let gauges = mv_state::gauge::load(dir.path());
        let entry = gauges.get("codex:solo");

        // Before the gauge's own reset clock: still trusted, still DRAINING.
        let before_reset = time::macros::datetime!(2020-01-01 01:00:00 UTC);
        assert_eq!(
            draining_detail(entry, 10.0, before_reset, None),
            Some("1% left (floor 10%)".to_owned())
        );

        // Past the gauge's own reset clock: too old to trust.
        let after_reset = time::macros::datetime!(2020-01-01 06:00:00 UTC);
        assert_eq!(
            draining_detail(entry, 10.0, after_reset, None),
            None,
            "a reading from before the pool's own reset clock is too old to trust"
        );
    }

    /// Card `20261105-fixer-9d070c`: a gauge observed before a pool's own
    /// manual-reset tombstone is no longer evidence of draining — a human
    /// reset the seat, and `draining_detail` must not immediately report it
    /// DRAINING again off the stale pre-reset reading.
    #[test]
    fn draining_ignores_a_gauge_observed_before_a_manual_reset() {
        let dir = mv_core::test_support::private_tempdir();
        mv_state::breaker_store::with_locked(dir.path(), |map| {
            map.insert(
                "codex:solo".to_owned(),
                mv_state::breaker_store::BreakerEntry {
                    close_reason: Some("manual reset".to_owned()),
                    closed_at: Some("2020-01-02T00:00:00Z".to_owned()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        mv_state::gauge::with_locked(dir.path(), |map| {
            map.insert(
                "codex:solo".to_owned(),
                GaugeEntry {
                    percent_left: Some(1.0),
                    observed_at: Some("2020-01-01T00:00:00Z".to_owned()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let gauges = mv_state::gauge::load(dir.path());
        let reset_at = manual_reset_at(dir.path(), "codex:solo").unwrap();
        assert!(reset_at.is_some());

        let now = time::macros::datetime!(2020-01-02 01:00:00 UTC);
        let detail = draining_detail(gauges.get("codex:solo"), 10.0, now, reset_at);
        assert_eq!(
            detail, None,
            "a reading from before the pool's own manual reset is not evidence of draining"
        );
    }

    #[test]
    fn a_capped_seat_shows_herdr_unreachable_when_no_fake_binary_answers() {
        let _guard = HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        seatstate::set_cap(dir.path(), "codex-a", Some(2)).unwrap();

        let lines = live.list().unwrap();
        assert!(lines
            .iter()
            .any(|l| l.trim_start() == "⛁ open: unknown (cap: 2; Herdr unreachable: spawn error)"));
    }

    /// Card `20261105-fixer-9d070c`: before this task, `account_state` had
    /// no open-agent-cap reading at all — a capped seat whose live count
    /// was actually at or above its cap still read `"available"` in the
    /// STATE column, the exact `AccountSelector._availability` check 5
    /// this task ports. `live_open_count` is passed in already resolved
    /// (the same value the caller also uses for the adjacent "⛁ open:
    /// N/cap" line) rather than `account_state` reading Herdr itself — see
    /// its own doc comment for why a second independent read was rejected.
    #[test]
    fn account_state_reads_at_cap_from_a_live_open_count_at_or_above_the_cap() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        seatstate::set_cap(dir.path(), "codex-a", Some(1)).unwrap();

        let gauges = mv_state::gauge::load(dir.path());
        let state = account_state(
            &live.config,
            dir.path(),
            &gauges,
            &live.config.accounts["codex-a"],
            Some(1),
            &selector::HttpLocalLivenessProbe,
        );
        assert_eq!(state, "at cap: 1/1 open agents");
    }

    /// The Herdr-unreachable twin of the test above: the STATE column
    /// itself (not just the supplementary "⛁ open:" line) must read
    /// unknown rather than claiming the capped seat is full.
    #[test]
    fn account_state_reads_unknown_when_herdr_is_unreachable() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        seatstate::set_cap(dir.path(), "codex-a", Some(2)).unwrap();

        let gauges = mv_state::gauge::load(dir.path());
        let state = account_state(
            &live.config,
            dir.path(),
            &gauges,
            &live.config.accounts["codex-a"],
            None,
            &selector::HttpLocalLivenessProbe,
        );
        assert_eq!(state, "open: unknown (Herdr unreachable)");
    }

    /// A scripted [`selector::LocalLivenessProbe`] — card `20261106-b-255666`
    /// tests never make a real GET.
    struct FakeLocalProbe(Result<(), String>);

    impl selector::LocalLivenessProbe for FakeLocalProbe {
        fn probe(&self, _account_name: &str, _url: &str) -> Result<(), String> {
            self.0.clone()
        }
    }

    fn local_seat_live_config(state_dir: &Path) -> LiveConfig {
        let content = r#"
[accounts.ollama-win]
kind = "local"
vendor = "local"
config_dir_var = "LOCAL_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "local:ollama-win"
short = "ow"
health_url = "http://192.0.2.1:1234/v1/models"
"#;
        let config = crate::commands::load_config_str(content, Path::new("config.toml"))
            .expect("valid fixture");
        LiveConfig {
            config,
            state_dir: state_dir.to_path_buf(),
        }
    }

    /// Card `20261106-b-255666`: before this task `account_state` never
    /// probed a `vendor = "local"` seat at all (see its own doc comment,
    /// pre-fix) — a dead local seat still read `"available"`. The reason
    /// string is returned verbatim, matching `_account_state` returning
    /// `_availability`'s own `why_not` unchanged for a non-breaker,
    /// non-capacity `SkipCause.UNAVAILABLE`.
    #[test]
    fn account_state_reports_a_dead_local_seat_s_own_probe_reason() {
        let dir = mv_core::test_support::private_tempdir();
        let live = local_seat_live_config(dir.path());
        let gauges = mv_state::gauge::load(dir.path());
        let probe = FakeLocalProbe(Err(
            "local seat health check failed at http://192.0.2.1:1234/v1/models (timed out)"
                .to_string(),
        ));
        let state = account_state(
            &live.config,
            dir.path(),
            &gauges,
            &live.config.accounts["ollama-win"],
            None,
            &probe,
        );
        assert_eq!(
            state,
            "local seat health check failed at http://192.0.2.1:1234/v1/models (timed out)"
        );
    }

    #[test]
    fn account_state_reads_available_for_a_live_local_seat() {
        let dir = mv_core::test_support::private_tempdir();
        let live = local_seat_live_config(dir.path());
        let gauges = mv_state::gauge::load(dir.path());
        let probe = FakeLocalProbe(Ok(()));
        let state = account_state(
            &live.config,
            dir.path(),
            &gauges,
            &live.config.accounts["ollama-win"],
            None,
            &probe,
        );
        assert_eq!(state, "available");
    }

    #[cfg(unix)]
    fn with_routed_agents(
        mut live: LiveConfig,
        root: &Path,
        agents: &[(&str, &str)],
    ) -> LiveConfig {
        let config = crate::commands::load_config_str(
            &format!("[projects.fixture]\npath = '{}'\n", root.display()),
            &root.join("config.toml"),
        )
        .unwrap();
        live.config.projects = config.projects;
        std::fs::create_dir_all(root.join(".multiverse")).unwrap();
        let log: String = agents.iter().enumerate().map(|(i, (account, agent))| {
            format!("2020-01-01T00:00:00+00:00\tevent=dispatch\ttask=20261218-builder-{i:06x}\trole=builder\taccount={account}\tagent={agent}\n")
        }).collect();
        std::fs::write(root.join(".multiverse/routing.log"), log).unwrap();
        live
    }

    /// Card `20261105-fixer-9d070c`: `LiveConfig::list` resolves a capped
    /// seat's live open count once and threads it into both `account_state`
    /// (the STATE column's own at-cap check) and the adjacent "⛁ open:
    /// N/cap" line — never twice. A capped seat appearing in the listing
    /// must cost exactly one `agent list` call, the same single round trip
    /// Python's own cached `AccountSelector._open_counts()` makes per
    /// listing; two would desync this surface's own Herdr traffic (and any
    /// conformance scenario scripting a fixed reply) from Python's.
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn listing_a_capped_seat_calls_herdr_agent_list_exactly_once() {
        let marker = tempfile::NamedTempFile::new().unwrap();
        // `.into_temp_path()` closes the `tempfile()` handle immediately:
        // an open write fd on the script (Linux only; not a race) makes
        // the later `execve` fail with `ETXTBSY` ("text file busy").
        let script = tempfile::Builder::new()
            .prefix("mv-cli-fake-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nprintf '%s' '{{\"result\": {{\"agents\": [{{\"pane_id\": \"w1:p1\", \"agent_status\": \"working\", \"name\": \"mv-fixer-1-sc\"}}]}}}}'\n",
                marker.path().display()
            ),
        )
        .unwrap();
        chmod_script(&script);
        let _guard = HerdrEnvGuard::set(&script);

        let dir = mv_core::test_support::private_tempdir();
        // Two different-vendor seats (`two_seat_live_config`), never each
        // other's "same vendor" sibling — the one capped seat's own live
        // count is resolved exactly once per listing.
        let live = with_routed_agents(
            two_seat_live_config(dir.path()),
            dir.path(),
            &[("scout-1", "mv-fixer-1-sc")],
        );
        seatstate::set_cap(dir.path(), "scout-1", Some(1)).unwrap();

        let lines = live.list().unwrap();
        assert!(lines
            .iter()
            .any(|l| l.starts_with("scout-1") && l.contains("at cap: 1/1")));
        assert!(lines.iter().any(|l| l.trim_start() == "⛁ open: 1/1"));

        let log = std::fs::read_to_string(marker.path()).unwrap();
        assert_eq!(
            log.lines().filter(|l| *l == "agent list").count(),
            1,
            "exactly one `agent list` call for one capped seat: {log:?}"
        );
    }

    #[cfg(unix)]
    fn four_codex_pools_live_config(state_dir: &Path) -> LiveConfig {
        let content = r#"
[accounts.codex-1]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:p1"
short = "c1"

[accounts.codex-2]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:p2"
short = "c2"

[accounts.codex-3]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:p3"
short = "c3"

[accounts.codex-4]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:p4"
short = "c4"
"#;
        let config = crate::commands::load_config_str(content, Path::new("config.toml"))
            .expect("valid fixture");
        LiveConfig {
            config,
            state_dir: state_dir.to_path_buf(),
        }
    }

    /// Backlog `20261206-b-210f69`: four capped same-vendor seats on distinct
    /// pools (each printing 3 sibling rows) previously cost 4 + 4*3 = 16
    /// `herdr agent list` calls. One shared fetch per `accounts` run must
    /// produce the exact same main and sibling rows in a single `agent list`
    /// call.
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn listing_four_capped_same_vendor_seats_calls_herdr_agent_list_once() {
        let marker = tempfile::NamedTempFile::new().unwrap();
        let script = tempfile::Builder::new()
            .prefix("mv-cli-fake-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{}'\n\
                 printf '%s' '{{\"result\": {{\"agents\": [\
                   {{\"pane_id\": \"w1:p1\", \"agent_status\": \"working\", \"name\": \"mv-builder-1-c1\"}},\
                   {{\"pane_id\": \"w1:p2\", \"agent_status\": \"working\", \"name\": \"mv-builder-1-c2\"}},\
                   {{\"pane_id\": \"w1:p3\", \"agent_status\": \"working\", \"name\": \"mv-builder-1-c3\"}},\
                   {{\"pane_id\": \"w1:p4\", \"agent_status\": \"blocked\", \"name\": \"mv-scout-2-c3\"}}\
                 ]}}}}'\n",
                marker.path().display()
            ),
        )
        .unwrap();
        chmod_script(&script);
        let _guard = HerdrEnvGuard::set(&script);

        let dir = mv_core::test_support::private_tempdir();
        let live = with_routed_agents(
            four_codex_pools_live_config(dir.path()),
            dir.path(),
            &[
                ("codex-1", "mv-builder-1-c1"),
                ("codex-2", "mv-builder-1-c2"),
                ("codex-3", "mv-builder-1-c3"),
                ("codex-3", "mv-scout-2-c3"),
            ],
        );
        seatstate::set_cap(dir.path(), "codex-1", Some(1)).unwrap();
        seatstate::set_cap(dir.path(), "codex-2", Some(2)).unwrap();
        seatstate::set_cap(dir.path(), "codex-3", Some(2)).unwrap();
        seatstate::set_cap(dir.path(), "codex-4", Some(1)).unwrap();

        let lines = live.list().unwrap();
        let expected = vec![
            format!(
                "{:<18} {:<16} {:<12} CONFIG DIR",
                "ACCOUNT", "POOL", "STATE"
            ),
            format!(
                "{:<18} {:<16} {:<12} CODEX_HOME=<<PLACEHOLDER: path>>  ← placeholder",
                "codex-1", "codex:p1", "at cap: 1/1 open agents"
            ),
            format!("{:<18} ⛁ open: 1/1", ""),
            format!(
                "{:<18} ↳ same vendor (codex): codex-2 on codex:p2 — available",
                ""
            ),
            format!(
                "{:<18} ↳ same vendor (codex): codex-3 on codex:p3 — at cap: 2/2 open agents",
                ""
            ),
            format!(
                "{:<18} ↳ same vendor (codex): codex-4 on codex:p4 — available",
                ""
            ),
            format!(
                "{:<18} {:<16} {:<12} CODEX_HOME=<<PLACEHOLDER: path>>  ← placeholder",
                "codex-2", "codex:p2", "available"
            ),
            format!("{:<18} ⛁ open: 1/2", ""),
            format!(
                "{:<18} ↳ same vendor (codex): codex-1 on codex:p1 — at cap: 1/1 open agents",
                ""
            ),
            format!(
                "{:<18} ↳ same vendor (codex): codex-3 on codex:p3 — at cap: 2/2 open agents",
                ""
            ),
            format!(
                "{:<18} ↳ same vendor (codex): codex-4 on codex:p4 — available",
                ""
            ),
            format!(
                "{:<18} {:<16} {:<12} CODEX_HOME=<<PLACEHOLDER: path>>  ← placeholder",
                "codex-3", "codex:p3", "at cap: 2/2 open agents"
            ),
            format!("{:<18} ⛁ open: 2/2", ""),
            format!(
                "{:<18} ↳ same vendor (codex): codex-1 on codex:p1 — at cap: 1/1 open agents",
                ""
            ),
            format!(
                "{:<18} ↳ same vendor (codex): codex-2 on codex:p2 — available",
                ""
            ),
            format!(
                "{:<18} ↳ same vendor (codex): codex-4 on codex:p4 — available",
                ""
            ),
            format!(
                "{:<18} {:<16} {:<12} CODEX_HOME=<<PLACEHOLDER: path>>  ← placeholder",
                "codex-4", "codex:p4", "available"
            ),
            format!("{:<18} ⛁ open: 0/1", ""),
            format!(
                "{:<18} ↳ same vendor (codex): codex-1 on codex:p1 — at cap: 1/1 open agents",
                ""
            ),
            format!(
                "{:<18} ↳ same vendor (codex): codex-2 on codex:p2 — available",
                ""
            ),
            format!(
                "{:<18} ↳ same vendor (codex): codex-3 on codex:p3 — at cap: 2/2 open agents",
                ""
            ),
        ];
        assert_eq!(lines, expected);

        let log = std::fs::read_to_string(marker.path()).unwrap();
        assert_eq!(
            log.lines().filter(|l| *l == "agent list").count(),
            1,
            "4 capped same-vendor seats must share one `agent list` call: {log:?}"
        );
    }

    /// Backlog `20261206-b-210f69`: when Herdr is unreachable, `accounts`
    /// still makes only one `agent list` attempt across all capped same-vendor
    /// seats and reports every main and sibling count as unknown — never 0.
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn listing_four_capped_same_vendor_seats_with_unreachable_herdr_shows_unknown_once() {
        let fake_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join("target/fake-herdr/accounts");
        std::fs::create_dir_all(&fake_root).unwrap();
        let fixture = tempfile::tempdir_in(fake_root).unwrap();
        let marker = tempfile::NamedTempFile::new_in(fixture.path()).unwrap();
        let script = tempfile::Builder::new()
            .prefix("mv-cli-fake-herdr-fail-")
            .suffix(".sh")
            .tempfile_in(fixture.path())
            .unwrap()
            .into_temp_path();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{}'\n\
                 echo 'herdr: socket unavailable' >&2\n\
                 exit 1\n",
                marker.path().display()
            ),
        )
        .unwrap();
        chmod_script(&script);
        let _guard = HerdrEnvGuard::set(&script);

        let dir = mv_core::test_support::private_tempdir();
        let live = four_codex_pools_live_config(dir.path());
        seatstate::set_cap(dir.path(), "codex-1", Some(1)).unwrap();
        seatstate::set_cap(dir.path(), "codex-2", Some(2)).unwrap();
        seatstate::set_cap(dir.path(), "codex-3", Some(2)).unwrap();
        seatstate::set_cap(dir.path(), "codex-4", Some(1)).unwrap();

        let lines = live.list().unwrap();
        for (seat, pool, cap) in [
            ("codex-1", "codex:p1", 1),
            ("codex-2", "codex:p2", 2),
            ("codex-3", "codex:p3", 2),
            ("codex-4", "codex:p4", 1),
        ] {
            assert!(
                lines.iter().any(|l| l.starts_with(seat)
                    && l.contains(pool)
                    && l.contains("open: unknown (Herdr unreachable: non-zero exit: herdr: socket unavailable)")),
                "main row for {seat} must report unknown: {lines:#?}"
            );
            assert!(
                lines.iter().any(|l| l.trim_start()
                    == format!("⛁ open: unknown (cap: {cap}; Herdr unreachable: non-zero exit: herdr: socket unavailable)")),
                "open line for {seat} must report unknown with cap {cap}: {lines:#?}"
            );
        }
        assert_eq!(
            lines
                .iter()
                .filter(|l| {
                    l.contains("↳ same vendor (codex):")
                        && l.ends_with("— open: unknown (Herdr unreachable: non-zero exit: herdr: socket unavailable)")
                })
                .count(),
            12,
            "all 12 sibling rows must report unknown: {lines:#?}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| l.contains("0/") || l.contains("at cap")),
            "unreachable Herdr must never fabricate 0 or at-cap counts: {lines:#?}"
        );

        let log = std::fs::read_to_string(marker.path()).unwrap();
        assert_eq!(
            log.lines().filter(|l| *l == "agent list").count(),
            2,
            "unreachable Herdr is retried once (two attempts) across 4 capped same-vendor seats: {log:?}"
        );
    }

    #[cfg(unix)]
    fn counting_fake_herdr(dir: &Path, first_body: &str, later_body: &str) -> PathBuf {
        let counter = dir.join("agent-list-count");
        let script = dir.join("fake-herdr.sh");
        std::fs::write(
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
        )
        .unwrap();
        chmod_script(&script);
        script
    }

    /// Card `20261209-b-648fa2`: one transient non-zero `agent list` is
    /// retried; the listing then shows the live count, not unknown.
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn listing_recovers_counts_after_one_failed_agent_list() {
        let dir = mv_core::test_support::private_tempdir();
        let script = counting_fake_herdr(
            dir.path(),
            "exit 1",
            r#"printf '%s' '{"result":{"agents":[{"pane_id":"w1:p1","agent_status":"working","name":"mv-builder-1-ca"}]}}'"#,
        );
        let _guard = HerdrEnvGuard::set(&script);
        let live = with_routed_agents(
            two_codex_pools_live_config(dir.path()),
            dir.path(),
            &[("codex-a", "mv-builder-1-ca")],
        );
        seatstate::set_cap(dir.path(), "codex-a", Some(2)).unwrap();

        let lines = live.list().unwrap();
        assert!(
            lines.iter().any(|l| l.trim_start() == "⛁ open: 1/2"),
            "retry success must show the live count: {lines:#?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("Herdr unreachable")),
            "retry success must not name a listing failure: {lines:#?}"
        );
        let calls: u32 = std::fs::read_to_string(dir.path().join("agent-list-count"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(calls, 2);
    }

    /// Card `20261209-b-648fa2`: both attempts failing names the last
    /// kind on the unknown line.
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn listing_names_nonzero_exit_when_both_agent_list_attempts_fail() {
        let dir = mv_core::test_support::private_tempdir();
        let script = counting_fake_herdr(dir.path(), "exit 1", "exit 1");
        let _guard = HerdrEnvGuard::set(&script);
        let live = two_codex_pools_live_config(dir.path());
        seatstate::set_cap(dir.path(), "codex-a", Some(2)).unwrap();

        let lines = live.list().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.trim_start()
                    == "⛁ open: unknown (cap: 2; Herdr unreachable: non-zero exit)"),
            "both failures must name the kind: {lines:#?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("open: unknown (Herdr unreachable: non-zero exit)")),
            "STATE column must name the kind: {lines:#?}"
        );
    }

    /// Backlog `20261207-b-476076`: each main row resolves its STATE from
    /// `seat_gauges.get(&account.name)` and each same-vendor sibling row from
    /// `seat_gauges.get(&sibling.name)`. Two capped seats of one vendor with
    /// different stored gauges — one draining, one healthy — must each show
    /// their own seat's state on both their main row and the other seat's
    /// sibling row, whichever seat sorts first. Reading the main account's
    /// gauge for a sibling row would print the wrong state here.
    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn capped_same_vendor_main_and_sibling_rows_show_their_own_gauge_state() {
        let script = tempfile::Builder::new()
            .prefix("mv-cli-fake-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             printf '%s' '{\"result\": {\"agents\": [\
               {\"pane_id\": \"w1:p1\", \"agent_status\": \"working\", \"name\": \"mv-builder-1-c1\"},\
               {\"pane_id\": \"w1:p2\", \"agent_status\": \"working\", \"name\": \"mv-builder-1-c2\"}\
             ]}}'\n",
        )
        .unwrap();
        chmod_script(&script);
        let _guard = HerdrEnvGuard::set(&script);

        let content = r#"
dispatch_min_quota_percent = 10

[accounts.codex-1]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:p1"
short = "c1"

[accounts.codex-2]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:p2"
short = "c2"
"#;
        let observed_at = mv_core::time::format_seconds_utc(
            mv_core::time::now_utc() - time::Duration::minutes(5),
        );
        let draining = "DRAINING — 1% left (floor 10%)";
        // Each name order: the draining seat sorts first, then second.
        for (draining_pool, healthy_pool) in [("codex:p1", "codex:p2"), ("codex:p2", "codex:p1")] {
            let dir = mv_core::test_support::private_tempdir();
            let live = LiveConfig {
                config: crate::commands::load_config_str(content, Path::new("config.toml"))
                    .expect("valid fixture"),
                state_dir: dir.path().to_path_buf(),
            };
            seatstate::set_cap(dir.path(), "codex-1", Some(2)).unwrap();
            seatstate::set_cap(dir.path(), "codex-2", Some(2)).unwrap();
            mv_state::gauge::with_locked(dir.path(), |map| {
                for (pool, percent_left) in [(draining_pool, 1.0), (healthy_pool, 90.0)] {
                    map.insert(
                        pool.to_owned(),
                        GaugeEntry {
                            percent_left: Some(percent_left),
                            observed_at: Some(observed_at.clone()),
                            ..Default::default()
                        },
                    );
                }
            })
            .unwrap();

            let state_of = |pool: &str| {
                if pool == draining_pool {
                    draining
                } else {
                    "available"
                }
            };
            let lines = live.list().unwrap();
            for (seat, pool, other_seat, other_pool) in [
                ("codex-1", "codex:p1", "codex-2", "codex:p2"),
                ("codex-2", "codex:p2", "codex-1", "codex:p1"),
            ] {
                let main = format!(
                    "{:<18} {:<16} {:<12} CODEX_HOME=<<PLACEHOLDER: path>>  ← placeholder",
                    seat,
                    pool,
                    state_of(pool)
                );
                assert!(
                    lines.contains(&main),
                    "main row for {seat} must show its own gauge state ({draining_pool} draining): {lines:#?}"
                );
                let sibling = format!(
                    "{:<18} ↳ same vendor (codex): {other_seat} on {other_pool} — {}",
                    "",
                    state_of(other_pool)
                );
                assert!(
                    lines.contains(&sibling),
                    "sibling row for {other_seat} under {seat} must show {other_seat}'s own gauge state ({draining_pool} draining): {lines:#?}"
                );
            }
        }
    }

    #[test]
    fn a_seat_with_lend_off_reads_lent_off_not_unavailable() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        seatstate::set_lend(dir.path(), "codex-a", false).unwrap();

        let lines = live.list().unwrap();
        assert!(lines.iter().any(|l| l.starts_with("codex-a")
            && l.contains("lent off — not in chains right now (`accounts lend` to change it)")));
    }

    // -- cards 20261103-b-cad0bc / 20261103-b-09f3fc: trip/reset stdout --

    #[test]
    fn listing_after_a_weekly_trip_uses_python_comma_resets_form() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        live.trip("codex:solo", Some("weekly"), None).unwrap();
        let lines = live.list().unwrap();
        let line = lines
            .iter()
            .find(|l| l.starts_with("codex-a "))
            .expect("codex-a row");
        assert!(
            line.contains("FENCED (manual) — breaker open for pool 'codex:solo', resets ")
                && line.contains("; kind=weekly, vendor=codex, tripped by cmd_accounts"),
            "{line}"
        );
        assert!(!line.contains("resets at "), "{line}");
    }

    #[test]
    fn trip_prints_weekly_reset_time_and_manual_fence_warning() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        let lines = live.trip("codex:solo", Some("weekly"), None).unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].starts_with("tripped codex:solo: resets "),
            "{lines:?}"
        );
        assert!(
            lines[1].contains("MANUAL fence") && lines[1].contains("accounts reset codex:solo"),
            "{lines:?}"
        );
    }

    #[test]
    fn trip_budget_prints_no_automatic_reset() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        let lines = live.trip("codex:solo", Some("budget"), None).unwrap();
        assert_eq!(
            lines[0],
            "tripped codex:solo: no automatic reset (kind=budget) — a \
             human has to resolve this and run `accounts reset`"
        );
        assert!(lines[1].contains("MANUAL fence"), "{lines:?}");
    }

    #[test]
    fn trip_until_with_weekly_announces_the_override() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        let lines = live
            .trip("codex:solo", Some("weekly"), Some("2030-01-01T00:00:00Z"))
            .unwrap();
        assert_eq!(
            lines[0],
            "--until 2030-01-01T00:00:00Z overrides --kind weekly's cooldown; \
             the explicit time was used."
        );
        assert!(
            lines[1].starts_with("tripped codex:solo: resets 2030-01-01T00:00:00"),
            "{lines:?}"
        );
    }

    #[test]
    fn reset_reports_nothing_to_close_on_an_untripped_pool() {
        let _guard = HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        let lines = live.reset("codex:solo").unwrap();
        assert_eq!(
            lines,
            vec!["reset codex:solo: nothing to close (no open breaker).".to_owned()]
        );
    }

    #[test]
    fn reset_reports_closing_an_open_breaker() {
        let _guard = HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        live.trip("codex:solo", Some("weekly"), None).unwrap();
        let lines = live.reset("codex:solo").unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("reset codex:solo: closed an open breaker (was resetting at ")
                && lines[0].ends_with(")."),
            "{lines:?}"
        );
    }

    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn reset_calls_herdr_agent_list_fail_open() {
        let marker = tempfile::NamedTempFile::new().unwrap();
        // `.into_temp_path()` closes the `tempfile()` handle immediately:
        // an open write fd on the script (Linux only; not a race) makes
        // the later `execve` fail with `ETXTBSY` ("text file busy").
        let script = tempfile::Builder::new()
            .prefix("mv-cli-fake-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nexit 99\n",
                marker.path().display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let _guard = HerdrEnvGuard::set(&script);

        let dir = mv_core::test_support::private_tempdir();
        let live = two_codex_pools_live_config(dir.path());
        live.reset("codex:solo").unwrap();

        let log = std::fs::read_to_string(marker.path()).unwrap();
        assert!(
            log.contains("agent list"),
            "reset must fail-open through herdr agent list: {log:?}"
        );
    }

    #[cfg(unix)]
    fn chmod_script(path: &Path) {
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(unix)]
    fn fake_herdr_list_and_read(agent_status: &str, banner: &str) -> tempfile::TempPath {
        // `.into_temp_path()` closes the `tempfile()` handle immediately:
        // an open write fd on the script (Linux only; not a race) makes
        // the later `execve` fail with `ETXTBSY` ("text file busy").
        let script = tempfile::Builder::new()
            .prefix("mv-cli-fake-herdr-")
            .suffix(".sh")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 case \" $* \" in\n\
                   *\" agent list \"*)\n\
                     printf '%s\\n' '{{\"id\":\"cli:agent:list\",\"result\":{{\"type\":\"agent_list\",\"agents\":[{{\"name\":\"demo-fix-cl\",\"pane_id\":\"w1:p1\",\"agent_status\":\"{agent_status}\"}}]}}}}'\n\
                     exit 0\n\
                     ;;\n\
                   *\" agent read \"*)\n\
                     printf '%s' '{banner}'\n\
                     exit 0\n\
                     ;;\n\
                 esac\n\
                 exit 1\n"
            ),
        )
        .unwrap();
        chmod_script(&script);
        script
    }

    fn project_with_parked_task(state_dir: &Path, project: &Path) -> LiveConfig {
        std::fs::create_dir_all(project.join(".multiverse")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            "2026-09-07T06:04:23+00:00\tevent=dispatch\ttask=t1\tproject=sandbox\t\
             role=fixer\taccount=codex-a\tpool=codex:solo\toutcome=chain-primary\t\
             reason=r\tagent=demo-fix-cl\n\
             2026-09-07T06:04:30+00:00\tevent=started\ttask=t1\tpane=w1:p1\n",
        )
        .unwrap();
        let content = format!(
            r#"
[accounts.codex-a]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "codex:solo"

[projects.sandbox]
path = {:?}
"#,
            project.to_str().unwrap()
        );
        let config = crate::commands::load_config_str(&content, Path::new("config.toml"))
            .expect("valid fixture");
        LiveConfig {
            config,
            state_dir: state_dir.to_path_buf(),
        }
    }

    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn reset_snapshots_a_parked_pane_and_prints_the_exemption_line() {
        let script = fake_herdr_list_and_read("idle", "Your workspace is out of credits");
        let _guard = HerdrEnvGuard::set(&script);
        let state_dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let live = project_with_parked_task(state_dir.path(), project.path());
        live.trip("codex:solo", Some("budget"), None).unwrap();

        let lines = live.reset("codex:solo").unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l
                    .starts_with("reset codex:solo: closed an open breaker (was resetting at ")),
            "{lines:?}"
        );
        assert_eq!(
            lines.last().map(String::as_str),
            Some(
                "reset codex:solo: 1 still-stranded pane(s) exempted from \
                 re-tripping until they show new text: sandbox:w1:p1."
            )
        );

        let memory = std::fs::read_to_string(
            project
                .path()
                .join(".multiverse")
                .join(nudge_memory::STRANDED_TRIP_MEMORY_FILENAME),
        )
        .unwrap();
        assert!(memory.contains("w1:p1"), "{memory}");
        assert!(
            memory.contains(&nudge_memory::fingerprint(
                "Your workspace is out of credits"
            )),
            "{memory}"
        );
    }

    #[test]
    fn reset_refuses_unreadable_history_and_preserves_breaker_and_memory() {
        let _guard = HerdrEnvGuard::unreachable();
        let state = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(project.path()).unwrap();
        let live = project_with_parked_task(state.path(), &root);
        live.trip("codex:solo", Some("budget"), None).unwrap();
        let log = root.join(".multiverse").join("routing.log");
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        let error = live.reset("codex:solo").unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(
            error.to_string().contains(&log.display().to_string()),
            "{error}"
        );
        assert!(
            breaker::pool_status(state.path(), "codex:solo")
                .unwrap()
                .open
        );
        assert!(!root
            .join(".multiverse")
            .join(nudge_memory::STRANDED_TRIP_MEMORY_FILENAME)
            .exists());
    }

    // Unix only: the fake Herdr is a shell script.
    #[cfg(unix)]
    #[test]
    fn reset_does_not_snapshot_a_working_pane() {
        let script = fake_herdr_list_and_read("working", "still computing");
        let _guard = HerdrEnvGuard::set(&script);
        let state_dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let live = project_with_parked_task(state_dir.path(), project.path());

        let lines = live.reset("codex:solo").unwrap();
        assert!(
            lines.iter().all(|l| !l.contains("still-stranded pane")),
            "{lines:?}"
        );
        assert!(!project
            .path()
            .join(".multiverse")
            .join(nudge_memory::STRANDED_TRIP_MEMORY_FILENAME)
            .exists());
    }

    /// One account on `pool`, with a real (non-placeholder) project path —
    /// evidence lives under `project/.multiverse/evidence`, so the listing
    /// needs a resolvable project root to find it at all.
    fn live_config_with_project(state_dir: &Path, project: &Path, pool: &str) -> LiveConfig {
        let content = format!(
            r#"
[accounts.seat-a]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: path>>"
pool = "{pool}"

[projects.sandbox]
path = {:?}
"#,
            project.to_str().unwrap()
        );
        let config = crate::commands::load_config_str(&content, Path::new("config.toml"))
            .expect("valid fixture");
        LiveConfig {
            config,
            state_dir: state_dir.to_path_buf(),
        }
    }

    /// Card `20261118-b-75220a` step 1: zero evidence must leave the
    /// listing's output exactly as it already reads (conformance pins it).
    #[test]
    fn list_prints_no_evidence_line_with_zero_evidence_files() {
        let state_dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let live = live_config_with_project(state_dir.path(), project.path(), "codex:solo");

        let lines = live.list().unwrap();
        assert!(!lines.iter().any(|l| l.contains("sweep escalation")));
    }

    #[test]
    fn list_surfaces_recent_sweep_escalation_evidence_for_the_matching_pool_only() {
        let state_dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let live = live_config_with_project(state_dir.path(), project.path(), "codex:solo");
        let now = mv_core::time::now_utc();
        let latest = breaker::write_evidence(
            project.path(),
            "codex:solo",
            "task",
            now - time::Duration::hours(2),
            "first",
        )
        .unwrap();
        breaker::write_evidence(
            project.path(),
            "codex:solo",
            "task",
            now - time::Duration::days(1),
            "second",
        )
        .unwrap();
        // A different pool's own evidence must not show up under this
        // account, and must not count toward its total.
        breaker::write_evidence(
            project.path(),
            "codex:other",
            "task",
            now - time::Duration::hours(1),
            "unrelated pool",
        )
        .unwrap();

        let lines = live.list().unwrap();
        let warn = lines
            .iter()
            .find(|l| l.contains("sweep escalation"))
            .unwrap_or_else(|| panic!("no evidence line in {lines:?}"));
        assert!(warn.contains("2 sweep escalation(s) since"), "{warn}");
        assert!(warn.contains(&latest.display().to_string()), "{warn}");
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.contains("sweep escalation"))
                .count(),
            1,
            "{lines:?}"
        );
    }

    /// Only evidence from the last 7 days counts (`breaker::
    /// EVIDENCE_WINDOW`) — an 8-day-old file must not surface at all.
    #[test]
    fn list_does_not_count_evidence_older_than_the_evidence_window() {
        let state_dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let live = live_config_with_project(state_dir.path(), project.path(), "codex:solo");
        let now = mv_core::time::now_utc();
        breaker::write_evidence(
            project.path(),
            "codex:solo",
            "task",
            now - time::Duration::days(8),
            "stale",
        )
        .unwrap();

        let lines = live.list().unwrap();
        assert!(
            !lines.iter().any(|l| l.contains("sweep escalation")),
            "{lines:?}"
        );
    }

    #[test]
    fn live_config_multi_seat_prefer_persists_ordered_fleet_list_renders_and_clears() {
        let dir = mv_core::test_support::private_tempdir();
        let live = two_seat_live_config(dir.path());

        // Short code "s2" resolves to "scout-2"; order is preserved.
        live.prefer(&["s2".to_owned(), "scout-1".to_owned()], false)
            .unwrap();
        assert_eq!(
            selector::load_fleet_prefer(dir.path()),
            vec!["scout-2", "scout-1"]
        );

        let lines = live.list().unwrap();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("#1 in fleet preference (scout-2 → scout-1")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("#2 in fleet preference (scout-2 → scout-1")),
            "{lines:?}"
        );

        // Unknown seat in a multi-seat call fails before modifying state.
        let err = live
            .prefer(&["scout-1".to_owned(), "ghost".to_owned()], false)
            .unwrap_err();
        assert_eq!(err.code(), 3);
        assert_eq!(
            selector::load_fleet_prefer(dir.path()),
            vec!["scout-2", "scout-1"]
        );

        // --clear drops both fleet-prefer.json and seat-state flags.
        live.prefer(&[], true).unwrap();
        assert!(selector::load_fleet_prefer(dir.path()).is_empty());
        let after_clear = live.list().unwrap();
        assert!(
            !after_clear.iter().any(|l| l.contains("⛁ prefer:")),
            "{after_clear:?}"
        );
    }
}
