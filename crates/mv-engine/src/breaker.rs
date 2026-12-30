//! FENCED/AVAILABLE seat breaker, backed by
//! [`mv_state::breaker_store`].
//!
//! Decision order per pool (`spec-seats-quotas.md`, "FENCED / AVAILABLE /
//! half-open state machine"):
//! 1. No store/entry/unparseable `reset_at` → closed.
//! 2. A manual fence past its own `reset_at` → open, half-open.
//!    An automatic fence past its reset re-trips until the latest fresh
//!    exhausted window's reset, or closes if no fresh window is exhausted.
//! 3. Still within `reset_at`: a fresh gauge reading that would reopen the
//!    pool surfaces as `gauge_would_reopen` on a **manual** trip (a human's
//!    fence is never silently overridden) but actually closes an
//!    **automatic** one, provided the reading is of the window its `kind`
//!    names. A `budget` trip never closes this way.
//! 4. Otherwise, a fresh exhausted gauge reading (`percent_left<=0`,
//!    strictly newer than the entry's last recorded change) can open the
//!    pool with no prior pane-banner trip at all.
//! 5. `open_pools` is just this logic re-run per known pool.
//!
//! [`read_status`] is a pure decision function — it takes an entry and a
//! gauge reading and returns a [`BreakerStatus`], with no store access of
//! its own. The readers that also persist ([`pool_status_persisting`] and
//! dispatch's query) act on the same `decide` call it returns from. The mutating entry points ([`trip`], [`reset`], the trial
//! lifecycle functions) hold [`mv_state::breaker_store`]'s advisory lock
//! across their entire read-decide-write span via `with_locked`, which is
//! what makes them race-safe: there is no window where one writer's read
//! can go stale before its write, so there is no separate "detect a
//! concurrent writer and re-read" step to port — the lock already rules
//! that case out structurally.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use time::OffsetDateTime;

use mv_core::redact::redact;
use mv_core::time::format_seconds_utc;
use mv_state::breaker_store::{self, BreakerEntry, BreakerMap};
use mv_state::gauge::GaugeEntry;

use crate::selector;

/// Cooldowns and escalation constants (`spec-seats-quotas.md`,
/// "FENCED / AVAILABLE" and "Half-open trials" sections).
pub const DEFAULT_COOLDOWN: time::Duration = time::Duration::hours(5);
/// The flat cooldown for a `Weekly`-kind trip.
pub const WEEKLY_COOLDOWN: time::Duration = time::Duration::days(7);
/// How long a claimed half-open trial stays active with no live pane.
pub const TRIAL_TIMEOUT: time::Duration = time::Duration::minutes(30);
/// The gap since the last trip of an escalating rule, past which the next
/// trip restarts the escalation ladder at its first step instead of
/// climbing further.
pub const ESCALATION_RESET_WINDOW: time::Duration = time::Duration::minutes(30);
/// The escalation ladder itself: 5, then 10, then 15 minutes, holding at
/// the last step for any further trip within the window.
pub const ESCALATION_STEPS_MINUTES: [i64; 3] = [5, 10, 15];

/// The shortest fence a vendor's own stated reset can set: a "Retry in 0s."
/// still has to outlast the dispatch that is about to read it.
pub const MIN_STATED_RESET: time::Duration = time::Duration::minutes(1);

/// A year far enough out that a `BUDGET` trip never auto-resets — a
/// human-reset-only sentinel rather than a special-cased `Option`, so every
/// other comparison (`now >= reset_at`) stays uniform.
pub const NO_AUTOMATIC_RESET_YEAR: i32 = 9999;

/// `rule`s that climb the escalation ladder instead of using a flat
/// cooldown. Deliberately excludes `claude_rate_limit_error` (the vendor
/// already states its own "retry in Ns" — never override with a guess) and
/// non-throttle rules like `codex_usage_limit_reached` (escalating would
/// shorten a real multi-hour outage to minutes).
pub fn is_escalating_rule(rule: &str) -> bool {
    rule == "codex_retry_limit_exceeded"
}

/// Which cooldown rule governs a trip: a fixed weekly window, a
/// human-reset-only budget trip, or the default rolling cooldown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerKind {
    /// Resets after [`WEEKLY_COOLDOWN`].
    Weekly,
    /// Never resets automatically — see [`NO_AUTOMATIC_RESET_YEAR`].
    Budget,
    /// Resets after [`DEFAULT_COOLDOWN`], or sooner via escalation.
    Rolling,
}

impl BreakerKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Weekly => "weekly",
            Self::Budget => "budget",
            Self::Rolling => "rolling",
        }
    }
}

/// The flat (non-escalating) cooldown for a trip of this kind.
pub fn reset_for_kind(kind: BreakerKind, now: OffsetDateTime) -> OffsetDateTime {
    match kind {
        BreakerKind::Weekly => now + WEEKLY_COOLDOWN,
        BreakerKind::Budget => BUDGET_SENTINEL,
        BreakerKind::Rolling => now + DEFAULT_COOLDOWN,
    }
}

/// A fixed instant in [`NO_AUTOMATIC_RESET_YEAR`], never derived from "now":
/// that year has no 29 February to move a leap day onto.
const BUDGET_SENTINEL: OffsetDateTime = time::macros::datetime!(9999-01-01 00:00:00 UTC);

/// The decision this module exists to make: is a pool open (fenced) or
/// closed (available) right now, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct BreakerStatus {
    pub open: bool,
    pub reset_at: Option<OffsetDateTime>,
    pub rule: Option<String>,
    pub kind: Option<String>,
    pub vendor: Option<String>,
    pub caller: Option<String>,
    pub evidence_path: Option<String>,
    pub manual: bool,
    /// A fresh gauge reading would reopen this pool, but it is a manual
    /// fence, so it stays open — surfaced for display, never acted on
    /// automatically.
    pub gauge_would_reopen: bool,
    pub half_open: bool,
    pub trial_task_id: Option<String>,
}

impl BreakerStatus {
    /// The universal fail-open/available answer.
    pub fn closed() -> Self {
        Self {
            open: false,
            reset_at: None,
            rule: None,
            kind: None,
            vendor: None,
            caller: None,
            evidence_path: None,
            manual: false,
            gauge_would_reopen: false,
            half_open: false,
            trial_task_id: None,
        }
    }
}

/// A fresh quota reading, already parsed out of [`GaugeEntry`]'s raw
/// strings — see [`gauge_reading_from_entry`]. The top-level fields are the
/// primary window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GaugeReading {
    pub percent_left: f64,
    pub observed_at: OffsetDateTime,
    pub resets_at: Option<OffsetDateTime>,
    pub window_minutes: Option<u32>,
    /// Which kind of trip the primary window can answer for.
    pub window_kind: BreakerKind,
    pub secondary: Option<GaugeWindow>,
}

/// One quota window of a [`GaugeReading`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GaugeWindow {
    pub percent_left: f64,
    pub observed_at: OffsetDateTime,
    pub resets_at: Option<OffsetDateTime>,
    pub window_minutes: Option<u32>,
    pub window_kind: BreakerKind,
}

impl GaugeReading {
    fn primary(&self) -> GaugeWindow {
        GaugeWindow {
            percent_left: self.percent_left,
            observed_at: self.observed_at,
            resets_at: self.resets_at,
            window_minutes: self.window_minutes,
            window_kind: self.window_kind,
        }
    }
}

/// Whether a stored gauge window is the weekly or the rolling one: by its
/// stated length, else by its label, else `by_position` (a [`GaugeEntry`]'s
/// secondary is the longer-period window). Grok's pane banner stores no
/// label, and only ever states the weekly limit.
fn gauge_window_kind(
    minutes: Option<u32>,
    label: Option<&str>,
    vendor: Option<&str>,
    by_position: BreakerKind,
) -> BreakerKind {
    if let Some(minutes) = minutes.filter(|minutes| *minutes > 0) {
        return if time::Duration::minutes(minutes.into()) >= WEEKLY_COOLDOWN {
            BreakerKind::Weekly
        } else {
            BreakerKind::Rolling
        };
    }
    match label {
        Some("weekly limit" | "weekly") => BreakerKind::Weekly,
        Some("session limit" | "5h") => BreakerKind::Rolling,
        _ if vendor == Some("grok") => BreakerKind::Weekly,
        _ => by_position,
    }
}

/// `limits.GAUGE_MAX_AGE`: how long a reset-less gauge reading stays
/// current on its observation timestamp alone.
const GAUGE_MAX_AGE: time::Duration = time::Duration::hours(6);

/// `limits.gauge_is_stale`: whether a gauge window has already reset
/// (`resets_at` in the past), or — when it hasn't, or is unknown — its
/// `observed_at` is older than the shorter of six hours and the
/// window's own `window_minutes`. A missing `observed_at` cannot establish
/// age and so never expires on its own.
///
/// Shared by breaker decisions, dispatch's quota pacing and the
/// accounts/board quota displays.
pub fn gauge_is_stale(
    resets_at: Option<time::OffsetDateTime>,
    observed_at: Option<time::OffsetDateTime>,
    window_minutes: Option<u32>,
    now: time::OffsetDateTime,
) -> bool {
    if resets_at.is_some_and(|reset_at| reset_at <= now) {
        return true;
    }
    let Some(observed_at) = observed_at else {
        return false;
    };
    let mut max_age = GAUGE_MAX_AGE;
    if let Some(minutes) = window_minutes.filter(|minutes| *minutes > 0) {
        max_age = max_age.min(time::Duration::minutes(minutes.into()));
    }
    now - observed_at >= max_age
}

/// Parse a stored [`GaugeEntry`] into a fresh [`GaugeReading`]; `None` if
/// required fields are missing or neither window is fresh.
pub fn gauge_reading_from_entry(entry: &GaugeEntry) -> Option<GaugeReading> {
    gauge_reading_from_entry_at(entry, OffsetDateTime::now_utc())
}

fn gauge_reading_from_entry_at(entry: &GaugeEntry, now: OffsetDateTime) -> Option<GaugeReading> {
    let vendor = entry.vendor.as_deref();
    let secondary = entry
        .percent_left_secondary
        .zip(crate::limits::secondary_observed_at(entry).and_then(parse_stored_timestamp))
        .map(|(percent_left, observed_at)| GaugeWindow {
            percent_left,
            observed_at,
            resets_at: entry
                .resets_at_secondary
                .as_deref()
                .and_then(parse_stored_timestamp),
            window_minutes: entry.window_minutes_secondary,
            window_kind: gauge_window_kind(
                entry.window_minutes_secondary,
                entry.label_secondary.as_deref(),
                vendor,
                BreakerKind::Weekly,
            ),
        });
    let reading = GaugeReading {
        percent_left: entry.percent_left?,
        observed_at: entry
            .observed_at
            .as_deref()
            .and_then(parse_stored_timestamp)?,
        resets_at: entry.resets_at.as_deref().and_then(parse_stored_timestamp),
        window_minutes: entry.window_minutes,
        window_kind: gauge_window_kind(
            entry.window_minutes,
            entry.label.as_deref(),
            vendor,
            BreakerKind::Rolling,
        ),
        secondary,
    };
    (!gauge_is_stale(
        reading.resets_at,
        Some(reading.observed_at),
        entry.window_minutes,
        now,
    ) || reading.secondary.is_some_and(|window| {
        !gauge_is_stale(
            window.resets_at,
            Some(window.observed_at),
            window.window_minutes,
            now,
        )
    }))
    .then_some(reading)
}

fn fresh_gauge(gauge: Option<&GaugeReading>, now: OffsetDateTime) -> Option<&GaugeReading> {
    gauge.filter(|g| !gauge_is_stale(g.resets_at, Some(g.observed_at), g.window_minutes, now))
}

/// Parse a stored ISO-8601 timestamp, coercing a naive (offset-less) value
/// to UTC rather than leaving it ambiguous — the `f7bd09c` regression this
/// must not reintroduce: a naive timestamp compared directly against an
/// offset-aware "now" silently misorders reset/trip times.
pub fn parse_stored_timestamp(value: &str) -> Option<OffsetDateTime> {
    if let Ok(parsed) = OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
    {
        return Some(parsed);
    }
    let naive_format =
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");
    let naive = time::PrimitiveDateTime::parse(value, &naive_format).ok()?;
    Some(naive.assume_utc())
}

fn open_status_from_entry(entry: &BreakerEntry, reset_at: OffsetDateTime) -> BreakerStatus {
    BreakerStatus {
        open: true,
        half_open: false,
        reset_at: Some(reset_at),
        rule: entry.rule.clone(),
        kind: entry.kind.clone(),
        vendor: entry.vendor.clone(),
        caller: entry.caller.clone(),
        evidence_path: entry.evidence_path.clone(),
        manual: entry.manual == Some(true),
        gauge_would_reopen: false,
        trial_task_id: None,
    }
}

/// When an entry last changed state: its close on a tombstone, else its
/// trip. A gauge reading must be newer than this to say anything about it.
fn last_change_at(entry: &BreakerEntry) -> Option<OffsetDateTime> {
    entry
        .closed_at
        .as_deref()
        .or(entry.tripped_at.as_deref())
        .and_then(parse_stored_timestamp)
}

/// Step 4: a pool can open purely from a fresh exhausted gauge reading —
/// `percent_left <= 0`, strictly newer than `last_change_at` — with no
/// prior pane-banner trip at all. Always `kind=Rolling`,
/// `caller="gauge exhausted"`, reset from the gauge's own `resets_at` or
/// [`DEFAULT_COOLDOWN`].
fn trip_from_gauge(
    gauge: Option<&GaugeReading>,
    last_change_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> Option<BreakerStatus> {
    let gauge = fresh_gauge(gauge, now)?;
    if gauge.percent_left > 0.0 {
        return None;
    }
    if let Some(last_change_at) = last_change_at {
        if gauge.observed_at <= last_change_at {
            return None;
        }
    }
    let reset_at = gauge.resets_at.unwrap_or(now + DEFAULT_COOLDOWN);
    Some(BreakerStatus {
        open: true,
        half_open: false,
        reset_at: Some(reset_at),
        rule: None,
        kind: Some(BreakerKind::Rolling.as_str().to_string()),
        vendor: None,
        caller: Some(GAUGE_EXHAUSTED_CALLER.to_string()),
        evidence_path: None,
        manual: false,
        gauge_would_reopen: false,
        trial_task_id: None,
    })
}

/// Whether any of `gauge`'s windows currently reads 0% and is not stale.
/// A Codex pool with a spent weekly window and a healthy 5-hour window
/// still cannot admit work.
fn any_fresh_window_exhausted(gauge: &GaugeReading, now: OffsetDateTime) -> bool {
    std::iter::once(gauge.primary())
        .chain(gauge.secondary)
        .any(|window| {
            window.percent_left <= 0.0
                && !gauge_is_stale(
                    window.resets_at,
                    Some(window.observed_at),
                    window.window_minutes,
                    now,
                )
        })
}

/// The kind a `codex_usage_limit_reached` trip should record: the
/// exhausted window's own kind, preferring weekly when that window reads
/// 0% so a healthy 5-hour reading cannot close the fence. The banner does
/// not name a window, so [`crate::limits::classify`] still returns
/// [`BreakerKind::Rolling`] as the no-gauge default.
fn kind_from_exhausted_gauge(
    gauge: Option<&GaugeReading>,
    fallback: BreakerKind,
    now: OffsetDateTime,
) -> BreakerKind {
    let Some(gauge) = gauge else {
        return fallback;
    };
    let exhausted: Vec<GaugeWindow> = std::iter::once(gauge.primary())
        .chain(gauge.secondary)
        .filter(|window| {
            window.percent_left <= 0.0
                && !gauge_is_stale(
                    window.resets_at,
                    Some(window.observed_at),
                    window.window_minutes,
                    now,
                )
        })
        .collect();
    if exhausted
        .iter()
        .any(|window| window.window_kind == BreakerKind::Weekly)
    {
        BreakerKind::Weekly
    } else if exhausted
        .iter()
        .any(|window| window.window_kind == BreakerKind::Rolling)
    {
        BreakerKind::Rolling
    } else {
        fallback
    }
}

/// The `caller` recorded on a trip that came from the gauge itself.
const GAUGE_EXHAUSTED_CALLER: &str = "gauge exhausted";

/// The gauge window that shows `entry`'s quota is back: positive, and
/// observed after the entry last changed. A `budget` trip has none, since
/// no quota window speaks for a spent budget. A `weekly` or `rolling` trip
/// needs its own window, except one the gauge's primary window made
/// ([`trip_from_gauge`] always records `rolling`), which that same window
/// answers. A manual fence is only ever told what the primary shows, and an
/// entry with no recorded kind has nothing better to go by. Any fresh
/// window at 0% blocks reopen: a Codex rolling trip with a spent weekly
/// window must not close on the healthy 5-hour reading.
fn recovered_window(
    entry: &BreakerEntry,
    gauge: &GaugeReading,
    now: OffsetDateTime,
) -> Option<GaugeWindow> {
    let primary = gauge.primary();
    // A reading that would itself trip the pool never reopens it.
    if any_fresh_window_exhausted(gauge, now) {
        return None;
    }
    let by_primary =
        entry.manual == Some(true) || entry.caller.as_deref() == Some(GAUGE_EXHAUSTED_CALLER);
    let window = match entry.kind.as_deref() {
        _ if by_primary => primary,
        Some("budget") => return None,
        Some(kind @ ("weekly" | "rolling")) => [Some(primary), gauge.secondary]
            .into_iter()
            .flatten()
            .find(|window| window.window_kind.as_str() == kind)?,
        _ => primary,
    };
    (window.percent_left > 0.0
        && last_change_at(entry).is_none_or(|last| window.observed_at > last)
        && !gauge_is_stale(
            window.resets_at,
            Some(window.observed_at),
            window.window_minutes,
            now,
        ))
    .then_some(window)
}

/// The store write that would make a [`decide`] answer durable.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Correction {
    /// The stored entry already says what was decided.
    None,
    /// Record a fence an exhausted gauge opened or renewed.
    OpenFromGauge,
    /// Close an automatic fence. `resets_at` is the reset the recovered
    /// gauge window states, if a gauge is what closed it.
    Close {
        reason: &'static str,
        resets_at: Option<OffsetDateTime>,
    },
}

/// The FENCED/AVAILABLE decision for one pool, with the correction a
/// persisting reader writes for it. The only copy of the five-step order in
/// the module doc: every reader goes through here.
fn decide(
    entry: Option<&BreakerEntry>,
    gauge: Option<&GaugeReading>,
    now: OffsetDateTime,
) -> (BreakerStatus, Correction) {
    // Nothing fences the pool any more: only a fresh exhausted gauge reading,
    // newer than the entry's last change, can open it.
    let unfenced = |correction: Correction| {
        trip_from_gauge(gauge, entry.and_then(last_change_at), now).map_or_else(
            || (BreakerStatus::closed(), correction),
            |status| (status, Correction::OpenFromGauge),
        )
    };
    let Some(fence) = entry.filter(|entry| entry.open != Some(false)) else {
        // No entry, or a closed tombstone.
        return unfenced(Correction::None);
    };
    let Some(reset_at) = fence.reset_at.as_deref().and_then(parse_stored_timestamp) else {
        // Step 1: no store/entry/unparseable reset_at -> closed.
        return unfenced(Correction::None);
    };

    let manual = fence.manual == Some(true);
    let mut status = open_status_from_entry(fence, reset_at);

    if now >= reset_at {
        if manual {
            // Step 2: a manual fence past its own reset_at is half-open,
            // not closed — it waits for a trial, not the clock.
            status.half_open = true;
            return (status, Correction::None);
        }
        // Re-trip until the latest exhausted window resets, so the fence
        // outlives the reading even if no further gauge observations arrive.
        if let Some(window) = gauge.and_then(|gauge| {
            std::iter::once(gauge.primary())
                .chain(gauge.secondary)
                .filter(|window| {
                    window.percent_left <= 0.0
                        && !gauge_is_stale(
                            window.resets_at,
                            Some(window.observed_at),
                            window.window_minutes,
                            now,
                        )
                })
                .max_by_key(|window| window.resets_at.unwrap_or(now + DEFAULT_COOLDOWN))
        }) {
            status.reset_at = Some(window.resets_at.unwrap_or(now + DEFAULT_COOLDOWN));
            status.kind = Some(window.window_kind.as_str().to_string());
            status.rule = None;
            // Plain "gauge exhausted" entries recover by primary; this
            // re-trip must recover by the selected window's kind instead.
            status.caller = Some("gauge window exhausted".to_string());
            status.evidence_path = None;
            return (status, Correction::OpenFromGauge);
        }
        // An automatic trip past its own reset_at otherwise closes.
        return unfenced(Correction::Close {
            reason: "cooldown elapsed",
            resets_at: None,
        });
    }

    let tripped_at = fence.tripped_at.as_deref().and_then(parse_stored_timestamp);
    if tripped_at.is_none() {
        // A legacy bare entry with no tripped_at stays open unconditionally
        // until reset_at.
        return (status, Correction::None);
    }

    let Some(window) = gauge.and_then(|gauge| recovered_window(fence, gauge, now)) else {
        return (status, Correction::None);
    };
    if manual {
        // Step 3: a human's fence is never silently overridden — it
        // only surfaces that a fresh reading would reopen it.
        status.gauge_would_reopen = true;
        return (status, Correction::None);
    }
    // An automatic trip actually closes.
    (
        BreakerStatus::closed(),
        Correction::Close {
            reason: "gauge shows window open",
            resets_at: window.resets_at,
        },
    )
}

/// The pure FENCED/AVAILABLE decision for one pool. See the module doc for
/// the five-step order this implements.
pub fn read_status(
    entry: Option<&BreakerEntry>,
    gauge: Option<&GaugeReading>,
    now: OffsetDateTime,
) -> BreakerStatus {
    decide(entry, gauge, now).0
}

/// Step 5: re-run [`read_status`] for every known pool — no separate
/// parsing path.
pub fn open_pools(
    map: &BreakerMap,
    gauge_for_pool: impl Fn(&str) -> Option<GaugeReading>,
    now: OffsetDateTime,
) -> Vec<&str> {
    map.keys()
        .map(String::as_str)
        .filter(|pool| read_status(map.get(*pool), gauge_for_pool(pool).as_ref(), now).open)
        .collect()
}

/// Fill in `trial_task_id` on a half-open status if an unexpired trial is
/// currently active. A claim stays active for [`TRIAL_TIMEOUT`] regardless
/// of pane liveness; past that, it is only still active if its pane shows
/// up live. `is_pane_live` is the caller's Herdr-backed liveness check,
/// injected so this module carries no Herdr dependency of its own — a
/// liveness-check failure must be reported as `true` by the caller (fails
/// open, never silently expires a trial on a flaky call).
pub fn with_active_trial(
    mut status: BreakerStatus,
    entry: &BreakerEntry,
    now: OffsetDateTime,
    is_pane_live: impl FnOnce(&str) -> bool,
) -> BreakerStatus {
    if !status.half_open {
        return status;
    }
    let Some(claimed_at) = entry
        .trial_claimed_at
        .as_deref()
        .and_then(parse_stored_timestamp)
    else {
        return status;
    };
    let within_timeout = now - claimed_at <= TRIAL_TIMEOUT;
    let pane_live = entry.trial_pane_id.as_deref().is_some_and(is_pane_live);
    if within_timeout || pane_live {
        status.trial_task_id = entry.trial_task_id.clone();
    }
    status
}

/// `_owns_trial`: requires `manual == true`, the pool currently open (not a
/// closed tombstone), and an exact `(task_id, token)` match.
pub fn owns_trial(entry: &BreakerEntry, task_id: &str, token: &str) -> bool {
    entry.manual == Some(true)
        && entry.open != Some(false)
        && entry.trial_task_id.as_deref() == Some(task_id)
        && entry.trial_token.as_deref() == Some(token)
}

/// Why [`claim_trial`] refused a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClaimRefused {
    /// The pool is not currently half-open, so there is no trial to claim.
    #[error("pool is not half-open")]
    NotHalfOpen,
    /// A different `(task_id, token)` already holds an unexpired trial.
    #[error("an unexpired trial is already claimed by another caller")]
    AlreadyClaimed,
}

/// Whether [`claim_trial`] would succeed for this entry, without writing.
/// Shared by the persisting write path and the persist=false preview so
/// expiry and token rules cannot drift.
fn trial_claim_would_succeed(
    entry: &BreakerEntry,
    now: OffsetDateTime,
    task_id: &str,
    token: &str,
    gauge: Option<&GaugeReading>,
    is_pane_live: impl FnOnce(&str) -> bool,
) -> Result<(), ClaimRefused> {
    let status = read_status(Some(entry), gauge, now);
    if !status.half_open {
        return Err(ClaimRefused::NotHalfOpen);
    }
    if owns_trial(entry, task_id, token) {
        return Ok(());
    }
    // Same rule as `with_active_trial`: past the timeout, a live pane still
    // holds the trial.
    let trial_active = entry
        .trial_claimed_at
        .as_deref()
        .and_then(parse_stored_timestamp)
        .is_some_and(|claimed| {
            now - claimed <= TRIAL_TIMEOUT
                || entry.trial_pane_id.as_deref().is_some_and(is_pane_live)
        });
    if trial_active && entry.trial_task_id.is_some() {
        return Err(ClaimRefused::AlreadyClaimed);
    }
    Ok(())
}

/// Step: `claim_trial` only succeeds when the pool is currently half-open;
/// an existing unexpired trial refuses any claimant except the exact same
/// `(task_id, token)`. `is_pane_live` follows [`with_active_trial`]'s
/// contract.
///
/// The store is read once before the lock is taken, so a refusal writes
/// nothing and the liveness check (a Herdr call) never runs under the
/// breaker lock.
pub fn claim_trial(
    config_dir: &Path,
    pool: &str,
    now: OffsetDateTime,
    task_id: &str,
    token: &str,
    gauge: Option<&GaugeReading>,
    is_pane_live: impl FnOnce(&str) -> bool,
) -> Result<Result<(), ClaimRefused>, breaker_store::StoreError> {
    let seen = breaker_store::load(config_dir)?;
    let Some(seen) = seen.get(pool) else {
        return Ok(Err(ClaimRefused::NotHalfOpen));
    };
    if let Err(refused) = trial_claim_would_succeed(seen, now, task_id, token, gauge, is_pane_live)
    {
        return Ok(Err(refused));
    }
    breaker_store::with_locked(config_dir, |map| {
        let Some(entry) = map.get_mut(pool) else {
            return Err(ClaimRefused::NotHalfOpen);
        };
        // The liveness answer above covers only the pane it was asked about;
        // a pane bound since then counts as live.
        trial_claim_would_succeed(entry, now, task_id, token, gauge, |pane| {
            seen.trial_pane_id.as_deref() != Some(pane)
        })?;
        if owns_trial(entry, task_id, token) {
            return Ok(());
        }
        entry.trial_pane_id = None;
        entry.trial_artifact_root = None;
        entry.trial_project_root = None;
        entry.trial_harness = None;
        entry.trial_task_id = Some(task_id.to_string());
        entry.trial_token = Some(token.to_string());
        entry.trial_claimed_at = Some(format_seconds_utc(now));
        entry.manual = Some(true);
        Ok(())
    })
}

/// Release ownership of a trial without closing the pool — only the exact
/// owning `(task_id, token)` can do this.
pub fn release_trial(
    config_dir: &Path,
    pool: &str,
    task_id: &str,
    token: &str,
) -> Result<bool, breaker_store::StoreError> {
    breaker_store::with_locked(config_dir, |map| {
        let Some(entry) = map.get_mut(pool) else {
            return false;
        };
        if !owns_trial(entry, task_id, token) {
            return false;
        }
        entry.trial_task_id = None;
        entry.trial_token = None;
        entry.trial_claimed_at = None;
        entry.trial_pane_id = None;
        entry.trial_artifact_root = None;
        entry.trial_project_root = None;
        entry.trial_harness = None;
        true
    })
}

/// Attach the pane id (and, once a prompt lands, the artifact/project
/// root and harness) to an owned trial.
#[allow(clippy::too_many_arguments)]
pub fn bind_trial(
    config_dir: &Path,
    pool: &str,
    task_id: &str,
    token: &str,
    pane_id: &str,
    artifact_root: Option<&str>,
    project_root: Option<&str>,
    harness: Option<&str>,
) -> Result<bool, breaker_store::StoreError> {
    breaker_store::with_locked(config_dir, |map| {
        let Some(entry) = map.get_mut(pool) else {
            return false;
        };
        if !owns_trial(entry, task_id, token) {
            return false;
        }
        entry.trial_pane_id = Some(pane_id.to_string());
        if let Some(root) = artifact_root {
            entry.trial_artifact_root = Some(root.to_string());
        }
        if let Some(root) = project_root {
            entry.trial_project_root = Some(root.to_string());
        }
        if let Some(harness) = harness {
            entry.trial_harness = Some(harness.to_string());
        }
        true
    })
}

/// Close a trial by closing the pool outright (the trial succeeded, or the
/// task genuinely failed) — only the exact owning `(task_id, token)` can do
/// this.
pub fn close_trial(
    config_dir: &Path,
    pool: &str,
    task_id: &str,
    token: &str,
    now: OffsetDateTime,
    reason: &str,
) -> Result<bool, breaker_store::StoreError> {
    breaker_store::with_locked(config_dir, |map| {
        let Some(entry) = map.get_mut(pool) else {
            return false;
        };
        if !owns_trial(entry, task_id, token) {
            return false;
        }
        entry.open = Some(false);
        entry.closed_at = Some(format_seconds_utc(now));
        entry.close_reason = Some(reason.to_string());
        true
    })
}

/// Escalation step for a trip of an escalating `rule`: a cluster of the
/// same rule on the same pool within [`ESCALATION_RESET_WINDOW`] climbs
/// 5→10→15 minutes and holds at 15 past the third trip; a gap over the
/// window restarts at 5. Returns `(cooldown_minutes, new_trip_count)`.
pub fn escalated_cooldown_minutes(
    prior_count: u32,
    last_tripped_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> (i64, u32) {
    let restarts = match last_tripped_at {
        Some(last) => now - last > ESCALATION_RESET_WINDOW,
        None => true,
    };
    let next_count = if restarts { 1 } else { prior_count + 1 };
    let step_index = (next_count as usize - 1).min(ESCALATION_STEPS_MINUTES.len() - 1);
    (ESCALATION_STEPS_MINUTES[step_index], next_count)
}

/// The filename-safe transform for a pool name, shared by
/// [`write_evidence`] (which writes it into a filename) and
/// [`recent_evidence`] (which matches it back out of a directory listing)
/// — kept as one function so the two sides can never drift apart. The task
/// id in an evidence filename goes through it too. Its output never holds
/// [`EVIDENCE_FIELD_SEPARATOR`].
fn safe_pool_component(pool: &str) -> String {
    let safe: String = pool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe = safe.replace("..", "_");
    if safe.is_empty() {
        "_".to_string()
    } else {
        safe
    }
}

/// The length, in bytes, of the filename-embedded timestamp
/// [`write_evidence`] stamps every evidence file with: `YYYYMMDDTHHMMSSZ`.
const EVIDENCE_TIMESTAMP_LEN: usize = 16;

/// What sets the pool apart from the task id and counter in an evidence
/// filename. [`safe_pool_component`] never lets it through, so a pool name
/// always ends at the first one.
const EVIDENCE_FIELD_SEPARATOR: char = '+';

/// How many names [`write_evidence`] tries for one task in one second.
const EVIDENCE_NAME_ATTEMPTS: u32 = 100;

/// Save redacted pane text as project-local diagnostic evidence, in
/// `.multiverse/evidence/<UTC timestamp>-<safe pool>+<safe task>+<n>.txt`.
/// The task id keeps two lanes fenced in the same second apart, and `n`
/// counts up from 1 past any name already taken, so no call ever replaces
/// another's file. Python, and this crate before the task id was added,
/// wrote `<UTC timestamp>-<safe pool>.txt`; readers take both. The content
/// is plain UTF-8, without a header or added newline.
/// Evidence is best-effort: an I/O failure must never prevent a trip or
/// stuck-lane escalation.
pub fn write_evidence(
    project_root: &Path,
    pool: &str,
    task_id: &str,
    now: OffsetDateTime,
    text: &str,
) -> Option<PathBuf> {
    let write = || -> std::io::Result<PathBuf> {
        let directory = project_root.join(".multiverse").join("evidence");
        fs::create_dir_all(&directory)?;
        mv_core::private::restrict_dir(&directory)?;
        let safe_pool = safe_pool_component(pool);
        let safe_task = safe_pool_component(task_id);
        let timestamp = format_seconds_utc(now)
            .replace("+00:00", "Z")
            .replace(['-', ':'], "");
        let stem = format!("{timestamp}-{safe_pool}{EVIDENCE_FIELD_SEPARATOR}{safe_task}");
        let text = redact(text);
        for n in 1..=EVIDENCE_NAME_ATTEMPTS {
            let path = directory.join(format!("{stem}{EVIDENCE_FIELD_SEPARATOR}{n}.txt"));
            // Published whole and only under a free name: a reader never
            // sees part of a file, and a symlink planted at the leaf counts
            // as taken, so it is never written through.
            match mv_core::atomic::write_atomic_new(&path, |file| file.write_all(text.as_bytes())) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(ErrorKind::AlreadyExists.into())
    };
    write().ok()
}

/// Parse an evidence filename's own `YYYYMMDDTHHMMSSZ` stamp back into an
/// [`OffsetDateTime`] — the exact inverse of the stamp [`write_evidence`]
/// builds from `format_seconds_utc`. `None` for anything that is not
/// exactly that shape.
fn parse_evidence_timestamp(stamp: &str) -> Option<OffsetDateTime> {
    let format = time::macros::format_description!("[year][month][day]T[hour][minute][second]Z");
    time::PrimitiveDateTime::parse(stamp, &format)
        .ok()
        .map(time::PrimitiveDateTime::assume_utc)
}

/// How far back [`recent_evidence`] counts a pool's sweep-escalation
/// evidence files. `spec-seats-quotas.md` names no window of its own for
/// this surfacing; a week keeps the account listing pointing at genuinely
/// recent escalations rather than accumulating forever (card
/// `20261118-b-75220a` step 1 — evidence only, no automatic trip).
pub const EVIDENCE_WINDOW: time::Duration = time::Duration::days(7);

/// One pool's recent sweep-escalation evidence, as surfaced by
/// `multiverse accounts` — read-only, so an operator sees a repeatedly
/// failing pool before deciding by hand whether to trip it.
#[derive(Debug, Clone, PartialEq)]
pub struct EvidenceSummary {
    /// How many of `pool`'s evidence files, across every project root
    /// passed to [`recent_evidence`], were written within
    /// [`EVIDENCE_WINDOW`] of `now`.
    pub count: usize,
    /// The earliest of those files' own timestamps — the "since" an
    /// operator reads as when this pool started escalating.
    pub earliest_at: OffsetDateTime,
    /// The most recently written of those files.
    pub latest_path: PathBuf,
    pub latest_at: OffsetDateTime,
}

/// Every evidence file `project_root` holds for `pool`, with the time in its
/// name, in name order. Takes both the names [`write_evidence`] gives and
/// the older ones without a task id. Empty when there is no readable evidence
/// directory.
fn pool_evidence(project_root: &Path, pool: &str) -> Vec<(PathBuf, OffsetDateTime)> {
    let safe_pool = safe_pool_component(pool);
    let evidence_dir = project_root.join(".multiverse").join("evidence");
    // `fs::read_dir` on a symlinked *directory* lists the target's own
    // entries — `symlink_metadata` (not `metadata`) is what tells a
    // real evidence directory apart from one a project root symlinks
    // elsewhere, the same check `hostdisk::dir_size` already makes
    // for a lane's `target/` (card `20261118-b-c328a3` M3).
    if !fs::symlink_metadata(&evidence_dir).is_ok_and(|meta| !meta.file_type().is_symlink()) {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&evidence_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        // A symlinked file dirent would otherwise display as an
        // in-tree `evidence/` path while its bytes live wherever the
        // link points, so skip it outright.
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.file_type().is_symlink() => {}
            _ => continue,
        }
        let Some(stem) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".txt"))
        else {
            continue;
        };
        if stem.len() <= EVIDENCE_TIMESTAMP_LEN + 1
            || !stem.is_char_boundary(EVIDENCE_TIMESTAMP_LEN)
            || !stem.is_char_boundary(EVIDENCE_TIMESTAMP_LEN + 1)
            || stem.as_bytes()[EVIDENCE_TIMESTAMP_LEN] != b'-'
        {
            continue;
        }
        // An older name has no separator, so all of the rest is its pool.
        let rest = &stem[EVIDENCE_TIMESTAMP_LEN + 1..];
        if rest.split(EVIDENCE_FIELD_SEPARATOR).next() != Some(safe_pool.as_str()) {
            continue;
        }
        let Some(observed_at) = parse_evidence_timestamp(&stem[..EVIDENCE_TIMESTAMP_LEN]) else {
            continue;
        };
        found.push((path, observed_at));
    }
    // Several files can share a second, so directory order would leave
    // `recent_evidence` naming a different latest one from run to run.
    found.sort();
    found
}

/// Read-only: count `pool`'s sweep cap/resume escalation evidence
/// ([`write_evidence`], called from `sweep_nudges.rs`'s `resume_stuck_
/// lanes`/`cap_long_running_lanes`) written within [`EVIDENCE_WINDOW`] of
/// `now`, across every path in `project_roots` — sweep writes into
/// whichever project it was sweeping, and a pool can be shared by accounts
/// in more than one configured project. `None` when there is no evidence
/// directory, or nothing recent for this pool; never an error, since a
/// missing or unreadable directory just means nothing to report.
pub fn recent_evidence(
    project_roots: &[&Path],
    pool: &str,
    now: OffsetDateTime,
) -> Option<EvidenceSummary> {
    let cutoff = now - EVIDENCE_WINDOW;
    let mut count = 0usize;
    let mut earliest: Option<OffsetDateTime> = None;
    let mut latest: Option<(PathBuf, OffsetDateTime)> = None;
    for root in project_roots {
        for (path, observed_at) in pool_evidence(root, pool) {
            if observed_at < cutoff {
                continue;
            }
            count += 1;
            earliest = Some(earliest.map_or(observed_at, |e| e.min(observed_at)));
            if latest.as_ref().is_none_or(|(_, at)| observed_at > *at) {
                latest = Some((path, observed_at));
            }
        }
    }
    let (latest_path, latest_at) = latest?;
    Some(EvidenceSummary {
        count,
        earliest_at: earliest.expect("count > 0 implies earliest was recorded"),
        latest_path,
        latest_at,
    })
}

/// Everything a trip needs that isn't the pool name or `now`.
pub struct TripRequest<'a> {
    pub vendor: &'a str,
    pub kind: BreakerKind,
    pub rule: &'a str,
    pub caller: &'a str,
    pub evidence_path: Option<&'a str>,
    /// Both a nonempty pane and its project are required to save evidence.
    /// A successful write supersedes any caller-supplied `evidence_path`.
    pub pane_text: Option<&'a str>,
    pub project_root: Option<&'a Path>,
    /// The task whose pane this is, which goes into the evidence filename.
    pub task_id: Option<&'a str>,
    pub manual: bool,
    /// The vendor's own stated reset time, when its text gave one. Held
    /// between [`MIN_STATED_RESET`] and `kind`'s flat cooldown, and ignored
    /// for an escalating rule, whose ladder already governs the wait.
    pub reset_at: Option<OffsetDateTime>,
}

/// Why [`trip`] failed to record a trip.
#[derive(Debug, thiserror::Error)]
pub enum TripError {
    /// `vendor == "local"` was passed; a local seat has nothing to fence.
    #[error("vendor \"local\" cannot be fenced behind a breaker — nothing to trip")]
    LocalVendor,
    /// The store write itself failed.
    #[error(transparent)]
    Store(#[from] breaker_store::StoreError),
}

/// Trip `pool`'s breaker. `vendor == "local"` is refused outright — a local
/// (e.g. Ollama) seat has nothing to fence behind a breaker. An automatic
/// trip never replaces a running fence that only a human may lift (a manual
/// or `budget` one); it returns that fence's status instead. Nor does it
/// count one banner twice: while the fence a banner made is running, tripping
/// on the same screen again changes nothing and writes no evidence.
pub fn trip(
    config_dir: &Path,
    pool: &str,
    now: OffsetDateTime,
    req: TripRequest<'_>,
) -> Result<BreakerStatus, TripError> {
    trip_with_reset(config_dir, pool, now, req, None)
}

/// The reset time of a fence an automatic trip of `kind` must not replace: a
/// manual one, or a `budget` one unless the new trip is `budget` too. Only
/// while its reset is still ahead: `manual` alone also describes a half-open
/// pool, where a failed trial must be able to trip the pool again.
fn standing_human_fence(
    entry: &BreakerEntry,
    kind: BreakerKind,
    now: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let budget = BreakerKind::Budget;
    let human_only = entry.manual == Some(true)
        || (entry.kind.as_deref() == Some(budget.as_str()) && kind != budget);
    if !human_only {
        return None;
    }
    running_reset(entry, now)
}

/// When an entry that is still fenced on its own clock resets.
fn running_reset(entry: &BreakerEntry, now: OffsetDateTime) -> Option<OffsetDateTime> {
    entry
        .reset_at
        .as_deref()
        .filter(|_| entry.open != Some(false))
        .and_then(parse_stored_timestamp)
        .filter(|reset_at| now < *reset_at)
}

/// Whether the evidence file at `path` shows `banner`, a
/// [`limits::banner_fingerprint`](crate::limits::banner_fingerprint) of
/// already-redacted text.
fn evidence_shows(path: &Path, rule: &str, banner: &str) -> bool {
    mv_core::atomic::open_owned_regular(path)
        .and_then(std::io::read_to_string)
        .is_ok_and(|text| crate::limits::banner_fingerprint(&text, rule).as_deref() == Some(banner))
}

/// The running fence `req`'s own banner already made, if `entry` is it: the
/// same rule, and evidence showing the same screen.
fn same_banner_fence(
    entry: &BreakerEntry,
    req: &TripRequest<'_>,
    now: OffsetDateTime,
) -> Option<BreakerStatus> {
    if req.manual || entry.rule.as_deref() != Some(req.rule) {
        return None;
    }
    let reset_at = running_reset(entry, now)?;
    let evidence = Path::new(entry.evidence_path.as_deref()?);
    let banner = crate::limits::banner_fingerprint(&redact(req.pane_text?), req.rule)?;
    evidence_shows(evidence, req.rule, &banner).then(|| open_status_from_entry(entry, reset_at))
}

/// Whether the `rule` banner in `pane_text` has already been acted on, so
/// that seeing it again is not news even after its fence was reset or ran
/// out. True when `project_root` holds evidence of the same screen and the
/// pool's entry changed no earlier than that evidence was saved, or a fence
/// only a human may lift is still on the pool. Evidence newer than the entry
/// belongs to a trip that failed to reach the store, which must be retried.
///
/// Evidence of every task on the pool counts, and older evidence names no
/// task, so a caller must know by other means that this same pane was
/// already reported (`tasks` reads its own `event=limit` line).
pub fn banner_already_tripped(
    config_dir: &Path,
    project_root: &Path,
    pool: &str,
    now: OffsetDateTime,
    kind: BreakerKind,
    rule: &str,
    pane_text: &str,
) -> bool {
    let Ok(entries) = breaker_store::load(config_dir) else {
        return false;
    };
    let Some(entry) = entries.get(pool) else {
        return false;
    };
    let Some(banner) = crate::limits::banner_fingerprint(&redact(pane_text), rule) else {
        return false;
    };
    let human_fence = (entry.manual == Some(true) && entry.open != Some(false))
        || standing_human_fence(entry, kind, now).is_some();
    let changed_at = last_change_at(entry);
    pool_evidence(project_root, pool)
        .iter()
        .filter(|(_, saved_at)| human_fence || changed_at.is_some_and(|at| *saved_at <= at))
        .any(|(path, _)| evidence_shows(path, rule, &banner))
}

fn trip_with_reset(
    config_dir: &Path,
    pool: &str,
    now: OffsetDateTime,
    req: TripRequest<'_>,
    reset_override: Option<OffsetDateTime>,
) -> Result<BreakerStatus, TripError> {
    if req.vendor == "local" {
        return Err(TripError::LocalVendor);
    }
    // The Codex usage-limit banner does not name a window. Overlay the
    // kind from a fresh exhausted gauge window so a spent weekly quota
    // fences for a week instead of reopening on the 5-hour reading.
    let kind = if !req.manual && req.rule == "codex_usage_limit_reached" {
        let gauges = mv_state::gauge::load(config_dir);
        let reading = gauges
            .get(pool)
            .and_then(|entry| gauge_reading_from_entry_at(entry, now));
        kind_from_exhausted_gauge(reading.as_ref(), req.kind, now)
    } else {
        req.kind
    };
    // Asked before any evidence is saved, and again under the lock in case a
    // concurrent reader of the same pane got there first. A store that will
    // not load is left for the locked write below to report.
    if let Some(status) = breaker_store::load(config_dir)
        .ok()
        .and_then(|map| same_banner_fence(map.get(pool)?, &req, now))
    {
        return Ok(status);
    }
    let evidence_path = req
        .project_root
        .zip(req.pane_text.filter(|text| !text.is_empty()))
        .and_then(|(root, text)| {
            write_evidence(root, pool, req.task_id.unwrap_or_default(), now, text)
        });
    let escalating = is_escalating_rule(req.rule);
    let status = breaker_store::with_locked(config_dir, |map| {
        let prior = map.get(pool);
        if let Some(status) = prior.and_then(|prior| same_banner_fence(prior, &req, now)) {
            return status;
        }
        if let Some((prior, reset_at)) = prior
            .filter(|_| !req.manual)
            .and_then(|prior| Some((prior, standing_human_fence(prior, kind, now)?)))
        {
            return open_status_from_entry(prior, reset_at);
        }
        let (reset_at, trip_count, last_tripped_at) = if escalating {
            let prior_count = prior.and_then(|e| e.trip_count).unwrap_or(0);
            let prior_last = prior
                .and_then(|e| e.last_tripped_at.as_deref())
                .and_then(parse_stored_timestamp);
            let (minutes, next_count) = escalated_cooldown_minutes(prior_count, prior_last, now);
            (
                now + time::Duration::minutes(minutes),
                Some(next_count),
                Some(now),
            )
        } else {
            let flat = reset_for_kind(kind, now);
            let reset_at = req.reset_at.map_or(flat, |stated| {
                // A brief throttle does not cut short a longer fence that is
                // already running.
                prior
                    .and_then(|prior| running_reset(prior, now))
                    .map_or(stated, |running| running.max(stated))
                    .clamp(now + MIN_STATED_RESET, flat)
            });
            (reset_at, None, None)
        };

        let reset_at = reset_override.unwrap_or(reset_at);
        // Python's `breaker.trip` writes `rule` only when the caller named
        // one (`if rule is not None`). An empty string is the CLI's
        // "no classification" sentinel (`manual_trip`); omit it so the
        // store matches `{caller, kind, manual, reset_at, tripped_at, vendor}`
        // (card `20261103-b-cad0bc`).
        let rule = (!req.rule.is_empty()).then(|| req.rule.to_string());
        let entry = BreakerEntry {
            open: None,
            tripped_at: Some(format_seconds_utc(now)),
            reset_at: Some(format_seconds_utc(reset_at)),
            vendor: Some(req.vendor.to_string()),
            kind: Some(kind.as_str().to_string()),
            rule,
            caller: Some(req.caller.to_string()),
            manual: req.manual.then_some(true),
            evidence_path: evidence_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .or_else(|| req.evidence_path.map(str::to_string)),
            trip_count,
            last_tripped_at: last_tripped_at.map(format_seconds_utc),
            ..Default::default()
        };
        map.insert(pool.to_string(), entry);
        open_status_from_entry(map.get(pool).expect("just inserted"), reset_at)
    })?;
    Ok(status)
}

/// Close `pool`'s breaker, writing a tombstone (`open: false`, `closed_at`,
/// `close_reason`) rather than deleting the entry — a popped entry loses
/// the `_last_change_at` a stale gauge reading needs to be told it is
/// stale, which is the bug this tombstone shape exists to prevent
/// (`audit-dispatch-tasks-seats.md` finding 6).
pub fn reset(
    config_dir: &Path,
    pool: &str,
    now: OffsetDateTime,
    reason: &str,
) -> Result<(), breaker_store::StoreError> {
    breaker_store::with_locked(config_dir, |map| {
        // Python's `breaker.reset` replaces the whole entry with a three-field
        // tombstone (`open`/`closed_at`/`close_reason`) rather than mutating
        // the prior trip in place — leftover `kind`/`caller`/`manual` keys
        // would diverge the on-disk store from the oracle.
        map.insert(
            pool.to_string(),
            BreakerEntry {
                open: Some(false),
                closed_at: Some(format_seconds_utc(now)),
                close_reason: Some(reason.to_string()),
                ..Default::default()
            },
        );
    })?;
    Ok(())
}

/// Read current pool admission state without mutating any store.
pub fn pool_status(
    state_dir: &Path,
    pool: &str,
) -> Result<BreakerStatus, breaker_store::StoreError> {
    let now = OffsetDateTime::now_utc();
    let entries = breaker_store::load(state_dir)?;
    let gauges = mv_state::gauge::load(state_dir);
    let gauge = gauges
        .get(pool)
        .and_then(|entry| gauge_reading_from_entry_at(entry, now));
    Ok(read_status(entries.get(pool), gauge.as_ref(), now))
}

/// Same decision as [`pool_status`], but — like Python's
/// `breaker.read_status(..., read_only=False)` — persists the two
/// corrections `read_status` only computes: closing an **automatic** fence
/// after its cooldown or when a fresh gauge shows recovery, and opening a
/// pool straight from a fresh exhausted gauge with no prior trip (step 4),
/// or re-tripping an elapsed automatic fence until its exhausted windows reset.
/// A **manual** fence is never corrected this
/// way — it only ever surfaces `gauge_would_reopen` for a human to act on,
/// same as [`read_status`]. A legacy bare entry stays open until its
/// cooldown expires. Callers that must leave the store untouched (a `--read-only`/`MULTIVERSE_READ_ONLY`
/// listing) use [`pool_status`] instead.
pub fn pool_status_persisting(
    state_dir: &Path,
    pool: &str,
) -> Result<BreakerStatus, breaker_store::StoreError> {
    if std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1") {
        return pool_status(state_dir, pool);
    }
    let now = OffsetDateTime::now_utc();
    let gauge_entry = mv_state::gauge::load(state_dir).remove(pool);
    let gauge = gauge_entry
        .as_ref()
        .and_then(|entry| gauge_reading_from_entry_at(entry, now));
    let entries = breaker_store::load(state_dir)?;
    let entry = entries.get(pool);
    let (status, correction) = decide(entry, gauge.as_ref(), now);
    match (correction, entry) {
        (Correction::OpenFromGauge, _) => {
            // [`GaugeReading`] carries no vendor, so it comes from the
            // gauge's own stored entry.
            let vendor = gauge_entry.and_then(|entry| entry.vendor);
            open_from_gauge(state_dir, pool, entry, status, vendor, now)
        }
        (Correction::Close { reason, resets_at }, Some(entry)) => {
            close_automatic(state_dir, pool, entry, resets_at, now, reason)
        }
        _ => Ok(status),
    }
}

/// The pool's status as the stores now stand, for a correction that lost a
/// race with another writer.
fn reread_status(
    state_dir: &Path,
    pool: &str,
    now: OffsetDateTime,
) -> Result<BreakerStatus, breaker_store::StoreError> {
    let entries = breaker_store::load(state_dir)?;
    let gauge = mv_state::gauge::load(state_dir)
        .get(pool)
        .and_then(|entry| gauge_reading_from_entry_at(entry, now));
    Ok(read_status(entries.get(pool), gauge.as_ref(), now))
}

/// Persist a computed automatic close, retaining the trip's history. The
/// compare under the breaker lock prevents overwriting a concurrent trip.
/// No Herdr calls or fleet/project locks are taken inside its write span,
/// so dispatch can call this with a fleet/project lock already held.
fn close_automatic(
    state_dir: &Path,
    pool: &str,
    expected: &BreakerEntry,
    resets_at: Option<OffsetDateTime>,
    now: OffsetDateTime,
    reason: &str,
) -> Result<BreakerStatus, breaker_store::StoreError> {
    let wrote = breaker_store::with_locked(state_dir, |map| {
        if map.get(pool) != Some(expected) {
            return false;
        }
        let current = map.get_mut(pool).expect("just matched Some(expected)");
        current.open = Some(false);
        current.closed_at = Some(format_seconds_utc(now));
        current.close_reason = Some(reason.to_string());
        if let Some(resets_at) = resets_at {
            current.reset_at = Some(format_seconds_utc(resets_at));
        }
        true
    })?;
    if !wrote {
        return reread_status(state_dir, pool, now);
    }
    Ok(BreakerStatus::closed())
}

/// Persist `status`, the fence an exhausted gauge opened or renewed over
/// `expected`. Mirrors Python's `_trip_from_gauge`'s own read-decide-write,
/// including its same-race fallback.
fn open_from_gauge(
    state_dir: &Path,
    pool: &str,
    expected: Option<&BreakerEntry>,
    status: BreakerStatus,
    vendor: Option<String>,
    now: OffsetDateTime,
) -> Result<BreakerStatus, breaker_store::StoreError> {
    let wrote = breaker_store::with_locked(state_dir, |map| {
        if map.get(pool) != expected {
            return false;
        }
        map.insert(
            pool.to_string(),
            BreakerEntry {
                tripped_at: Some(format_seconds_utc(now)),
                reset_at: status.reset_at.map(format_seconds_utc),
                vendor,
                kind: status.kind.clone(),
                caller: status.caller.clone(),
                ..Default::default()
            },
        );
        true
    })?;
    if !wrote {
        return reread_status(state_dir, pool, now);
    }
    Ok(status)
}

/// Human-readable reason used by the account listing. Mirrors Python's
/// `_availability` why-not plus `accounts._breaker_why_suffix`: a budget
/// trip uses a colon and "no automatic reset"; a timed trip uses a comma
/// and "resets {timestamp}" with no "at" (`accounts.py` ~1195-1212).
/// `rule`/`kind`/`vendor`/`caller` each add their own clause when present,
/// `gauge_would_reopen` appends one further clause once a fresh gauge
/// reading would have closed this breaker were it not a manual fence, and
/// a store entry carrying none of those (written before any of those
/// fields existed) reads as "reason not recorded" rather than a bare,
/// unexplained reset time.
pub fn describe(pool: &str, status: &BreakerStatus) -> String {
    let body = match status.reset_at {
        Some(reset) if reset.year() == NO_AUTOMATIC_RESET_YEAR => {
            format!(
                "breaker open for pool '{pool}': no automatic reset — a human has to resolve this and run `accounts reset`"
            )
        }
        Some(reset) => format!(
            "breaker open for pool '{pool}', resets {}",
            format_seconds_utc(reset)
        ),
        None => format!("breaker open for pool '{pool}': reset time unknown"),
    };
    let mut detail = Vec::new();
    // An empty `rule` (`manual_trip`'s own sentinel for "no classification
    // was made") reads as absent, same as Python's `rule=None` — never a
    // literal `rule=` clause with nothing after the `=`.
    if let Some(rule) = status.rule.as_deref().filter(|rule| !rule.is_empty()) {
        detail.push(format!("rule={rule}"));
    }
    if let Some(kind) = &status.kind {
        detail.push(format!("kind={kind}"));
    }
    if let Some(vendor) = &status.vendor {
        detail.push(format!("vendor={vendor}"));
    }
    if let Some(caller) = &status.caller {
        detail.push(format!("tripped by {caller}"));
    }
    if status.gauge_would_reopen {
        detail.push("gauge shows open; manual fence held".to_owned());
    }
    let suffix = if detail.is_empty() {
        "; reason not recorded".to_owned()
    } else {
        format!("; {}", detail.join(", "))
    };
    format!("{body}{suffix}")
}

/// Why [`manual_trip`] failed before it ever reached the store.
#[derive(Debug, thiserror::Error)]
pub enum ManualTripError {
    /// The `--kind` argument was not one of `rolling`, `weekly`, `budget`.
    #[error("unknown breaker kind {0:?}; expected rolling, weekly, or budget")]
    Kind(String),
    /// The `--until` argument did not parse as a timestamp.
    #[error("invalid breaker reset timestamp {0:?}")]
    Until(String),
    /// The underlying trip itself failed (e.g. `vendor == "local"`).
    #[error(transparent)]
    Trip(#[from] TripError),
}

/// Operator trips retain the explicit reset override in the same atomic write.
pub fn manual_trip(
    state_dir: &Path,
    pool: &str,
    vendor: &str,
    kind: Option<&str>,
    until: Option<&str>,
) -> Result<BreakerStatus, ManualTripError> {
    let kind = match kind.unwrap_or("rolling") {
        "rolling" => BreakerKind::Rolling,
        "weekly" => BreakerKind::Weekly,
        "budget" => BreakerKind::Budget,
        other => return Err(ManualTripError::Kind(other.to_owned())),
    };
    let reset = until
        .map(|value| {
            parse_stored_timestamp(value).ok_or_else(|| ManualTripError::Until(value.to_owned()))
        })
        .transpose()?;
    Ok(trip_with_reset(
        state_dir,
        pool,
        OffsetDateTime::now_utc(),
        TripRequest {
            vendor,
            kind,
            // Card `20261102-b-430436`: an operator's `accounts trip` never
            // names a classification rule in Python either (`cli.py`'s own
            // `breaker.trip(...)` call passes no `rule=` at all, so it
            // defaults to `None`) — `manuality` is already carried by
            // `manual: true` below, independent of this field. Empty, not
            // a placeholder word like the `"manual"` this used to read:
            // `describe` treats an empty rule as "none recorded", exactly
            // like Python's `None` does, rather than fabricating a
            // classification that was never made.
            rule: "",
            caller: "cmd_accounts",
            evidence_path: None,
            pane_text: None,
            project_root: None,
            task_id: None,
            manual: true,
            reset_at: None,
        },
        reset,
    )?)
}

/// Operator reset: closes `pool` with the fixed `"manual reset"` reason.
pub fn manual_reset(state_dir: &Path, pool: &str) -> Result<(), breaker_store::StoreError> {
    // Python's `breaker.reset` hardcodes `close_reason: "manual reset"`,
    // independent of the CLI caller name recorded on a trip.
    reset(state_dir, pool, OffsetDateTime::now_utc(), "manual reset")
}

/// Correlates one wall-clock reading with one `Instant` reading, so this
/// module's wall-clock decisions ([`read_status`]'s `reset_at`) can be
/// expressed as the `Instant` [`selector::BreakerQuery`] requires without
/// this module depending on `Instant` for anything else. The same trick
/// `_returns_soon` relies on from the other direction (there, dispatch
/// already has an `Instant` "now" and needs no wall clock at all); here, the
/// breaker decides in wall-clock terms and the caller needs an `Instant`
/// back, so the bridge carries both readings of the same instant.
#[derive(Debug, Clone, Copy)]
pub struct ClockBridge {
    pub wall_now: OffsetDateTime,
    pub instant_now: Instant,
}

impl ClockBridge {
    /// A bridge anchored to the real clock: `instant_now` and `wall_now` are
    /// read back to back, so the two readings describe the same instant to
    /// within a function call's worth of drift.
    pub fn now() -> Self {
        Self {
            wall_now: OffsetDateTime::now_utc(),
            instant_now: Instant::now(),
        }
    }

    /// `wall`, expressed as an `Instant` relative to this bridge's anchor.
    /// Saturates at `instant_now` rather than panicking or wrapping if
    /// `wall` is far enough in the past that the equivalent `Instant` would
    /// underflow — this only ever feeds a reset time into `ResetAt::At`,
    /// where a saturated "already passed" instant is exactly as correct as
    /// the real one would have been.
    fn to_instant(self, wall: OffsetDateTime) -> Instant {
        let delta = wall - self.wall_now;
        if delta.is_negative() {
            self.instant_now
                .checked_sub(delta.unsigned_abs())
                .unwrap_or(self.instant_now)
        } else {
            self.instant_now + delta.unsigned_abs()
        }
    }
}

/// Same owner-liveness judgment as [`with_active_trial`], but returning the
/// full `(task_id, token)` pair [`selector::TrialClaim`] needs rather than
/// just the task id — nothing before [`StoreBreakerQuery`] needed the token
/// back out of a status read, only the trial lifecycle functions that
/// already take it as an argument.
fn active_trial_claim(
    entry: &BreakerEntry,
    now: OffsetDateTime,
    is_pane_live: impl FnOnce(&str) -> bool,
) -> Option<selector::TrialClaim> {
    let claimed_at = entry
        .trial_claimed_at
        .as_deref()
        .and_then(parse_stored_timestamp)?;
    let task_id = entry.trial_task_id.clone()?;
    let token = entry.trial_token.clone()?;
    let within_timeout = now - claimed_at <= TRIAL_TIMEOUT;
    let pane_live = entry.trial_pane_id.as_deref().is_some_and(is_pane_live);
    (within_timeout || pane_live).then_some(selector::TrialClaim { task_id, token })
}

/// A fresh, unguessable trial-claim token — this module's equivalent of
/// Python's `uuid.uuid4().hex`, without taking on a UUID dependency for this
/// one call site. Not a cryptographic guarantee (`RandomState` is not a CSPRNG),
/// which is fine here: the token is a capability check against concurrent
/// dispatches racing the same half-open pool, not a secrecy boundary, and
/// `RandomState::new()`'s own per-instance random keys already make it
/// unguessable in practice. The atomic counter only guarantees two tokens
/// minted in the same process never collide even if two calls landed in the
/// same instant.
fn generate_trial_token() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let first = RandomState::new().hash_one((counter, pid));
    let second = RandomState::new().hash_one((pid, counter));
    format!("{first:016x}{second:016x}")
}

/// The real [`selector::BreakerQuery`], backed by `breaker-state.json` via
/// [`read_status`]/[`claim_trial`] and bridged onto `Instant` via
/// [`ClockBridge`]. `gauge_for_pool` and `is_pane_live` are injected rather
/// than read from a fixed location, the same way [`with_active_trial`]
/// takes its liveness check as a parameter — this module stays free of a
/// Herdr dependency of its own; a caller wires in a real gauge store read
/// and a real pane-liveness check.
pub struct StoreBreakerQuery<'a, G, L> {
    pub config_dir: &'a Path,
    pub clock: ClockBridge,
    pub gauge_for_pool: G,
    pub is_pane_live: L,
}

impl<'a, G, L> StoreBreakerQuery<'a, G, L>
where
    G: Fn(&str) -> Option<GaugeReading>,
    L: Fn(&str) -> bool,
{
    /// Opt into automatic-close persistence for dispatch selection.
    /// The base query stays read-only for `check` and other snapshot callers.
    pub fn persisting(self) -> PersistingStoreBreakerQuery<'a, G, L> {
        PersistingStoreBreakerQuery {
            query: self,
            persist: true,
            preview_claims: false,
        }
    }

    /// Same decision as [`claim_trial`], using [`breaker_store::load`]
    /// rather than [`breaker_store::with_locked`] — the latter always
    /// rewrites the store even when the callback does not mutate it.
    fn preview_claim_trial(
        &self,
        pool: &str,
        task_id: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, breaker_store::StoreError> {
        let map = breaker_store::load(self.config_dir)?;
        let default = BreakerEntry::default();
        let entry = map.get(pool).unwrap_or(&default);
        let gauge = (self.gauge_for_pool)(pool);
        let token = token
            .map(str::to_string)
            .unwrap_or_else(generate_trial_token);
        Ok(trial_claim_would_succeed(
            entry,
            self.clock.wall_now,
            task_id,
            &token,
            gauge.as_ref(),
            &self.is_pane_live,
        )
        .ok()
        .map(|()| token))
    }

    fn status_with_persistence(
        &self,
        pool: &str,
        persist: bool,
    ) -> Result<selector::BreakerStatus, breaker_store::StoreError> {
        let map = breaker_store::load(self.config_dir)?;
        let gauge = (self.gauge_for_pool)(pool);
        let now = self.clock.wall_now;
        let (mut status, correction) = decide(map.get(pool), gauge.as_ref(), now);
        // Only closes are written here; an exhausted gauge fences this
        // selection without a store entry.
        if let (true, Correction::Close { reason, resets_at }, Some(entry)) =
            (persist, correction, map.get(pool))
        {
            status = close_automatic(self.config_dir, pool, entry, resets_at, now, reason)?;
        }
        if !status.open {
            return Ok(selector::BreakerStatus::CLOSED);
        }
        let (reset_at, reset_display) = match status.reset_at {
            Some(t) if t.year() == NO_AUTOMATIC_RESET_YEAR => {
                (selector::ResetAt::NoAutomaticReset, None)
            }
            Some(t) => (
                selector::ResetAt::At(self.clock.to_instant(t)),
                Some(format_seconds_utc(t)),
            ),
            None => (selector::ResetAt::None, None),
        };
        let trial_claimed_by = if status.half_open {
            let map = if persist {
                breaker_store::load(self.config_dir)?
            } else {
                map
            };
            map.get(pool).and_then(|entry| {
                active_trial_claim(entry, self.clock.wall_now, &self.is_pane_live)
            })
        } else {
            None
        };
        Ok(selector::BreakerStatus {
            open: true,
            half_open: status.half_open,
            reset_at,
            reset_display,
            trial_claimed_by,
        })
    }
}

/// Dispatch's persisting adapter. Snapshot users retain [`StoreBreakerQuery`].
pub struct PersistingStoreBreakerQuery<'a, G, L> {
    query: StoreBreakerQuery<'a, G, L>,
    persist: bool,
    preview_claims: bool,
}

impl<G, L> PersistingStoreBreakerQuery<'_, G, L> {
    /// Disable status and trial-claim writes for a dispatch preview while
    /// keeping the same query.
    pub fn with_persistence(mut self, persist: bool) -> Self {
        self.persist = persist;
        self
    }

    /// Answer a trial claim without taking it, while automatic closes still
    /// persist. For a queue drain's probe, which holds no lock: a claim it
    /// took and gave back could refuse a concurrent drain's real one.
    pub fn with_claim_preview(mut self, preview: bool) -> Self {
        self.preview_claims = preview;
        self
    }
}

impl<G, L> selector::BreakerQuery for PersistingStoreBreakerQuery<'_, G, L>
where
    G: Fn(&str) -> Option<GaugeReading>,
    L: Fn(&str) -> bool,
{
    fn status(&self, pool: &str) -> Result<selector::BreakerStatus, breaker_store::StoreError> {
        let persist = self.persist && std::env::var("MULTIVERSE_READ_ONLY").as_deref() != Ok("1");
        self.query.status_with_persistence(pool, persist)
    }

    fn claim_trial(
        &self,
        pool: &str,
        task_id: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, breaker_store::StoreError> {
        if std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1") {
            return Ok(None);
        }
        if !self.persist || self.preview_claims {
            return self.query.preview_claim_trial(pool, task_id, token);
        }
        selector::BreakerQuery::claim_trial(&self.query, pool, task_id, token)
    }
}

impl<G, L> selector::BreakerQuery for StoreBreakerQuery<'_, G, L>
where
    G: Fn(&str) -> Option<GaugeReading>,
    L: Fn(&str) -> bool,
{
    fn status(&self, pool: &str) -> Result<selector::BreakerStatus, breaker_store::StoreError> {
        self.status_with_persistence(pool, false)
    }

    fn claim_trial(
        &self,
        pool: &str,
        task_id: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, breaker_store::StoreError> {
        let gauge = (self.gauge_for_pool)(pool);
        let token = token
            .map(str::to_string)
            .unwrap_or_else(generate_trial_token);
        match claim_trial(
            self.config_dir,
            pool,
            self.clock.wall_now,
            task_id,
            &token,
            gauge.as_ref(),
            &self.is_pane_live,
        ) {
            Ok(Ok(())) => Ok(Some(token)),
            Ok(Err(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn damaged_and_directory_breaker_state_refuse_status_trials_and_selection() {
        use selector::BreakerQuery;
        for directory in [false, true] {
            let dir = mv_core::test_support::private_tempdir();
            let root = dir.path().canonicalize().unwrap();
            let path = breaker_store::store_path(&root);
            if directory {
                fs::create_dir(&path).unwrap();
            } else {
                fs::write(&path, b"{not json").unwrap();
            }
            let query = StoreBreakerQuery {
                config_dir: &root,
                clock: ClockBridge::now(),
                gauge_for_pool: |_: &str| None,
                is_pane_live: |_: &str| false,
            };
            for error in [
                pool_status(&root, "pool").unwrap_err(),
                pool_status_persisting(&root, "pool").unwrap_err(),
                query.status("pool").unwrap_err(),
                query.preview_claim_trial("pool", "task", None).unwrap_err(),
                query.claim_trial("pool", "task", None).unwrap_err(),
            ] {
                assert!(
                    matches!(&error, breaker_store::StoreError::Unreadable { path: named, .. } if named == &path)
                );
                assert!(error.to_string().contains("aside to reset"));
            }
            let query = query.persisting();
            assert!(query.status("pool").is_err());
            let chain = [usable_seat("first", "pool"), usable_seat("second", "other")];
            let params = select_params("task", None);
            let error = selector::select(&chain, &params, &query, Instant::now()).unwrap_err();
            assert_eq!(
                error.skipped.len(),
                1,
                "must not fall back after a store error"
            );
            assert_eq!(error.skipped[0].cause, selector::Cause::AdmissionState);
            assert!(error.to_string().contains(&path.display().to_string()));
            if directory {
                assert!(path.is_dir());
            } else {
                assert_eq!(fs::read(&path).unwrap(), b"{not json");
            }
        }
    }

    #[test]
    fn missing_breaker_state_keeps_status_and_preview_defaults_without_creating_store() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let query = StoreBreakerQuery {
            config_dir: &root,
            clock: ClockBridge::now(),
            gauge_for_pool: |_: &str| None,
            is_pane_live: |_: &str| false,
        };
        assert!(!pool_status(&root, "pool").unwrap().open);
        assert!(!pool_status_persisting(&root, "pool").unwrap().open);
        assert!(query
            .preview_claim_trial("pool", "task", None)
            .unwrap()
            .is_none());
        assert!(!breaker_store::store_path(&root).exists());
    }

    #[test]
    fn manual_budget_trip_and_reset_round_trip_from_a_missing_store() {
        let dir = mv_core::test_support::private_tempdir();
        assert!(!pool_status(dir.path(), "codex:test").unwrap().open);
        manual_trip(dir.path(), "codex:test", "codex", Some("budget"), None).unwrap();
        let status = pool_status(dir.path(), "codex:test").unwrap();
        assert_eq!(describe("codex:test", &status), "breaker open for pool 'codex:test': no automatic reset — a human has to resolve this and run `accounts reset`; kind=budget, vendor=codex, tripped by cmd_accounts");
        assert!(status.manual);
        manual_reset(dir.path(), "codex:test").unwrap();
        assert!(!pool_status(dir.path(), "codex:test").unwrap().open);
        let store = breaker_store::load(dir.path()).unwrap();
        assert_eq!(store["codex:test"].open, Some(false));
        assert!(store["codex:test"].closed_at.is_some());
        assert_eq!(
            store["codex:test"].close_reason.as_deref(),
            Some("manual reset")
        );
        assert!(
            store["codex:test"].tripped_at.is_none()
                && store["codex:test"].kind.is_none()
                && store["codex:test"].caller.is_none()
                && store["codex:test"].manual.is_none(),
            "reset replaces the trip with a three-field tombstone, matching Python"
        );
    }

    /// Card `20261103-b-cad0bc`: Python's `accounts trip` never writes a
    /// `rule` key (`breaker.trip` is called with `rule` defaulting to
    /// `None`). An empty-string sentinel must not leak into the store.
    #[test]
    fn manual_trip_omits_empty_rule_from_the_store() {
        let dir = mv_core::test_support::private_tempdir();
        manual_trip(dir.path(), "codex:test", "codex", Some("weekly"), None).unwrap();
        let text = std::fs::read_to_string(breaker_store::store_path(dir.path())).unwrap();
        assert!(
            !text.contains("\"rule\""),
            "manual trip must omit rule, not write an empty string: {text}"
        );
        let store = breaker_store::load(dir.path()).unwrap();
        assert_eq!(store["codex:test"].rule, None);
        assert_eq!(store["codex:test"].caller.as_deref(), Some("cmd_accounts"));
        assert_eq!(store["codex:test"].kind.as_deref(), Some("weekly"));
        assert_eq!(store["codex:test"].manual, Some(true));
    }

    /// `manual_trip` names no classification rule (`rule: ""`), matching
    /// Python's own `accounts trip`, which never passes `rule=` to
    /// `breaker.trip` either — `describe` must not turn that sentinel
    /// into a bare, meaningless `rule=` clause.
    #[test]
    fn describe_treats_an_empty_rule_as_absent_not_a_bare_clause() {
        let status = BreakerStatus {
            reset_at: Some(datetime!(2030-01-01 00:00:00 UTC)),
            rule: Some(String::new()),
            vendor: Some("codex".to_owned()),
            ..BreakerStatus::closed()
        };
        assert_eq!(
            describe("codex:test", &status),
            "breaker open for pool 'codex:test', resets 2030-01-01T00:00:00+00:00; vendor=codex"
        );
    }

    #[test]
    fn describe_names_a_store_entry_with_none_of_the_four_reason_fields_as_not_recorded() {
        let status = BreakerStatus {
            reset_at: Some(datetime!(2030-01-01 00:00:00 UTC)),
            ..BreakerStatus::closed()
        };
        assert_eq!(
            describe("codex:test", &status),
            "breaker open for pool 'codex:test', resets 2030-01-01T00:00:00+00:00; reason not recorded"
        );
    }

    #[test]
    fn describe_appends_the_gauge_would_reopen_clause_once() {
        let status = BreakerStatus {
            reset_at: Some(datetime!(2030-01-01 00:00:00 UTC)),
            vendor: Some("codex".to_owned()),
            gauge_would_reopen: true,
            ..BreakerStatus::closed()
        };
        assert_eq!(
            describe("codex:test", &status),
            "breaker open for pool 'codex:test', resets 2030-01-01T00:00:00+00:00; vendor=codex, gauge shows open; manual fence held"
        );
    }

    #[test]
    fn manual_trip_honors_until_and_rejects_invalid_input_before_writing() {
        let dir = mv_core::test_support::private_tempdir();
        assert!(manual_trip(dir.path(), "pool", "codex", Some("typo"), None).is_err());
        assert!(manual_trip(dir.path(), "pool", "codex", None, Some("bad time")).is_err());
        assert!(breaker_store::load(dir.path()).unwrap().is_empty());
        let until = "2030-01-01T00:00:00Z";
        let status = manual_trip(dir.path(), "pool", "codex", Some("budget"), Some(until)).unwrap();
        assert_eq!(status.reset_at, parse_stored_timestamp(until));
        assert_eq!(
            pool_status(dir.path(), "pool").unwrap().reset_at,
            status.reset_at
        );
        assert!(manual_trip(dir.path(), "local", "local", None, None).is_err());
    }

    /// Writes one `GaugeEntry` for `pool` straight to the gauge store, the
    /// same on-disk shape `pool_status_persisting` reads back via
    /// `mv_state::gauge::load`.
    fn save_gauge(
        state_dir: &Path,
        pool: &str,
        vendor: &str,
        percent_left: f64,
        observed_at: OffsetDateTime,
    ) {
        let mut map = mv_state::gauge::GaugeMap::new();
        map.insert(
            pool.to_string(),
            GaugeEntry {
                vendor: Some(vendor.to_string()),
                percent_left: Some(percent_left),
                observed_at: Some(format_seconds_utc(observed_at)),
                ..Default::default()
            },
        );
        mv_state::gauge::save(state_dir, &map).unwrap();
    }

    #[test]
    fn pool_status_persisting_closes_and_persists_an_automatic_gauge_reopen() {
        let dir = mv_core::test_support::private_tempdir();
        let now = OffsetDateTime::now_utc();
        let mut map = BreakerMap::new();
        map.insert(
            "codex:test".to_string(),
            BreakerEntry {
                tripped_at: Some(format_seconds_utc(now - time::Duration::hours(2))),
                reset_at: Some(format_seconds_utc(now + time::Duration::hours(3))),
                vendor: Some("codex".to_string()),
                kind: Some("rolling".to_string()),
                caller: Some("runner".to_string()),
                ..Default::default()
            },
        );
        breaker_store::save(dir.path(), &map).unwrap();
        save_gauge(
            dir.path(),
            "codex:test",
            "codex",
            50.0,
            now - time::Duration::minutes(5),
        );

        let status = pool_status_persisting(dir.path(), "codex:test").unwrap();
        assert!(
            !status.open,
            "a fresh positive gauge reading must close an automatic fence"
        );

        let stored = breaker_store::load(dir.path()).unwrap();
        let entry = &stored["codex:test"];
        assert_eq!(entry.open, Some(false));
        assert_eq!(
            entry.close_reason.as_deref(),
            Some("gauge shows window open")
        );
        assert_eq!(
            entry.vendor.as_deref(),
            Some("codex"),
            "the correction mutates the entry in place; it must not lose prior history"
        );
        assert_eq!(entry.caller.as_deref(), Some("runner"));

        // Idempotent: a second read sees the already-closed tombstone and
        // makes no further change.
        assert!(
            !pool_status_persisting(dir.path(), "codex:test")
                .unwrap()
                .open
        );
        assert_eq!(
            breaker_store::load(dir.path()).unwrap()["codex:test"],
            *entry
        );
    }

    // Revert: allow a gauge recovery to close manual entries and this stored
    // fence changes instead of only reporting gauge_would_reopen.
    #[test]
    fn pool_status_persisting_never_writes_over_a_manual_fence() {
        let dir = mv_core::test_support::private_tempdir();
        let now = OffsetDateTime::now_utc();
        let mut map = BreakerMap::new();
        map.insert(
            "codex:test".to_string(),
            BreakerEntry {
                tripped_at: Some(format_seconds_utc(now - time::Duration::hours(2))),
                reset_at: Some(format_seconds_utc(now + time::Duration::hours(3))),
                vendor: Some("codex".to_string()),
                manual: Some(true),
                ..Default::default()
            },
        );
        breaker_store::save(dir.path(), &map).unwrap();
        save_gauge(
            dir.path(),
            "codex:test",
            "codex",
            50.0,
            now - time::Duration::minutes(5),
        );

        let status = pool_status_persisting(dir.path(), "codex:test").unwrap();
        assert!(status.open, "a manual fence is never silently overridden");
        assert!(status.gauge_would_reopen);

        let stored = breaker_store::load(dir.path()).unwrap();
        assert_eq!(
            stored["codex:test"], map["codex:test"],
            "a manual entry must be left byte-for-byte untouched"
        );
    }

    #[test]
    fn pool_status_persisting_opens_and_persists_a_fresh_exhausted_gauge() {
        let dir = mv_core::test_support::private_tempdir();
        let now = OffsetDateTime::now_utc();
        assert!(breaker_store::load(dir.path()).unwrap().is_empty());
        save_gauge(dir.path(), "chatgpt:codex", "codex", 0.0, now);

        let status = pool_status_persisting(dir.path(), "chatgpt:codex").unwrap();
        assert!(status.open);
        assert_eq!(status.caller.as_deref(), Some("gauge exhausted"));

        let stored = breaker_store::load(dir.path()).unwrap();
        let entry = &stored["chatgpt:codex"];
        assert!(entry.tripped_at.is_some());
        assert_eq!(entry.kind.as_deref(), Some("rolling"));
        assert_eq!(entry.caller.as_deref(), Some("gauge exhausted"));
        assert_eq!(
            entry.vendor.as_deref(),
            Some("codex"),
            "the persisted trip must carry the gauge's own vendor, not drop it \
             the way `GaugeReading` (with no vendor field of its own) would"
        );
    }

    // Revert: remove the freshness gate in trip_from_gauge and the past-reset
    // and six-hour readings below incorrectly fence an available pool.
    #[test]
    fn stale_exhausted_readings_never_trip_or_retrip() {
        let now = datetime!(2026-12-08 12:00:00 UTC);
        let stale = [
            GaugeReading {
                percent_left: 0.0,
                observed_at: now - time::Duration::minutes(5),
                resets_at: Some(now - time::Duration::minutes(1)),
                window_minutes: None,
                window_kind: BreakerKind::Rolling,
                secondary: None,
            },
            GaugeReading {
                percent_left: 0.0,
                observed_at: now - time::Duration::hours(6),
                resets_at: Some(now + time::Duration::hours(2)),
                window_minutes: None,
                window_kind: BreakerKind::Rolling,
                secondary: None,
            },
            gauge(0.0, now - time::Duration::hours(7)),
        ];
        let expired = BreakerEntry {
            tripped_at: Some(format_seconds_utc(now - time::Duration::hours(8))),
            reset_at: Some(format_seconds_utc(now - time::Duration::minutes(1))),
            ..Default::default()
        };
        let closed = BreakerEntry {
            open: Some(false),
            closed_at: expired.tripped_at.clone(),
            ..Default::default()
        };
        for reading in stale {
            assert!(trip_from_gauge(Some(&reading), None, now).is_none());
            for entry in [None, Some(&expired), Some(&closed)] {
                assert!(
                    !read_status(entry, Some(&reading), now).open,
                    "{entry:?} {reading:?}"
                );
            }
        }
        assert!(
            read_status(None, Some(&gauge(0.0, now)), now).open,
            "a fresh exhausted reading still fences the pool"
        );
    }

    // Revert: bypass the shared staleness helper in the stored-entry parser
    // and a short expired window (or one older than six hours) stays usable.
    #[test]
    fn stored_gauge_freshness_uses_the_boards_window_boundaries() {
        let now = datetime!(2026-12-08 12:00:00 UTC);
        let mut entry = GaugeEntry {
            percent_left: Some(0.0),
            observed_at: Some(format_seconds_utc(now - time::Duration::minutes(30))),
            resets_at: Some(format_seconds_utc(now + time::Duration::hours(2))),
            window_minutes: Some(30),
            ..Default::default()
        };
        assert!(gauge_reading_from_entry_at(&entry, now).is_none());
        entry.window_minutes = Some(60);
        assert!(gauge_reading_from_entry_at(&entry, now).is_some());
        entry.window_minutes = Some(0);
        assert!(gauge_reading_from_entry_at(&entry, now).is_some());
        entry.observed_at = Some(format_seconds_utc(now - time::Duration::hours(6)));
        assert!(gauge_reading_from_entry_at(&entry, now).is_none());
        entry.observed_at = Some(format_seconds_utc(now));
        entry.resets_at = Some(format_seconds_utc(now));
        assert!(gauge_reading_from_entry_at(&entry, now).is_none());
        // Unknown observation time keeps the display's historical fail-open
        // age rule, but cannot supply a breaker GaugeReading.
        assert!(!gauge_is_stale(None, None, None, now));
        entry.observed_at = None;
        entry.resets_at = None;
        assert!(gauge_reading_from_entry_at(&entry, now).is_none());
    }

    // Revert: stop filtering read_status's gauge and this old positive reading
    // closes a still-current automatic fence (or suggests reopening a manual one).
    #[test]
    fn stale_positive_readings_cannot_reopen_a_fence() {
        let now = datetime!(2026-12-08 12:00:00 UTC);
        let mut entry = BreakerEntry {
            tripped_at: Some(format_seconds_utc(now - time::Duration::hours(8))),
            reset_at: Some(format_seconds_utc(now + time::Duration::hours(1))),
            ..Default::default()
        };
        let reading = gauge(80.0, now - time::Duration::hours(7));
        assert!(read_status(Some(&entry), Some(&reading), now).open);
        entry.manual = Some(true);
        let status = read_status(Some(&entry), Some(&reading), now);
        assert!(status.open);
        assert!(!status.gauge_would_reopen);
    }

    // Revert: return only the computed close when an automatic cooldown passes
    // and the persisted entry remains open. Removing freshness also re-trips it.
    #[test]
    fn expired_automatic_fence_persists_closed_without_retripping_a_stale_zero() {
        for old_observation in [false, true] {
            let dir = mv_core::test_support::private_tempdir();
            let now = OffsetDateTime::now_utc();
            let entry = BreakerEntry {
                tripped_at: Some(format_seconds_utc(now - time::Duration::hours(8))),
                reset_at: Some(format_seconds_utc(now - time::Duration::minutes(1))),
                vendor: Some("codex".into()),
                rule: Some("quota".into()),
                ..Default::default()
            };
            breaker_store::save(
                dir.path(),
                &BreakerMap::from([("pool".into(), entry.clone())]),
            )
            .unwrap();
            let gauge = GaugeEntry {
                percent_left: Some(0.0),
                observed_at: Some(format_seconds_utc(
                    now - if old_observation {
                        time::Duration::hours(7)
                    } else {
                        time::Duration::minutes(5)
                    },
                )),
                resets_at: Some(format_seconds_utc(
                    now + if old_observation {
                        time::Duration::hours(2)
                    } else {
                        -time::Duration::minutes(1)
                    },
                )),
                ..Default::default()
            };
            mv_state::gauge::save(
                dir.path(),
                &mv_state::gauge::GaugeMap::from([("pool".into(), gauge)]),
            )
            .unwrap();
            let before = fs::read(breaker_store::store_path(dir.path())).unwrap();
            assert!(!pool_status(dir.path(), "pool").unwrap().open);
            assert_eq!(
                fs::read(breaker_store::store_path(dir.path())).unwrap(),
                before
            );
            assert!(!pool_status_persisting(dir.path(), "pool").unwrap().open);
            let stored = &breaker_store::load(dir.path()).unwrap()["pool"];
            assert_eq!(stored.open, Some(false));
            assert_eq!(stored.rule, entry.rule);
            assert_eq!(stored.vendor, entry.vendor);
            assert_eq!(stored.close_reason.as_deref(), Some("cooldown elapsed"));
            assert!(stored.closed_at.is_some());
            let closed = fs::read(breaker_store::store_path(dir.path())).unwrap();
            assert!(!pool_status_persisting(dir.path(), "pool").unwrap().open);
            assert_eq!(
                fs::read(breaker_store::store_path(dir.path())).unwrap(),
                closed
            );
        }
    }

    // Revert: drop close_automatic's expected-entry comparison and this stale
    // recovery overwrites a newer manual fence inside the breaker lock.
    #[test]
    fn automatic_close_does_not_overwrite_a_newer_manual_fence() {
        let dir = mv_core::test_support::private_tempdir();
        let now = OffsetDateTime::now_utc();
        let automatic = BreakerEntry {
            tripped_at: Some(format_seconds_utc(now - time::Duration::hours(2))),
            reset_at: Some(format_seconds_utc(now + time::Duration::hours(2))),
            ..Default::default()
        };
        let manual = BreakerEntry {
            manual: Some(true),
            ..automatic.clone()
        };
        breaker_store::save(
            dir.path(),
            &BreakerMap::from([("pool".into(), manual.clone())]),
        )
        .unwrap();
        let status = close_automatic(
            dir.path(),
            "pool",
            &automatic,
            None,
            now,
            "gauge shows window open",
        )
        .unwrap();
        assert!(status.open);
        assert!(status.manual);
        assert_eq!(breaker_store::load(dir.path()).unwrap()["pool"], manual);
    }

    // Revert: use read_status alone in the persisting adapter and the query
    // reports CLOSED while leaving the stored automatic trip open.
    #[test]
    fn dispatch_query_persists_recovery_but_snapshot_query_does_not() {
        use selector::BreakerQuery;
        for expired in [false, true] {
            let dir = mv_core::test_support::private_tempdir();
            let now = OffsetDateTime::now_utc();
            let entry = BreakerEntry {
                tripped_at: Some(format_seconds_utc(now - time::Duration::hours(2))),
                reset_at: Some(format_seconds_utc(
                    now + if expired {
                        -time::Duration::minutes(1)
                    } else {
                        time::Duration::hours(2)
                    },
                )),
                ..Default::default()
            };
            breaker_store::save(dir.path(), &BreakerMap::from([("pool".into(), entry)])).unwrap();
            let reading = (!expired).then(|| gauge(80.0, now - time::Duration::minutes(5)));
            let query = StoreBreakerQuery {
                config_dir: dir.path(),
                clock: ClockBridge {
                    wall_now: now,
                    instant_now: Instant::now(),
                },
                gauge_for_pool: |_: &str| reading,
                is_pane_live: |_: &str| panic!("automatic recovery must not call Herdr"),
            };
            let before = fs::read(breaker_store::store_path(dir.path())).unwrap();
            assert_eq!(
                query.status("pool").unwrap(),
                selector::BreakerStatus::CLOSED
            );
            assert_eq!(
                fs::read(breaker_store::store_path(dir.path())).unwrap(),
                before
            );
            let query = query.persisting().with_persistence(false);
            assert_eq!(
                query.status("pool").unwrap(),
                selector::BreakerStatus::CLOSED
            );
            assert_eq!(
                fs::read(breaker_store::store_path(dir.path())).unwrap(),
                before
            );
            assert_eq!(
                query.with_persistence(true).status("pool").unwrap(),
                selector::BreakerStatus::CLOSED
            );
            assert_eq!(
                breaker_store::load(dir.path()).unwrap()["pool"].open,
                Some(false)
            );
        }
    }

    // Run only this test in a child with its own environment and one test
    // thread. Mutating the parent's environment under a local mutex would
    // still race every other breaker test that reads MULTIVERSE_READ_ONLY.
    // Revert: remove the adapter's environment gate; persist=true then
    // writes the recovered close and changes the stored bytes below.
    #[test]
    fn persisting_query_honors_read_only_environment_with_persistence_enabled() {
        use selector::BreakerQuery;
        const CHILD: &str = "MULTIVERSE_TEST_BREAKER_READ_ONLY_CHILD";
        if std::env::var(CHILD).as_deref() != Ok("1") {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "breaker::tests::persisting_query_honors_read_only_environment_with_persistence_enabled",
                    "--test-threads=1",
                ])
                .env(CHILD, "1")
                .env("MULTIVERSE_READ_ONLY", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "stdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        assert_eq!(std::env::var("MULTIVERSE_READ_ONLY").as_deref(), Ok("1"));
        let dir = mv_core::test_support::private_tempdir();
        let now = OffsetDateTime::now_utc();
        let entry = BreakerEntry {
            open: Some(true),
            tripped_at: Some(format_seconds_utc(now - time::Duration::hours(2))),
            reset_at: Some(format_seconds_utc(now + time::Duration::hours(2))),
            ..Default::default()
        };
        breaker_store::save(dir.path(), &BreakerMap::from([("pool".into(), entry)])).unwrap();
        let query = StoreBreakerQuery {
            config_dir: dir.path(),
            clock: ClockBridge {
                wall_now: now,
                instant_now: Instant::now(),
            },
            gauge_for_pool: |_: &str| Some(gauge(80.0, now - time::Duration::minutes(5))),
            is_pane_live: |_: &str| panic!("automatic recovery must not call Herdr"),
        }
        .persisting();
        assert!(query.persist);
        let before = fs::read(breaker_store::store_path(dir.path())).unwrap();
        assert_eq!(
            query.status("pool").unwrap(),
            selector::BreakerStatus::CLOSED
        );
        assert_eq!(
            fs::read(breaker_store::store_path(dir.path())).unwrap(),
            before
        );
    }

    // Revert: use now_utc in the race fallback's stored-gauge parser. The
    // historical query clock sees recovery; the real clock sees stale data.
    #[test]
    fn query_race_fallback_uses_its_bridge_clock_for_stored_gauge_freshness() {
        use selector::BreakerQuery;
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2020-01-01 12:00:00 UTC);
        let automatic = BreakerEntry {
            open: Some(true),
            tripped_at: Some(format_seconds_utc(now - time::Duration::hours(2))),
            reset_at: Some(format_seconds_utc(now + time::Duration::hours(2))),
            ..Default::default()
        };
        let concurrent = BreakerEntry {
            rule: Some("concurrent trip".into()),
            ..automatic.clone()
        };
        breaker_store::save(dir.path(), &BreakerMap::from([("pool".into(), automatic)])).unwrap();
        save_gauge(
            dir.path(),
            "pool",
            "codex",
            80.0,
            now - time::Duration::minutes(5),
        );
        let query = StoreBreakerQuery {
            config_dir: dir.path(),
            clock: ClockBridge {
                wall_now: now,
                instant_now: Instant::now(),
            },
            gauge_for_pool: |_: &str| {
                // status has already read the expected automatic entry.
                breaker_store::save(
                    dir.path(),
                    &BreakerMap::from([("pool".into(), concurrent.clone())]),
                )
                .unwrap();
                Some(gauge(80.0, now - time::Duration::minutes(5)))
            },
            is_pane_live: |_: &str| panic!("automatic recovery must not call Herdr"),
        }
        .persisting();
        assert_eq!(
            query.status("pool").unwrap(),
            selector::BreakerStatus::CLOSED
        );
        assert_eq!(breaker_store::load(dir.path()).unwrap()["pool"], concurrent);
        // The step-4 compare-failure path must use the same decision clock.
        let exhausted = gauge(0.0, now);
        assert!(
            !open_from_gauge(
                dir.path(),
                "pool",
                None,
                read_status(None, Some(&exhausted), now),
                None,
                now
            )
            .unwrap()
            .open
        );
    }

    // Revert: drop window_minutes from fresh_gauge. A short-window reading
    // then stays usable for six hours when injected directly into a query.
    #[test]
    fn query_freshness_uses_bridge_clock_and_the_gauges_short_window() {
        use selector::BreakerQuery;
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2020-01-01 12:00:00 UTC);
        let entry = BreakerEntry {
            open: Some(true),
            tripped_at: Some(format_seconds_utc(now - time::Duration::hours(2))),
            reset_at: Some(format_seconds_utc(now + time::Duration::hours(2))),
            ..Default::default()
        };
        breaker_store::save(dir.path(), &BreakerMap::from([("pool".into(), entry)])).unwrap();
        for (minutes, open) in [(5, false), (45, true)] {
            let reading = GaugeReading {
                window_minutes: Some(30),
                ..gauge(80.0, now - time::Duration::minutes(minutes))
            };
            let query = StoreBreakerQuery {
                config_dir: dir.path(),
                clock: ClockBridge {
                    wall_now: now,
                    instant_now: Instant::now(),
                },
                gauge_for_pool: |_: &str| Some(reading),
                is_pane_live: |_: &str| panic!("automatic recovery must not call Herdr"),
            };
            assert_eq!(query.status("pool").unwrap().open, open);
        }
    }

    fn gauge(percent_left: f64, observed_at: OffsetDateTime) -> GaugeReading {
        GaugeReading {
            percent_left,
            observed_at,
            resets_at: None,
            window_minutes: None,
            window_kind: BreakerKind::Rolling,
            secondary: None,
        }
    }

    #[test]
    fn no_entry_is_closed() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        assert_eq!(read_status(None, None, now), BreakerStatus::closed());
    }

    #[test]
    fn entry_with_unparseable_reset_at_is_closed() {
        let entry = BreakerEntry {
            tripped_at: Some("2026-11-02T10:00:00+00:00".to_string()),
            reset_at: Some("not a timestamp".to_string()),
            ..Default::default()
        };
        let now = datetime!(2026-11-02 12:00:00 UTC);
        assert!(!read_status(Some(&entry), None, now).open);
    }

    #[test]
    fn active_automatic_trip_within_window_is_open() {
        let entry = BreakerEntry {
            tripped_at: Some("2026-11-02T10:00:00+00:00".to_string()),
            reset_at: Some("2026-11-02T15:00:00+00:00".to_string()),
            rule: Some("codex_usage_limit_reached".to_string()),
            ..Default::default()
        };
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let status = read_status(Some(&entry), None, now);
        assert!(status.open);
        assert!(!status.half_open);
        assert!(!status.manual);
    }

    #[test]
    fn manual_fence_past_reset_at_is_half_open_not_closed() {
        let entry = BreakerEntry {
            tripped_at: Some("2026-11-02T06:00:00+00:00".to_string()),
            reset_at: Some("2026-11-02T10:00:00+00:00".to_string()),
            manual: Some(true),
            ..Default::default()
        };
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let status = read_status(Some(&entry), None, now);
        assert!(status.open);
        assert!(status.half_open);
        assert!(status.manual);
    }

    #[test]
    fn automatic_trip_past_reset_at_closes() {
        let entry = BreakerEntry {
            tripped_at: Some("2026-11-02T06:00:00+00:00".to_string()),
            reset_at: Some("2026-11-02T10:00:00+00:00".to_string()),
            ..Default::default()
        };
        let now = datetime!(2026-11-02 12:00:00 UTC);
        assert!(!read_status(Some(&entry), None, now).open);
    }

    #[test]
    fn fresh_gauge_reopens_an_automatic_trip_early() {
        let entry = BreakerEntry {
            tripped_at: Some("2026-11-02T10:00:00+00:00".to_string()),
            reset_at: Some("2026-11-02T15:00:00+00:00".to_string()),
            ..Default::default()
        };
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let g = gauge(50.0, datetime!(2026-11-02 11:00:00 UTC));
        assert!(!read_status(Some(&entry), Some(&g), now).open);
    }

    #[test]
    fn fresh_gauge_never_silently_closes_a_manual_fence() {
        let entry = BreakerEntry {
            tripped_at: Some("2026-11-02T10:00:00+00:00".to_string()),
            reset_at: Some("2026-11-02T15:00:00+00:00".to_string()),
            manual: Some(true),
            ..Default::default()
        };
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let g = gauge(50.0, datetime!(2026-11-02 11:00:00 UTC));
        let status = read_status(Some(&entry), Some(&g), now);
        assert!(status.open);
        assert!(!status.half_open);
        assert!(status.gauge_would_reopen);
    }

    #[test]
    fn a_stale_gauge_reading_does_not_reopen_anything() {
        let entry = BreakerEntry {
            tripped_at: Some("2026-11-02T10:00:00+00:00".to_string()),
            reset_at: Some("2026-11-02T15:00:00+00:00".to_string()),
            ..Default::default()
        };
        let now = datetime!(2026-11-02 12:00:00 UTC);
        // Observed *before* the trip: stale, must not reopen.
        let g = gauge(50.0, datetime!(2026-11-02 09:00:00 UTC));
        assert!(read_status(Some(&entry), Some(&g), now).open);
    }

    #[test]
    fn exhausted_gauge_opens_a_pool_with_no_prior_trip() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let g = gauge(0.0, now);
        let status = read_status(None, Some(&g), now);
        assert!(status.open);
        assert_eq!(status.caller.as_deref(), Some("gauge exhausted"));
        assert_eq!(status.kind.as_deref(), Some("rolling"));
    }

    #[test]
    fn exhausted_gauge_does_not_retrip_right_after_a_manual_reset() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let entry = BreakerEntry {
            open: Some(false),
            closed_at: Some(format_seconds_utc(now)),
            close_reason: Some("manual reset".to_string()),
            ..Default::default()
        };
        // A stale exhausted reading observed *before* the reset: must not
        // retrip — this is the tombstone's whole purpose.
        let g = gauge(0.0, now - time::Duration::minutes(5));
        assert!(!read_status(Some(&entry), Some(&g), now).open);
    }

    #[test]
    fn a_fresh_exhausted_gauge_after_a_reset_can_still_retrip() {
        let closed_at = datetime!(2026-11-02 12:00:00 UTC);
        let entry = BreakerEntry {
            open: Some(false),
            closed_at: Some(format_seconds_utc(closed_at)),
            ..Default::default()
        };
        let later = closed_at + time::Duration::minutes(10);
        let g = gauge(0.0, later);
        assert!(read_status(Some(&entry), Some(&g), later).open);
    }

    #[test]
    fn legacy_bare_entry_with_no_tripped_at_stays_open_until_reset_at() {
        let entry = BreakerEntry {
            reset_at: Some("2026-11-02T15:00:00+00:00".to_string()),
            ..Default::default()
        };
        let now = datetime!(2026-11-02 12:00:00 UTC);
        assert!(read_status(Some(&entry), None, now).open);
    }

    #[test]
    fn naive_timestamps_are_coerced_to_utc_not_misordered() {
        let instant = parse_stored_timestamp("2026-11-02T12:00:00").unwrap();
        assert_eq!(instant, datetime!(2026-11-02 12:00:00 UTC));
    }

    #[test]
    fn budget_cooldown_is_the_far_future_sentinel() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let reset_at = reset_for_kind(BreakerKind::Budget, now);
        assert_eq!(reset_at.year(), NO_AUTOMATIC_RESET_YEAR);
    }

    #[test]
    fn weekly_cooldown_is_seven_days() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        assert_eq!(
            reset_for_kind(BreakerKind::Weekly, now),
            now + WEEKLY_COOLDOWN
        );
    }

    #[test]
    fn escalation_climbs_five_ten_fifteen_and_holds() {
        let t0 = datetime!(2026-11-02 12:00:00 UTC);
        let (m1, c1) = escalated_cooldown_minutes(0, None, t0);
        assert_eq!((m1, c1), (5, 1));
        let t1 = t0 + time::Duration::minutes(1);
        let (m2, c2) = escalated_cooldown_minutes(c1, Some(t0), t1);
        assert_eq!((m2, c2), (10, 2));
        let t2 = t1 + time::Duration::minutes(1);
        let (m3, c3) = escalated_cooldown_minutes(c2, Some(t1), t2);
        assert_eq!((m3, c3), (15, 3));
        let t3 = t2 + time::Duration::minutes(1);
        let (m4, c4) = escalated_cooldown_minutes(c3, Some(t2), t3);
        assert_eq!((m4, c4), (15, 4));
    }

    #[test]
    fn escalation_restarts_after_a_gap_over_the_window() {
        let t0 = datetime!(2026-11-02 12:00:00 UTC);
        let later = t0 + ESCALATION_RESET_WINDOW + time::Duration::minutes(1);
        let (minutes, count) = escalated_cooldown_minutes(2, Some(t0), later);
        assert_eq!((minutes, count), (5, 1));
    }

    #[test]
    fn vendor_local_can_never_be_tripped() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let result = trip(
            dir.path(),
            "ollama",
            now,
            TripRequest {
                vendor: "local",
                kind: BreakerKind::Rolling,
                rule: "whatever",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: false,
                reset_at: None,
            },
        );
        assert!(matches!(result, Err(TripError::LocalVendor)));
    }

    fn evidence_request<'a>(root: Option<&'a Path>, text: Option<&'a str>) -> TripRequest<'a> {
        TripRequest {
            vendor: "codex",
            kind: BreakerKind::Rolling,
            rule: "codex_usage_limit_reached",
            caller: "test",
            evidence_path: None,
            pane_text: text,
            project_root: root,
            task_id: None,
            manual: false,
            reset_at: None,
        }
    }

    #[test]
    fn trip_saves_redacted_evidence_and_round_trips_its_path() {
        let config = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 06:03:04 -06:00);
        let pane = "Limit reached — café\nBearer fake-bearer-value\napi_key='fake-key-value'";
        let status = trip(
            config.path(),
            "chatgpt:codex",
            now,
            TripRequest {
                task_id: Some("20261102-scout-aaaaaa"),
                ..evidence_request(Some(project.path()), Some(pane))
            },
        )
        .unwrap();
        let path = project
            .path()
            .join(".multiverse")
            .join("evidence")
            .join("20261102T120304Z-chatgpt_codex+20261102-scout-aaaaaa+1.txt");
        assert_eq!(status.evidence_path.as_deref(), path.to_str());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "Limit reached — café\nBearer …[redacted]\napi_key='…[redacted]'"
        );
        let entries = breaker_store::load(config.path()).unwrap();
        assert_eq!(entries["chatgpt:codex"].evidence_path, status.evidence_path);
        assert_eq!(
            read_status(entries.get("chatgpt:codex"), None, now).evidence_path,
            status.evidence_path
        );
        assert!(!config.path().join(".multiverse").join("evidence").exists());
    }

    #[test]
    fn evidence_sanitizes_pool_names_to_one_filename_component() {
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        for (pool, safe) in [
            ("chatgpt:codex", "chatgpt_codex"),
            ("../../x\\y\0é", "____x_y__"),
            ("....", "__"),
            ("", "_"),
            ("pool_name-1.2", "pool_name-1.2"),
            ("a+b", "a_b"),
        ] {
            let path = write_evidence(project.path(), pool, "task", now, "pane").unwrap();
            assert_eq!(
                path.parent(),
                Some(
                    project
                        .path()
                        .join(".multiverse")
                        .join("evidence")
                        .as_path()
                )
            );
            assert_eq!(
                path.file_name().unwrap().to_str().unwrap(),
                format!("20261102T120000Z-{safe}+task+1.txt")
            );
            assert_eq!(fs::read_to_string(path).unwrap(), "pane");
        }
    }

    #[test]
    fn evidence_is_private() {
        let project = mv_core::test_support::private_tempdir();
        let directory = project.path().join(".multiverse").join("evidence");
        fs::create_dir_all(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let path = write_evidence(project.path(), "pool", "task", now, "pane").unwrap();
        assert!(mv_core::test_support::is_private(&directory));
        assert!(mv_core::test_support::is_private(&path));
    }

    // Revert: publish with write_atomic under a fixed name and the second
    // write replaces the first; follow the leaf and the victim is written.
    #[test]
    fn evidence_never_replaces_a_file_or_follows_a_leaf_symlink() {
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let save = |text: &str| write_evidence(project.path(), "pool", "task", now, text).unwrap();
        let named = |n: u32| {
            project
                .path()
                .join(".multiverse")
                .join("evidence")
                .join(format!("20261102T120000Z-pool+task+{n}.txt"))
        };
        assert_eq!(save("earlier pane"), named(1));
        assert_eq!(save("later"), named(2));
        assert_eq!(fs::read_to_string(named(1)).unwrap(), "earlier pane");
        assert_eq!(fs::read_to_string(named(2)).unwrap(), "later");

        let outside = mv_core::test_support::private_tempdir();
        let victim = outside.path().join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, named(3)).unwrap();
        // A link to a file needs a right on Windows that one to a folder does not.
        #[cfg(windows)]
        mv_core::test_support::link_dir(outside.path(), &named(3));
        assert_eq!(save("planted"), named(4));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert_eq!(fs::read_to_string(named(4)).unwrap(), "planted");
    }

    #[test]
    fn evidence_write_failure_does_not_prevent_the_trip() {
        let config = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        fs::create_dir(project.path().join(".multiverse")).unwrap();
        fs::write(
            project.path().join(".multiverse").join("evidence"),
            "not a directory",
        )
        .unwrap();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let status = trip(
            config.path(),
            "pool",
            now,
            evidence_request(Some(project.path()), Some("pane")),
        )
        .unwrap();
        assert!(status.open);
        assert_eq!(status.reset_at, Some(now + DEFAULT_COOLDOWN));
        assert_eq!(status.evidence_path, None);
        assert!(
            read_status(
                breaker_store::load(config.path()).unwrap().get("pool"),
                None,
                now
            )
            .open
        );
    }

    #[test]
    fn evidence_requires_both_nonempty_text_and_a_project() {
        let config = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        for (root, text) in [
            (None, None),
            (None, Some("pane")),
            (Some(project.path()), None),
            (Some(project.path()), Some("")),
        ] {
            let status = trip(config.path(), "pool", now, evidence_request(root, text)).unwrap();
            assert!(status.open);
            assert_eq!(status.evidence_path, None);
            assert!(!project.path().join(".multiverse").exists());
        }
        let mut request = evidence_request(Some(project.path()), Some("pane"));
        request.vendor = "local";
        assert!(matches!(
            trip(config.path(), "local", now, request),
            Err(TripError::LocalVendor)
        ));
        assert!(!project.path().join(".multiverse").exists());
    }

    #[test]
    fn trip_then_read_status_round_trips_through_the_store() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        trip(
            dir.path(),
            "chatgpt",
            now,
            TripRequest {
                vendor: "codex",
                kind: BreakerKind::Rolling,
                rule: "codex_usage_limit_reached",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: false,
                reset_at: None,
            },
        )
        .unwrap();
        let map = breaker_store::load(dir.path()).unwrap();
        let status = read_status(map.get("chatgpt"), None, now);
        assert!(status.open);
        assert!(!status.manual);
    }

    #[test]
    fn reset_writes_a_tombstone_not_a_deletion() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        trip(
            dir.path(),
            "chatgpt",
            now,
            TripRequest {
                vendor: "codex",
                kind: BreakerKind::Rolling,
                rule: "codex_usage_limit_reached",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: true,
                reset_at: None,
            },
        )
        .unwrap();
        reset(dir.path(), "chatgpt", now, "manual reset").unwrap();
        let map = breaker_store::load(dir.path()).unwrap();
        let entry = map.get("chatgpt").expect("tombstone, not a deletion");
        assert_eq!(entry.open, Some(false));
        assert_eq!(entry.close_reason.as_deref(), Some("manual reset"));
        assert!(
            entry.rule.is_none() && entry.tripped_at.is_none() && entry.kind.is_none(),
            "tombstone must not keep the prior trip's diagnostic fields"
        );
    }

    #[test]
    fn claim_trial_only_succeeds_when_half_open() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        trip(
            dir.path(),
            "chatgpt",
            now,
            TripRequest {
                vendor: "codex",
                kind: BreakerKind::Rolling,
                rule: "codex_usage_limit_reached",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: false,
                reset_at: None,
            },
        )
        .unwrap();
        // Not manual, so never half-open: claim must refuse.
        let result = claim_trial(
            dir.path(),
            "chatgpt",
            now,
            "task-1",
            "token-1",
            None,
            |_| false,
        )
        .unwrap();
        assert_eq!(result, Err(ClaimRefused::NotHalfOpen));
    }

    #[test]
    fn claim_trial_succeeds_once_half_open_and_refuses_a_second_claimant() {
        let dir = mv_core::test_support::private_tempdir();
        let trip_time = datetime!(2026-11-02 06:00:00 UTC);
        trip(
            dir.path(),
            "chatgpt",
            trip_time,
            TripRequest {
                vendor: "codex",
                kind: BreakerKind::Rolling,
                rule: "manual fence",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: true,
                reset_at: None,
            },
        )
        .unwrap();
        // Force past reset_at by resetting the stored reset_at backward.
        breaker_store::with_locked(dir.path(), |map| {
            map.get_mut("chatgpt").unwrap().reset_at =
                Some(format_seconds_utc(trip_time + time::Duration::minutes(1)));
        })
        .unwrap();
        let now = trip_time + time::Duration::hours(1);

        let first = claim_trial(
            dir.path(),
            "chatgpt",
            now,
            "task-1",
            "token-1",
            None,
            |_| false,
        )
        .unwrap();
        assert_eq!(first, Ok(()));

        let second = claim_trial(
            dir.path(),
            "chatgpt",
            now,
            "task-2",
            "token-2",
            None,
            |_| false,
        )
        .unwrap();
        assert_eq!(second, Err(ClaimRefused::AlreadyClaimed));

        // The same (task_id, token) re-claiming is idempotent, not refused.
        let same = claim_trial(
            dir.path(),
            "chatgpt",
            now,
            "task-1",
            "token-1",
            None,
            |_| false,
        )
        .unwrap();
        assert_eq!(same, Ok(()));
    }

    #[test]
    fn owns_trial_requires_exact_token_match() {
        let entry = BreakerEntry {
            manual: Some(true),
            trial_task_id: Some("task-1".to_string()),
            trial_token: Some("token-1".to_string()),
            ..Default::default()
        };
        assert!(owns_trial(&entry, "task-1", "token-1"));
        assert!(!owns_trial(&entry, "task-1", "wrong-token"));
        assert!(!owns_trial(&entry, "other-task", "token-1"));
    }

    #[test]
    fn release_trial_clears_fields_without_closing_the_pool() {
        let dir = mv_core::test_support::private_tempdir();
        breaker_store::with_locked(dir.path(), |map| {
            map.insert(
                "chatgpt".to_string(),
                BreakerEntry {
                    manual: Some(true),
                    trial_task_id: Some("task-1".to_string()),
                    trial_token: Some("token-1".to_string()),
                    reset_at: Some("2026-11-02T15:00:00+00:00".to_string()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        let released = release_trial(dir.path(), "chatgpt", "task-1", "token-1").unwrap();
        assert!(released);
        let map = breaker_store::load(dir.path()).unwrap();
        let entry = &map["chatgpt"];
        assert_eq!(entry.trial_task_id, None);
        assert_ne!(entry.open, Some(false));
    }

    #[test]
    fn with_active_trial_fails_open_on_a_flaky_liveness_check() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let entry = BreakerEntry {
            manual: Some(true),
            trial_task_id: Some("task-1".to_string()),
            trial_pane_id: Some("pane-1".to_string()),
            trial_claimed_at: Some(format_seconds_utc(
                now - TRIAL_TIMEOUT - time::Duration::hours(1),
            )),
            ..Default::default()
        };
        let status = BreakerStatus {
            half_open: true,
            ..BreakerStatus::closed()
        };
        // Past the timeout, but the caller reports liveness as true (a
        // flaky Herdr call failing open), so the trial is still active.
        let filled = with_active_trial(status, &entry, now, |_pane| true);
        assert_eq!(filled.trial_task_id.as_deref(), Some("task-1"));
    }

    #[test]
    fn open_pools_lists_only_pools_currently_open() {
        let mut map = BreakerMap::new();
        map.insert(
            "chatgpt".to_string(),
            BreakerEntry {
                tripped_at: Some("2026-11-02T10:00:00+00:00".to_string()),
                reset_at: Some("2026-11-02T15:00:00+00:00".to_string()),
                ..Default::default()
            },
        );
        map.insert("claude".to_string(), BreakerEntry::default());
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let open = open_pools(&map, |_pool| None, now);
        assert_eq!(open, vec!["chatgpt"]);
    }

    #[test]
    fn clock_bridge_converts_a_wall_clock_offset_to_the_same_relative_instant() {
        let bridge = ClockBridge {
            wall_now: datetime!(2026-11-02 12:00:00 UTC),
            instant_now: Instant::now(),
        };
        let future = bridge.wall_now + time::Duration::hours(2);
        assert_eq!(
            bridge.to_instant(future),
            bridge.instant_now + std::time::Duration::from_secs(2 * 3600)
        );
    }

    #[test]
    fn clock_bridge_converts_a_past_wall_clock_offset_the_same_way() {
        let bridge = ClockBridge {
            wall_now: datetime!(2026-11-02 12:00:00 UTC),
            instant_now: Instant::now(),
        };
        let past = bridge.wall_now - time::Duration::minutes(30);
        assert_eq!(
            bridge.to_instant(past),
            bridge.instant_now - std::time::Duration::from_secs(30 * 60)
        );
    }

    #[test]
    fn store_breaker_query_reports_closed_for_an_absent_pool() {
        use super::selector::BreakerQuery;
        let dir = mv_core::test_support::private_tempdir();
        let store = StoreBreakerQuery {
            config_dir: dir.path(),
            clock: ClockBridge::now(),
            gauge_for_pool: |_: &str| None,
            is_pane_live: |_: &str| false,
        };
        assert_eq!(
            store.status("nope").unwrap(),
            selector::BreakerStatus::CLOSED
        );
    }

    #[test]
    fn store_breaker_query_maps_the_budget_sentinel_to_no_automatic_reset() {
        use super::selector::BreakerQuery;
        let dir = mv_core::test_support::private_tempdir();
        manual_trip(dir.path(), "codex:test", "codex", Some("budget"), None).unwrap();
        let store = StoreBreakerQuery {
            config_dir: dir.path(),
            clock: ClockBridge::now(),
            gauge_for_pool: |_: &str| None,
            is_pane_live: |_: &str| false,
        };
        let status = store.status("codex:test").unwrap();
        assert!(status.open);
        assert!(matches!(
            status.reset_at,
            selector::ResetAt::NoAutomaticReset
        ));
    }

    #[test]
    fn store_breaker_query_reports_half_open_with_no_active_trial_as_claimable() {
        use super::selector::BreakerQuery;
        let dir = mv_core::test_support::private_tempdir();
        let trip_time = datetime!(2026-11-02 06:00:00 UTC);
        trip(
            dir.path(),
            "chatgpt",
            trip_time,
            TripRequest {
                vendor: "codex",
                kind: BreakerKind::Rolling,
                rule: "manual fence",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: true,
                reset_at: None,
            },
        )
        .unwrap();
        // Force past reset_at by resetting the stored reset_at backward.
        breaker_store::with_locked(dir.path(), |map| {
            map.get_mut("chatgpt").unwrap().reset_at =
                Some(format_seconds_utc(trip_time + time::Duration::minutes(1)));
        })
        .unwrap();
        let wall_now = trip_time + time::Duration::hours(1);
        let store = StoreBreakerQuery {
            config_dir: dir.path(),
            clock: ClockBridge {
                wall_now,
                instant_now: Instant::now(),
            },
            gauge_for_pool: |_: &str| None,
            is_pane_live: |_: &str| false,
        };
        let status = store.status("chatgpt").unwrap();
        assert!(status.open);
        assert!(status.half_open);
        assert!(status.trial_claimed_by.is_none());
    }

    #[test]
    fn store_breaker_query_claim_trial_mints_a_token_and_refuses_a_second_claimant() {
        use super::selector::BreakerQuery;
        let dir = mv_core::test_support::private_tempdir();
        let trip_time = datetime!(2026-11-02 06:00:00 UTC);
        trip(
            dir.path(),
            "chatgpt",
            trip_time,
            TripRequest {
                vendor: "codex",
                kind: BreakerKind::Rolling,
                rule: "manual fence",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: true,
                reset_at: None,
            },
        )
        .unwrap();
        breaker_store::with_locked(dir.path(), |map| {
            map.get_mut("chatgpt").unwrap().reset_at =
                Some(format_seconds_utc(trip_time + time::Duration::minutes(1)));
        })
        .unwrap();
        let wall_now = trip_time + time::Duration::hours(1);
        let store = StoreBreakerQuery {
            config_dir: dir.path(),
            clock: ClockBridge {
                wall_now,
                instant_now: Instant::now(),
            },
            gauge_for_pool: |_: &str| None,
            is_pane_live: |_: &str| false,
        };

        let token = store
            .claim_trial("chatgpt", "task-1", None)
            .unwrap()
            .expect("a half-open pool with no active trial must mint a token");
        assert!(!token.is_empty());

        // The same owner re-presenting its own token is idempotent.
        let same = store
            .claim_trial("chatgpt", "task-1", Some(&token))
            .unwrap();
        assert_eq!(same.as_deref(), Some(token.as_str()));

        // A different task, with no token, is refused — the trial is live.
        assert!(store
            .claim_trial("chatgpt", "task-2", None)
            .unwrap()
            .is_none());

        let status = store.status("chatgpt").unwrap();
        let claim = status.trial_claimed_by.expect("claim recorded on status");
        assert_eq!(claim.task_id, "task-1");
        assert_eq!(claim.token, token);
    }

    #[test]
    fn store_breaker_query_claim_trial_refuses_a_pool_that_is_not_half_open() {
        use super::selector::BreakerQuery;
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        trip(
            dir.path(),
            "chatgpt",
            now,
            TripRequest {
                vendor: "codex",
                kind: BreakerKind::Rolling,
                rule: "codex_usage_limit_reached",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: false,
                reset_at: None,
            },
        )
        .unwrap();
        let store = StoreBreakerQuery {
            config_dir: dir.path(),
            clock: ClockBridge {
                wall_now: now,
                instant_now: Instant::now(),
            },
            gauge_for_pool: |_: &str| None,
            is_pane_live: |_: &str| false,
        };
        assert!(store
            .claim_trial("chatgpt", "task-1", None)
            .unwrap()
            .is_none());
    }

    #[test]
    fn recent_evidence_is_none_with_no_evidence_at_all() {
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-18 12:00:00 UTC);
        assert!(recent_evidence(&[project.path()], "chatgpt:codex", now).is_none());
    }

    #[test]
    fn recent_evidence_counts_only_the_matching_pool_within_the_window() {
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-18 12:00:00 UTC);
        write_evidence(
            project.path(),
            "chatgpt:codex",
            "task",
            now - time::Duration::days(1),
            "first",
        )
        .unwrap();
        let latest = write_evidence(
            project.path(),
            "chatgpt:codex",
            "task",
            now - time::Duration::hours(1),
            "second",
        )
        .unwrap();
        // An 8-day-old file is outside the 7-day window and must not count.
        write_evidence(
            project.path(),
            "chatgpt:codex",
            "task",
            now - time::Duration::days(8),
            "stale",
        )
        .unwrap();
        // A different pool's evidence must not bleed into this count.
        write_evidence(
            project.path(),
            "chatgpt:other",
            "task",
            now - time::Duration::hours(2),
            "unrelated pool",
        )
        .unwrap();

        let summary =
            recent_evidence(&[project.path()], "chatgpt:codex", now).expect("two recent files");
        assert_eq!(summary.count, 2);
        assert_eq!(summary.earliest_at, now - time::Duration::days(1));
        assert_eq!(summary.latest_at, now - time::Duration::hours(1));
        assert_eq!(summary.latest_path, latest);

        let other =
            recent_evidence(&[project.path()], "chatgpt:other", now).expect("one matching file");
        assert_eq!(other.count, 1);

        assert!(recent_evidence(&[project.path()], "no-such-pool", now).is_none());
    }

    #[test]
    fn recent_evidence_spans_every_project_root_passed_in() {
        let project_a = mv_core::test_support::private_tempdir();
        let project_b = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-18 12:00:00 UTC);
        write_evidence(
            project_a.path(),
            "pool",
            "task",
            now - time::Duration::hours(3),
            "a",
        )
        .unwrap();
        write_evidence(
            project_b.path(),
            "pool",
            "task",
            now - time::Duration::hours(1),
            "b",
        )
        .unwrap();

        let summary = recent_evidence(&[project_a.path(), project_b.path()], "pool", now)
            .expect("evidence from both roots");
        assert_eq!(summary.count, 2);
        assert_eq!(summary.earliest_at, now - time::Duration::hours(3));
        assert_eq!(summary.latest_at, now - time::Duration::hours(1));
    }

    /// Card `20261118-b-c328a3` M3: `fs::read_dir` on a symlinked
    /// *directory* lists the target's own entries, so a project root
    /// whose `.multiverse/evidence` is a symlink elsewhere must never be
    /// walked at all — the same posture `hostdisk::dir_size` already
    /// takes for a lane's `target/`. Revert check: drop the
    /// `symlink_metadata`/`is_symlink` guard on `evidence_dir` and this
    /// fails (count becomes 1, pulled from outside the project).
    #[test]
    fn recent_evidence_ignores_a_symlinked_evidence_directory() {
        let outside = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-18 12:00:00 UTC);
        write_evidence(
            outside.path(),
            "chatgpt:codex",
            "task",
            now - time::Duration::hours(1),
            "outside",
        )
        .unwrap();

        let project = mv_core::test_support::private_tempdir();
        fs::create_dir_all(project.path().join(".multiverse")).unwrap();
        mv_core::test_support::link_dir(
            &outside.path().join(".multiverse").join("evidence"),
            &project.path().join(".multiverse").join("evidence"),
        );

        assert!(
            recent_evidence(&[project.path()], "chatgpt:codex", now).is_none(),
            "a symlinked evidence directory must never be walked"
        );
    }

    /// Card `20261118-b-c328a3` M3: a regular-file symlink *inside* a
    /// real evidence directory, named to match the counted pattern, must
    /// be skipped the same way — its bytes live wherever the link
    /// points, never read here, but the count and `latest:` path would
    /// otherwise mislead. Revert check: drop the per-entry
    /// `symlink_metadata`/`is_symlink` guard and this fails (count
    /// becomes 1).
    #[test]
    fn recent_evidence_skips_a_symlinked_file_dirent() {
        let outside = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-18 12:00:00 UTC);
        let real = write_evidence(
            outside.path(),
            "chatgpt:codex",
            "task",
            now - time::Duration::hours(1),
            "outside",
        )
        .unwrap();

        let project = mv_core::test_support::private_tempdir();
        let directory = project.path().join(".multiverse").join("evidence");
        fs::create_dir_all(&directory).unwrap();
        let stamp = format_seconds_utc(now - time::Duration::hours(1))
            .replace("+00:00", "Z")
            .replace(['-', ':'], "");
        let link = directory.join(format!("{stamp}-chatgpt_codex.txt"));
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, link).unwrap();
        // A link to a file needs a right on Windows that one to a folder does not.
        #[cfg(windows)]
        mv_core::test_support::link_dir(real.parent().unwrap(), &link);

        assert!(
            recent_evidence(&[project.path()], "chatgpt:codex", now).is_none(),
            "a symlinked file dirent must never be counted"
        );
    }

    fn file_hashes(root: &Path) -> std::collections::BTreeMap<PathBuf, u64> {
        fn walk(dir: &Path, root: &Path, out: &mut std::collections::BTreeMap<PathBuf, u64>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            let mut entries: Vec<_> = entries.map(|e| e.unwrap()).collect();
            entries.sort_by_key(|e| e.file_name());
            for entry in entries {
                let path = entry.path();
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    Err(_) => continue,
                };
                if meta.is_dir() {
                    walk(&path, root, out);
                } else if meta.is_file() {
                    let bytes = fs::read(&path).unwrap();
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    std::hash::Hasher::write(&mut hasher, &bytes);
                    out.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::hash::Hasher::finish(&hasher),
                    );
                }
            }
        }
        let mut out = std::collections::BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    fn open_manual_pool_past_reset(dir: &Path, pool: &str, trip_time: OffsetDateTime) {
        trip(
            dir,
            pool,
            trip_time,
            TripRequest {
                vendor: "codex",
                kind: BreakerKind::Rolling,
                rule: "manual fence",
                caller: "test",
                evidence_path: None,
                pane_text: None,
                project_root: None,
                task_id: None,
                manual: true,
                reset_at: None,
            },
        )
        .unwrap();
        breaker_store::with_locked(dir, |map| {
            map.get_mut(pool).unwrap().reset_at =
                Some(format_seconds_utc(trip_time + time::Duration::minutes(1)));
        })
        .unwrap();
    }

    fn persisting_query(
        config_dir: &Path,
        wall_now: OffsetDateTime,
    ) -> PersistingStoreBreakerQuery<'_, impl Fn(&str) -> Option<GaugeReading>, impl Fn(&str) -> bool>
    {
        StoreBreakerQuery {
            config_dir,
            clock: ClockBridge {
                wall_now,
                instant_now: Instant::now(),
            },
            gauge_for_pool: |_: &str| None,
            is_pane_live: |_: &str| false,
        }
        .persisting()
    }

    fn usable_seat(name: &str, pool: &str) -> selector::Seat {
        selector::Seat {
            name: name.to_string(),
            vendor: "codex".to_string(),
            pool: pool.to_string(),
            kind: "codex".to_string(),
            available: true,
            unavailable_reason: None,
            unavailable_until: None,
            lent: true,
            has_model: true,
            roles_allowed: None,
            max_brief_chars: None,
            has_command: true,
            cap: None,
            open_count: None,
            quota_primary_percent: None,
            quota_secondary_percent: None,
            local_alive: None,
        }
    }

    fn select_params<'a>(task_id: &'a str, token: Option<&'a str>) -> selector::SelectParams<'a> {
        selector::SelectParams {
            role: "builder",
            reviewer_role: "critic",
            nexus_role: "nexus",
            exclude_vendors: &[],
            task_len_chars: 100,
            floors: selector::QuotaFloors::default(),
            policy: selector::FallbackPolicy::Degrade,
            task_id,
            trial_token: token,
            project: "sandbox",
        }
    }

    // Revert: drop the persist=false branch in PersistingStoreBreakerQuery::claim_trial
    // and this writes a trial claim (config hashes change) for a free half-open pool.
    #[test]
    fn persisting_query_without_persistence_previews_a_free_half_open_trial_without_writing() {
        use super::selector::BreakerQuery;
        let config_dir = mv_core::test_support::private_tempdir();
        let state_dir = mv_core::test_support::private_tempdir();
        fs::write(state_dir.path().join("marker"), b"state").unwrap();
        let trip_time = datetime!(2026-11-02 06:00:00 UTC);
        open_manual_pool_past_reset(config_dir.path(), "chatgpt", trip_time);
        let wall_now = trip_time + time::Duration::hours(1);
        let before_config = file_hashes(config_dir.path());
        let before_state = file_hashes(state_dir.path());

        let query = persisting_query(config_dir.path(), wall_now).with_persistence(false);
        let token = query
            .claim_trial("chatgpt", "20261102-builder-aaaaaa", None)
            .unwrap()
            .expect("a free half-open trial must preview as claimable");
        assert!(!token.is_empty());

        let chain = [usable_seat("author", "chatgpt")];
        let params = select_params("20261102-builder-aaaaaa", None);
        let selected = selector::select(&chain, &params, &query, Instant::now())
            .expect("a free half-open seat must be selected");
        assert_eq!(selected.seat.name, "author");
        assert!(
            selected.trial_token.is_some(),
            "the preview must still carry a trial token so selection matches a real dispatch"
        );

        assert_eq!(file_hashes(config_dir.path()), before_config);
        assert_eq!(file_hashes(state_dir.path()), before_state);
        let stored = breaker_store::load(config_dir.path()).unwrap();
        assert!(stored["chatgpt"].trial_task_id.is_none());
        assert!(stored["chatgpt"].trial_token.is_none());
        assert!(stored["chatgpt"].trial_claimed_at.is_none());
    }

    // Revert: ignore `preview_claims` in PersistingStoreBreakerQuery::claim_trial
    // and a queue drain's unlocked probe takes the trial.
    #[test]
    fn a_claim_preview_answers_like_a_claim_without_taking_the_trial() {
        use super::selector::BreakerQuery;
        let config_dir = mv_core::test_support::private_tempdir();
        let trip_time = datetime!(2026-12-25 06:00:00 UTC);
        open_manual_pool_past_reset(config_dir.path(), "chatgpt", trip_time);
        let wall_now = trip_time + time::Duration::hours(1);
        let probe = persisting_query(config_dir.path(), wall_now).with_claim_preview(true);
        assert!(probe
            .claim_trial("chatgpt", "20261225-builder-aaaaaa", None)
            .unwrap()
            .is_some());
        let stored = breaker_store::load(config_dir.path()).unwrap();
        assert!(stored["chatgpt"].trial_task_id.is_none());

        let real = persisting_query(config_dir.path(), wall_now);
        assert!(real
            .claim_trial("chatgpt", "20261225-builder-bbbbbb", None)
            .unwrap()
            .is_some());
        assert!(probe
            .claim_trial("chatgpt", "20261225-builder-aaaaaa", None)
            .unwrap()
            .is_none());
    }

    // Revert: persist=false claim_trial that always returns Some (or always None)
    // either writes a second claim or selects a seat another dispatch already holds.
    #[test]
    fn persisting_query_without_persistence_skips_a_trial_held_by_another_dispatch_without_writing()
    {
        use super::selector::BreakerQuery;
        let config_dir = mv_core::test_support::private_tempdir();
        let state_dir = mv_core::test_support::private_tempdir();
        fs::write(state_dir.path().join("marker"), b"state").unwrap();
        let trip_time = datetime!(2026-11-02 06:00:00 UTC);
        open_manual_pool_past_reset(config_dir.path(), "chatgpt", trip_time);
        let wall_now = trip_time + time::Duration::hours(1);
        let wrote = claim_trial(
            config_dir.path(),
            "chatgpt",
            wall_now,
            "20261102-builder-bbbbbb",
            "held-token",
            None,
            |_| false,
        )
        .unwrap();
        assert_eq!(wrote, Ok(()));

        let before_config = file_hashes(config_dir.path());
        let before_state = file_hashes(state_dir.path());
        let query = persisting_query(config_dir.path(), wall_now).with_persistence(false);
        assert!(
            query
                .claim_trial("chatgpt", "20261102-builder-aaaaaa", None)
                .unwrap()
                .is_none(),
            "another dispatch's unexpired trial must preview as unclaimable"
        );

        let chain = [
            usable_seat("author", "chatgpt"),
            usable_seat("other", "claude"),
        ];
        let params = select_params("20261102-builder-aaaaaa", None);
        let preview = selector::select(&chain, &params, &query, Instant::now())
            .expect("the second seat is closed and usable");
        assert_eq!(preview.seat.name, "other");
        assert_eq!(preview.skipped.len(), 1);
        assert_eq!(preview.skipped[0].seat, "author");
        let preview_reason = preview.skipped[0].reason.clone();

        let real_query = persisting_query(config_dir.path(), wall_now).with_persistence(true);
        let real = selector::select(&chain, &params, &real_query, Instant::now())
            .expect("a real dispatch skips the held trial the same way");
        assert_eq!(real.seat.name, "other");
        assert_eq!(real.skipped[0].reason, preview_reason);
        assert_eq!(preview_reason, "HALF-OPEN (trial: 20261102-builder-bbbbbb)");

        assert_eq!(file_hashes(config_dir.path()), before_config);
        assert_eq!(file_hashes(state_dir.path()), before_state);
        let stored = breaker_store::load(config_dir.path()).unwrap();
        assert_eq!(
            stored["chatgpt"].trial_task_id.as_deref(),
            Some("20261102-builder-bbbbbb")
        );
        assert_eq!(stored["chatgpt"].trial_token.as_deref(), Some("held-token"));
    }

    #[test]
    fn persisting_query_without_persistence_reconfirms_an_owned_trial_without_writing() {
        use super::selector::BreakerQuery;
        let config_dir = mv_core::test_support::private_tempdir();
        let trip_time = datetime!(2026-11-02 06:00:00 UTC);
        open_manual_pool_past_reset(config_dir.path(), "chatgpt", trip_time);
        let wall_now = trip_time + time::Duration::hours(1);
        assert_eq!(
            claim_trial(
                config_dir.path(),
                "chatgpt",
                wall_now,
                "20261102-builder-aaaaaa",
                "owned-token",
                None,
                |_| false,
            )
            .unwrap(),
            Ok(())
        );
        let before = file_hashes(config_dir.path());
        let query = persisting_query(config_dir.path(), wall_now).with_persistence(false);
        assert_eq!(
            query
                .claim_trial("chatgpt", "20261102-builder-aaaaaa", Some("owned-token"))
                .unwrap()
                .as_deref(),
            Some("owned-token")
        );
        assert_eq!(file_hashes(config_dir.path()), before);
    }

    fn stored_entry(kind: Option<&str>, now: OffsetDateTime) -> BreakerEntry {
        BreakerEntry {
            tripped_at: Some(format_seconds_utc(now - time::Duration::hours(2))),
            reset_at: Some(format_seconds_utc(now + time::Duration::hours(3))),
            vendor: Some("claude".into()),
            kind: kind.map(str::to_string),
            caller: Some("dispatch".into()),
            ..Default::default()
        }
    }

    /// A stored gauge read five minutes ago, one `(percent_left, label)`
    /// per window.
    fn two_window_gauge(
        vendor: &str,
        primary: (f64, Option<&str>),
        secondary: Option<(f64, Option<&str>)>,
        now: OffsetDateTime,
    ) -> GaugeEntry {
        GaugeEntry {
            vendor: Some(vendor.into()),
            percent_left: Some(primary.0),
            label: primary.1.map(str::to_string),
            observed_at: Some(format_seconds_utc(now - time::Duration::minutes(5))),
            percent_left_secondary: secondary.map(|(left, _)| left),
            label_secondary: secondary.and_then(|(_, label)| label.map(str::to_string)),
            ..Default::default()
        }
    }

    // Revert: drop trip_with_reset's standing_human_fence check and the
    // rolling banner replaces the week-long manual fence.
    #[test]
    fn automatic_trip_keeps_a_running_manual_fence() {
        let dir = mv_core::test_support::private_tempdir();
        manual_trip(dir.path(), "pool", "codex", Some("weekly"), None).unwrap();
        breaker_store::with_locked(dir.path(), |map| {
            map.get_mut("pool").unwrap().trial_task_id = Some("earlier-trial".into());
        })
        .unwrap();
        let before = breaker_store::load(dir.path()).unwrap();
        let now = OffsetDateTime::now_utc();
        let status = trip(dir.path(), "pool", now, evidence_request(None, None)).unwrap();
        assert!(status.open && status.manual);
        assert_eq!(status.kind.as_deref(), Some("weekly"));
        assert_eq!(breaker_store::load(dir.path()).unwrap(), before);

        // A person can still replace their own fence.
        let replaced = manual_trip(dir.path(), "pool", "codex", Some("budget"), None).unwrap();
        assert_eq!(replaced.kind.as_deref(), Some("budget"));
    }

    // Revert: test the manual flag alone in standing_human_fence and the
    // failed trial leaves the pool half-open instead of fencing it again.
    #[test]
    fn automatic_trip_replaces_a_half_open_manual_fence_after_a_failed_trial() {
        let dir = mv_core::test_support::private_tempdir();
        let trip_time = datetime!(2026-11-02 06:00:00 UTC);
        open_manual_pool_past_reset(dir.path(), "pool", trip_time);
        let now = trip_time + time::Duration::hours(1);
        claim_trial(dir.path(), "pool", now, "task", "token", None, |_| false)
            .unwrap()
            .unwrap();
        trip(dir.path(), "pool", now, evidence_request(None, None)).unwrap();
        let stored = &breaker_store::load(dir.path()).unwrap()["pool"];
        assert_eq!(stored.manual, None);
        assert_eq!(stored.trial_task_id, None);
        let status = read_status(Some(stored), None, now);
        assert!(status.open && !status.half_open);
        assert_eq!(status.reset_at, Some(now + DEFAULT_COOLDOWN));
    }

    // Revert: drop the budget half of standing_human_fence and a rolling
    // banner turns the budget fence into one that closes in five hours.
    #[test]
    fn automatic_rolling_trip_keeps_an_automatic_budget_fence() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let budget = TripRequest {
            kind: BreakerKind::Budget,
            rule: "",
            ..evidence_request(None, None)
        };
        trip(dir.path(), "pool", now, budget).unwrap();
        let before = breaker_store::load(dir.path()).unwrap();
        let later = now + time::Duration::minutes(1);
        let status = trip(dir.path(), "pool", later, evidence_request(None, None)).unwrap();
        assert_eq!(status.kind.as_deref(), Some("budget"));
        assert_eq!(breaker_store::load(dir.path()).unwrap(), before);
    }

    // Revert: ignore TripRequest::reset_at and every case below reads five
    // hours; drop the clamp and the first and last cases escape its bounds.
    #[test]
    fn trip_honours_the_vendors_stated_reset_within_bounds() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        for (stated, expected) in [
            (Some(time::Duration::seconds(8)), MIN_STATED_RESET),
            (Some(-time::Duration::hours(1)), MIN_STATED_RESET),
            (
                Some(time::Duration::minutes(20)),
                time::Duration::minutes(20),
            ),
            (Some(time::Duration::days(30)), DEFAULT_COOLDOWN),
            (None, DEFAULT_COOLDOWN),
        ] {
            let dir = mv_core::test_support::private_tempdir();
            let request = TripRequest {
                rule: "claude_rate_limit_error",
                reset_at: stated.map(|wait| now + wait),
                ..evidence_request(None, None)
            };
            let status = trip(dir.path(), "pool", now, request).unwrap();
            assert_eq!(status.reset_at, Some(now + expected), "{stated:?}");
            let stored = &breaker_store::load(dir.path()).unwrap()["pool"];
            assert_eq!(
                stored.reset_at.as_deref().and_then(parse_stored_timestamp),
                Some(now + expected)
            );
        }
    }

    // Revert: use the stated reset without looking at the running fence and
    // a "Retry in 8s" reopens a pool that was out for another two hours.
    #[test]
    fn a_stated_reset_never_shortens_a_longer_running_fence() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        trip(dir.path(), "pool", now, evidence_request(None, None)).unwrap();
        let later = now + time::Duration::hours(3);
        let request = TripRequest {
            rule: "claude_rate_limit_error",
            reset_at: Some(later + time::Duration::seconds(8)),
            ..evidence_request(None, None)
        };
        let status = trip(dir.path(), "pool", later, request).unwrap();
        assert_eq!(status.reset_at, Some(now + DEFAULT_COOLDOWN));
    }

    // Revert: let a stated reset override the ladder and the second and
    // third trips stay at codex's five-minute floor.
    #[test]
    fn a_stated_reset_does_not_flatten_the_escalation_ladder() {
        let dir = mv_core::test_support::private_tempdir();
        let mut now = datetime!(2026-11-02 12:00:00 UTC);
        for minutes in ESCALATION_STEPS_MINUTES {
            let request = TripRequest {
                rule: "codex_retry_limit_exceeded",
                reset_at: Some(now + crate::limits::CODEX_RETRY_COOLDOWN),
                ..evidence_request(None, None)
            };
            let status = trip(dir.path(), "pool", now, request).unwrap();
            assert_eq!(
                status.reset_at,
                Some(now + time::Duration::minutes(minutes))
            );
            now += time::Duration::minutes(minutes);
        }
    }

    // Revert: drop the budget arm of recovered_window and both the pure and
    // the persisting reader close the fence on a healthy gauge.
    #[test]
    fn a_healthy_gauge_never_closes_an_automatic_budget_trip() {
        let dir = mv_core::test_support::private_tempdir();
        let now = OffsetDateTime::now_utc();
        let entry = BreakerEntry {
            reset_at: Some(format_seconds_utc(BUDGET_SENTINEL)),
            ..stored_entry(Some("budget"), now)
        };
        breaker_store::save(dir.path(), &BreakerMap::from([("pool".into(), entry)])).unwrap();
        let gauge = two_window_gauge("codex", (90.0, None), Some((90.0, None)), now);
        mv_state::gauge::save(
            dir.path(),
            &mv_state::gauge::GaugeMap::from([("pool".into(), gauge)]),
        )
        .unwrap();
        let before = breaker_store::load(dir.path()).unwrap();
        assert!(pool_status(dir.path(), "pool").unwrap().open);
        assert!(pool_status_persisting(dir.path(), "pool").unwrap().open);
        assert_eq!(breaker_store::load(dir.path()).unwrap(), before);
    }

    // Revert: judge a weekly trip by the primary window and the first case
    // closes on a healthy five-hour window with no weekly quota left.
    #[test]
    fn a_weekly_trip_reopens_only_on_its_weekly_window() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let entry = stored_entry(Some("weekly"), now);
        for (gauge, open) in [
            (
                two_window_gauge("codex", (80.0, None), Some((0.0, None)), now),
                true,
            ),
            (two_window_gauge("codex", (80.0, None), None, now), true),
            (
                two_window_gauge("codex", (80.0, None), Some((40.0, None)), now),
                false,
            ),
            // Grok's banner carries no label but is always the weekly limit.
            (two_window_gauge("grok", (40.0, None), None, now), false),
        ] {
            let reading = gauge_reading_from_entry_at(&gauge, now).unwrap();
            let status = read_status(Some(&entry), Some(&reading), now);
            assert_eq!(status.open, open, "{gauge:?}");
        }
    }

    // Revert: judge a rolling trip by the primary window and Claude's weekly
    // headline closes a fence its session window is still holding.
    #[test]
    fn a_rolling_trip_reopens_only_on_its_rolling_window() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let entry = stored_entry(Some("rolling"), now);
        let weekly = (80.0, Some("weekly limit"));
        let session = |left| Some((left, Some("session limit")));
        for (gauge, open) in [
            (two_window_gauge("claude", weekly, session(0.0), now), true),
            (two_window_gauge("claude", weekly, None, now), true),
            (
                two_window_gauge("claude", weekly, session(60.0), now),
                false,
            ),
            (two_window_gauge("codex", (80.0, None), None, now), false),
        ] {
            let reading = gauge_reading_from_entry_at(&gauge, now).unwrap();
            let status = read_status(Some(&entry), Some(&reading), now);
            assert_eq!(status.open, open, "{gauge:?}");
        }

        // The matching window is held to its own observation time.
        let mut gauge = two_window_gauge("claude", weekly, session(60.0), now);
        gauge.extra.insert(
            "observed_at_secondary".into(),
            format_seconds_utc(now - time::Duration::hours(3)).into(),
        );
        let reading = gauge_reading_from_entry_at(&gauge, now).unwrap();
        assert!(read_status(Some(&entry), Some(&reading), now).open);
    }

    // Revert: drop the secondary 0% arm of any_fresh_window_exhausted and
    // a rolling Codex trip closes on a healthy 5-hour window.
    #[test]
    fn a_rolling_codex_trip_stays_open_while_the_weekly_window_is_exhausted() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let entry = BreakerEntry {
            rule: Some("codex_usage_limit_reached".into()),
            vendor: Some("codex".into()),
            ..stored_entry(Some("rolling"), now)
        };
        let gauge = two_window_gauge(
            "codex",
            (80.0, Some("primary window")),
            Some((0.0, Some("secondary window"))),
            now,
        );
        let reading = gauge_reading_from_entry_at(&gauge, now).unwrap();
        assert!(read_status(Some(&entry), Some(&reading), now).open);
        let recovered = two_window_gauge(
            "codex",
            (80.0, Some("primary window")),
            Some((40.0, Some("secondary window"))),
            now,
        );
        let recovered = gauge_reading_from_entry_at(&recovered, now).unwrap();
        assert!(!read_status(Some(&entry), Some(&recovered), now).open);
    }

    // Revert: close on cooldown expiry before checking weekly exhaustion
    // and the fence closes at the reset boundary despite a fresh 0% window.
    #[test]
    fn a_rolling_codex_trip_stays_open_past_reset_while_the_weekly_window_is_exhausted() {
        let tripped_at = datetime!(2026-11-02 12:00:00 UTC);
        let reset_at = tripped_at + DEFAULT_COOLDOWN;
        let entry = BreakerEntry {
            tripped_at: Some(format_seconds_utc(tripped_at)),
            reset_at: Some(format_seconds_utc(reset_at)),
            rule: Some("codex_usage_limit_reached".into()),
            vendor: Some("codex".into()),
            kind: Some("rolling".into()),
            ..Default::default()
        };
        for seconds_from_reset in [-1, 0, 1] {
            let now = reset_at + time::Duration::seconds(seconds_from_reset);
            let gauge = two_window_gauge(
                "codex",
                (80.0, Some("primary window")),
                Some((0.0, Some("secondary window"))),
                now,
            );
            let reading = gauge_reading_from_entry_at(&gauge, now).unwrap();
            let (status, correction) = decide(Some(&entry), Some(&reading), now);
            assert!(status.open, "{seconds_from_reset}");
            assert!(!status.half_open);
            assert_eq!(
                correction,
                if seconds_from_reset < 0 {
                    Correction::None
                } else {
                    Correction::OpenFromGauge
                }
            );

            let mut recovered = reading;
            recovered.secondary.as_mut().unwrap().percent_left = 40.0;
            assert!(!read_status(Some(&entry), Some(&recovered), now).open);

            let mut stale = reading;
            stale.secondary.as_mut().unwrap().observed_at = now - time::Duration::hours(7);
            assert!(!read_status(Some(&entry), Some(&stale), now).open);
        }
    }

    // Revert: hold the expired entry without OpenFromGauge and the primary's
    // real reset is lost as soon as its six-hour observation ages out.
    #[test]
    fn elapsed_automatic_fence_persists_the_exhausted_primary_reset() {
        let dir = mv_core::test_support::private_tempdir();
        let now = parse_stored_timestamp(&format_seconds_utc(OffsetDateTime::now_utc())).unwrap();
        let reset_at = now + time::Duration::days(3);
        let entry = BreakerEntry {
            tripped_at: Some(format_seconds_utc(now - time::Duration::minutes(2))),
            reset_at: Some(format_seconds_utc(now - time::Duration::minutes(1))),
            vendor: Some("claude".into()),
            kind: Some("rolling".into()),
            ..Default::default()
        };
        breaker_store::save(
            dir.path(),
            &BreakerMap::from([("pool".into(), entry.clone())]),
        )
        .unwrap();
        let gauge = GaugeEntry {
            vendor: Some("claude".into()),
            percent_left: Some(0.0),
            observed_at: Some(format_seconds_utc(now - time::Duration::seconds(30))),
            resets_at: Some(format_seconds_utc(reset_at)),
            label: Some("weekly limit".into()),
            ..Default::default()
        };
        mv_state::gauge::save(
            dir.path(),
            &mv_state::gauge::GaugeMap::from([("pool".into(), gauge.clone())]),
        )
        .unwrap();
        let reading = gauge_reading_from_entry_at(&gauge, now).unwrap();
        let (status, correction) = decide(Some(&entry), Some(&reading), now);
        assert!(status.open);
        assert_eq!(status.reset_at, Some(reset_at));
        assert_eq!(correction, Correction::OpenFromGauge);
        assert_eq!(pool_status_persisting(dir.path(), "pool").unwrap(), status);

        let stored = breaker_store::load(dir.path()).unwrap();
        assert_eq!(stored["pool"].reset_at, Some(format_seconds_utc(reset_at)));
        let later = now + time::Duration::hours(7);
        assert!(gauge_reading_from_entry_at(&gauge, later).is_none());
        let status = read_status(stored.get("pool"), Some(&reading), later);
        assert!(
            status.open,
            "the stored reset must outlive the gauge reading"
        );
        assert_eq!(status.reset_at, Some(reset_at));
        assert!(!read_status(stored.get("pool"), None, reset_at).open);
    }

    // Revert: omit the persisted secondary reset, or use the primary-only
    // "gauge exhausted" caller, and the weekly fence below is lost early.
    #[test]
    fn elapsed_automatic_fence_persists_and_recovers_by_the_exhausted_secondary() {
        let dir = mv_core::test_support::private_tempdir();
        let now = parse_stored_timestamp(&format_seconds_utc(OffsetDateTime::now_utc())).unwrap();
        let reset_at = now + time::Duration::days(3);
        let entry = BreakerEntry {
            tripped_at: Some(format_seconds_utc(now - DEFAULT_COOLDOWN)),
            reset_at: Some(format_seconds_utc(now - time::Duration::seconds(1))),
            vendor: Some("codex".into()),
            kind: Some("rolling".into()),
            ..Default::default()
        };
        breaker_store::save(
            dir.path(),
            &BreakerMap::from([("pool".into(), entry.clone())]),
        )
        .unwrap();
        let mut gauge = two_window_gauge(
            "codex",
            (80.0, Some("primary window")),
            Some((0.0, Some("secondary window"))),
            now,
        );
        // An idle seat may have no observation newer than its original trip.
        gauge.observed_at = entry.tripped_at.clone();
        gauge.resets_at = Some(format_seconds_utc(now - time::Duration::hours(3)));
        gauge.window_minutes = Some(300);
        gauge.resets_at_secondary = Some(format_seconds_utc(reset_at));
        gauge.window_minutes_secondary = Some(10080);
        mv_state::gauge::save(
            dir.path(),
            &mv_state::gauge::GaugeMap::from([("pool".into(), gauge.clone())]),
        )
        .unwrap();
        let reading = gauge_reading_from_entry_at(&gauge, now).unwrap();
        let (status, correction) = decide(Some(&entry), Some(&reading), now);
        assert!(status.open);
        assert_eq!(status.reset_at, Some(reset_at));
        assert_eq!(status.kind.as_deref(), Some("weekly"));
        assert_ne!(status.caller.as_deref(), Some(GAUGE_EXHAUSTED_CALLER));
        assert_eq!(correction, Correction::OpenFromGauge);
        assert_eq!(pool_status_persisting(dir.path(), "pool").unwrap(), status);

        let stored = breaker_store::load(dir.path()).unwrap();
        assert_eq!(stored["pool"].reset_at, Some(format_seconds_utc(reset_at)));
        assert_eq!(stored["pool"].kind.as_deref(), Some("weekly"));
        assert_eq!(stored["pool"].caller, status.caller);
        let later = now + time::Duration::hours(7);
        assert!(gauge_reading_from_entry_at(&gauge, later).is_none());
        assert!(read_status(stored.get("pool"), Some(&reading), later).open);

        let mut newer = reading;
        newer.observed_at = later;
        newer.resets_at = Some(later + DEFAULT_COOLDOWN);
        // A fresh healthy primary cannot answer for the now-stale secondary.
        assert!(read_status(stored.get("pool"), Some(&newer), later).open);
        let secondary = newer.secondary.as_mut().unwrap();
        secondary.observed_at = later;
        secondary.percent_left = 40.0;
        assert!(!read_status(stored.get("pool"), Some(&newer), later).open);
        assert!(!read_status(stored.get("pool"), None, reset_at).open);
    }

    // Revert: choose the primary or secondary unconditionally and one of
    // these reset orders lets an exhausted pool reopen too soon.
    #[test]
    fn elapsed_automatic_fence_uses_the_latest_exhausted_window_reset() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let entry = BreakerEntry {
            tripped_at: Some(format_seconds_utc(now - time::Duration::minutes(2))),
            reset_at: Some(format_seconds_utc(now - time::Duration::minutes(1))),
            kind: Some("rolling".into()),
            ..Default::default()
        };
        for (primary_days, kind) in [(2, "weekly"), (4, "rolling")] {
            let reading = GaugeReading {
                resets_at: Some(now + time::Duration::days(primary_days)),
                secondary: Some(GaugeWindow {
                    percent_left: 0.0,
                    observed_at: now,
                    resets_at: Some(now + time::Duration::days(3)),
                    window_minutes: None,
                    window_kind: BreakerKind::Weekly,
                }),
                ..gauge(0.0, now)
            };
            let (status, correction) = decide(Some(&entry), Some(&reading), now);
            assert!(status.open);
            assert_eq!(
                status.reset_at,
                Some(now + time::Duration::days(primary_days.max(3)))
            );
            assert_eq!(status.kind.as_deref(), Some(kind));
            assert_eq!(correction, Correction::OpenFromGauge);
        }
    }

    // Revert: store req.kind unchanged and a usage-limit trip with a 0%
    // weekly gauge still fences for five hours as rolling.
    #[test]
    fn a_codex_usage_limit_trip_takes_weekly_kind_from_an_exhausted_gauge() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        mv_state::gauge::save(
            dir.path(),
            &mv_state::gauge::GaugeMap::from([(
                "chatgpt".into(),
                two_window_gauge(
                    "codex",
                    (50.0, Some("primary window")),
                    Some((0.0, Some("secondary window"))),
                    now,
                ),
            )]),
        )
        .unwrap();
        let status = trip(dir.path(), "chatgpt", now, evidence_request(None, None)).unwrap();
        assert_eq!(status.kind.as_deref(), Some("weekly"));
        assert_eq!(status.reset_at, Some(now + WEEKLY_COOLDOWN));
        let stored = &breaker_store::load(dir.path()).unwrap()["chatgpt"];
        assert_eq!(stored.kind.as_deref(), Some("weekly"));
        assert!(
            read_status(
                Some(stored),
                Some(
                    &gauge_reading_from_entry_at(
                        &two_window_gauge(
                            "codex",
                            (50.0, Some("primary window")),
                            Some((0.0, Some("secondary window"))),
                            now,
                        ),
                        now
                    )
                    .unwrap()
                ),
                now
            )
            .open
        );
    }

    // Revert: discard the whole gauge when its primary has reset and this
    // trip falls back to rolling despite a fresh exhausted weekly window.
    #[test]
    fn a_codex_usage_limit_trip_takes_weekly_kind_after_the_primary_resets() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let mut gauge = two_window_gauge(
            "codex",
            (80.0, Some("primary window")),
            Some((0.0, Some("secondary window"))),
            now,
        );
        gauge.resets_at = Some(format_seconds_utc(now - time::Duration::minutes(1)));
        gauge.window_minutes = Some(300);
        gauge.resets_at_secondary = Some(format_seconds_utc(now + time::Duration::days(3)));
        gauge.window_minutes_secondary = Some(10080);
        mv_state::gauge::save(
            dir.path(),
            &mv_state::gauge::GaugeMap::from([("chatgpt".into(), gauge)]),
        )
        .unwrap();

        let status = trip(dir.path(), "chatgpt", now, evidence_request(None, None)).unwrap();
        assert_eq!(status.kind.as_deref(), Some("weekly"));
        let stored = breaker_store::load(dir.path()).unwrap();
        assert_eq!(stored["chatgpt"].kind.as_deref(), Some("weekly"));
    }

    #[test]
    fn a_codex_usage_limit_trip_stays_rolling_when_only_the_five_hour_window_is_exhausted() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        mv_state::gauge::save(
            dir.path(),
            &mv_state::gauge::GaugeMap::from([(
                "chatgpt".into(),
                two_window_gauge(
                    "codex",
                    (0.0, Some("primary window")),
                    Some((40.0, Some("secondary window"))),
                    now,
                ),
            )]),
        )
        .unwrap();
        let status = trip(dir.path(), "chatgpt", now, evidence_request(None, None)).unwrap();
        assert_eq!(status.kind.as_deref(), Some("rolling"));
        assert_eq!(status.reset_at, Some(now + DEFAULT_COOLDOWN));
    }

    // Revert: drop the "gauge exhausted" case from recovered_window. The
    // trip is stored as rolling, so a weekly primary could never reopen it.
    #[test]
    fn a_gauge_exhausted_trip_reopens_on_the_window_that_tripped_it() {
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let entry = BreakerEntry {
            caller: Some(GAUGE_EXHAUSTED_CALLER.into()),
            ..stored_entry(Some("rolling"), now)
        };
        for (left, open) in [(30.0, false), (0.0, true)] {
            let gauge = two_window_gauge(
                "claude",
                (left, Some("weekly limit")),
                Some((60.0, Some("session limit"))),
                now,
            );
            let reading = gauge_reading_from_entry_at(&gauge, now).unwrap();
            let status = read_status(Some(&entry), Some(&reading), now);
            assert_eq!(status.open, open, "{left}");
        }
    }

    // Revert: derive the sentinel with now.replace_year and a budget trip on
    // a leap day resets at the moment it is made.
    #[test]
    fn a_budget_trip_on_a_leap_day_still_never_resets() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2028-02-29 12:00:00 UTC);
        let budget = TripRequest {
            kind: BreakerKind::Budget,
            ..evidence_request(None, None)
        };
        let status = trip(dir.path(), "pool", now, budget).unwrap();
        assert_eq!(
            status.reset_at.map(OffsetDateTime::year),
            Some(NO_AUTOMATIC_RESET_YEAR)
        );
        let map = breaker_store::load(dir.path()).unwrap();
        assert!(read_status(map.get("pool"), None, now + time::Duration::days(400)).open);
    }

    // Revert: stop clearing the bound fields in claim_trial and the new
    // trial inherits the dead one's pane, roots and harness.
    #[test]
    fn a_new_trial_claim_drops_the_previous_trials_bindings() {
        let dir = mv_core::test_support::private_tempdir();
        let trip_time = datetime!(2026-11-02 06:00:00 UTC);
        open_manual_pool_past_reset(dir.path(), "pool", trip_time);
        let first = trip_time + time::Duration::hours(1);
        claim_trial(dir.path(), "pool", first, "old", "old-token", None, |_| {
            false
        })
        .unwrap()
        .unwrap();
        assert!(bind_trial(
            dir.path(),
            "pool",
            "old",
            "old-token",
            "w1:p1",
            Some("/artifacts"),
            Some("/project"),
            Some("codex"),
        )
        .unwrap());

        let later = first + TRIAL_TIMEOUT + time::Duration::minutes(1);
        claim_trial(dir.path(), "pool", later, "new", "new-token", None, |_| {
            false
        })
        .unwrap()
        .unwrap();
        let stored = &breaker_store::load(dir.path()).unwrap()["pool"];
        assert!(owns_trial(stored, "new", "new-token"));
        assert_eq!(stored.trial_claimed_at, Some(format_seconds_utc(later)));
        assert_eq!(stored.trial_pane_id, None);
        assert_eq!(stored.trial_artifact_root, None);
        assert_eq!(stored.trial_project_root, None);
        assert_eq!(stored.trial_harness, None);
    }

    // Revert: go back to map.entry(..).or_default() under the lock and the
    // refused claim leaves an empty entry, and a store file, behind.
    #[test]
    fn a_refused_trial_claim_writes_nothing() {
        let dir = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let refused = claim_trial(dir.path(), "pool", now, "task", "token", None, |_| false);
        assert_eq!(refused.unwrap(), Err(ClaimRefused::NotHalfOpen));
        assert!(!breaker_store::store_path(dir.path()).exists());
    }

    // Revert: judge an old claim by its age alone and a second dispatch
    // takes over a trial whose pane is still running.
    #[test]
    fn a_trial_past_its_timeout_is_still_held_while_its_pane_is_live() {
        use super::selector::BreakerQuery;
        let dir = mv_core::test_support::private_tempdir();
        let trip_time = datetime!(2026-11-02 06:00:00 UTC);
        open_manual_pool_past_reset(dir.path(), "pool", trip_time);
        let first = trip_time + time::Duration::hours(1);
        claim_trial(dir.path(), "pool", first, "old", "old-token", None, |_| {
            false
        })
        .unwrap()
        .unwrap();
        assert!(bind_trial(
            dir.path(),
            "pool",
            "old",
            "old-token",
            "w1:p1",
            None,
            None,
            None
        )
        .unwrap());
        let before = breaker_store::load(dir.path()).unwrap();
        let query = |live: bool| StoreBreakerQuery {
            config_dir: dir.path(),
            clock: ClockBridge {
                wall_now: first + TRIAL_TIMEOUT + time::Duration::minutes(1),
                instant_now: Instant::now(),
            },
            gauge_for_pool: |_: &str| None,
            is_pane_live: move |pane: &str| live && pane == "w1:p1",
        };
        assert_eq!(query(true).claim_trial("pool", "new", None).unwrap(), None);
        assert_eq!(
            query(true)
                .preview_claim_trial("pool", "new", None)
                .unwrap(),
            None
        );
        assert_eq!(breaker_store::load(dir.path()).unwrap(), before);
        assert!(query(false)
            .claim_trial("pool", "new", None)
            .unwrap()
            .is_some());
    }

    fn retry_limit_request<'a>(root: &'a Path, screen: &'a str) -> TripRequest<'a> {
        TripRequest {
            rule: "codex_retry_limit_exceeded",
            ..evidence_request(Some(root), Some(screen))
        }
    }

    const RETRY_LIMIT_SCREEN: &str =
        "Ran the suite\nexceeded retry limit, last status: 429 Too Many Requests\n";

    // Revert: drop same_banner_fence from trip_with_reset and the second look
    // climbs the ladder to ten minutes and saves a second evidence file.
    #[test]
    fn tripping_twice_on_one_banner_changes_nothing_while_its_fence_runs() {
        let dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let request = || retry_limit_request(project.path(), RETRY_LIMIT_SCREEN);
        let first = trip(dir.path(), "pool", now, request()).unwrap();
        let before = breaker_store::load(dir.path()).unwrap();
        let later = now + time::Duration::minutes(2);
        assert_eq!(trip(dir.path(), "pool", later, request()).unwrap(), first);
        assert_eq!(breaker_store::load(dir.path()).unwrap(), before);
        assert_eq!(pool_evidence(project.path(), "pool").len(), 1);

        // Another screen is another hit, and so is this one after its fence
        // ran out: both climb the ladder.
        let other = format!("Another lane\n{RETRY_LIMIT_SCREEN}");
        let second = retry_limit_request(project.path(), &other);
        let status = trip(dir.path(), "pool", later, second).unwrap();
        assert_eq!(status.reset_at, Some(later + time::Duration::minutes(10)));
        let expired = later + time::Duration::minutes(11);
        let status = trip(dir.path(), "pool", expired, request()).unwrap();
        assert_eq!(status.reset_at, Some(expired + time::Duration::minutes(15)));
    }

    // Revert: drop the task id and counter from the evidence filename and the
    // second fence replaces the first lane's evidence, so its banner is news.
    #[test]
    fn two_lanes_fenced_in_the_same_second_each_keep_their_own_evidence() {
        let dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let first = format!("First lane\n{RETRY_LIMIT_SCREEN}");
        let second = format!("Second lane\n{RETRY_LIMIT_SCREEN}");
        for (task, screen) in [("task-a", &first), ("task-b", &second)] {
            let request = TripRequest {
                task_id: Some(task),
                ..retry_limit_request(project.path(), screen)
            };
            let status = trip(dir.path(), "pool", now, request).unwrap();
            let evidence = status.evidence_path.unwrap();
            assert!(
                Path::new(&evidence).ends_with(format!("20261102T120000Z-pool+{task}+1.txt")),
                "{evidence}"
            );
            assert_eq!(&fs::read_to_string(evidence).unwrap(), screen);
        }
        assert_eq!(pool_evidence(project.path(), "pool").len(), 2);
        for screen in [&first, &second] {
            assert!(
                banner_already_tripped(
                    dir.path(),
                    project.path(),
                    "pool",
                    now,
                    BreakerKind::Rolling,
                    "codex_retry_limit_exceeded",
                    screen,
                ),
                "{screen}"
            );
        }
    }

    // Revert: accept only names with a task id and every reader below loses
    // the evidence an earlier version saved.
    #[test]
    fn evidence_under_an_old_name_is_still_read() {
        let dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let later = now + time::Duration::minutes(2);
        let request = || retry_limit_request(project.path(), RETRY_LIMIT_SCREEN);
        let saved = trip(dir.path(), "pool", now, request()).unwrap();
        let old = project
            .path()
            .join(".multiverse")
            .join("evidence")
            .join("20261102T120000Z-pool.txt");
        fs::rename(saved.evidence_path.unwrap(), &old).unwrap();
        breaker_store::with_locked(dir.path(), |map| {
            map.get_mut("pool").unwrap().evidence_path = Some(old.display().to_string());
        })
        .unwrap();

        // The store's own reference: the same banner is not a second hit.
        let status = trip(dir.path(), "pool", later, request()).unwrap();
        assert_eq!(status.evidence_path.as_deref(), old.to_str());
        assert_eq!(status.reset_at, saved.reset_at);
        // The directory listing behind `tasks` and `accounts`.
        assert!(banner_already_tripped(
            dir.path(),
            project.path(),
            "pool",
            later,
            BreakerKind::Rolling,
            "codex_retry_limit_exceeded",
            RETRY_LIMIT_SCREEN,
        ));
        let new = write_evidence(project.path(), "pool", "task", later, "pane").unwrap();
        write_evidence(project.path(), "pool-b", "task", later, "pane").unwrap();
        let summary = recent_evidence(&[project.path()], "pool", later).unwrap();
        assert_eq!((summary.count, summary.earliest_at), (2, now));
        assert_eq!(summary.latest_path, new);
    }

    // Revert: ignore the entry's last change and evidence of a trip that
    // never reached the store reads as handled.
    #[test]
    fn a_banner_counts_as_tripped_only_once_the_store_has_changed_for_it() {
        let dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        let now = datetime!(2026-11-02 12:00:00 UTC);
        let later = now + time::Duration::hours(6);
        let handled = |screen: &str| {
            banner_already_tripped(
                dir.path(),
                project.path(),
                "pool",
                later,
                BreakerKind::Rolling,
                "codex_retry_limit_exceeded",
                screen,
            )
        };
        write_evidence(project.path(), "pool", "task", now, RETRY_LIMIT_SCREEN).unwrap();
        assert!(!handled(RETRY_LIMIT_SCREEN), "no entry at all");
        let earlier = now - time::Duration::hours(1);
        reset(dir.path(), "pool", earlier, "manual reset").unwrap();
        assert!(!handled(RETRY_LIMIT_SCREEN), "entry older than evidence");
        reset(dir.path(), "pool", now, "manual reset").unwrap();
        assert!(handled(RETRY_LIMIT_SCREEN));
        assert!(!handled(
            "exceeded retry limit, last status: 429 Too Many Requests"
        ));
        assert!(!handled("Ran the suite"));

        // A person's fence answers for every banner seen while it stands.
        breaker_store::with_locked(dir.path(), |map| {
            map.insert(
                "pool".into(),
                BreakerEntry {
                    manual: Some(true),
                    tripped_at: Some(format_seconds_utc(earlier)),
                    reset_at: Some(format_seconds_utc(BUDGET_SENTINEL)),
                    ..Default::default()
                },
            );
        })
        .unwrap();
        assert!(handled(RETRY_LIMIT_SCREEN));
    }

    // Revert: decide any of these entries differently in one reader (say, let
    // pool_status_persisting close a budget trip) and the readers disagree.
    #[test]
    fn every_reader_makes_the_same_decision_for_the_same_entry() {
        use selector::BreakerQuery;
        let now = OffsetDateTime::now_utc();
        let ago = |hours| Some(format_seconds_utc(now - time::Duration::hours(hours)));
        let running = |kind| stored_entry(Some(kind), now);
        let entries = [
            BreakerEntry::default(),
            BreakerEntry {
                open: Some(false),
                closed_at: ago(1),
                ..Default::default()
            },
            BreakerEntry {
                tripped_at: None,
                ..running("rolling")
            },
            BreakerEntry {
                reset_at: ago(1),
                ..running("rolling")
            },
            BreakerEntry {
                reset_at: ago(1),
                manual: Some(true),
                ..running("rolling")
            },
            BreakerEntry {
                manual: Some(true),
                ..running("rolling")
            },
            running("rolling"),
            running("weekly"),
            running("budget"),
        ];
        for entry in entries {
            for percent_left in [None, Some(0.0), Some(90.0)] {
                let dir = mv_core::test_support::private_tempdir();
                breaker_store::save(
                    dir.path(),
                    &BreakerMap::from([("pool".into(), entry.clone())]),
                )
                .unwrap();
                let gauge = percent_left.map(|left| {
                    two_window_gauge("codex", (left, Some("5h")), Some((90.0, None)), now)
                });
                if let Some(gauge) = &gauge {
                    mv_state::gauge::save(
                        dir.path(),
                        &mv_state::gauge::GaugeMap::from([("pool".into(), gauge.clone())]),
                    )
                    .unwrap();
                }
                let case = format!("{entry:?} with {percent_left:?}% left");
                let query = StoreBreakerQuery {
                    config_dir: dir.path(),
                    clock: ClockBridge::now(),
                    gauge_for_pool: |_: &str| gauge.as_ref().and_then(gauge_reading_from_entry),
                    is_pane_live: |_: &str| false,
                };
                let queried = query.status("pool").unwrap();
                let read = pool_status(dir.path(), "pool").unwrap();
                assert_eq!(queried.open, read.open, "{case}");
                assert_eq!(queried.half_open, read.half_open, "{case}");
                let persisted = pool_status_persisting(dir.path(), "pool").unwrap();
                assert_eq!(persisted.open, read.open, "{case}");
                assert_eq!(persisted.half_open, read.half_open, "{case}");
                assert_eq!(persisted.gauge_would_reopen, read.gauge_would_reopen);
                // What was persisted reads back as the same decision.
                let reread = pool_status(dir.path(), "pool").unwrap();
                assert_eq!(reread.open, read.open, "{case}");
            }
        }
    }
}
