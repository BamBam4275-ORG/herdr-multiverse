//! Account/seat selection for a role, given breaker and quota state.
//!
//! Ported from `multiverse/accounts.py`'s `AccountSelector`: `_availability`
//! (`accounts.py:1048-1237`), `candidates` (`:1282-1467`), `select`
//! (`:1467-1577`), and `select_or_wait` (`:1593-1714`).
//!
//! `mv-config`'s `Account`/`FallbackPolicy` types and the real breaker/
//! seatstate/quota stores (`mv-engine::{breaker,seatstate,limits}`,
//! `mv-state::{breaker_store,seatstate_store,gauge}`) have not landed yet —
//! this module is deliberately self-contained, the same way `mv-herdr`'s
//! `error.rs` is. It defines its own [`Seat`] shape and a narrow
//! [`BreakerQuery`] trait rather than importing types that do not exist in
//! this checkout. A caller assembles a `Seat` per chain entry from
//! `mv-config`'s account config plus a live breaker/seatstate/quota read
//! once those land; quota-aware dispatch also supplies a passive snapshot.
//!
//! Role names are taken as plain `&str` (the wire name a caller already
//! has from `mv-config`) rather than a role enum, for the same reason:
//! `mv-config::roles` has not landed. The one role distinction this module
//! cares about — "is this seat's pool breaker check skipped for the
//! orchestrator" and "does the reviewer's own quota floor apply" — is
//! expressed by comparing against caller-supplied role names
//! (`nexus_role`, `reviewer_role`), not a hardcoded wire string.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// A chain entry's static/observed state, as far as selection needs to
/// know it. Stand-in for `mv-config::Account` joined with a live read of
/// `mv-engine::{breaker,seatstate,limits}` — a caller builds one of these
/// per chain entry once those modules land.
#[derive(Debug, Clone)]
pub struct Seat {
    /// Account/seat name, used in skip messages and capacity keys.
    pub name: String,
    /// Vendor family (`account.vendor`) — drives Critic exclusion.
    pub vendor: String,
    /// Quota pool (`account.pool`) — drives breaker/capacity keying.
    /// Independent of `vendor`: two seats can share a vendor while
    /// holding distinct pools, or share a pool across two account names
    /// (two codex-family account names on one `chatgpt` pool).
    pub pool: String,
    /// Agent kind (`"claude" | "codex" | "grok" | "antigravity" | "local" | ...`).
    pub kind: String,
    /// `account.available` — a static operator-set flag.
    pub available: bool,
    /// Human reason shown when `available` is false
    /// (`account.unavailable_reason`).
    pub unavailable_reason: Option<String>,
    /// `account.unavailable_until`, already resolved relative to the
    /// caller's own clock.
    pub unavailable_until: Option<Instant>,
    /// `seatstate.is_lent(name)`.
    pub lent: bool,
    /// Whether the role being dispatched has a model configured for this
    /// seat's `kind` (`settings.serves(account.kind)`).
    pub has_model: bool,
    /// `account.roles_allowed`; `None` means every role is allowed.
    pub roles_allowed: Option<Vec<String>>,
    /// `account.max_brief_chars`; `None` means uncapped.
    pub max_brief_chars: Option<usize>,
    /// Whether a non-empty command wrapper is configured. Only consulted
    /// when `kind == "claude"`.
    pub has_command: bool,
    /// `seatstate.get_cap(name)`; `None` means uncapped.
    pub cap: Option<u32>,
    /// Live open-agent count for this seat, or `None` when Herdr is
    /// unreachable. An unknown count does not block selection; dispatch
    /// warns when the count cannot be read. Only consulted when `cap` is set.
    pub open_count: Option<u32>,
    /// Last-read primary usage-window percent left, or `None` if unknown.
    pub quota_primary_percent: Option<f64>,
    /// Last-read secondary (e.g. weekly) usage-window percent left, or
    /// `None` if unknown/not applicable.
    pub quota_secondary_percent: Option<f64>,
    /// Liveness probe result for a `vendor == "local"` seat; `None` for
    /// every other vendor (never consulted). `Ok(())` is a successful probe;
    /// `Err(reason)` carries [`LocalLivenessProbe`]'s own prose verbatim —
    /// `_probe_ollama_liveness`'s wording (`accounts.py:521-566`) — which
    /// becomes check 6's skip reason unchanged. A caller (`mv-cli`'s
    /// `check_seat`/`account_state`) calls the probe
    /// once per seat read and fills this field; this module itself never
    /// performs the GET (see the module doc).
    pub local_alive: Option<Result<(), String>>,
}

/// Extension field keys stored in `GaugeEntry.extra` for provider schema v1
/// quota signals (card `20261204-b-6550ff`).
pub const GAUGE_EXTRA_PROJECTED_THRESHOLD_AT: &str = "projected_threshold_at";
pub const GAUGE_EXTRA_PROJECTED_THRESHOLD_AT_SECONDARY: &str = "projected_threshold_at_secondary";
pub const GAUGE_EXTRA_RATE_LIMITED_UNTIL: &str = "rate_limited_until";
pub const GAUGE_EXTRA_RATE_PER_HOUR: &str = "rate_per_hour";
pub const GAUGE_EXTRA_HEADROOM: &str = "headroom";
pub const GAUGE_EXTRA_PROJECTION_WARNINGS: &str = "projection_warnings";
pub const GAUGE_EXTRA_IN_FLIGHT: &str = "in_flight";

const GAUGE_V1_EXTRA_KEYS: [&str; 7] = [
    GAUGE_EXTRA_PROJECTED_THRESHOLD_AT,
    GAUGE_EXTRA_PROJECTED_THRESHOLD_AT_SECONDARY,
    GAUGE_EXTRA_RATE_LIMITED_UNTIL,
    GAUGE_EXTRA_RATE_PER_HOUR,
    GAUGE_EXTRA_HEADROOM,
    GAUGE_EXTRA_PROJECTION_WARNINGS,
    GAUGE_EXTRA_IN_FLIGHT,
];

/// Optional provider schema v1 metadata normalized into `GaugeEntry.extra`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GaugeV1Metadata {
    pub projected_threshold_at: Option<String>,
    pub projected_threshold_at_secondary: Option<String>,
    pub rate_limited_until: Option<String>,
    pub rate_per_hour: Option<f64>,
    pub rate_per_hour_windows: std::collections::BTreeMap<String, f64>,
    pub headroom: std::collections::BTreeMap<String, f64>,
    pub projection_warnings: Vec<String>,
    pub in_flight: Option<u64>,
}

/// Remove every provider schema v1 extension key from `entry`.
pub fn clear_gauge_v1_metadata(entry: &mut mv_state::gauge::GaugeEntry) {
    for key in GAUGE_V1_EXTRA_KEYS {
        entry.extra.remove(key);
    }
}

/// Replace every provider schema v1 extension key on `entry` with `meta`.
/// Omitted/empty fields are removed rather than serialized as nulls so legacy
/// readings without v1 fields remain unchanged on disk.
pub fn apply_gauge_v1_metadata(entry: &mut mv_state::gauge::GaugeEntry, meta: &GaugeV1Metadata) {
    clear_gauge_v1_metadata(entry);
    if let Some(ts) = &meta.projected_threshold_at {
        entry.extra.insert(
            GAUGE_EXTRA_PROJECTED_THRESHOLD_AT.to_owned(),
            serde_json::Value::String(ts.clone()),
        );
    }
    if let Some(ts) = &meta.projected_threshold_at_secondary {
        entry.extra.insert(
            GAUGE_EXTRA_PROJECTED_THRESHOLD_AT_SECONDARY.to_owned(),
            serde_json::Value::String(ts.clone()),
        );
    }
    if let Some(ts) = &meta.rate_limited_until {
        entry.extra.insert(
            GAUGE_EXTRA_RATE_LIMITED_UNTIL.to_owned(),
            serde_json::Value::String(ts.clone()),
        );
    }
    if !meta.rate_per_hour_windows.is_empty() {
        let mut map = serde_json::Map::new();
        for (window, rate) in &meta.rate_per_hour_windows {
            if let Some(num) = serde_json::Number::from_f64(*rate) {
                map.insert(window.clone(), serde_json::Value::Number(num));
            }
        }
        if !map.is_empty() {
            entry.extra.insert(
                GAUGE_EXTRA_RATE_PER_HOUR.to_owned(),
                serde_json::Value::Object(map),
            );
        }
    } else if let Some(rate) = meta.rate_per_hour.filter(|r| r.is_finite()) {
        if let Some(num) = serde_json::Number::from_f64(rate) {
            entry.extra.insert(
                GAUGE_EXTRA_RATE_PER_HOUR.to_owned(),
                serde_json::Value::Number(num),
            );
        }
    }
    if !meta.headroom.is_empty() {
        let mut map = serde_json::Map::new();
        for (window, value) in &meta.headroom {
            if let Some(num) = serde_json::Number::from_f64(*value) {
                map.insert(window.clone(), serde_json::Value::Number(num));
            }
        }
        if !map.is_empty() {
            entry.extra.insert(
                GAUGE_EXTRA_HEADROOM.to_owned(),
                serde_json::Value::Object(map),
            );
        }
    }
    if !meta.projection_warnings.is_empty() {
        entry.extra.insert(
            GAUGE_EXTRA_PROJECTION_WARNINGS.to_owned(),
            serde_json::Value::Array(
                meta.projection_warnings
                    .iter()
                    .cloned()
                    .map(serde_json::Value::String)
                    .collect(),
            ),
        );
    }
    if let Some(in_flight) = meta.in_flight {
        entry.extra.insert(
            GAUGE_EXTRA_IN_FLIGHT.to_owned(),
            serde_json::Value::from(in_flight),
        );
    }
}

/// Copy provider schema v1 extension keys from `src` to `dst`, clearing any
/// previously persisted v1 keys that are no longer present in `src`.
pub fn copy_gauge_v1_metadata(
    src: &mv_state::gauge::GaugeEntry,
    dst: &mut mv_state::gauge::GaugeEntry,
) {
    clear_gauge_v1_metadata(dst);
    for key in GAUGE_V1_EXTRA_KEYS {
        if let Some(val) = src.extra.get(key) {
            dst.extra.insert(key.to_owned(), val.clone());
        }
    }
}

/// Passive gauge snapshot for a dispatch attempt. Re-read on every wait poll.
#[derive(Debug, Clone)]
pub struct QuotaSnapshot {
    pub policy: mv_config::load::DispatchQuota,
    pub gauges: mv_state::gauge::GaugeMap,
    pub breakers: mv_state::breaker_store::BreakerMap,
    pub now: time::OffsetDateTime,
}

impl QuotaSnapshot {
    pub fn load(
        policy: mv_config::load::DispatchQuota,
        state_dir: &std::path::Path,
    ) -> Result<Self, mv_state::breaker_store::StoreError> {
        Ok(Self {
            policy,
            gauges: mv_state::gauge::load(state_dir),
            breakers: mv_state::breaker_store::load(state_dir)?,
            now: mv_core::time::now_utc(),
        })
    }

    fn manual_reset_at(&self, pool: &str) -> Option<time::OffsetDateTime> {
        self.breakers
            .get(pool)
            .filter(|entry| entry.close_reason.as_deref() == Some("manual reset"))
            .and_then(|entry| entry.closed_at.as_deref())
            .and_then(crate::breaker::parse_stored_timestamp)
    }

    /// Active future `rate_limited_until` timestamp for `pool`, or `None` when
    /// quota pacing is disabled, absent, expired (`<= now`), or predating a
    /// manual breaker reset.
    pub fn rate_limited_until(&self, pool: &str) -> Option<time::OffsetDateTime> {
        if !self.policy.enabled {
            return None;
        }
        let entry = self.gauges.get(pool)?;
        let observed = entry
            .observed_at
            .as_deref()
            .and_then(crate::breaker::parse_stored_timestamp);
        if matches!((observed, self.manual_reset_at(pool)), (Some(o), Some(r)) if o <= r) {
            return None;
        }
        let until = entry
            .extra
            .get(GAUGE_EXTRA_RATE_LIMITED_UNTIL)
            .and_then(serde_json::Value::as_str)
            .and_then(crate::breaker::parse_stored_timestamp)?;
        (until > self.now).then_some(until)
    }

    /// Both windows constrain the seat: worst pace and highest used percentage win.
    /// A gateway gauge's percentages describe pool availability; any worst
    /// single-account percentage in its display label is diagnostic only.
    pub fn headroom(&self, pool: &str) -> Option<QuotaHeadroom> {
        if !self.policy.enabled {
            return None;
        }
        let entry = self.gauges.get(pool)?;
        let manual_reset = self.manual_reset_at(pool);
        let primary_projected = entry
            .extra
            .get(GAUGE_EXTRA_PROJECTED_THRESHOLD_AT)
            .and_then(serde_json::Value::as_str);
        let secondary_projected = entry
            .extra
            .get(GAUGE_EXTRA_PROJECTED_THRESHOLD_AT_SECONDARY)
            .and_then(serde_json::Value::as_str);
        let windows = [
            (
                entry.percent_left,
                entry.resets_at.as_deref(),
                entry.observed_at.as_deref(),
                entry.window_minutes,
                entry.label.as_deref(),
                primary_projected,
                false,
            ),
            (
                entry.percent_left_secondary,
                entry.resets_at_secondary.as_deref(),
                crate::limits::secondary_observed_at(entry),
                entry.window_minutes_secondary,
                entry.label_secondary.as_deref(),
                secondary_projected,
                true,
            ),
        ];
        let mut result: Option<QuotaHeadroom> = None;
        for (left, reset, observed, minutes, label, projected, secondary) in windows {
            let Some(left) = left.filter(|p| p.is_finite() && (0.0..=100.0).contains(p)) else {
                continue;
            };
            let reset = reset.and_then(crate::breaker::parse_stored_timestamp);
            let observed = observed.and_then(crate::breaker::parse_stored_timestamp);
            if crate::breaker::gauge_is_stale(reset, observed, minutes, self.now)
                || matches!((observed, manual_reset), (Some(o), Some(r)) if o <= r)
            {
                continue;
            }
            let used = 100.0 - left;
            // Older gauge writers omit duration but retain the known window label.
            let pace_minutes = minutes.filter(|m| *m > 0).or(match label {
                Some("weekly limit" | "weekly") => Some(10080),
                Some("session limit" | "5h") => Some(300),
                _ if entry.vendor.as_deref() == Some("codex") => {
                    Some(if secondary { 10080 } else { 300 })
                }
                _ => None,
            });
            let pace = reset.zip(pace_minutes).map(|(reset, minutes)| {
                let fraction_left =
                    (reset - self.now).as_seconds_f64() / (f64::from(minutes) * 60.0);
                ((90.0 - used) / 90.0) / fraction_left
            });
            let projected_before_reset = projected
                .and_then(crate::breaker::parse_stored_timestamp)
                .zip(reset)
                .filter(|(projected, reset)| projected < reset)
                .map(|(projected, _)| projected);
            match &mut result {
                None => {
                    result = Some(QuotaHeadroom {
                        used_percent: used,
                        pace,
                        projected_threshold_at: projected_before_reset,
                    })
                }
                Some(current) => {
                    current.used_percent = current.used_percent.max(used);
                    current.pace = match (current.pace, pace) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    current.projected_threshold_at =
                        match (current.projected_threshold_at, projected_before_reset) {
                            (Some(a), Some(b)) => Some(a.min(b)),
                            (a, b) => a.or(b),
                        };
                }
            }
        }
        result
    }

    pub fn effective_cap(&self, pool: &str, cap: Option<u32>) -> Option<u32> {
        if self.rate_limited_until(pool).is_some() {
            return Some(0);
        }
        let Some(headroom) = self.headroom(pool) else {
            return cap;
        };
        if headroom.used_percent >= f64::from(self.policy.hard_ceiling_percent) {
            Some(0)
        } else if headroom.used_percent >= f64::from(self.policy.soft_ceiling_percent)
            || headroom.projected_threshold_at.is_some()
        {
            Some(cap.map_or(self.policy.at_ceiling_limit, |cap| {
                cap.min(self.policy.at_ceiling_limit)
            }))
        } else {
            cap
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct QuotaHeadroom {
    pub used_percent: f64,
    pub pace: Option<f64>,
    /// Earliest fresh window's `projected_threshold_at` strictly earlier than
    /// that window's `resets_at`, if any.
    pub projected_threshold_at: Option<time::OffsetDateTime>,
}

fn quota_notes(chain: &[Seat], quota: &QuotaSnapshot) -> Vec<String> {
    chain
        .iter()
        .map(|seat| {
            let rate_limited = quota.rate_limited_until(&seat.pool);
            match (quota.headroom(&seat.pool), rate_limited) {
                (None, Some(until)) => format!(
                    "{}: rate limited until {}: skipped",
                    seat.name,
                    mv_core::time::format_seconds_utc(until)
                ),
                (None, None) => format!("{}: quota unknown/stale; chain order retained", seat.name),
                (Some(h), rate_limited) => {
                    let pace = h.pace.map_or_else(
                        || "pace unknown; chain position retained".to_owned(),
                        |r| {
                            format!(
                                "r={r:.3} ({})",
                                if r >= 1.0 { "on pace" } else { "deprioritized" }
                            )
                        },
                    );
                    let action = if let Some(until) = rate_limited {
                        format!(
                            "; rate limited until {}: skipped",
                            mv_core::time::format_seconds_utc(until)
                        )
                    } else if h.used_percent >= f64::from(quota.policy.hard_ceiling_percent) {
                        format!(
                            "; hard ceiling {}%: skipped",
                            quota.policy.hard_ceiling_percent
                        )
                    } else if h.used_percent >= f64::from(quota.policy.soft_ceiling_percent) {
                        format!(
                            "; soft ceiling {}%: at most {} concurrent lanes",
                            quota.policy.soft_ceiling_percent, quota.policy.at_ceiling_limit
                        )
                    } else if let Some(projected) = h.projected_threshold_at {
                        format!(
                            "; projected threshold {} before reset: at most {} concurrent lanes",
                            mv_core::time::format_seconds_utc(projected),
                            quota.policy.at_ceiling_limit
                        )
                    } else {
                        String::new()
                    };
                    format!(
                        "{}: quota {:.1}% used; {pace}{action}",
                        seat.name, h.used_percent
                    )
                }
            }
        })
        .collect()
}

/// `_LOCAL_LIVENESS_TIMEOUT` (`accounts.py:518`): how long the HTTP
/// readiness probe for a `vendor = "local"` seat's `health_url` may wait,
/// per socket operation (connect, then each read), before deciding the
/// seat is unreachable. Mirrors Python's `urllib.request.urlopen(...,
/// timeout=...)`, which bounds each blocking socket call rather than the
/// request as a whole — a slow trickle can still take longer than this in
/// either implementation, here up to `LOCAL_LIVENESS_TOTAL_TIMEOUTS` times it.
pub const LOCAL_LIVENESS_TIMEOUT_SECS: f64 = 3.0;

/// How many per-operation timeouts one whole probe may spend, so a server
/// that trickles bytes without ever finishing cannot hang selection.
const LOCAL_LIVENESS_TOTAL_TIMEOUTS: u32 = 5;

/// The most of a health response that is read. A longer one is judged by
/// its status line alone.
const LOCAL_LIVENESS_MAX_RESPONSE: usize = 1024 * 1024;

/// `_probe_ollama_liveness`'s injection seam (`accounts.py:521-566`,
/// wired into `AccountSelector.__init__`'s `liveness_probe` parameter):
/// whether a configured local seat's HTTP API is ready, and why not.
/// [`HttpLocalLivenessProbe`] is the real, network-touching implementation;
/// a caller's tests inject a fixed-answer fake instead, so no suite run
/// ever makes a real GET (card `20261106-b-255666`).
pub trait LocalLivenessProbe {
    /// `account_name` feeds the "no health URL configured for local
    /// account {name}" wording when `url` is blank; `url` is the
    /// account's configured `health_url` (LM Studio's `/v1/models` for
    /// the Windows seat).
    fn probe(&self, account_name: &str, url: &str) -> Result<(), String>;
}

/// The production [`LocalLivenessProbe`]: a real, bounded GET of the
/// account's `health_url`, built on `std::net` alone — this workspace adds
/// no HTTP client dependency, matching its "no new async runtime" posture
/// for subprocess execution (AGENTS.md) and keeping `cargo deny check`'s
/// vetted dependency set unchanged for a single local-only health check.
pub struct HttpLocalLivenessProbe;

impl LocalLivenessProbe for HttpLocalLivenessProbe {
    fn probe(&self, account_name: &str, url: &str) -> Result<(), String> {
        probe_local_http(
            account_name,
            url,
            Duration::from_secs_f64(LOCAL_LIVENESS_TIMEOUT_SECS),
        )
    }
}

/// `http://host[:port][/path]` split into connect target and request path.
/// Only plain `http` is supported — a local seat's health endpoint is a
/// loopback/LAN address, never one needing TLS, and this workspace has no
/// TLS dependency to spend on it.
fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok()?),
        None => (authority, 80),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), port, path.to_string()))
}

/// Reads an HTTP status code off a response's leading status line
/// (`"HTTP/1.1 200 OK"`); `None` if the buffer has no parseable one.
fn parse_status_code(response: &[u8]) -> Option<u16> {
    let text = String::from_utf8_lossy(response);
    let status_line = text.lines().next()?;
    let code = status_line.split_whitespace().nth(1)?;
    code.parse::<u16>().ok()
}

/// A read/write/connect error's detail, in `_probe_ollama_liveness`'s own
/// vocabulary: Python's `str(exc)` on a `socket.timeout`/`TimeoutError`
/// reads as exactly `"timed out"` (the wording the originating backlog
/// finding quotes), so a Rust I/O timeout is normalized to match rather
/// than printing `io::Error`'s own, differently-worded message.
fn describe_io_error(error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "timed out".to_string(),
        _ => error.to_string(),
    }
}

/// The time one more socket operation may take: `timeout`, or what is left
/// before `deadline`. A spent deadline is a timeout.
fn operation_timeout(timeout: Duration, deadline: Instant) -> std::io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    Ok(timeout.min(left))
}

/// Connect to the first of `addrs` that accepts, or report the last error.
fn connect_any(
    addrs: &[SocketAddr],
    timeout: Duration,
    deadline: Instant,
) -> std::io::Result<TcpStream> {
    let mut last = std::io::Error::from(std::io::ErrorKind::AddrNotAvailable);
    for addr in addrs {
        match TcpStream::connect_timeout(addr, operation_timeout(timeout, deadline)?) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error,
        }
    }
    Err(last)
}

/// Read `stream` to its end, or to [`LOCAL_LIVENESS_MAX_RESPONSE`].
fn read_response(
    stream: &mut TcpStream,
    timeout: Duration,
    deadline: Instant,
) -> std::io::Result<Vec<u8>> {
    let mut response = Vec::new();
    let mut chunk = [0u8; 8192];
    while response.len() < LOCAL_LIVENESS_MAX_RESPONSE {
        let _ = stream.set_read_timeout(Some(operation_timeout(timeout, deadline)?));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => response.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(response)
}

/// `_probe_ollama_liveness` (`accounts.py:521-566`): a GET of `url`, not a
/// cached flag or a bare TCP connect. The full body is read (not just
/// headers) under the same bounded timeout, so a server that accepts a
/// connection and sends headers but never completes the response is
/// treated as unreachable exactly as Python's own `response.read()` would
/// be — matching that function's own documented intent, not just its
/// happy path. Every resolved address is tried in turn, so `localhost`
/// resolving to `::1` first still finds a server on `127.0.0.1`.
fn probe_local_http(account_name: &str, url: &str, timeout: Duration) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err(format!(
            "no health URL configured for local account {account_name}"
        ));
    }
    let Some((host, port, path)) = parse_http_url(url) else {
        return Err(format!(
            "local seat health check failed at {url} (unsupported or invalid URL)"
        ));
    };
    let addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map(Iterator::collect)
        .unwrap_or_default();
    if addrs.is_empty() {
        return Err(format!(
            "local seat health check failed at {url} (could not resolve host)"
        ));
    }
    let deadline = Instant::now() + timeout * LOCAL_LIVENESS_TOTAL_TIMEOUTS;
    let mut stream = match connect_any(&addrs, timeout, deadline) {
        Ok(stream) => stream,
        Err(error) => {
            return Err(format!(
                "local seat health check failed at {url} ({})",
                describe_io_error(&error)
            ))
        }
    };
    let _ = stream.set_write_timeout(Some(timeout));
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nUser-Agent: multiverse-health-probe/1\r\n\r\n");
    if let Err(error) = stream.write_all(request.as_bytes()) {
        return Err(format!(
            "local seat health check failed at {url} ({})",
            describe_io_error(&error)
        ));
    }
    let response = match read_response(&mut stream, timeout, deadline) {
        Ok(response) => response,
        Err(error) => {
            return Err(format!(
                "local seat health check failed at {url} ({})",
                describe_io_error(&error)
            ))
        }
    };
    match parse_status_code(&response) {
        Some(status) if (200..300).contains(&status) => Ok(()),
        Some(status) => Err(format!(
            "local seat health check at {url} returned HTTP {status}"
        )),
        None => Err(format!(
            "local seat health check failed at {url} (malformed HTTP response)"
        )),
    }
}

/// The fleet-wide and reviewer-specific quota floors a selection run
/// checks. Mirrors `config.dispatch_min_quota_percent` and
/// `config.review_policy.min_quota_percent`.
#[derive(Debug, Clone, Copy, Default)]
pub struct QuotaFloors {
    /// Critic's own floor (`review_policy.min_quota_percent`); only
    /// consulted when the role being dispatched is the reviewer role.
    /// Below this floor (strictly) is [`Cause::LowQuota`].
    pub reviewer_min_quota_percent: Option<f64>,
    /// Fleet-wide floor (`dispatch_min_quota_percent`); consulted for
    /// every other role, or for the reviewer role when it has no floor of
    /// its own. At or below this floor is [`Cause::Draining`]. `0` or
    /// `None` disables it.
    pub fleet_min_quota_percent: Option<f64>,
}

fn quota_strictly_below(seat: &Seat, floor: f64) -> bool {
    seat.quota_primary_percent.is_some_and(|p| p < floor)
        || seat.quota_secondary_percent.is_some_and(|p| p < floor)
}

fn quota_at_or_below(seat: &Seat, floor: f64) -> bool {
    seat.quota_primary_percent.is_some_and(|p| p <= floor)
        || seat.quota_secondary_percent.is_some_and(|p| p <= floor)
}

/// `FallbackPolicy` (`config.py:543`), controlling how far [`select`] walks
/// past an unusable seat before giving up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackPolicy {
    /// Stop at the first `Unavailable`, `AtCapacity`, or `NoCommand` skip
    /// rather than silently swapping seats.
    Warn,
    /// Stop at the first `AtCapacity` skip, or an `Unavailable` seat with
    /// a near-term timed return — the stop condition [`select_or_wait`]
    /// polls on.
    Queue,
    /// Tolerate exactly one `Unavailable`/`AtCapacity` skip, then stop.
    DegradeOnce,
    /// Walk the whole chain regardless of skip reason (the default).
    Degrade,
}

/// Why one chain entry could not be used, without the per-seat detail —
/// used to classify and compare skip reasons (`SkipCause` in
/// `accounts.py`). Checked, in this order, by `evaluate_candidate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cause {
    /// The seat's vendor is in the caller's `exclude_vendors` list (e.g.
    /// Critic's own §12.1 same-vendor exclusion).
    VendorExcluded,
    /// The dispatched role has no model configured for this seat's `kind`.
    NoModel,
    /// The seat's `roles_allowed` is set and does not include this role.
    RoleNotAllowed,
    /// The task brief exceeds the seat's `max_brief_chars`.
    BriefTooLong,
    /// A `claude`-kind seat has no command wrapper configured.
    NoCommand,
    /// Operator-disabled, lent off, still inside a future
    /// `unavailable_until`, fenced by an open breaker, or a failed local
    /// liveness probe.
    Unavailable,
    /// The seat's known live open-agent count is at its cap.
    AtCapacity,
    /// Strictly below the reviewer's own quota floor
    /// (`reviewer_min_quota_percent`).
    LowQuota,
    /// At or below the fleet-wide quota floor (`fleet_min_quota_percent`).
    Draining,
    /// Capacity requires an active operator grant whose `--seat` target does
    /// not include this seat.
    GrantSeatMismatch,
    /// Admission state could not be read; never fall back or wait.
    AdmissionState,
}

/// Causes that reflect deliberate configuration rather than an outage —
/// `_CHAIN_EXHAUSTED_BY_DESIGN_CAUSES` (`accounts.py:343`). Notably,
/// `NoModel`/`NoCommand`/`Draining` are *not* in this set despite also
/// never being a real candidate.
const BY_DESIGN_CAUSES: [Cause; 4] = [
    Cause::VendorExcluded,
    Cause::RoleNotAllowed,
    Cause::BriefTooLong,
    Cause::GrantSeatMismatch,
];

/// Explicit operator-grant selector rules for one dispatch attempt.
///
/// A grant is a capacity override, never a seat-health, quota, or breaker
/// override. The only eligibility check it may bypass is `roles_allowed`, and
/// only when an active grant for the dispatching project explicitly names the
/// dispatched role (and seat, when the grant specifies one). When fleet or
/// project capacity requires a grant and every matching grant targets specific
/// seats, only those seats are eligible candidates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrantSelectorRules {
    /// When `Some(seats)`, only seats whose `name` is in `seats` may be
    /// selected. Seats outside this set are skipped with
    /// [`Cause::GrantSeatMismatch`].
    pub required_seats: Option<std::collections::BTreeSet<String>>,
    /// When `true`, any seat in the chain may bypass `seat.roles_allowed`
    /// because an active grant for `(project, role)` with `seat: None`
    /// explicitly names this role.
    pub bypass_roles_allowed_any_seat: bool,
    /// Specific seats that may bypass `seat.roles_allowed` because an active
    /// grant for `(project, role, seat)` explicitly names both the role and
    /// that seat.
    pub bypass_roles_allowed_seats: std::collections::BTreeSet<String>,
}

impl GrantSelectorRules {
    /// Whether `seat_name` may bypass `roles_allowed` under these explicit
    /// grant rules.
    pub fn allows_role_bypass(&self, seat_name: &str) -> bool {
        self.bypass_roles_allowed_any_seat || self.bypass_roles_allowed_seats.contains(seat_name)
    }

    /// Whether `seat_name` is permitted by the grant's target seat restriction.
    pub fn allows_seat_target(&self, seat_name: &str) -> bool {
        self.required_seats
            .as_ref()
            .is_none_or(|allowed| allowed.contains(seat_name))
    }

    /// True when neither seat restriction nor role bypass is active.
    pub fn is_empty(&self) -> bool {
        self.required_seats.is_none()
            && !self.bypass_roles_allowed_any_seat
            && self.bypass_roles_allowed_seats.is_empty()
    }
}

/// One chain entry that could not be used, carrying enough detail to
/// build a [`ChainExhaustedError`] message and to drive
/// [`FallbackPolicy`]'s stop conditions.
#[derive(Debug, Clone, PartialEq)]
pub struct Skip {
    pub seat: String,
    pub cause: Cause,
    pub reason: String,
    /// Whether `_returns_soon` judged this seat likely to become usable
    /// again within the fixed 1800s horizon. Always `false` for causes
    /// other than `Unavailable`; irrelevant to every policy but `Queue`.
    pub returns_soon: bool,
    /// Whether this skip clears without a chain or account-config change.
    /// Set at the construction site from the availability check that
    /// produced it, never from [`Self::reason`] text.
    ///
    /// `true` for an open breaker, a future [`Seat::unavailable_until`],
    /// a failed local liveness probe, a half-open trial claimed by
    /// another dispatch, [`Cause::AtCapacity`], [`Cause::Draining`], and
    /// [`Cause::LowQuota`]. `false` for operator-disabled
    /// (`available = false`), lent-off, and the by-design eligibility
    /// skips. Not serialized: [`Skip`] has no serde impl, and printed
    /// skip lines stay `{seat}: {reason}`.
    pub transient: bool,
}

/// The fence state of one quota pool, as far as the selector needs to
/// know it — stand-in for `breaker.read_status`'s return narrowed to
/// exactly what `_availability`/`_returns_soon`/`select` consume.
#[derive(Debug, Clone, PartialEq)]
pub struct BreakerStatus {
    pub open: bool,
    pub half_open: bool,
    pub reset_at: ResetAt,
    /// Wall-clock `isoformat(timespec="seconds")` form of a timed
    /// [`ResetAt::At`], used only in skip-reason prose (`accounts.py`
    /// `_availability`: `"breaker open for pool {pool!r}, resets {iso}"`).
    /// `Instant` cannot recover that string, so [`crate::breaker::StoreBreakerQuery`]
    /// fills it when it still has the `OffsetDateTime`.
    pub reset_display: Option<String>,
    /// Set only when a trial is currently active; compared to the
    /// dispatch's own task id to judge whether the trial is still
    /// claimable.
    pub trial_claimed_by: Option<TrialClaim>,
}

impl BreakerStatus {
    /// The universal closed/available answer.
    pub const CLOSED: BreakerStatus = BreakerStatus {
        open: false,
        half_open: false,
        reset_at: ResetAt::None,
        reset_display: None,
        trial_claimed_by: None,
    };
}

/// When a pool's fence is open, when (if ever) it is expected to lift.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ResetAt {
    /// A concrete instant the fence is expected to lift.
    At(Instant),
    /// `breaker.NO_AUTOMATIC_RESET` — human-reset-only; rendered as prose,
    /// never a timestamp.
    NoAutomaticReset,
    /// No reset recorded at all (closed breaker, or a legacy bare entry).
    None,
}

/// Identifies whoever currently holds a half-open trial claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialClaim {
    pub task_id: String,
    pub token: String,
}

/// Breaker consumption narrowed to exactly the two entry points the
/// selector calls: a read, and an attempt to claim a half-open trial.
/// No other breaker mechanics (trip/reset/escalation) are needed here.
pub trait BreakerQuery {
    /// Current fence state for `pool`.
    fn status(&self, pool: &str) -> Result<BreakerStatus, mv_state::breaker_store::StoreError>;

    /// Attempt to claim (or re-confirm) the half-open trial slot for
    /// `pool` on behalf of `task_id`. Returns the owning token on
    /// success, `None` if another dispatch already holds it.
    fn claim_trial(
        &self,
        pool: &str,
        task_id: &str,
        token: Option<&str>,
    ) -> Result<Option<String>, mv_state::breaker_store::StoreError>;
}

/// `select`/`select_or_wait`'s fixed horizon for "returns soon"
/// (`DEFAULT_SEAT_WAIT_TIMEOUT`, `accounts.py:934`) — independent of
/// whatever timeout a caller passes to [`select_or_wait`].
const RETURNS_SOON_HORIZON: Duration = Duration::from_secs(1800);

/// `_returns_soon` (`accounts.py:1237-1260`): whether `seat` is likely to
/// become usable again within [`RETURNS_SOON_HORIZON`] of `now`. Only
/// meaningful for a seat that is currently `Unavailable`; `Queue` uses
/// this to decide whether to keep waiting on it rather than giving up.
fn returns_soon(seat: &Seat, breaker: &dyn BreakerQuery, now: Instant) -> bool {
    if !seat.available || !seat.lent {
        return false;
    }
    let horizon = now + RETURNS_SOON_HORIZON;
    let mut return_at = seat.unavailable_until;
    if let Some(until) = return_at {
        if until > horizon {
            return false;
        }
    }
    // Only an *open* breaker can push the return time out further (or
    // rule it out); a closed breaker leaves `unavailable_until` as the
    // whole answer, matching `_returns_soon` only consulting
    // `self._breaker_view` inside its `if status.open:` branch.
    let Ok(status) = breaker.status(&seat.pool) else {
        return false;
    };
    if status.open {
        let reset_at = match status.reset_at {
            ResetAt::At(t) => Some(t),
            ResetAt::NoAutomaticReset | ResetAt::None => None,
        };
        if status.half_open || reset_at.is_none_or(|t| t > horizon) {
            return false;
        }
        return_at = match (return_at, reset_at) {
            (Some(u), Some(r)) => Some(u.max(r)),
            (Some(u), None) => Some(u),
            (None, r) => r,
        };
    }
    return_at.is_some_and(|t| now < t && t <= horizon)
}

/// Build a [`Cause::Unavailable`] skip. `transient` is the caller's
/// typed marker: an open breaker, a future `unavailable_until`, and a
/// failed local liveness probe are transient; operator-disabled and
/// lent-off are not.
fn unavailable(
    seat: &Seat,
    reason: impl Into<String>,
    breaker: &dyn BreakerQuery,
    now: Instant,
    transient: bool,
) -> Skip {
    Skip {
        seat: seat.name.clone(),
        cause: Cause::Unavailable,
        reason: reason.into(),
        returns_soon: returns_soon(seat, breaker, now),
        transient,
    }
}

fn admission_skip(seat: &Seat, error: mv_state::breaker_store::StoreError) -> Skip {
    Skip {
        seat: seat.name.clone(),
        cause: Cause::AdmissionState,
        reason: error.to_string(),
        returns_soon: false,
        transient: false,
    }
}

fn at_capacity(seat: &Seat, reason: impl Into<String>) -> Skip {
    Skip {
        seat: seat.name.clone(),
        cause: Cause::AtCapacity,
        reason: reason.into(),
        returns_soon: false,
        transient: true,
    }
}

/// `_availability` (`accounts.py:1048-1237`): six ordered,
/// short-circuiting checks. `role == nexus_role` skips only the breaker
/// check (4), and only while the pool is not half-open — a manual fence
/// past its own reset still blocks the orchestrator until a trial is
/// claimed.
#[allow(clippy::too_many_arguments)]
fn availability(
    seat: &Seat,
    role: &str,
    nexus_role: &str,
    breaker: &dyn BreakerQuery,
    task_id: &str,
    trial_token: Option<&str>,
    now: Instant,
) -> Result<(), Skip> {
    // 1. Static operator flag.
    if !seat.available {
        return Err(unavailable(
            seat,
            seat.unavailable_reason
                .clone()
                .unwrap_or_else(|| "marked unavailable in config".to_string()),
            breaker,
            now,
            false,
        ));
    }

    // 2. A still-future unavailable_until.
    if let Some(until) = seat.unavailable_until {
        if until > now {
            return Err(unavailable(
                seat,
                "unavailable until a future time",
                breaker,
                now,
                true,
            ));
        }
    }

    // 3. Lent off.
    if !seat.lent {
        return Err(unavailable(
            seat,
            "lent off — not in chains right now (`accounts lend` to change it)",
            breaker,
            now,
            false,
        ));
    }

    // 4. Pool breaker, bypassed only for the orchestrator while not half-open.
    let status = breaker
        .status(&seat.pool)
        .map_err(|error| admission_skip(seat, error))?;
    let trial_candidate = status.half_open
        && status.trial_claimed_by.as_ref().is_none_or(|claim| {
            trial_token.is_some_and(|token| claim.task_id == task_id && claim.token == token)
        });
    let breaker_check_applies = role != nexus_role || status.half_open;
    if status.open && !trial_candidate && breaker_check_applies {
        let reason = if status.half_open {
            format!(
                "HALF-OPEN (trial: {})",
                status
                    .trial_claimed_by
                    .as_ref()
                    .map(|c| c.task_id.as_str())
                    .unwrap_or("unclaimed")
            )
        } else if matches!(status.reset_at, ResetAt::NoAutomaticReset) {
            format!("breaker open for pool '{}': no automatic reset — a human has to resolve this and run `accounts reset`", seat.pool)
        } else if let Some(iso) = &status.reset_display {
            format!("breaker open for pool '{}', resets {iso}", seat.pool)
        } else {
            format!("breaker open for pool '{}'", seat.pool)
        };
        return Err(unavailable(seat, reason, breaker, now, true));
    }

    // 5. Seat cap vs. live open-agent count.
    if let Some(cap) = seat.cap {
        let name = &seat.name;
        match seat.open_count {
            Some(open) if open >= cap => {
                return Err(at_capacity(
                    seat,
                    format!(
                    "{} (`accounts limit {name} <n>` / `accounts limit {name} --off` to change it)",
                    crate::seatstate::cap_status(open, cap)
                ),
                ))
            }
            Some(_) | None => {}
        }
    }

    // 6. Local liveness, only for a local vendor.
    if seat.vendor == "local" {
        if let Some(Err(reason)) = &seat.local_alive {
            return Err(unavailable(seat, reason.clone(), breaker, now, true));
        }
    }

    Ok(())
}

/// `candidates`' per-entry filter (`accounts.py:1282-1467`), in its exact
/// order: vendor exclusion, no model, roles_allowed, max_brief_chars, no
/// command, availability, then (only once available) the reviewer's own
/// quota floor or else the fleet-wide one.
#[allow(clippy::too_many_arguments)]
fn evaluate_candidate(
    seat: &Seat,
    role: &str,
    reviewer_role: &str,
    nexus_role: &str,
    exclude_vendors: &[String],
    task_len_chars: usize,
    floors: QuotaFloors,
    breaker: &dyn BreakerQuery,
    task_id: &str,
    trial_token: Option<&str>,
    now: Instant,
    grant_rules: Option<&GrantSelectorRules>,
) -> Result<(), Skip> {
    if grant_rules.is_some_and(|rules| !rules.allows_seat_target(&seat.name)) {
        return Err(Skip {
            seat: seat.name.clone(),
            cause: Cause::GrantSeatMismatch,
            reason: "not targeted by active operator grant".to_string(),
            returns_soon: false,
            transient: false,
        });
    }
    if exclude_vendors.iter().any(|v| v == &seat.vendor) {
        return Err(Skip {
            seat: seat.name.clone(),
            cause: Cause::VendorExcluded,
            // Python's `f"vendor {account.vendor!r} excluded"`: `!r` is a
            // single-quoted repr, not `{:?}`'s double-quoted Rust Debug
            // form — a difference `conformance/diff_fuzz.py` catches on
            // any fallback reason this clause ends up inside (card
            // `<this task>`, scout2-gaps.md row #30's accompanying council
            // divergence, surfaced through council's own skip reasons).
            reason: format!("vendor '{}' excluded", seat.vendor),
            returns_soon: false,
            transient: false,
        });
    }
    if !seat.has_model {
        return Err(Skip {
            seat: seat.name.clone(),
            cause: Cause::NoModel,
            // Same `!r`-vs-`{:?}` quoting fix as the vendor-excluded skip
            // just above.
            reason: format!("{role} has no model for kind '{}'", seat.kind),
            returns_soon: false,
            transient: false,
        });
    }
    if let Some(allowed) = &seat.roles_allowed {
        let bypass = grant_rules.is_some_and(|rules| rules.allows_role_bypass(&seat.name));
        if !allowed.iter().any(|r| r == role) && !bypass {
            return Err(Skip {
                seat: seat.name.clone(),
                cause: Cause::RoleNotAllowed,
                reason: format!("{role} is not in {}'s roles_allowed", seat.name),
                returns_soon: false,
                transient: false,
            });
        }
    }
    if let Some(max_chars) = seat.max_brief_chars {
        if task_len_chars > max_chars {
            return Err(Skip {
                seat: seat.name.clone(),
                cause: Cause::BriefTooLong,
                reason: format!(
                    "brief is {task_len_chars} chars, over {}'s max_brief_chars ({max_chars})",
                    seat.name
                ),
                returns_soon: false,
                transient: false,
            });
        }
    }
    if seat.kind == "claude" && !seat.has_command {
        return Err(Skip {
            seat: seat.name.clone(),
            cause: Cause::NoCommand,
            reason: format!(
                "no command wrapper configured; set accounts.{}.command to the Claude wrapper from docs/install.md",
                seat.name
            ),
            returns_soon: false,
            transient: false,
        });
    }

    availability(seat, role, nexus_role, breaker, task_id, trial_token, now)?;

    if role == reviewer_role {
        if let Some(floor) = floors.reviewer_min_quota_percent {
            if quota_strictly_below(seat, floor) {
                return Err(Skip {
                    seat: seat.name.clone(),
                    cause: Cause::LowQuota,
                    reason: format!("below critic's quota floor of {floor}%"),
                    returns_soon: false,
                    transient: true,
                });
            }
            return Ok(());
        }
    }
    if let Some(floor) = floors.fleet_min_quota_percent.filter(|f| *f > 0.0) {
        if quota_at_or_below(seat, floor) {
            return Err(Skip {
                seat: seat.name.clone(),
                cause: Cause::Draining,
                reason: format!("draining: at or below the fleet quota floor of {floor}%"),
                returns_soon: false,
                transient: true,
            });
        }
    }
    Ok(())
}

/// Whether hitting `skip` under `policy` should end the walk right here.
/// `degrade_once_spent` tracks whether `DegradeOnce` has already used its
/// one tolerated step; vendor/model/role/brief-length mismatches never
/// consume it (`accounts.py`'s `VENDOR_EXCLUDED`/`NO_MODEL` carve-out,
/// extended here to the rest of [`BY_DESIGN_CAUSES`] plus `NoModel`,
/// none of which are in either policy's trigger set).
fn should_stop(policy: FallbackPolicy, skip: &Skip, degrade_once_spent: &mut bool) -> bool {
    match policy {
        FallbackPolicy::Degrade => false,
        FallbackPolicy::Warn => matches!(
            skip.cause,
            Cause::Unavailable | Cause::AtCapacity | Cause::NoCommand
        ),
        FallbackPolicy::Queue => {
            skip.cause == Cause::AtCapacity
                || (skip.cause == Cause::Unavailable && skip.returns_soon)
        }
        FallbackPolicy::DegradeOnce => {
            if matches!(skip.cause, Cause::Unavailable | Cause::AtCapacity) {
                if *degrade_once_spent {
                    true
                } else {
                    *degrade_once_spent = true;
                    false
                }
            } else {
                false
            }
        }
    }
}

/// Where an active dispatch seat preference came from, for ACCOUNT SELECTION
/// outcome and reason logging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreferenceSource {
    /// Per-dispatch `--prefer <seat>` flag(s).
    DispatchFlag,
    /// Fleet-wide default stored in `HERDR_PLUGIN_STATE_DIR` via
    /// `accounts prefer <seat>...`.
    FleetDefault,
}

impl PreferenceSource {
    /// Human-readable label included in selection reasons and dry-run blocks.
    pub fn label(self) -> &'static str {
        match self {
            Self::DispatchFlag => "--prefer",
            Self::FleetDefault => "fleet preference",
        }
    }
}

/// Ordered seat preference resolved for a selection run. Deduplicated while
/// preserving first-seen order; empty `seats` means no preference is active.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SeatPreference {
    pub seats: Vec<String>,
    pub source: Option<PreferenceSource>,
}

impl SeatPreference {
    pub fn is_empty(&self) -> bool {
        self.seats.is_empty()
    }
}

/// Resolve the effective seat preference for a dispatch: explicit `--prefer`
/// flags override the fleet default (`accounts prefer`). Duplicates are dropped
/// while preserving first-seen order, and blank entries are ignored.
pub fn resolve_preference(dispatch_prefer: &[String], fleet_prefer: &[String]) -> SeatPreference {
    let dedup = |list: &[String]| -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for raw in list {
            let name = raw.trim();
            if !name.is_empty() && seen.insert(name.to_string()) {
                out.push(name.to_string());
            }
        }
        out
    };
    let from_flag = dedup(dispatch_prefer);
    if !from_flag.is_empty() {
        return SeatPreference {
            seats: from_flag,
            source: Some(PreferenceSource::DispatchFlag),
        };
    }
    let from_fleet = dedup(fleet_prefer);
    if !from_fleet.is_empty() {
        return SeatPreference {
            seats: from_fleet,
            source: Some(PreferenceSource::FleetDefault),
        };
    }
    SeatPreference::default()
}

/// Fleet-wide ordered seat preference file stored in `HERDR_PLUGIN_STATE_DIR`
/// by `accounts prefer <seat>...` / cleared by `accounts prefer --clear`.
pub const FLEET_PREFER_FILENAME: &str = "fleet-prefer.json";
const FLEET_PREFER_LOCK_FILENAME: &str = "fleet-prefer.lock";

/// Path to the fleet-wide ordered seat preference file inside `state_dir`.
pub fn fleet_prefer_path(state_dir: &Path) -> PathBuf {
    state_dir.join(FLEET_PREFER_FILENAME)
}

/// Load the fleet-wide ordered seat preference from `state_dir`. Missing or
/// corrupt files fail open to an empty list so dispatch is never blocked.
pub fn load_fleet_prefer(state_dir: &Path) -> Vec<String> {
    let path = fleet_prefer_path(state_dir);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(raw) = serde_json::from_str::<Vec<String>>(&text) else {
        return Vec::new();
    };
    resolve_preference(&[], &raw).seats
}

/// Atomically persist the fleet-wide ordered seat preference in `state_dir`
/// under a lock. Passing an empty list clears the file.
pub fn save_fleet_prefer(state_dir: &Path, seats: &[String]) -> Result<(), String> {
    let normalized = resolve_preference(&[], seats).seats;
    if normalized.is_empty() {
        return clear_fleet_prefer(state_dir);
    }
    let lock_path = state_dir.join(FLEET_PREFER_LOCK_FILENAME);
    let _lock = mv_core::lock::acquire(
        &lock_path,
        "fleet-prefer",
        mv_core::lock::LOCK_ACQUIRE_TIMEOUT,
    )
    .map_err(|e| format!("failed to lock {}: {e}", lock_path.display()))?;
    let path = fleet_prefer_path(state_dir);
    let bytes = serde_json::to_vec_pretty(&normalized).expect("Vec<String> always serializes");
    mv_core::atomic::write_atomic(&path, &bytes)
        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    Ok(())
}

/// Remove the fleet-wide ordered seat preference file in `state_dir`.
pub fn clear_fleet_prefer(state_dir: &Path) -> Result<(), String> {
    let path = fleet_prefer_path(state_dir);
    if !path.exists() {
        return Ok(());
    }
    let lock_path = state_dir.join(FLEET_PREFER_LOCK_FILENAME);
    let _lock = mv_core::lock::acquire(
        &lock_path,
        "fleet-prefer",
        mv_core::lock::LOCK_ACQUIRE_TIMEOUT,
    )
    .map_err(|e| format!("failed to lock {}: {e}", lock_path.display()))?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("failed to remove {}: {e}", path.display())),
    }
}

/// A successful selection: the chosen seat, every entry skipped to reach
/// it, and (when the chosen seat's pool was half-open) the trial token
/// claimed on its behalf.
#[derive(Debug, Clone)]
pub struct Selection {
    pub seat: Seat,
    pub skipped: Vec<Skip>,
    pub trial_token: Option<String>,
    /// Pacing decisions included in dispatch output and the routing reason.
    pub quota_notes: Vec<String>,
    /// Active seat preference that applied to this selection, if any.
    pub preference: Option<SeatPreference>,
    /// Whether the chosen seat came directly from the active preference list
    /// rather than falling through to the unpreferred chain.
    pub selected_via_preference: bool,
}

impl Selection {
    /// Whether this selection fell back past at least one skipped seat,
    /// as opposed to landing on the chain's first entry.
    pub fn is_fallback(&self) -> bool {
        !self.skipped.is_empty()
    }

    /// Routing-log / ACCOUNT SELECTION `outcome` label for this selection.
    pub fn outcome(&self) -> &'static str {
        if self.selected_via_preference {
            if self.skipped.is_empty() {
                "preferred"
            } else {
                "preferred-fallback"
            }
        } else if self.is_fallback() {
            "chain-fallback"
        } else {
            "chain-primary"
        }
    }

    /// Human-readable selection reason for ACCOUNT SELECTION and the routing
    /// log, combining preference source, skipped seats, and quota headroom.
    pub fn describe_reason(&self, role_display: &str, project_name: &str) -> String {
        let skipped_summary = || {
            self.skipped
                .iter()
                .map(|s| format!("{} ({})", s.seat, s.reason))
                .collect::<Vec<_>>()
                .join("; ")
        };
        let active_pref = self.preference.as_ref().filter(|p| !p.is_empty());
        let reason = match active_pref {
            Some(pref) => {
                let source = pref
                    .source
                    .map(PreferenceSource::label)
                    .unwrap_or("preference");
                let list = pref.seats.join(" → ");
                if self.selected_via_preference {
                    if self.skipped.is_empty() {
                        format!(
                            "selected via {source} ({list}) in {role_display} chain for {project_name}"
                        )
                    } else {
                        format!(
                            "selected via {source} ({list}) in {role_display} chain for {project_name}; skipped {}",
                            skipped_summary()
                        )
                    }
                } else if !self.skipped.is_empty() {
                    format!(
                        "entry {} in {role_display} chain for {project_name} (after {source} {list}); skipped {}",
                        self.skipped.len() + 1,
                        skipped_summary()
                    )
                } else if !self.quota_notes.is_empty() {
                    format!(
                        "selected by quota headroom in {role_display} chain for {project_name} ({source} {list} not in chain)"
                    )
                } else {
                    format!(
                        "first entry in {role_display} chain for {project_name} ({source} {list} not in chain)"
                    )
                }
            }
            None => {
                if self.skipped.is_empty() && !self.quota_notes.is_empty() {
                    format!("selected by quota headroom in {role_display} chain for {project_name}")
                } else if self.skipped.is_empty() {
                    format!("first entry in {role_display} chain for {project_name}")
                } else {
                    format!(
                        "entry {} in {role_display} chain for {project_name}; skipped {}",
                        self.skipped.len() + 1,
                        skipped_summary()
                    )
                }
            }
        };
        if self.quota_notes.is_empty() {
            reason
        } else {
            format!("{reason}; quota headroom: {}", self.quota_notes.join("; "))
        }
    }
}

/// Every chain entry was unusable. Mirrors `ChainExhaustedError`
/// (`accounts.py:348-487`). `policy` is `Some` only when an early
/// policy-driven stop ended the walk (`Warn`/`Queue`/a spent
/// `DegradeOnce` step); it is `None` when `Degrade` ran out the chain
/// "naturally".
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct ChainExhaustedError {
    pub role: String,
    pub skipped: Vec<Skip>,
    pub exclude_vendors: Vec<String>,
    pub policy: Option<FallbackPolicy>,
    pub message: String,
}

fn causes_of(skipped: &[Skip]) -> HashSet<Cause> {
    skipped.iter().map(|s| s.cause).collect()
}

/// `s.account: s.reason` pairs, joined by `sep` — Python's own
/// `"; ".join(...)`/`"\n".join(...)` comprehensions (`accounts.py:389,
/// 414,432`), which share this exact pairing and differ only in
/// separator and whether each line is bulleted.
fn join_reasons(skipped: &[Skip], sep: &str) -> String {
    skipped
        .iter()
        .map(|s| format!("{}: {}", s.seat, s.reason))
        .collect::<Vec<_>>()
        .join(sep)
}

/// `  - account: reason` lines, one per skip — `accounts.py:439`'s own
/// `"\n".join(f"  - {s.account}: {s.reason}" for s in skipped)`.
fn format_reasons(skipped: &[Skip]) -> String {
    skipped
        .iter()
        .map(|s| format!("  - {}: {}", s.seat, s.reason))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `role`'s current display name, falling back to the raw wire string for
/// anything [`mv_config::roles::Role`] does not recognise (never expected
/// in practice — every caller passes one of the nine current keys — but
/// this message must not panic over a title).
fn display_role(role: &str) -> String {
    mv_config::roles::Role::from_config_key(role)
        .map(|r| r.display_name().to_string())
        .unwrap_or_else(|_| role.to_string())
}

/// `self.policy`'s wire word — Python's `FallbackPolicy(str, Enum)` reads
/// back as its own value (`"queue"`, `"warn"`, `"degrade_once"`) in an
/// f-string, never a Python-ism like `FallbackPolicy.QUEUE`.
fn policy_word(policy: FallbackPolicy) -> &'static str {
    match policy {
        FallbackPolicy::Warn => "warn",
        FallbackPolicy::Queue => "queue",
        FallbackPolicy::DegradeOnce => "degrade_once",
        FallbackPolicy::Degrade => "degrade",
    }
}

/// Byte-faithful port of `ChainExhaustedError.__init__`
/// (`accounts.py:367-485`), including its branch order, its early
/// returns, and every literal sentence — this is the text a human (or an
/// orchestrator parsing stderr) reads, and [`crate::council`]'s own
/// `CouncilTooSmallError` embeds this message verbatim (newline-flattened,
/// `council.py:269`) rather than re-deriving a summary of its own.
fn build_message(
    role: &str,
    project: &str,
    skipped: &[Skip],
    exclude_vendors: &[String],
    policy: Option<FallbackPolicy>,
) -> String {
    let role_display = display_role(role);
    let causes = causes_of(skipped);

    // `accounts.py:388-401`: an early policy-driven stop (`Warn`/`Queue`)
    // never reaches the generic "every account ... is unavailable" shape
    // below, and carries no TAIL sentence of its own.
    if matches!(
        policy,
        Some(FallbackPolicy::Queue) | Some(FallbackPolicy::Warn)
    ) {
        let policy = policy.expect("guarded by the outer match");
        let detail = join_reasons(skipped, "; ");
        let action = match policy {
            FallbackPolicy::Queue => {
                "Wait for the seat to become available; capacity waits can be retried with --wait-for-seat."
            }
            FallbackPolicy::Warn => "Warn and stop; automatic seat swaps and capacity waits are disabled.",
            FallbackPolicy::DegradeOnce | FallbackPolicy::Degrade => {
                unreachable!("guarded by the outer match")
            }
        };
        return format!(
            "the first eligible seat in the {role_display} chain for '{project}' is \
             unavailable ({detail}); fallback policy is {}, which does not permit a \
             seat swap. {action}",
            policy_word(policy)
        );
    }

    // `accounts.py:403-419`: a chain skipped purely for `AtCapacity` is a
    // retry, not a config problem — the fleet may be well below its own
    // cap while this one project's chain is briefly full.
    if skipped.iter().all(|s| s.cause == Cause::AtCapacity) && !skipped.is_empty() {
        return format!(
            "every seat in the {role_display} chain for '{project}' is at capacity \
             ({}); retry on a later tick.",
            join_reasons(skipped, "; ")
        );
    }

    // `accounts.py:421-438`: `AtCapacity` mixed only with by-design causes
    // (never a real candidate either way) keeps the same "retry" framing,
    // not the generic "something is unavailable" one below.
    if !skipped.is_empty()
        && causes.contains(&Cause::AtCapacity)
        && causes
            .iter()
            .all(|c| *c == Cause::AtCapacity || BY_DESIGN_CAUSES.contains(c))
    {
        return format!(
            "every seat in the {role_display} chain for '{project}' is at capacity \
             or excluded by design ({}); retry on a later tick.",
            join_reasons(skipped, "; ")
        );
    }

    // `accounts.py:439-443`: the generic shape every other exhaustion
    // falls through to.
    let mut message = format!(
        "every account in the {role_display} chain for '{project}' is unavailable:\n{}\n",
        format_reasons(skipped)
    );

    // `accounts.py:451-465`: a chain exhausted entirely by eligibility
    // causes (vendor exclusion, a role allow-list, a brief-length cap) is
    // working as designed, not a missing account.
    if !skipped.is_empty()
        && !causes.is_empty()
        && causes.iter().all(|c| BY_DESIGN_CAUSES.contains(c))
    {
        if causes == HashSet::from([Cause::VendorExcluded]) && !exclude_vendors.is_empty() {
            let vendors = exclude_vendors
                .iter()
                .map(|v| format!("'{v}'"))
                .collect::<Vec<_>>()
                .join(", ");
            message.push_str(&format!(
                "\nEvery seat left in the chain shares the excluded vendor ({vendors}) \
                 — reviewing same-vendor is refused by design (§12.1), not a missing \
                 account.\n"
            ));
        } else {
            message.push_str(
                "\nEvery seat left in the chain was never a candidate for this \
                 dispatch — excluded by §12.1's vendor rule, a role allow-list, or a \
                 brief-length cap — refused by design, not a missing account.\n",
            );
        }
    }

    // `accounts.py:466-473`.
    if !skipped.is_empty() && skipped.iter().all(|s| s.cause == Cause::LowQuota) {
        message.push_str(
            "\nEvery seat left in the chain is below [review_policy].min_quota_percent \
             — not down, just scarce. Wait for a seat's quota to reset, or lower \
             min_quota_percent in config if spending one anyway is acceptable.\n",
        );
    }

    // `accounts.py:474-480`: the only `policy` that can still be `Some`
    // here is `DegradeOnce` — `Warn`/`Queue` already returned above, and
    // `Degrade` running the chain out naturally passes `None` (this
    // module's own [`select`] mirrors that).
    if let Some(policy) = policy {
        message.push_str(&format!(
            "\n{role_display}'s fallback policy is {}, which accepts only one step \
             down the chain before refusing. That step is already spent on the seats \
             above, so any seat further down the chain was never tried.\n",
            policy_word(policy)
        ));
    }

    // `accounts.py:481-484`.
    message.push_str(
        "Multiverse will not route to an account outside the chain (route by path, \
         never by quota).",
    );
    message
}

impl ChainExhaustedError {
    fn new(
        role: &str,
        project: &str,
        skipped: Vec<Skip>,
        exclude_vendors: &[String],
        policy: Option<FallbackPolicy>,
    ) -> Self {
        let message = build_message(role, project, &skipped, exclude_vendors, policy);
        ChainExhaustedError {
            role: role.to_string(),
            skipped,
            exclude_vendors: exclude_vendors.to_vec(),
            policy,
            message,
        }
    }
}

/// Everything [`select`]/[`select_or_wait`] need about one dispatch's
/// chain walk *except* the chain itself, bundled so neither function
/// takes an unreadable argument list. The chain is passed separately
/// (to [`select`] directly, to [`select_or_wait`] through a closure) so a
/// caller can re-read live seat state — cap, open count, quota, breaker
/// inputs — on every poll, the way `_open_counts()`'s cache is cleared
/// and Herdr is re-read on every `select_or_wait` iteration
/// (`accounts.py:1593-1714`) rather than deciding against one stale
/// snapshot for the whole wait.
#[derive(Debug, Clone)]
pub struct SelectParams<'a> {
    pub role: &'a str,
    pub reviewer_role: &'a str,
    pub nexus_role: &'a str,
    pub exclude_vendors: &'a [String],
    pub task_len_chars: usize,
    pub floors: QuotaFloors,
    pub policy: FallbackPolicy,
    pub task_id: &'a str,
    pub trial_token: Option<&'a str>,
    /// The dispatching project's name, quoted into
    /// [`ChainExhaustedError`]'s message the way Python's own
    /// `project.name!r}` is (`accounts.py:397,417,435,441`) — this
    /// module is otherwise store/project-agnostic, but the refusal text
    /// a human reads needs to say which project's chain ran out.
    pub project: &'a str,
}

/// Reorders `chain` by seat preference before a [`select`] or
/// [`select_or_wait`] walk — the port of `accounts.py`'s
/// `AccountSelector._reorder_chain_by_preference` (card
/// `20261102-b-423e4e`: today neither walker reorders at all, so
/// `accounts prefer` configuration has no effect on seat choice).
///
/// A stable partition, not a full sort: every seat `preferred` answers
/// `true` for is moved ahead of every seat it does not, each group
/// keeping its original relative order. `lend` plays no part here —
/// a lent-off seat is not specially demoted by this function, because
/// it does not need to be: `availability`'s own check already skips
/// a `seat.lent == false` entry wherever it ends up in the chain, so a
/// preferred-but-lent-off seat still loses to the next usable one.
/// "lend off beats prefer" is therefore a property of availability,
/// not of reordering.
///
/// The preference walk stays deliberately store-agnostic (see the module
/// doc) — `preferred` is a plain closure rather than a live
/// `mv_engine::seatstate` read, so a caller supplies
/// a predicate over a successfully loaded seat-state map (or an
/// equivalent) once it has a seatstate store to read, and calls this
/// before [`select`]/[`select_or_wait`] rather than this module
/// reading one itself.
pub fn reorder_chain_by_preference(chain: &[Seat], preferred: impl Fn(&str) -> bool) -> Vec<Seat> {
    let mut front = Vec::with_capacity(chain.len());
    let mut back = Vec::with_capacity(chain.len());
    for seat in chain {
        if preferred(&seat.name) {
            front.push(seat.clone());
        } else {
            back.push(seat.clone());
        }
    }
    front.extend(back);
    front
}

/// Reorders `chain` by an ordered list of preferred seat names: every name in
/// `preferred` that exists in `chain` moves to the front in `preferred`'s exact
/// order (ignoring duplicates and names absent from `chain`), followed by the
/// remaining chain entries in their original order.
pub fn reorder_chain_by_ordered_preference(chain: &[Seat], preferred: &[String]) -> Vec<Seat> {
    partition_chain_by_ordered_preference(chain, preferred)
        .0
        .into_iter()
        .map(|(_, seat)| seat)
        .collect()
}

/// Partition `chain` into `(ordered_entries_with_orig_index, preferred_count)`.
fn partition_chain_by_ordered_preference(
    chain: &[Seat],
    preferred: &[String],
) -> (Vec<(usize, Seat)>, usize) {
    let mut chosen_indices = HashSet::new();
    let mut front = Vec::with_capacity(chain.len());
    for pref_name in preferred {
        if let Some((orig_idx, seat)) = chain
            .iter()
            .enumerate()
            .find(|(idx, s)| s.name == *pref_name && !chosen_indices.contains(idx))
        {
            chosen_indices.insert(orig_idx);
            front.push((orig_idx, seat.clone()));
        }
    }
    let preferred_count = front.len();
    for (orig_idx, seat) in chain.iter().enumerate() {
        if !chosen_indices.contains(&orig_idx) {
            front.push((orig_idx, seat.clone()));
        }
    }
    (front, preferred_count)
}

/// `select` (`accounts.py:1467-1577`): walk the chain, claiming a
/// half-open trial on the first otherwise-usable seat and failing that
/// one candidate over (not the whole call) if another dispatch already
/// holds it.
pub fn select(
    chain: &[Seat],
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    now: Instant,
) -> Result<Selection, ChainExhaustedError> {
    select_with_quota(chain, params, breaker, now, None)
}

/// Dispatch selection with optional quota pacing, preserving unknown entries' positions.
pub fn select_with_quota(
    chain: &[Seat],
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    now: Instant,
    quota: Option<&QuotaSnapshot>,
) -> Result<Selection, ChainExhaustedError> {
    select_with_quota_and_preference(chain, params, breaker, now, quota, None)
}

/// Single-seat eligibility and safety check mirroring
/// [`select_with_quota_preference_and_grants`], used at final admission under
/// the fleet lock to verify a selected seat still passes every quota, breaker,
/// cap, availability, and role-eligibility rule before any grant is consumed.
pub fn check_seat_with_quota_and_grants(
    seat: &Seat,
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    now: Instant,
    quota: Option<&QuotaSnapshot>,
    grant_rules: Option<&GrantSelectorRules>,
) -> Result<(), Skip> {
    if grant_rules.is_some_and(|rules| !rules.allows_seat_target(&seat.name)) {
        return Err(Skip {
            seat: seat.name.clone(),
            cause: Cause::GrantSeatMismatch,
            reason: "not targeted by active operator grant".to_string(),
            returns_soon: false,
            transient: false,
        });
    }
    let quota = quota.filter(|q| q.policy.enabled);
    if let Some(q) = quota {
        if let Some(until) = q.rate_limited_until(&seat.pool) {
            return Err(Skip {
                seat: seat.name.clone(),
                cause: Cause::Draining,
                reason: format!(
                    "rate limited until {}: skipped",
                    mv_core::time::format_seconds_utc(until)
                ),
                returns_soon: false,
                transient: true,
            });
        }
        if q.headroom(&seat.pool)
            .is_some_and(|h| h.used_percent >= f64::from(q.policy.hard_ceiling_percent))
        {
            return Err(Skip {
                seat: seat.name.clone(),
                cause: Cause::Draining,
                reason: format!(
                    "quota hard ceiling {}% used: skipped until window resets",
                    q.policy.hard_ceiling_percent
                ),
                returns_soon: false,
                transient: true,
            });
        }
    }
    let mut capped = seat.clone();
    if let Some(q) = quota {
        capped.cap = q.effective_cap(&seat.pool, seat.cap);
    }
    evaluate_candidate(
        &capped,
        params.role,
        params.reviewer_role,
        params.nexus_role,
        params.exclude_vendors,
        params.task_len_chars,
        params.floors,
        breaker,
        params.task_id,
        params.trial_token,
        now,
        grant_rules,
    )
}

/// Dispatch selection with optional quota pacing and ordered seat preference.
///
/// Preferred seats present in `chain` move to the front in their requested
/// order and stay ahead of quota-paced unpreferred seats, while still being
/// subject to every eligibility check, quota hard ceiling skip, and quota soft
/// ceiling cap. Ineligible preferred seats are skipped with their logged reason
/// and never forced.
pub fn select_with_quota_and_preference(
    chain: &[Seat],
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    now: Instant,
    quota: Option<&QuotaSnapshot>,
    preference: Option<&SeatPreference>,
) -> Result<Selection, ChainExhaustedError> {
    select_with_quota_preference_and_grants(chain, params, breaker, now, quota, preference, None)
}

/// Dispatch selection with optional quota pacing, ordered seat preference, and
/// explicit operator-grant selector rules.
pub fn select_with_quota_preference_and_grants(
    chain: &[Seat],
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    now: Instant,
    quota: Option<&QuotaSnapshot>,
    preference: Option<&SeatPreference>,
    grant_rules: Option<&GrantSelectorRules>,
) -> Result<Selection, ChainExhaustedError> {
    let active_pref = preference.filter(|p| !p.is_empty());
    let (mut ordered, preferred_count) = match active_pref {
        Some(pref) => partition_chain_by_ordered_preference(chain, &pref.seats),
        None => (
            chain
                .iter()
                .enumerate()
                .map(|(i, s)| (i, s.clone()))
                .collect(),
            0,
        ),
    };
    let quota = quota.filter(|q| q.policy.enabled);
    let ordered_seats: Vec<Seat> = ordered.iter().map(|(_, s)| s.clone()).collect();
    let notes = quota
        .filter(|q| {
            ordered_seats
                .iter()
                .any(|s| q.headroom(&s.pool).is_some() || q.rate_limited_until(&s.pool).is_some())
        })
        .map_or_else(Vec::new, |q| quota_notes(&ordered_seats, q));
    if let Some(q) = quota {
        // Pace only eligible unpreferred slots with a known pace; preferred
        // seats keep their explicit order ahead of the unpreferred suffix.
        let mut positions = Vec::new();
        let mut paced = Vec::new();
        for (index, (orig_idx, seat)) in ordered.iter().enumerate().skip(preferred_count) {
            if q.rate_limited_until(&seat.pool).is_some() {
                continue;
            }
            let Some(headroom) = q.headroom(&seat.pool) else {
                continue;
            };
            let Some(pace) = headroom.pace else { continue };
            if headroom.used_percent >= f64::from(q.policy.hard_ceiling_percent) {
                continue;
            }
            let mut capped = seat.clone();
            capped.cap = q.effective_cap(&seat.pool, seat.cap);
            if evaluate_candidate(
                &capped,
                params.role,
                params.reviewer_role,
                params.nexus_role,
                params.exclude_vendors,
                params.task_len_chars,
                params.floors,
                breaker,
                params.task_id,
                params.trial_token,
                now,
                grant_rules,
            )
            .is_ok()
            {
                positions.push(index);
                paced.push((*orig_idx, seat.clone(), pace));
            }
        }
        paced.sort_by(|a, b| b.2.total_cmp(&a.2));
        for (index, (orig_idx, seat, _)) in positions.into_iter().zip(paced) {
            ordered[index] = (orig_idx, seat);
        }
    }
    let mut skipped = Vec::new();
    let mut degrade_once_spent = false;

    for (pos, (orig_idx, seat)) in ordered.iter().enumerate() {
        let in_preferred_prefix = pos < preferred_count;
        let promoted_by_preference = in_preferred_prefix
            && ordered[pos + 1..]
                .iter()
                .any(|(later_orig, _)| *later_orig < *orig_idx);
        if grant_rules.is_some_and(|rules| !rules.allows_seat_target(&seat.name)) {
            skipped.push(Skip {
                seat: seat.name.clone(),
                cause: Cause::GrantSeatMismatch,
                reason: "not targeted by active operator grant".to_string(),
                returns_soon: false,
                transient: false,
            });
            continue;
        }
        if let Some(q) = quota {
            if let Some(until) = q.rate_limited_until(&seat.pool) {
                skipped.push(Skip {
                    seat: seat.name.clone(),
                    cause: Cause::Draining,
                    reason: format!(
                        "rate limited until {}: skipped",
                        mv_core::time::format_seconds_utc(until)
                    ),
                    returns_soon: false,
                    transient: true,
                });
                continue;
            }
            if q.headroom(&seat.pool)
                .is_some_and(|h| h.used_percent >= f64::from(q.policy.hard_ceiling_percent))
            {
                skipped.push(Skip {
                    seat: seat.name.clone(),
                    cause: Cause::Draining,
                    reason: format!(
                        "quota hard ceiling {}% used: skipped until window resets",
                        q.policy.hard_ceiling_percent
                    ),
                    returns_soon: false,
                    transient: true,
                });
                continue;
            }
        }
        let mut capped = seat.clone();
        if let Some(q) = quota {
            capped.cap = q.effective_cap(&seat.pool, seat.cap);
        }
        let seat = &capped;
        let candidate = evaluate_candidate(
            seat,
            params.role,
            params.reviewer_role,
            params.nexus_role,
            params.exclude_vendors,
            params.task_len_chars,
            params.floors,
            breaker,
            params.task_id,
            params.trial_token,
            now,
            grant_rules,
        );
        let skip = match candidate {
            Ok(()) => {
                let store_refusal = |error| {
                    ChainExhaustedError::new(
                        params.role,
                        params.project,
                        vec![admission_skip(seat, error)],
                        params.exclude_vendors,
                        None,
                    )
                };
                let status = breaker.status(&seat.pool).map_err(store_refusal)?;
                if !status.half_open {
                    return Ok(Selection {
                        seat: seat.clone(),
                        skipped,
                        trial_token: None,
                        quota_notes: notes,
                        preference: active_pref.cloned(),
                        selected_via_preference: in_preferred_prefix,
                    });
                }
                match breaker
                    .claim_trial(&seat.pool, params.task_id, params.trial_token)
                    .map_err(store_refusal)?
                {
                    Some(token) => {
                        return Ok(Selection {
                            seat: seat.clone(),
                            skipped,
                            trial_token: Some(token),
                            quota_notes: notes,
                            preference: active_pref.cloned(),
                            selected_via_preference: in_preferred_prefix,
                        })
                    }
                    None => Skip {
                        seat: seat.name.clone(),
                        cause: Cause::Unavailable,
                        reason: "half-open trial claimed by another dispatch".to_string(),
                        returns_soon: false,
                        transient: true,
                    },
                }
            }
            Err(skip) => skip,
        };

        let stop = skip.cause == Cause::AdmissionState
            || !promoted_by_preference
                && should_stop(params.policy, &skip, &mut degrade_once_spent);
        skipped.push(skip);
        if stop {
            return Err(ChainExhaustedError::new(
                params.role,
                params.project,
                skipped,
                params.exclude_vendors,
                Some(params.policy),
            ));
        }
    }

    Err(ChainExhaustedError::new(
        params.role,
        params.project,
        skipped,
        params.exclude_vendors,
        None,
    ))
}

/// Something able to pause the calling thread, injected so
/// [`select_or_wait`] is testable without a real 1800-second wait.
pub trait Sleeper {
    /// Block the calling thread for `duration`.
    fn sleep(&mut self, duration: Duration);
}

/// The production [`Sleeper`]: a real, blocking `std::thread::sleep`.
pub struct RealSleeper;

impl Sleeper for RealSleeper {
    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// `DEFAULT_SEAT_WAIT_TIMEOUT` (`accounts.py:934`).
pub const DEFAULT_SEAT_WAIT_TIMEOUT_SECS: f64 = 1800.0;
/// `select_or_wait`'s default `poll_interval`.
pub const DEFAULT_POLL_INTERVAL_SECS: f64 = 30.0;

/// Why [`select_or_wait`] gave up.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum WaitError {
    /// `timeout` was `NaN`, infinite, or negative.
    #[error("timeout must be None or a finite, non-negative number of seconds, got {0:?}")]
    InvalidTimeout(f64),
    /// The chain ran out for a reason waiting cannot fix.
    #[error(transparent)]
    ChainExhausted(#[from] ChainExhaustedError),
    /// The timeout elapsed while waitable seats were still at a cap or a
    /// quota ceiling (card `20261123-b-853616`): the same exhaustion, plus
    /// how long was waited for it to clear, so a refusal after a 30-minute
    /// wait does not read like one raised at once.
    #[error("{error}{}", crate::dispatch::waited_note(*.waited_secs))]
    TimedOut {
        error: ChainExhaustedError,
        waited_secs: f64,
    },
}

/// The seats [`select_or_wait`] will wait for: each one at its open-agent
/// cap ([`Cause::AtCapacity`]) or a quota ceiling ([`Cause::Draining`]),
/// matching [`crate::queue::seats_to_wait_for`]. Empty when waiting cannot
/// help: a `warn` policy stop (capacity waits are disabled), or admission
/// state that could not be read. By-design skips (excluded vendors, a role
/// allow-list) are ignored so a mixed chain still waits on the seats that
/// can free.
fn wait_entries(err: &ChainExhaustedError) -> Vec<&Skip> {
    if err.policy == Some(FallbackPolicy::Warn)
        || err
            .skipped
            .iter()
            .any(|skip| skip.cause == Cause::AdmissionState)
    {
        return Vec::new();
    }
    err.skipped
        .iter()
        .filter(|skip| matches!(skip.cause, Cause::AtCapacity | Cause::Draining))
        .collect()
}

fn should_keep_waiting(err: &ChainExhaustedError, policy: FallbackPolicy) -> bool {
    // Quota skips can exhaust the chain without recording an early policy stop.
    policy != FallbackPolicy::Warn && !wait_entries(err).is_empty()
}

/// Knobs for [`select_or_wait`] beyond the chain-walk request itself.
pub struct WaitOptions<'a> {
    /// `None` waits indefinitely; `Some(seconds)` must be finite and
    /// non-negative.
    pub timeout: Option<f64>,
    pub poll_interval: f64,
    pub sleeper: &'a mut dyn Sleeper,
    /// Called with a human-readable wait message before each sleep.
    pub on_wait: &'a mut dyn FnMut(&str),
}

impl<'a> WaitOptions<'a> {
    /// Default timeout/poll-interval (`DEFAULT_SEAT_WAIT_TIMEOUT_SECS`/
    /// `DEFAULT_POLL_INTERVAL_SECS`), with the caller's own `sleeper` and
    /// `on_wait`.
    pub fn new(sleeper: &'a mut dyn Sleeper, on_wait: &'a mut dyn FnMut(&str)) -> Self {
        WaitOptions {
            timeout: Some(DEFAULT_SEAT_WAIT_TIMEOUT_SECS),
            poll_interval: DEFAULT_POLL_INTERVAL_SECS,
            sleeper,
            on_wait,
        }
    }
}

fn wait_message(err: &ChainExhaustedError, poll_interval: f64, waited: f64) -> String {
    let subject = if err.policy == Some(FallbackPolicy::Queue) {
        "the selected seat"
    } else {
        "every seat"
    };
    let entries = wait_entries(err)
        .iter()
        .map(|s| format!("{}: {}", s.seat, s.reason))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "waiting on {subject} ({entries}); polled every {poll_interval}s, waited {waited}s so far"
    )
}

/// `select_or_wait` (`accounts.py:1593-1714`): poll [`select`] until it
/// succeeds, the timeout elapses, or a skip is hit that waiting cannot
/// fix. `chain` is called fresh on every attempt (including the first) so
/// a caller can hand back newly-read live state each poll — mirroring
/// Python re-reading Herdr every iteration rather than trusting a stale
/// snapshot. `now` is likewise re-read every attempt so a fake clock can
/// advance it in lockstep with a fake [`Sleeper`].
pub fn select_or_wait(
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    chain: impl FnMut() -> Vec<Seat>,
    opts: WaitOptions,
    now: impl FnMut() -> Instant,
) -> Result<Selection, WaitError> {
    select_or_wait_with_quota(params, breaker, chain, opts, now, &|| None)
}

/// Re-read quota evidence with each live chain poll.
pub fn select_or_wait_with_quota(
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    chain: impl FnMut() -> Vec<Seat>,
    opts: WaitOptions,
    now: impl FnMut() -> Instant,
    quota: &dyn Fn() -> Option<QuotaSnapshot>,
) -> Result<Selection, WaitError> {
    select_or_wait_with_quota_and_preference(params, breaker, chain, opts, now, quota, None)
}

/// Re-read quota evidence with each live chain poll while honoring seat preference.
pub fn select_or_wait_with_quota_and_preference(
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    chain: impl FnMut() -> Vec<Seat>,
    opts: WaitOptions,
    now: impl FnMut() -> Instant,
    quota: &dyn Fn() -> Option<QuotaSnapshot>,
    preference: Option<&SeatPreference>,
) -> Result<Selection, WaitError> {
    select_or_wait_with_quota_preference_and_grants(
        params, breaker, chain, opts, now, quota, preference, None,
    )
}

/// Re-read quota evidence with each live chain poll while honoring seat
/// preference and explicit operator-grant selector rules.
#[allow(clippy::too_many_arguments)]
pub fn select_or_wait_with_quota_preference_and_grants(
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    mut chain: impl FnMut() -> Vec<Seat>,
    opts: WaitOptions,
    now: impl FnMut() -> Instant,
    quota: &dyn Fn() -> Option<QuotaSnapshot>,
    preference: Option<&SeatPreference>,
    grant_rules: Option<&GrantSelectorRules>,
) -> Result<Selection, WaitError> {
    match select_or_wait_checked_with_quota_preference_and_grants(
        params,
        breaker,
        || Ok::<_, std::convert::Infallible>(chain()),
        opts,
        now,
        quota,
        preference,
        grant_rules,
    ) {
        Ok(selection) => Ok(selection),
        Err(CheckedWaitError::Wait(error)) => Err(error),
        Err(CheckedWaitError::Source(never)) => match never {},
    }
}

/// A failed live chain read is distinct from selector exhaustion or timeout.
#[derive(Debug, thiserror::Error)]
pub enum CheckedWaitError<E> {
    /// The source could not establish current seat occupancy.
    #[error("seat source failed: {0}")]
    Source(E),
    /// Selection failed or the wait budget expired.
    #[error(transparent)]
    Wait(#[from] WaitError),
}

/// Fallible live chain polling. Source errors return before quota, breaker
/// claims, selection or sleeping; all ordinary wait behavior is shared with
/// [`select_or_wait_with_quota_preference_and_grants`].
#[allow(clippy::too_many_arguments)]
pub fn select_or_wait_checked_with_quota_preference_and_grants<E>(
    params: &SelectParams,
    breaker: &dyn BreakerQuery,
    mut chain: impl FnMut() -> Result<Vec<Seat>, E>,
    opts: WaitOptions,
    mut now: impl FnMut() -> Instant,
    quota: &dyn Fn() -> Option<QuotaSnapshot>,
    preference: Option<&SeatPreference>,
    grant_rules: Option<&GrantSelectorRules>,
) -> Result<Selection, CheckedWaitError<E>> {
    if let Some(timeout) = opts.timeout {
        if !timeout.is_finite() || timeout < 0.0 {
            return Err(WaitError::InvalidTimeout(timeout).into());
        }
    }

    let mut waited = 0.0_f64;
    loop {
        let current_chain = chain().map_err(CheckedWaitError::Source)?;
        match select_with_quota_preference_and_grants(
            &current_chain,
            params,
            breaker,
            now(),
            quota().as_ref(),
            preference,
            grant_rules,
        ) {
            Ok(selection) => return Ok(selection),
            Err(err) => {
                if !should_keep_waiting(&err, params.policy) {
                    return Err(WaitError::ChainExhausted(err).into());
                }
                if let Some(timeout) = opts.timeout {
                    if waited >= timeout {
                        return Err(WaitError::TimedOut {
                            error: err,
                            waited_secs: waited,
                        }
                        .into());
                    }
                }
                (opts.on_wait)(&wait_message(&err, opts.poll_interval, waited));
                let this_sleep = match opts.timeout {
                    None => opts.poll_interval,
                    Some(timeout) => opts.poll_interval.min(timeout - waited),
                }
                .max(0.0);
                opts.sleeper.sleep(Duration::from_secs_f64(this_sleep));
                waited += this_sleep;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(name: &str, pool: &str) -> Seat {
        Seat {
            name: name.to_string(),
            vendor: pool.split(':').next().unwrap_or(pool).to_string(),
            pool: pool.to_string(),
            kind: "claude".to_string(),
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

    fn quota_snapshot() -> QuotaSnapshot {
        QuotaSnapshot {
            policy: mv_config::load::DispatchQuota::default(),
            gauges: Default::default(),
            breakers: Default::default(),
            now: crate::breaker::parse_stored_timestamp("2026-12-04T12:00:00Z").unwrap(),
        }
    }

    fn quota_gauge(
        q: &QuotaSnapshot,
        used: f64,
        minutes: u32,
        left_minutes: i64,
    ) -> mv_state::gauge::GaugeEntry {
        mv_state::gauge::GaugeEntry {
            percent_left: Some(100.0 - used),
            window_minutes: Some(minutes),
            observed_at: Some(mv_core::time::format_seconds_utc(q.now)),
            resets_at: Some(mv_core::time::format_seconds_utc(
                q.now + time::Duration::minutes(left_minutes),
            )),
            ..Default::default()
        }
    }

    fn paced_select(
        chain: &[Seat],
        q: &QuotaSnapshot,
        policy: FallbackPolicy,
    ) -> Result<Selection, ChainExhaustedError> {
        select_with_quota(
            chain,
            &params(&[], policy),
            &FakeBreaker::new(),
            Instant::now(),
            Some(q),
        )
    }

    #[test]
    fn quota_pacing_orders_by_window_headroom_not_raw_percentage() {
        let mut q = quota_snapshot();
        q.gauges.insert("a".into(), quota_gauge(&q, 45.0, 300, 300)); // r = .5
        q.gauges.insert("b".into(), quota_gauge(&q, 72.0, 300, 30)); // r = 2
        let chain = [seat("a", "a"), seat("b", "b")];
        let selected = paced_select(&chain, &q, FallbackPolicy::Degrade).unwrap();
        assert_eq!(selected.seat.name, "b");
        assert!(selected
            .quota_notes
            .iter()
            .any(|s| s.contains("a: quota 45.0% used; r=0.500 (deprioritized)")));
        assert!(selected
            .quota_notes
            .iter()
            .any(|s| s.contains("b: quota 72.0% used; r=2.000 (on pace)")));
        // Weekly headroom can be tighter than the healthy session.
        let weekly = quota_gauge(&q, 81.0, 10080, 10080);
        let b = q.gauges.get_mut("b").unwrap();
        b.percent_left_secondary = weekly.percent_left;
        b.resets_at_secondary = weekly.resets_at;
        b.window_minutes_secondary = weekly.window_minutes;
        assert_eq!(
            paced_select(&chain, &q, FallbackPolicy::Degrade)
                .unwrap()
                .seat
                .name,
            "a"
        );
    }

    #[test]
    fn quota_pacing_uses_pool_availability_not_the_worst_account_in_its_label() {
        let mut q = quota_snapshot();
        let mut pool = quota_gauge(&q, 40.0, 10080, 2880);
        pool.vendor = Some("claude".into());
        pool.label = Some("pool 60% left · 3/5 with room · worst 95% used (57%/60% weekly)".into());
        q.gauges.insert("a".into(), pool);
        assert_eq!(q.headroom("a").unwrap().used_percent, 40.0);
        assert_eq!(q.effective_cap("a", None), None);
        let chain = [seat("a", "a"), seat("b", "b")];
        let selected = paced_select(&chain, &q, FallbackPolicy::Degrade).unwrap();
        assert_eq!(selected.seat.name, "a");
        assert!(selected.skipped.is_empty());

        // The hard ceiling still works when the pool itself has only 5% left.
        q.gauges.get_mut("a").unwrap().percent_left = Some(5.0);
        assert_eq!(q.effective_cap("a", None), Some(0));
        let selected = paced_select(&chain, &q, FallbackPolicy::Degrade).unwrap();
        assert_eq!(selected.seat.name, "b");
        assert_eq!(selected.skipped[0].cause, Cause::Draining);
    }

    #[test]
    fn quota_pacing_soft_ceiling_limits_concurrent_lanes_at_88_percent() {
        let mut q = quota_snapshot();
        q.gauges.insert("a".into(), quota_gauge(&q, 88.0, 300, 150));
        let mut a = seat("a", "a");
        a.open_count = Some(0);
        let chain = [a.clone(), seat("b", "b")];
        let selected = paced_select(&chain, &q, FallbackPolicy::Degrade).unwrap();
        assert_eq!(selected.seat.name, "a");
        assert_eq!(selected.seat.cap, Some(1));
        a.open_count = Some(1);
        assert_eq!(
            paced_select(&[a.clone(), seat("b", "b")], &q, FallbackPolicy::Degrade)
                .unwrap()
                .seat
                .name,
            "b"
        );
        assert_eq!(
            paced_select(&[a.clone()], &q, FallbackPolicy::Degrade)
                .unwrap_err()
                .skipped[0]
                .cause,
            Cause::AtCapacity
        );
        a.open_count = None;
        assert_eq!(
            paced_select(&[a.clone()], &q, FallbackPolicy::Degrade)
                .unwrap()
                .seat
                .cap,
            Some(1)
        );
        q.gauges.get_mut("a").unwrap().percent_left = Some(12.1);
        assert_eq!(
            paced_select(&[a], &q, FallbackPolicy::Degrade)
                .unwrap()
                .seat
                .cap,
            None
        );
    }

    #[test]
    fn quota_pacing_hard_ceiling_skips_at_93_percent_under_every_policy() {
        let mut q = quota_snapshot();
        q.gauges.insert("a".into(), quota_gauge(&q, 93.0, 300, 150));
        for policy in [
            FallbackPolicy::Degrade,
            FallbackPolicy::Warn,
            FallbackPolicy::Queue,
            FallbackPolicy::DegradeOnce,
        ] {
            let selected = paced_select(&[seat("a", "a"), seat("b", "b")], &q, policy).unwrap();
            assert_eq!(selected.seat.name, "b");
            assert_eq!(selected.skipped[0].cause, Cause::Draining);
            assert!(selected.skipped[0]
                .reason
                .contains("quota hard ceiling 93%"));
        }
        assert_eq!(q.effective_cap("a", None), Some(0));
        assert!(paced_select(&[seat("a", "a")], &q, FallbackPolicy::Degrade)
            .unwrap_err()
            .message
            .contains("quota hard ceiling"));
    }

    #[test]
    fn quota_pacing_stale_unknown_and_equal_gauges_keep_chain_order() {
        let mut q = quota_snapshot();
        let mut expired = quota_gauge(&q, 99.0, 300, 0);
        q.gauges.insert("a".into(), expired.clone());
        let chain = [seat("a", "a"), seat("b", "b")];
        assert_eq!(
            paced_select(&chain, &q, FallbackPolicy::Degrade)
                .unwrap()
                .seat
                .name,
            "a"
        );
        // Observation age expires at the shorter of six hours and the window.
        expired.resets_at = Some(mv_core::time::format_seconds_utc(
            q.now + time::Duration::hours(1),
        ));
        for (minutes, age) in [(300, 300), (10080, 360)] {
            expired.window_minutes = Some(minutes);
            expired.observed_at = Some(mv_core::time::format_seconds_utc(
                q.now - time::Duration::minutes(age),
            ));
            q.gauges.insert("a".into(), expired.clone());
            assert_eq!(
                paced_select(&chain, &q, FallbackPolicy::Degrade)
                    .unwrap()
                    .seat
                    .name,
                "a"
            );
        }
        q.gauges.clear();
        q.gauges.insert("a".into(), quota_gauge(&q, 45.0, 300, 150));
        q.gauges.insert("b".into(), quota_gauge(&q, 45.0, 300, 150));
        assert_eq!(
            paced_select(&chain, &q, FallbackPolicy::Degrade)
                .unwrap()
                .seat
                .name,
            "a"
        );
        // An unknown slot stays fixed even between two reordered, known slots.
        q.gauges.insert("b".into(), quota_gauge(&q, 10.0, 300, 30));
        let mixed = [seat("a", "a"), seat("unknown", "unknown"), seat("b", "b")];
        assert_eq!(
            paced_select(&mixed, &q, FallbackPolicy::Degrade)
                .unwrap()
                .seat
                .name,
            "b"
        );
        let mut a = seat("a", "a");
        a.available = false;
        assert_eq!(
            paced_select(
                &[a, seat("unknown", "unknown"), seat("b", "b")],
                &q,
                FallbackPolicy::Degrade
            )
            .unwrap()
            .seat
            .name,
            "unknown"
        );
    }

    // Revert: give headroom its own age limit again and it drifts from the
    // rule the breaker and the account listing use.
    #[test]
    fn quota_headroom_expires_with_the_shared_staleness_rule() {
        let mut q = quota_snapshot();
        for minutes in [None, Some(0), Some(30), Some(300), Some(10080)] {
            for age in [0, 29, 30, 299, 300, 359, 360] {
                for resets_in in [None, Some(0), Some(60)] {
                    let observed_at = q.now - time::Duration::minutes(age);
                    let resets_at = resets_in.map(|left| q.now + time::Duration::minutes(left));
                    let gauge = mv_state::gauge::GaugeEntry {
                        window_minutes: minutes,
                        observed_at: Some(mv_core::time::format_seconds_utc(observed_at)),
                        resets_at: resets_at.map(mv_core::time::format_seconds_utc),
                        ..quota_gauge(&q, 45.0, 300, 300)
                    };
                    q.gauges.insert("a".into(), gauge);
                    assert_eq!(
                        q.headroom("a").is_none(),
                        crate::breaker::gauge_is_stale(
                            resets_at,
                            Some(observed_at),
                            minutes,
                            q.now
                        ),
                        "window {minutes:?}, age {age}, resets in {resets_in:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn quota_pacing_windows_expire_independently_and_manual_reset_wins() {
        let mut q = quota_snapshot();
        let mut gauge = quota_gauge(&q, 99.0, 300, 0);
        gauge.percent_left_secondary = Some(7.0);
        gauge.window_minutes_secondary = Some(10080);
        gauge.resets_at_secondary = Some(mv_core::time::format_seconds_utc(
            q.now + time::Duration::days(2),
        ));
        q.gauges.insert("a".into(), gauge);
        assert_eq!(
            paced_select(
                &[seat("a", "a"), seat("b", "b")],
                &q,
                FallbackPolicy::Degrade
            )
            .unwrap()
            .seat
            .name,
            "b"
        );
        q.breakers.insert(
            "a".into(),
            mv_state::breaker_store::BreakerEntry {
                close_reason: Some("manual reset".into()),
                closed_at: Some(mv_core::time::format_seconds_utc(q.now)),
                ..Default::default()
            },
        );
        assert_eq!(
            paced_select(
                &[seat("a", "a"), seat("b", "b")],
                &q,
                FallbackPolicy::Degrade
            )
            .unwrap()
            .seat
            .name,
            "a"
        );
    }

    #[test]
    fn quota_pacing_legacy_windows_and_missing_clocks() {
        let mut q = quota_snapshot();
        let mut gauge = quota_gauge(&q, 45.0, 10080, 5040);
        gauge.window_minutes = None;
        gauge.label = Some("weekly limit".into());
        q.gauges.insert("a".into(), gauge.clone());
        assert_eq!(q.headroom("a").unwrap().pace, Some(1.0));
        gauge.label = Some("session limit".into());
        gauge.resets_at = Some(mv_core::time::format_seconds_utc(
            q.now + time::Duration::minutes(150),
        ));
        q.gauges.insert("a".into(), gauge.clone());
        assert_eq!(q.headroom("a").unwrap().pace, Some(1.0));
        gauge.label = None;
        gauge.vendor = Some("codex".into());
        q.gauges.insert("a".into(), gauge.clone());
        assert_eq!(q.headroom("a").unwrap().pace, Some(1.0));
        gauge.resets_at = None;
        gauge.percent_left = Some(7.0);
        q.gauges.insert("a".into(), gauge);
        assert_eq!(q.headroom("a").unwrap().pace, None);
        assert_eq!(
            paced_select(
                &[seat("a", "a"), seat("b", "b")],
                &q,
                FallbackPolicy::Degrade
            )
            .unwrap()
            .seat
            .name,
            "b"
        );
    }

    #[test]
    fn quota_pacing_honors_custom_limits_and_secondary_observation_age() {
        let mut q = quota_snapshot();
        q.policy.soft_ceiling_percent = 80;
        q.policy.hard_ceiling_percent = 95;
        q.policy.at_ceiling_limit = 2;
        q.gauges.insert("a".into(), quota_gauge(&q, 90.0, 300, 150));
        assert_eq!(q.effective_cap("a", None), Some(2));
        assert_eq!(q.effective_cap("a", Some(1)), Some(1));
        let mut gauge = quota_gauge(&q, 10.0, 300, 150);
        gauge.percent_left_secondary = Some(1.0);
        gauge.window_minutes_secondary = Some(10080);
        gauge.resets_at_secondary = Some(mv_core::time::format_seconds_utc(
            q.now + time::Duration::days(1),
        ));
        gauge.extra.insert(
            "observed_at_secondary".into(),
            serde_json::json!(mv_core::time::format_seconds_utc(
                q.now - time::Duration::hours(6)
            )),
        );
        q.gauges.insert("a".into(), gauge);
        assert_eq!(q.effective_cap("a", None), None);
        assert_eq!(q.headroom("a").unwrap().used_percent, 10.0);
    }

    #[test]
    fn quota_pacing_disabled_restores_chain_and_configured_caps() {
        let mut q = quota_snapshot();
        q.gauges.insert("a".into(), quota_gauge(&q, 99.0, 300, 150));
        q.policy.enabled = false;
        let selected = paced_select(
            &[seat("a", "a"), seat("b", "b")],
            &q,
            FallbackPolicy::Degrade,
        )
        .unwrap();
        assert_eq!(selected.seat.name, "a");
        assert_eq!(selected.seat.cap, None);
        assert!(selected.quota_notes.is_empty());
    }

    // --- Card 20261204-b-6550ff: provider schema v1 pacing signals ---

    #[test]
    fn quota_pacing_projection_before_reset_slows_pool_like_soft_ceiling() {
        let mut q = quota_snapshot();
        // 55% used is well below the 88% soft ceiling, but projected_threshold_at
        // is earlier than resets_at, so the pool is slowed to at_ceiling_limit=1.
        let mut gauge = quota_gauge(&q, 55.0, 10080, 48 * 60);
        let projected = mv_core::time::format_seconds_utc(q.now + time::Duration::hours(12));
        apply_gauge_v1_metadata(
            &mut gauge,
            &GaugeV1Metadata {
                projected_threshold_at: Some(projected.clone()),
                ..Default::default()
            },
        );
        q.gauges.insert("a".into(), gauge);

        let mut a = seat("a", "a");
        a.open_count = Some(0);
        let selected = paced_select(&[a.clone(), seat("b", "b")], &q, FallbackPolicy::Degrade)
            .expect("0 open lanes fits within at_ceiling_limit=1");
        assert_eq!(selected.seat.name, "a");
        assert_eq!(selected.seat.cap, Some(1));
        assert!(
            selected.quota_notes.iter().any(|note| {
                note.contains("a: quota 55.0% used")
                    && note.contains(&format!(
                        "projected threshold {projected} before reset: at most 1 concurrent lanes"
                    ))
            }),
            "{:?}",
            selected.quota_notes
        );
        assert!(
            selected
                .describe_reason("Builder", "sandbox")
                .contains(&format!("projected threshold {projected} before reset")),
            "{}",
            selected.describe_reason("Builder", "sandbox")
        );

        // At 1 open lane, the projection cap skips to fallback (or AtCapacity alone).
        a.open_count = Some(1);
        let fallback = paced_select(&[a.clone(), seat("b", "b")], &q, FallbackPolicy::Degrade)
            .expect("falls back when projection cap is full");
        assert_eq!(fallback.seat.name, "b");
        assert_eq!(fallback.skipped[0].cause, Cause::AtCapacity);
        assert!(
            fallback
                .quota_notes
                .iter()
                .any(|note| note.contains("projected threshold")),
            "{:?}",
            fallback.quota_notes
        );
        assert_eq!(
            paced_select(&[a.clone()], &q, FallbackPolicy::Degrade)
                .unwrap_err()
                .skipped[0]
                .cause,
            Cause::AtCapacity
        );
        // Tighter configured cap wins over at_ceiling_limit.
        q.policy.at_ceiling_limit = 2;
        assert_eq!(q.effective_cap("a", None), Some(2));
        assert_eq!(q.effective_cap("a", Some(1)), Some(1));
        q.policy.at_ceiling_limit = 1;

        // Projected at or after resets_at does NOT slow the pool.
        let at_reset = q.gauges["a"].resets_at.clone().unwrap();
        let after_reset = mv_core::time::format_seconds_utc(q.now + time::Duration::hours(60));
        for safe in [at_reset, after_reset] {
            apply_gauge_v1_metadata(
                q.gauges.get_mut("a").unwrap(),
                &GaugeV1Metadata {
                    projected_threshold_at: Some(safe),
                    ..Default::default()
                },
            );
            assert_eq!(q.effective_cap("a", None), None);
            assert!(q.headroom("a").unwrap().projected_threshold_at.is_none());
        }

        // Missing resets_at or disabled quota pacing keeps today's behavior.
        apply_gauge_v1_metadata(
            q.gauges.get_mut("a").unwrap(),
            &GaugeV1Metadata {
                projected_threshold_at: Some(projected.clone()),
                ..Default::default()
            },
        );
        q.gauges.get_mut("a").unwrap().resets_at = None;
        assert_eq!(q.effective_cap("a", None), None);
        q.gauges.get_mut("a").unwrap().resets_at = Some(mv_core::time::format_seconds_utc(
            q.now + time::Duration::hours(48),
        ));

        // Secondary window projection before its own reset also slows the pool.
        let sec_reset = mv_core::time::format_seconds_utc(q.now + time::Duration::hours(4));
        let sec_proj = mv_core::time::format_seconds_utc(q.now + time::Duration::hours(2));
        {
            let entry = q.gauges.get_mut("a").unwrap();
            entry.percent_left_secondary = Some(50.0);
            entry.resets_at_secondary = Some(sec_reset);
            entry.window_minutes_secondary = Some(300);
            apply_gauge_v1_metadata(
                entry,
                &GaugeV1Metadata {
                    projected_threshold_at_secondary: Some(sec_proj),
                    ..Default::default()
                },
            );
        }
        assert_eq!(q.effective_cap("a", None), Some(1));

        q.policy.enabled = false;
        assert_eq!(q.effective_cap("a", None), None);
    }

    #[test]
    fn quota_pacing_rate_limited_until_skips_like_hard_ceiling_until_expiry() {
        let mut q = quota_snapshot();
        // Low usage (30% used), but rate_limited_until is in the future.
        let mut gauge = quota_gauge(&q, 30.0, 10080, 72 * 60);
        let until = mv_core::time::format_seconds_utc(q.now + time::Duration::minutes(25));
        apply_gauge_v1_metadata(
            &mut gauge,
            &GaugeV1Metadata {
                rate_limited_until: Some(until.clone()),
                ..Default::default()
            },
        );
        q.gauges.insert("a".into(), gauge);

        assert_eq!(q.effective_cap("a", None), Some(0));
        for policy in [
            FallbackPolicy::Degrade,
            FallbackPolicy::Warn,
            FallbackPolicy::Queue,
            FallbackPolicy::DegradeOnce,
        ] {
            let selected = paced_select(&[seat("a", "a"), seat("b", "b")], &q, policy)
                .expect("falls back past rate-limited seat under every policy");
            assert_eq!(selected.seat.name, "b");
            assert_eq!(selected.skipped[0].cause, Cause::Draining);
            assert_eq!(
                selected.skipped[0].reason,
                format!("rate limited until {until}: skipped")
            );
            assert!(
                selected
                    .quota_notes
                    .iter()
                    .any(|note| note.contains(&format!("rate limited until {until}: skipped"))),
                "{:?}",
                selected.quota_notes
            );
        }

        // Preferred seat is also skipped when rate-limited.
        let pref = resolve_preference(&["a".into()], &[]);
        let pref_selected = select_with_quota_and_preference(
            &[seat("b", "b"), seat("a", "a")],
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            Some(&q),
            Some(&pref),
        )
        .unwrap();
        assert_eq!(pref_selected.seat.name, "b");
        assert_eq!(pref_selected.skipped[0].seat, "a");
        assert_eq!(pref_selected.skipped[0].cause, Cause::Draining);

        // Once now reaches or passes rate_limited_until, the skip clears.
        let mut expired = q.clone();
        expired.now = q.now + time::Duration::minutes(25);
        assert_eq!(expired.rate_limited_until("a"), None);
        assert_eq!(expired.effective_cap("a", None), None);
        assert_eq!(
            paced_select(
                &[seat("a", "a"), seat("b", "b")],
                &expired,
                FallbackPolicy::Degrade
            )
            .unwrap()
            .seat
            .name,
            "a"
        );

        // Manual breaker reset after observed_at clears an older rate_limited_until.
        let mut reset_q = q.clone();
        reset_q.breakers.insert(
            "a".into(),
            mv_state::breaker_store::BreakerEntry {
                close_reason: Some("manual reset".into()),
                closed_at: Some(mv_core::time::format_seconds_utc(q.now)),
                ..Default::default()
            },
        );
        assert_eq!(reset_q.rate_limited_until("a"), None);
        assert_eq!(
            paced_select(
                &[seat("a", "a"), seat("b", "b")],
                &reset_q,
                FallbackPolicy::Degrade
            )
            .unwrap()
            .seat
            .name,
            "a"
        );

        // Rate-limited seat with no percent_left still skips until expiry.
        let mut no_pct = quota_snapshot();
        let mut bare = mv_state::gauge::GaugeEntry::default();
        apply_gauge_v1_metadata(
            &mut bare,
            &GaugeV1Metadata {
                rate_limited_until: Some(until.clone()),
                ..Default::default()
            },
        );
        no_pct.gauges.insert("a".into(), bare);
        let sel = paced_select(
            &[seat("a", "a"), seat("b", "b")],
            &no_pct,
            FallbackPolicy::Warn,
        )
        .unwrap();
        assert_eq!(sel.seat.name, "b");
        assert!(sel
            .quota_notes
            .iter()
            .any(|note| note.contains(&format!("a: rate limited until {until}: skipped"))));
    }

    struct FakeBreaker {
        statuses: std::collections::HashMap<String, BreakerStatus>,
        claims: std::cell::RefCell<std::collections::HashMap<String, (String, String)>>,
    }

    impl FakeBreaker {
        fn new() -> Self {
            FakeBreaker {
                statuses: std::collections::HashMap::new(),
                claims: std::cell::RefCell::new(std::collections::HashMap::new()),
            }
        }

        fn with(mut self, pool: &str, status: BreakerStatus) -> Self {
            self.statuses.insert(pool.to_string(), status);
            self
        }
    }

    impl BreakerQuery for FakeBreaker {
        fn status(&self, pool: &str) -> Result<BreakerStatus, mv_state::breaker_store::StoreError> {
            Ok(self
                .statuses
                .get(pool)
                .cloned()
                .unwrap_or(BreakerStatus::CLOSED))
        }

        fn claim_trial(
            &self,
            pool: &str,
            task_id: &str,
            token: Option<&str>,
        ) -> Result<Option<String>, mv_state::breaker_store::StoreError> {
            let mut claims = self.claims.borrow_mut();
            Ok(match claims.get(pool) {
                Some((holder_task, holder_token)) => {
                    if holder_task == task_id && Some(holder_token.as_str()) == token {
                        Some(holder_token.clone())
                    } else {
                        None
                    }
                }
                None => {
                    let new_token = format!("token-{task_id}");
                    claims.insert(pool.to_string(), (task_id.to_string(), new_token.clone()));
                    Some(new_token)
                }
            })
        }
    }

    const ROLE: &str = "builder";
    const REVIEWER: &str = "critic";
    const NEXUS: &str = "nexus";

    fn params(exclude: &[String], policy: FallbackPolicy) -> SelectParams<'_> {
        SelectParams {
            role: ROLE,
            project: "sandbox",
            reviewer_role: REVIEWER,
            nexus_role: NEXUS,
            exclude_vendors: exclude,
            task_len_chars: 100,
            floors: QuotaFloors::default(),
            policy,
            task_id: "20261102-builder-abcdef",
            trial_token: None,
        }
    }

    // --- availability ordering ---

    #[test]
    fn available_false_beats_an_open_and_an_expired_breaker() {
        let mut s = seat("a", "pool");
        s.available = false;
        s.unavailable_reason = Some("disabled by operator".to_string());
        let breaker = FakeBreaker::new().with(
            "pool",
            BreakerStatus {
                open: true,
                half_open: false,
                reset_at: ResetAt::None,
                reset_display: None,
                trial_claimed_by: None,
            },
        );
        let err = availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).unwrap_err();
        assert_eq!(err.cause, Cause::Unavailable);
        assert_eq!(err.reason, "disabled by operator");
        assert!(!err.transient);
    }

    #[test]
    fn orchestrator_role_only_skips_the_breaker_check_when_not_half_open() {
        let s = seat("a", "pool");
        let breaker = FakeBreaker::new().with(
            "pool",
            BreakerStatus {
                open: true,
                half_open: false,
                reset_at: ResetAt::None,
                reset_display: None,
                trial_claimed_by: None,
            },
        );
        assert!(availability(&s, NEXUS, NEXUS, &breaker, "t1", None, Instant::now()).is_ok());
        assert!(availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).is_err());
    }

    #[test]
    fn orchestrator_still_blocked_by_a_half_open_breaker_without_a_trial() {
        let s = seat("a", "pool");
        let breaker = FakeBreaker::new().with(
            "pool",
            BreakerStatus {
                open: true,
                half_open: true,
                reset_at: ResetAt::None,
                reset_display: None,
                trial_claimed_by: Some(TrialClaim {
                    task_id: "other-task".to_string(),
                    token: "other-token".to_string(),
                }),
            },
        );
        let err = availability(&s, NEXUS, NEXUS, &breaker, "t1", None, Instant::now()).unwrap_err();
        assert_eq!(err.reason, "HALF-OPEN (trial: other-task)");
        assert!(err.transient);
    }

    #[test]
    fn tripping_one_pool_leaves_a_sibling_pool_of_the_same_vendor_usable() {
        let codex = seat("codex", "chatgpt");
        let codex_work = seat("codex-work", "chatgpt:work");
        let breaker = FakeBreaker::new().with(
            "chatgpt",
            BreakerStatus {
                open: true,
                half_open: false,
                reset_at: ResetAt::None,
                reset_display: None,
                trial_claimed_by: None,
            },
        );
        assert!(availability(&codex, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).is_err());
        assert!(availability(
            &codex_work,
            ROLE,
            NEXUS,
            &breaker,
            "t1",
            None,
            Instant::now()
        )
        .is_ok());
    }

    #[test]
    fn timed_breaker_skip_reason_includes_the_reset_timestamp() {
        // Python `_availability` (`accounts.py:1205-1212`): a timed trip
        // renders `breaker open for pool {pool!r}, resets {iso}`. Found
        // missing the `, resets …` clause via `conformance/diff_fuzz.py`
        // seed 9000.
        let s = seat("a", "pool");
        let breaker = FakeBreaker::new().with(
            "pool",
            BreakerStatus {
                open: true,
                half_open: false,
                reset_at: ResetAt::At(Instant::now() + Duration::from_secs(3600)),
                reset_display: Some("2030-01-01T00:00:00+00:00".into()),
                trial_claimed_by: None,
            },
        );
        let err = availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).unwrap_err();
        assert_eq!(
            err.reason,
            "breaker open for pool 'pool', resets 2030-01-01T00:00:00+00:00"
        );
        assert!(err.transient);
    }

    // --- capacity ---

    #[test]
    fn availability_below_cap_is_available() {
        let mut s = seat("a", "pool");
        s.cap = Some(2);
        s.open_count = Some(1);
        let breaker = FakeBreaker::new();
        assert!(availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).is_ok());
    }

    #[test]
    fn availability_at_cap_reads_at_capacity() {
        let mut s = seat("a", "pool");
        s.cap = Some(2);
        s.open_count = Some(2);
        let breaker = FakeBreaker::new();
        let err = availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).unwrap_err();
        assert_eq!(err.cause, Cause::AtCapacity);
        assert!(err.transient);
    }

    /// Card `20261118-b-2ff1de`: unlike `accounts`'s plain STATE column
    /// (pinned to the Python reference by conformance scenario
    /// `accounts-open-agent-cap`), no conformance scenario pins this
    /// dispatch-unavailability reason text, so it names its own clearing
    /// lever in the same inline style as the "lent off" reason above.
    #[test]
    fn at_cap_reason_names_the_clearing_lever() {
        let mut s = seat("a", "pool");
        s.cap = Some(2);
        s.open_count = Some(2);
        let breaker = FakeBreaker::new();
        let err = availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).unwrap_err();
        assert_eq!(
            err.reason,
            "at cap: 2/2 open agents \
             (`accounts limit a <n>` / `accounts limit a --off` to change it)"
        );
    }

    #[test]
    fn unreadable_count_does_not_bypass_local_liveness() {
        let mut s = seat("a", "pool");
        s.cap = Some(2);
        s.open_count = None;
        s.vendor = "local".to_owned();
        s.local_alive = Some(Err("local seat unreachable".to_owned()));
        let breaker = FakeBreaker::new();
        let err = availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).unwrap_err();
        assert_eq!(err.cause, Cause::Unavailable);
        assert_eq!(err.reason, "local seat unreachable");
        assert!(err.transient);
    }

    #[test]
    fn unreadable_count_allows_both_capped_and_uncapped_seats() {
        let mut capped = seat("capped", "pool");
        capped.cap = Some(1);
        capped.open_count = None;
        let mut uncapped = seat("uncapped", "pool2");
        uncapped.cap = None;
        uncapped.open_count = None;
        let breaker = FakeBreaker::new();
        assert!(availability(&capped, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).is_ok());
        assert!(availability(&uncapped, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).is_ok());
    }

    // --- local liveness (card `20261106-b-255666`) ---

    #[test]
    fn failed_local_liveness_probe_is_unavailable_with_the_probe_s_own_reason() {
        let mut s = seat("local-seat", "pool");
        s.vendor = "local".to_string();
        s.local_alive = Some(Err(
            "local seat health check failed at http://127.0.0.1:1234/v1/models (timed out)"
                .to_string(),
        ));
        let breaker = FakeBreaker::new();
        let err = availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).unwrap_err();
        assert_eq!(err.cause, Cause::Unavailable);
        assert_eq!(
            err.reason,
            "local seat health check failed at http://127.0.0.1:1234/v1/models (timed out)"
        );
        assert!(err.transient);
    }

    #[test]
    fn successful_local_liveness_probe_is_available() {
        let mut s = seat("local-seat", "pool");
        s.vendor = "local".to_string();
        s.local_alive = Some(Ok(()));
        let breaker = FakeBreaker::new();
        assert!(availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).is_ok());
    }

    #[test]
    fn an_unprobed_local_seat_is_not_blocked_by_check_6() {
        // `local_alive: None` means "not probed by this caller" (e.g.
        // `seed_seat`'s digest-only build) — check 6 must not fail-closed
        // on a seat it was never asked to evaluate.
        let mut s = seat("local-seat", "pool");
        s.vendor = "local".to_string();
        let breaker = FakeBreaker::new();
        assert!(availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).is_ok());
    }

    #[test]
    fn a_failed_probe_on_a_non_local_vendor_is_never_consulted() {
        let mut s = seat("cloud-seat", "pool");
        s.local_alive = Some(Err("would fail the chain if read".to_string()));
        let breaker = FakeBreaker::new();
        assert!(availability(&s, ROLE, NEXUS, &breaker, "t1", None, Instant::now()).is_ok());
    }

    #[test]
    fn parse_http_url_splits_host_port_and_path() {
        assert_eq!(
            parse_http_url("http://127.0.0.1:1234/v1/models"),
            Some(("127.0.0.1".to_string(), 1234, "/v1/models".to_string()))
        );
        assert_eq!(
            parse_http_url("http://localhost"),
            Some(("localhost".to_string(), 80, "/".to_string()))
        );
        assert_eq!(parse_http_url("https://example.com"), None);
        assert_eq!(parse_http_url("http://:1234/"), None);
    }

    #[test]
    fn parse_status_code_reads_the_leading_status_line() {
        assert_eq!(parse_status_code(b"HTTP/1.1 200 OK\r\n\r\n{}"), Some(200));
        assert_eq!(
            parse_status_code(b"HTTP/1.1 404 Not Found\r\n\r\n"),
            Some(404)
        );
        assert_eq!(parse_status_code(b"not an http response"), None);
    }

    /// Spins a one-shot loopback listener that writes `response` to the
    /// first connection then closes — a hermetic stand-in for the LM
    /// Studio/Ollama endpoint `probe_local_http` targets, touching only
    /// `127.0.0.1` and never the real fleet (AGENTS.md).
    fn serve_once(response: &'static [u8]) -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response);
                let _ = stream.flush();
            }
        });
        addr
    }

    #[test]
    fn probe_local_http_reports_ok_for_a_2xx_response() {
        let addr = serve_once(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
        let url = format!("http://{addr}/v1/models");
        // Card `20261212-b-dd1ba7`: the answer depends on `serve_once`'s
        // thread being scheduled, so allow a loaded host 30s.
        let result = probe_local_http("local", &url, Duration::from_secs(30));
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn probe_local_http_reports_the_status_for_a_non_2xx_response() {
        let addr = serve_once(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n");
        let url = format!("http://{addr}/v1/models");
        let result = probe_local_http("local", &url, Duration::from_secs(30));
        assert_eq!(
            result,
            Err(format!(
                "local seat health check at {url} returned HTTP 503"
            ))
        );
    }

    #[test]
    fn probe_local_http_reports_connection_refused_against_a_closed_port() {
        // Bind, read the ephemeral port, then drop the listener so nothing
        // is answering it — still entirely within loopback.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let url = format!("http://{addr}/v1/models");
        // Refused connections fail at once; 30s only bounds the unlikely
        // case that a parallel test rebound the port in between.
        let result = probe_local_http("local", &url, Duration::from_secs(30));
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .starts_with(&format!("local seat health check failed at {url} (")));
    }

    /// Finding B13. Revert: try only the first address and the server on
    /// the second is never reached.
    #[test]
    fn connect_any_moves_past_an_address_that_refuses() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let refused = closed.local_addr().unwrap();
        drop(closed);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap();
        let timeout = Duration::from_secs(30);
        let deadline = Instant::now() + timeout;
        let stream = connect_any(&[refused, open], timeout, deadline).unwrap();
        assert_eq!(stream.peer_addr().unwrap(), open);
        assert!(connect_any(std::slice::from_ref(&refused), timeout, deadline).is_err());
    }

    /// Finding B13. Revert: read to the end with only a per-read timeout
    /// and the trickle is waited out, then reported healthy.
    #[test]
    fn a_response_that_trickles_past_the_overall_deadline_times_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            // Six seconds of trickle against a two-second overall deadline.
            for _ in 0..120 {
                if stream.write_all(b"x").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let url = format!("http://{addr}/v1/models");
        assert_eq!(
            probe_local_http("local", &url, Duration::from_millis(400)),
            Err(format!(
                "local seat health check failed at {url} (timed out)"
            ))
        );
    }

    /// Finding B13. Revert: read without a size cap and this never returns
    /// before the deadline.
    #[test]
    fn an_endless_response_is_judged_by_its_status_line() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
            while stream.write_all(&[b'x'; 8192]).is_ok() {}
        });
        let url = format!("http://{addr}/v1/models");
        let result = probe_local_http("local", &url, Duration::from_secs(6));
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn probe_local_http_reports_no_health_url_configured_for_a_blank_url() {
        let result = probe_local_http("ollama-win", "   ", Duration::from_secs(2));
        assert_eq!(
            result,
            Err("no health URL configured for local account ollama-win".to_string())
        );
    }

    #[test]
    fn http_local_liveness_probe_wires_the_account_name_and_url_through() {
        let result = HttpLocalLivenessProbe.probe("ollama-win", "");
        assert_eq!(
            result,
            Err("no health URL configured for local account ollama-win".to_string())
        );
    }

    // --- reorder_chain_by_preference ---

    #[test]
    fn prefer_puts_the_preferred_seat_ahead_in_select() {
        let a = seat("a", "pool-a");
        let b = seat("b", "pool-b");
        let chain = [a, b];
        let reordered = reorder_chain_by_preference(&chain, |name| name == "b");
        let names: Vec<&str> = reordered.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["b", "a"]);

        let breaker = FakeBreaker::new();
        let exclude = vec![];
        let selection = select(
            &reordered,
            &params(&exclude, FallbackPolicy::Degrade),
            &breaker,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(selection.seat.name, "b");
    }

    #[test]
    fn lend_off_beats_prefer() {
        let a = seat("a", "pool-a");
        let mut b = seat("b", "pool-b");
        b.lent = false;
        let chain = [a, b];
        // "b" is preferred and so reordered ahead of "a" — but its lend
        // being off still makes it unavailable, so `select` falls
        // through to "a" regardless of chain position.
        let reordered = reorder_chain_by_preference(&chain, |name| name == "b");
        assert_eq!(reordered[0].name, "b");

        let breaker = FakeBreaker::new();
        let exclude = vec![];
        let selection = select(
            &reordered,
            &params(&exclude, FallbackPolicy::Degrade),
            &breaker,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(selection.seat.name, "a");
    }

    #[test]
    fn prefer_reversal_flips_the_selection_back() {
        let a = seat("a", "pool-a");
        let b = seat("b", "pool-b");
        let chain = [a, b];

        let b_preferred = reorder_chain_by_preference(&chain, |name| name == "b");
        assert_eq!(b_preferred[0].name, "b");

        let a_preferred = reorder_chain_by_preference(&chain, |name| name == "a");
        assert_eq!(a_preferred[0].name, "a");
    }

    #[test]
    fn reorder_is_a_stable_partition_not_a_sort() {
        let chain = [
            seat("a", "pool-a"),
            seat("b", "pool-b"),
            seat("c", "pool-c"),
            seat("d", "pool-d"),
        ];
        let reordered = reorder_chain_by_preference(&chain, |name| name == "b" || name == "d");
        let names: Vec<&str> = reordered.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["b", "d", "a", "c"]);
    }

    #[test]
    fn reorder_with_no_preference_leaves_the_chain_unchanged() {
        let chain = [seat("a", "pool-a"), seat("b", "pool-b")];
        let reordered = reorder_chain_by_preference(&chain, |_| false);
        let names: Vec<&str> = reordered.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    // --- FallbackPolicy stop conditions ---

    #[test]
    fn degrade_walks_past_both_and_reaches_the_third_seat() {
        let mut a = seat("a", "pool-a");
        a.available = false;
        let mut b = seat("b", "pool-b");
        b.cap = Some(1);
        b.open_count = Some(1);
        let c = seat("c", "pool-c");
        let chain = [a, b, c];
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let selection = select(
            &chain,
            &params(&exclude, FallbackPolicy::Degrade),
            &breaker,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(selection.seat.name, "c");
        assert_eq!(selection.skipped.len(), 2);
    }

    #[test]
    fn degrade_once_takes_one_step_then_refuses_the_next() {
        let mut a = seat("a", "pool-a");
        a.available = false;
        let b = seat("b", "pool-b");
        let c = seat("c", "pool-c");
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let chain_one_down = [a.clone(), b.clone(), c.clone()];
        let selection = select(
            &chain_one_down,
            &params(&exclude, FallbackPolicy::DegradeOnce),
            &breaker,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(selection.seat.name, "b");

        let mut b_unavailable = b.clone();
        b_unavailable.available = false;
        let chain_two_down = [a, b_unavailable, c];
        let err = select(
            &chain_two_down,
            &params(&exclude, FallbackPolicy::DegradeOnce),
            &breaker,
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(err.skipped.len(), 2);
        assert_eq!(err.policy, Some(FallbackPolicy::DegradeOnce));
    }

    #[test]
    fn vendor_exclusion_and_no_model_never_spend_the_degrade_once_step() {
        let mut excluded = seat("excluded", "pool-a");
        excluded.vendor = "codex".to_string();
        let mut no_model = seat("no-model", "pool-b");
        no_model.has_model = false;
        let mut unavailable_seat = seat("unavailable", "pool-c");
        unavailable_seat.available = false;
        let target = seat("target", "pool-d");
        let chain = [excluded, no_model, unavailable_seat, target];
        let exclude = vec!["codex".to_string()];
        let breaker = FakeBreaker::new();
        let selection = select(
            &chain,
            &params(&exclude, FallbackPolicy::DegradeOnce),
            &breaker,
            Instant::now(),
        )
        .unwrap();
        // Only one *countable* skip (the UNAVAILABLE seat) preceded the
        // selection, so DegradeOnce's single step was not yet spent.
        assert_eq!(selection.seat.name, "target");
        assert_eq!(selection.skipped.len(), 3);
    }

    #[test]
    fn no_command_stops_warn_but_not_degrade_once() {
        let mut no_command = seat("no-command", "pool-a");
        no_command.has_command = false;
        let fallback = seat("fallback", "pool-b");
        let chain = [no_command, fallback];
        let exclude = vec![];
        let breaker = FakeBreaker::new();

        let err = select(
            &chain,
            &params(&exclude, FallbackPolicy::Warn),
            &breaker,
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(err.skipped.len(), 1);
        assert_eq!(err.skipped[0].cause, Cause::NoCommand);

        let selection = select(
            &chain,
            &params(&exclude, FallbackPolicy::DegradeOnce),
            &breaker,
            Instant::now(),
        )
        .unwrap();
        assert_eq!(selection.seat.name, "fallback");
    }

    #[test]
    fn warn_refuses_capacity_without_waiting_or_swapping() {
        let mut capped = seat("capped", "pool-a");
        capped.cap = Some(1);
        capped.open_count = Some(1);
        let fallback = seat("fallback", "pool-b");
        let chain = [capped, fallback];
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let err = select(
            &chain,
            &params(&exclude, FallbackPolicy::Warn),
            &breaker,
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(err.skipped.len(), 1);
        assert_eq!(err.policy, Some(FallbackPolicy::Warn));
    }

    #[test]
    fn queue_waits_for_primary_capacity_instead_of_using_a_free_fallback() {
        let mut capped = seat("capped", "pool-a");
        capped.cap = Some(1);
        capped.open_count = Some(1);
        let fallback = seat("fallback", "pool-b");
        let chain = [capped, fallback];
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let err = select(
            &chain,
            &params(&exclude, FallbackPolicy::Queue),
            &breaker,
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(err.skipped.len(), 1);
        assert_eq!(err.skipped[0].cause, Cause::AtCapacity);
    }

    #[test]
    fn chain_exhausted_purely_at_capacity_is_a_single_line_retry_refusal() {
        let mut a = seat("a", "pool-a");
        a.cap = Some(1);
        a.open_count = Some(1);
        let mut b = seat("b", "pool-b");
        b.cap = Some(1);
        b.open_count = Some(1);
        let chain = [a, b];
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let err = select(
            &chain,
            &params(&exclude, FallbackPolicy::Degrade),
            &breaker,
            Instant::now(),
        )
        .unwrap_err();
        assert!(err.message.contains(
            "is at capacity (a: at cap: 1/1 open agents \
             (`accounts limit a <n>` / `accounts limit a --off` to change it); \
             b: at cap: 1/1 open agents \
             (`accounts limit b <n>` / `accounts limit b --off` to change it)); \
             retry on a later tick."
        ));
    }

    // --- quota floors ---

    #[test]
    fn reviewer_low_quota_is_strict_fleet_draining_is_at_or_below() {
        let mut low = seat("low", "pool-a");
        low.quota_primary_percent = Some(10.0);
        let floors = QuotaFloors {
            reviewer_min_quota_percent: Some(10.0),
            fleet_min_quota_percent: None,
        };
        // Strictly-below only: exactly at the reviewer floor still passes.
        let breaker = FakeBreaker::new();
        assert!(evaluate_candidate(
            &low,
            REVIEWER,
            REVIEWER,
            NEXUS,
            &[],
            10,
            floors,
            &breaker,
            "t1",
            None,
            Instant::now(),
            None,
        )
        .is_ok());

        let mut draining = seat("draining", "pool-b");
        draining.quota_primary_percent = Some(5.0);
        let fleet_floor = QuotaFloors {
            reviewer_min_quota_percent: None,
            fleet_min_quota_percent: Some(5.0),
        };
        let err = evaluate_candidate(
            &draining,
            ROLE,
            REVIEWER,
            NEXUS,
            &[],
            10,
            fleet_floor,
            &breaker,
            "t1",
            None,
            Instant::now(),
            None,
        )
        .unwrap_err();
        assert_eq!(err.cause, Cause::Draining);
    }

    // --- returns_soon ---

    #[test]
    fn returns_soon_waits_on_unavailable_until_with_a_closed_breaker() {
        let mut s = seat("a", "pool");
        let now = Instant::now();
        s.unavailable_until = Some(now + Duration::from_secs(60));
        // No entry in FakeBreaker's map resolves to `BreakerStatus::CLOSED`
        // (`open: false`), the common case for a seat that was merely lent
        // out for a while, not fenced by the breaker at all.
        let breaker = FakeBreaker::new();
        assert!(returns_soon(&s, &breaker, now));
    }

    #[test]
    fn returns_soon_false_past_the_horizon_even_with_a_closed_breaker() {
        let mut s = seat("a", "pool");
        let now = Instant::now();
        s.unavailable_until = Some(now + RETURNS_SOON_HORIZON + Duration::from_secs(1));
        let breaker = FakeBreaker::new();
        assert!(!returns_soon(&s, &breaker, now));
    }

    #[test]
    fn returns_soon_false_without_a_timed_return_even_with_a_closed_breaker() {
        let s = seat("a", "pool");
        let now = Instant::now();
        let breaker = FakeBreaker::new();
        assert!(!returns_soon(&s, &breaker, now));
    }

    #[test]
    fn returns_soon_still_consults_the_breaker_when_open() {
        let mut s = seat("a", "pool");
        let now = Instant::now();
        s.unavailable_until = Some(now + Duration::from_secs(60));
        let breaker = FakeBreaker::new().with(
            "pool",
            BreakerStatus {
                open: true,
                half_open: false,
                reset_at: ResetAt::NoAutomaticReset,
                reset_display: None,
                trial_claimed_by: None,
            },
        );
        // An open breaker with no automatic reset overrides a nearby timed
        // `unavailable_until` — matching `_returns_soon`'s `if status.open:`
        // branch, which is only reached (and only then applies) when the
        // breaker is actually open.
        assert!(!returns_soon(&s, &breaker, now));
    }

    #[test]
    fn queue_stops_at_a_timed_unavailable_seat_with_closed_breaker_instead_of_falling_back() {
        let mut timed_out = seat("a", "pool-a");
        timed_out.unavailable_until = Some(Instant::now() + Duration::from_secs(60));
        let fallback = seat("fallback", "pool-b");
        let chain = [timed_out, fallback];
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let err = select(
            &chain,
            &params(&exclude, FallbackPolicy::Queue),
            &breaker,
            Instant::now(),
        )
        .unwrap_err();
        assert_eq!(err.policy, Some(FallbackPolicy::Queue));
        assert_eq!(err.skipped.len(), 1);
        assert_eq!(err.skipped[0].seat, "a");
        assert_eq!(err.skipped[0].cause, Cause::Unavailable);
        assert!(err.skipped[0].returns_soon);
        assert!(err.skipped[0].transient);
    }

    // --- select_or_wait ---

    struct FakeSleeper {
        calls: Vec<Duration>,
    }

    impl Sleeper for FakeSleeper {
        fn sleep(&mut self, duration: Duration) {
            self.calls.push(duration);
        }
    }

    #[test]
    fn checked_wait_stops_on_second_poll_source_error() {
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut polls = 0;
        let error = select_or_wait_checked_with_quota_preference_and_grants(
            &params(&[], FallbackPolicy::Queue),
            &FakeBreaker::new(),
            || {
                polls += 1;
                if polls > 1 {
                    return Err("unreadable history");
                }
                let mut full = seat("full", "pool");
                full.cap = Some(1);
                full.open_count = Some(1);
                Ok(vec![full])
            },
            WaitOptions {
                timeout: Some(20.0),
                poll_interval: 1.0,
                sleeper: &mut sleeper,
                on_wait: &mut |_| {},
            },
            Instant::now,
            &|| None,
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            CheckedWaitError::Source("unreadable history")
        ));
        assert_eq!(polls, 2);
        assert_eq!(sleeper.calls, [Duration::from_secs(1)]);
    }

    #[test]
    fn checked_wait_stops_on_first_poll_source_error() {
        let mut sleeper = FakeSleeper { calls: vec![] };
        let error = select_or_wait_checked_with_quota_preference_and_grants(
            &params(&[], FallbackPolicy::Queue),
            &FakeBreaker::new(),
            || Err("unreadable history"),
            WaitOptions {
                timeout: Some(20.0),
                poll_interval: 1.0,
                sleeper: &mut sleeper,
                on_wait: &mut |_| panic!("must not wait"),
            },
            || panic!("must not select"),
            &|| panic!("must not read quota"),
            None,
            None,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            CheckedWaitError::Source("unreadable history")
        ));
        assert!(sleeper.calls.is_empty());
    }

    #[test]
    fn select_or_wait_rejects_non_finite_or_negative_timeout() {
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut on_wait = |_: &str| {};
        for bad in [f64::NAN, f64::INFINITY, -1.0] {
            let opts = WaitOptions {
                timeout: Some(bad),
                poll_interval: 1.0,
                sleeper: &mut sleeper,
                on_wait: &mut on_wait,
            };
            let err = select_or_wait(
                &params(&exclude, FallbackPolicy::Queue),
                &breaker,
                || vec![seat("a", "pool")],
                opts,
                Instant::now,
            )
            .unwrap_err();
            assert!(matches!(err, WaitError::InvalidTimeout(_)));
        }
    }

    #[test]
    fn select_or_wait_gives_up_after_its_timeout() {
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut on_wait = |_: &str| {};
        let start = Instant::now();
        let elapsed = std::cell::Cell::new(Duration::from_secs(0));
        let opts = WaitOptions {
            timeout: Some(5.0),
            poll_interval: 2.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let chain = || {
            let mut capped = seat("capped", "pool");
            capped.cap = Some(1);
            capped.open_count = Some(1); // never frees
            vec![capped]
        };
        // Drive the fake clock forward exactly as far as each queued sleep
        // asked for, rather than it actually elapsing.
        let result = select_or_wait(
            &params(&exclude, FallbackPolicy::Queue),
            &breaker,
            chain,
            opts,
            || {
                let t = start + elapsed.get();
                elapsed.set(elapsed.get() + Duration::from_secs_f64(2.0));
                t
            },
        );
        let Err(WaitError::TimedOut { waited_secs, .. }) = result else {
            panic!("expected a timed-out wait, got {result:?}");
        };
        assert_eq!(waited_secs, 5.0);
        assert!(!sleeper.calls.is_empty());
    }

    #[test]
    fn select_or_wait_raises_immediately_for_a_non_capacity_exhaustion() {
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut on_wait = |_: &str| {};
        let opts = WaitOptions {
            timeout: Some(100.0),
            poll_interval: 1.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let chain = || {
            let mut unavailable_seat = seat("a", "pool");
            unavailable_seat.available = false;
            vec![unavailable_seat]
        };
        let err = select_or_wait(
            &params(&exclude, FallbackPolicy::Degrade),
            &breaker,
            chain,
            opts,
            Instant::now,
        )
        .unwrap_err();
        assert!(matches!(err, WaitError::ChainExhausted(_)));
        assert!(sleeper.calls.is_empty());
    }

    #[test]
    fn select_or_wait_raises_immediately_when_no_seat_can_ever_admit() {
        let exclude = vec!["claude".to_string()];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut on_wait = |_: &str| panic!("must not wait");
        let opts = WaitOptions {
            timeout: Some(100.0),
            poll_interval: 1.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let chain = || {
            let mut disabled = seat("grok", "grok");
            disabled.available = false;
            vec![disabled, seat("claude", "claude")]
        };
        let err = select_or_wait(
            &params(&exclude, FallbackPolicy::Degrade),
            &breaker,
            chain,
            opts,
            Instant::now,
        )
        .unwrap_err();
        assert!(matches!(err, WaitError::ChainExhausted(_)));
        assert!(sleeper.calls.is_empty());
    }

    // Revert: restore the all-AtCapacity-or-GrantSeatMismatch guard on
    // should_keep_waiting and this mixed chain refuses on the first poll.
    #[test]
    fn select_or_wait_keeps_waiting_when_a_capped_seat_shares_the_chain_with_a_disabled_one() {
        let open_count = std::cell::Cell::new(Some(1_u32));
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut polls = 0;
        let mut on_wait = |_: &str| {
            polls += 1;
            open_count.set(Some(0));
        };
        let opts = WaitOptions {
            timeout: Some(100.0),
            poll_interval: 1.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let chain = || {
            let mut disabled = seat("a", "pool-a");
            disabled.available = false;
            let mut capped = seat("b", "pool-b");
            capped.cap = Some(1);
            capped.open_count = open_count.get();
            vec![disabled, capped]
        };
        let selection = select_or_wait(
            &params(&exclude, FallbackPolicy::Degrade),
            &breaker,
            chain,
            opts,
            Instant::now,
        )
        .expect("the capped seat freed on the second poll");
        assert_eq!(selection.seat.name, "b");
        assert_eq!(polls, 1);
        assert_eq!(sleeper.calls.len(), 1);
    }

    // Revert: drop VendorExcluded (or Draining) from wait_entries and the
    // wait gives up on the first poll with "retry on a later tick".
    #[test]
    fn select_or_wait_keeps_waiting_when_capped_and_quota_seats_share_the_chain_with_excluded_vendors(
    ) {
        let grok_open = std::cell::Cell::new(Some(5_u32));
        let exclude = vec!["claude".to_string(), "agy".to_string()];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut polls = 0;
        let mut on_wait = |_: &str| {
            polls += 1;
            grok_open.set(Some(0));
        };
        let opts = WaitOptions {
            timeout: Some(100.0),
            poll_interval: 1.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let chain = || {
            let mut grok = seat("grok", "grok");
            grok.cap = Some(5);
            grok.open_count = grok_open.get();
            vec![
                grok,
                seat("codex", "codex"),
                seat("claude", "claude"),
                seat("agy", "agy"),
            ]
        };
        let selection = select_or_wait_with_quota(
            &params(&exclude, FallbackPolicy::Degrade),
            &breaker,
            chain,
            opts,
            Instant::now,
            &|| {
                let mut quota = quota_snapshot();
                quota
                    .gauges
                    .insert("codex".into(), quota_gauge(&quota, 93.0, 300, 150));
                Some(quota)
            },
        )
        .expect("grok freed on the second poll");
        assert_eq!(selection.seat.name, "grok");
        assert_eq!(polls, 1);
        assert_eq!(sleeper.calls.len(), 1);
    }

    // Revert: require an AtCapacity skip and a quota-ceiling-only chain
    // refuses on the first poll.
    #[test]
    fn select_or_wait_keeps_waiting_when_every_allowed_seat_is_at_a_quota_ceiling() {
        let used = std::cell::Cell::new(93.0_f64);
        let exclude = vec!["claude".to_string()];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut polls = 0;
        let mut on_wait = |_: &str| {
            polls += 1;
            used.set(10.0);
        };
        let opts = WaitOptions {
            timeout: Some(100.0),
            poll_interval: 1.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let chain = || vec![seat("codex", "codex"), seat("claude", "claude")];
        let selection = select_or_wait_with_quota(
            &params(&exclude, FallbackPolicy::Degrade),
            &breaker,
            chain,
            opts,
            Instant::now,
            &|| {
                let mut quota = quota_snapshot();
                quota
                    .gauges
                    .insert("codex".into(), quota_gauge(&quota, used.get(), 300, 150));
                Some(quota)
            },
        )
        .expect("the quota ceiling cleared on the second poll");
        assert_eq!(selection.seat.name, "codex");
        assert_eq!(polls, 1);
        assert_eq!(sleeper.calls.len(), 1);
    }

    #[test]
    fn select_or_wait_raises_immediately_under_warn_even_when_a_seat_is_at_capacity() {
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut on_wait = |_: &str| panic!("warn disables capacity waits");
        let opts = WaitOptions {
            timeout: Some(100.0),
            poll_interval: 1.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let chain = || {
            let mut capped = seat("capped", "pool");
            capped.cap = Some(1);
            capped.open_count = Some(1);
            vec![capped]
        };
        let err = select_or_wait(
            &params(&exclude, FallbackPolicy::Warn),
            &breaker,
            chain,
            opts,
            Instant::now,
        )
        .unwrap_err();
        assert!(matches!(err, WaitError::ChainExhausted(_)));
        assert!(sleeper.calls.is_empty());
    }

    // Revert: infer Warn only from an early policy stop and a chain of
    // quota-only Draining skips enters the wait loop.
    #[test]
    fn select_or_wait_raises_immediately_under_warn_when_every_seat_is_at_a_quota_ceiling() {
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut polls = 0;
        let mut on_wait = |_: &str| panic!("warn disables quota waits");
        let opts = WaitOptions {
            timeout: Some(100.0),
            poll_interval: 1.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let error = select_or_wait_with_quota(
            &params(&exclude, FallbackPolicy::Warn),
            &breaker,
            || {
                polls += 1;
                vec![seat("codex", "codex"), seat("grok", "grok")]
            },
            opts,
            Instant::now,
            &|| {
                let mut quota = quota_snapshot();
                for pool in ["codex", "grok"] {
                    quota
                        .gauges
                        .insert(pool.into(), quota_gauge(&quota, 93.0, 300, 150));
                }
                Some(quota)
            },
        )
        .unwrap_err();
        let WaitError::ChainExhausted(error) = error else {
            panic!("expected an immediate chain exhaustion, got {error:?}");
        };
        assert_eq!(error.skipped.len(), 2);
        assert!(error
            .skipped
            .iter()
            .all(|skip| skip.cause == Cause::Draining));
        assert_eq!(polls, 1);
        assert!(sleeper.calls.is_empty());
    }

    #[test]
    fn select_or_wait_polls_until_capacity_frees_then_succeeds() {
        let open_count = std::cell::Cell::new(Some(1_u32));
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut polls = 0;
        let mut on_wait = |_: &str| {
            polls += 1;
            open_count.set(Some(0)); // the seat frees up after the first poll
        };
        let opts = WaitOptions {
            timeout: Some(100.0),
            poll_interval: 1.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let chain = || {
            let mut capped = seat("capped", "pool");
            capped.cap = Some(1);
            capped.open_count = open_count.get();
            vec![capped]
        };
        let result = select_or_wait(
            &params(&exclude, FallbackPolicy::Queue),
            &breaker,
            chain,
            opts,
            Instant::now,
        );
        let selection = result.expect("capacity freed on the second poll");
        assert_eq!(selection.seat.name, "capped");
        assert_eq!(polls, 1);
        assert_eq!(sleeper.calls.len(), 1);
    }

    #[test]
    fn select_or_wait_calls_on_wait_with_a_clear_message() {
        let exclude = vec![];
        let breaker = FakeBreaker::new();
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut messages = Vec::new();
        let open_count = std::cell::Cell::new(Some(1_u32));
        let mut on_wait = |msg: &str| {
            messages.push(msg.to_string());
            open_count.set(Some(0));
        };
        let opts = WaitOptions {
            timeout: Some(10.0),
            poll_interval: 1.0,
            sleeper: &mut sleeper,
            on_wait: &mut on_wait,
        };
        let chain = || {
            let mut capped = seat("capped", "pool");
            capped.cap = Some(1);
            capped.open_count = open_count.get();
            vec![capped]
        };
        select_or_wait(
            &params(&exclude, FallbackPolicy::Queue),
            &breaker,
            chain,
            opts,
            Instant::now,
        )
        .expect("capacity frees on the second poll");
        assert_eq!(messages.len(), 1);
        assert!(messages[0].contains("capped"));
    }

    // --- Card 20261204-b-b53950: ordered seat preference & quota pacing ---

    #[test]
    fn ordered_preference_selects_preferred_seats_in_order_ahead_of_chain_and_pace() {
        let mut q = quota_snapshot();
        // claude has better pace (r=2.0) than agy (r=0.5), but agy is below
        // hard ceiling and explicitly preferred.
        q.gauges
            .insert("claude".into(), quota_gauge(&q, 72.0, 300, 30)); // r = 2.0
        q.gauges
            .insert("agy".into(), quota_gauge(&q, 45.0, 300, 300)); // r = 0.5
        let chain = [
            seat("claude", "claude"),
            seat("codex", "codex"),
            seat("agy", "agy"),
            seat("grok", "grok"),
        ];
        let pref = resolve_preference(&["agy".into(), "codex".into()], &[]);
        let selection = select_with_quota_and_preference(
            &chain,
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            Some(&q),
            Some(&pref),
        )
        .unwrap();
        assert_eq!(selection.seat.name, "agy");
        assert!(selection.selected_via_preference);
        assert_eq!(selection.outcome(), "preferred");
        let reason = selection.describe_reason("Builder", "sandbox");
        assert!(reason.contains("--prefer (agy → codex)"), "{reason}");
        assert!(selection.skipped.is_empty());

        // If the first preferred seat is unavailable, the second preferred seat
        // wins ahead of the chain primary.
        let mut chain2 = chain.clone();
        chain2[2].available = false;
        let selection2 = select_with_quota_and_preference(
            &chain2,
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            Some(&q),
            Some(&pref),
        )
        .unwrap();
        assert_eq!(selection2.seat.name, "codex");
        assert!(selection2.selected_via_preference);
        assert_eq!(selection2.outcome(), "preferred-fallback");
        assert_eq!(selection2.skipped.len(), 1);
        assert_eq!(selection2.skipped[0].seat, "agy");
    }

    #[test]
    fn ineligible_preferred_seat_is_skipped_with_reason_and_never_forced() {
        let mut agy = seat("agy", "agy");
        agy.lent = false;
        let chain = [seat("claude", "claude"), agy];
        let pref = resolve_preference(&["agy".into()], &[]);

        // Even under FallbackPolicy::Warn, a promoted preferred seat that is
        // ineligible is skipped with its logged reason and falls back to the
        // chain primary rather than being forced or aborting the dispatch.
        for policy in [FallbackPolicy::Degrade, FallbackPolicy::Warn] {
            let selection = select_with_quota_and_preference(
                &chain,
                &params(&[], policy),
                &FakeBreaker::new(),
                Instant::now(),
                None,
                Some(&pref),
            )
            .unwrap();
            assert_eq!(selection.seat.name, "claude");
            assert!(!selection.selected_via_preference);
            assert_eq!(selection.outcome(), "chain-fallback");
            assert_eq!(selection.skipped.len(), 1);
            assert_eq!(selection.skipped[0].seat, "agy");
            assert!(selection.skipped[0].reason.contains("lent off"));
            assert!(!selection.skipped[0].transient);
            let reason = selection.describe_reason("Builder", "sandbox");
            assert!(reason.contains("after --prefer agy"), "{reason}");
            assert!(reason.contains("agy (lent off"), "{reason}");
        }

        // Vendor exclusion also skips a preferred seat instead of forcing it.
        let exclude = vec!["agy".to_string()];
        let chain_live = [seat("claude", "claude"), seat("agy", "agy")];
        let selection = select_with_quota_and_preference(
            &chain_live,
            &params(&exclude, FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            None,
            Some(&pref),
        )
        .unwrap();
        assert_eq!(selection.seat.name, "claude");
        assert_eq!(selection.skipped[0].seat, "agy");
        assert_eq!(selection.skipped[0].cause, Cause::VendorExcluded);
    }

    #[test]
    fn hard_ceiling_preferred_seat_is_skipped_and_soft_ceiling_cap_still_applies() {
        let mut q = quota_snapshot();
        q.gauges
            .insert("agy".into(), quota_gauge(&q, 95.0, 300, 150)); // >= 93% hard ceiling
        q.gauges
            .insert("claude".into(), quota_gauge(&q, 45.0, 300, 300)); // r = 0.5
        q.gauges
            .insert("codex".into(), quota_gauge(&q, 72.0, 300, 30)); // r = 2.0

        let chain = [
            seat("claude", "claude"),
            seat("codex", "codex"),
            seat("agy", "agy"),
        ];
        let pref = resolve_preference(&["agy".into()], &[]);
        let selection = select_with_quota_and_preference(
            &chain,
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            Some(&q),
            Some(&pref),
        )
        .unwrap();
        // Hard-ceiling preferred seat is skipped; remaining unpreferred seats
        // are still paced by headroom (codex r=2.0 ahead of claude r=0.5).
        assert_eq!(selection.seat.name, "codex");
        assert!(!selection.selected_via_preference);
        assert_eq!(selection.outcome(), "chain-fallback");
        assert_eq!(selection.skipped.len(), 1);
        assert_eq!(selection.skipped[0].seat, "agy");
        assert_eq!(selection.skipped[0].cause, Cause::Draining);
        assert!(selection.skipped[0].reason.contains("quota hard ceiling"));

        // Soft ceiling (88%) still caps a preferred seat to at_ceiling_limit=1.
        q.gauges
            .insert("agy".into(), quota_gauge(&q, 88.0, 300, 150));
        let mut agy_busy = seat("agy", "agy");
        agy_busy.open_count = Some(1);
        let chain_soft = [seat("claude", "claude"), agy_busy];
        let selection_soft = select_with_quota_and_preference(
            &chain_soft,
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            Some(&q),
            Some(&pref),
        )
        .unwrap();
        assert_eq!(selection_soft.seat.name, "claude");
        assert_eq!(selection_soft.skipped[0].seat, "agy");
        assert_eq!(selection_soft.skipped[0].cause, Cause::AtCapacity);
    }

    #[test]
    fn dispatch_flag_preference_overrides_fleet_preference() {
        let chain = [
            seat("claude", "claude"),
            seat("codex", "codex"),
            seat("agy", "agy"),
        ];
        let fleet_only = resolve_preference(&[], &["codex".into()]);
        assert_eq!(fleet_only.source, Some(PreferenceSource::FleetDefault));
        let sel_fleet = select_with_quota_and_preference(
            &chain,
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            None,
            Some(&fleet_only),
        )
        .unwrap();
        assert_eq!(sel_fleet.seat.name, "codex");
        assert!(sel_fleet
            .describe_reason("Builder", "sandbox")
            .contains("fleet preference (codex)"));

        // --prefer overrides fleet preference completely.
        let flag_override = resolve_preference(&["agy".into()], &["codex".into()]);
        assert_eq!(flag_override.source, Some(PreferenceSource::DispatchFlag));
        assert_eq!(flag_override.seats, vec!["agy"]);
        let sel_flag = select_with_quota_and_preference(
            &chain,
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            None,
            Some(&flag_override),
        )
        .unwrap();
        assert_eq!(sel_flag.seat.name, "agy");
        assert!(sel_flag
            .describe_reason("Builder", "sandbox")
            .contains("--prefer (agy)"));

        // When the --prefer seat is ineligible, dispatch falls through to
        // chain order (claude), NOT the overridden fleet preference (codex).
        let mut chain_agy_down = chain.clone();
        chain_agy_down[2].available = false;
        let sel_fallthrough = select_with_quota_and_preference(
            &chain_agy_down,
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            None,
            Some(&flag_override),
        )
        .unwrap();
        assert_eq!(sel_fallthrough.seat.name, "claude");
    }

    #[test]
    fn preferred_seat_not_in_chain_is_never_forced_and_logged_in_reason() {
        let chain = [seat("claude", "claude"), seat("codex", "codex")];
        let pref = resolve_preference(&[], &["agy".into()]);
        let selection = select_with_quota_and_preference(
            &chain,
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            Instant::now(),
            None,
            Some(&pref),
        )
        .unwrap();
        assert_eq!(selection.seat.name, "claude");
        assert!(!selection.selected_via_preference);
        assert_eq!(selection.outcome(), "chain-primary");
        assert!(selection
            .describe_reason("Critic", "sandbox")
            .contains("fleet preference agy not in chain"));
    }

    #[test]
    fn fleet_prefer_store_round_trips_clears_and_fails_open_on_corrupt_json() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_fleet_prefer(dir.path()).is_empty());

        save_fleet_prefer(dir.path(), &["agy".into(), "claude".into(), "agy".into()]).unwrap();
        assert_eq!(load_fleet_prefer(dir.path()), vec!["agy", "claude"]);

        clear_fleet_prefer(dir.path()).unwrap();
        assert!(load_fleet_prefer(dir.path()).is_empty());
        assert!(!fleet_prefer_path(dir.path()).exists());

        std::fs::write(fleet_prefer_path(dir.path()), b"{not json").unwrap();
        assert!(load_fleet_prefer(dir.path()).is_empty());
    }

    // --- operator lane grant selector rules ---

    #[test]
    fn grant_rules_bypass_roles_allowed_only_for_explicit_role_and_seat() {
        let mut seat_a = seat("seat-a", "pool-a");
        seat_a.roles_allowed = Some(vec!["scout".into()]);
        let mut seat_b = seat("seat-b", "pool-b");
        seat_b.roles_allowed = Some(vec!["scout".into()]);
        let chain = [seat_a, seat_b];
        let p = params(&[], FallbackPolicy::Degrade);
        let breaker = FakeBreaker::new();

        // No grant rules -> both seats refused as RoleNotAllowed.
        let err = select_with_quota_preference_and_grants(
            &chain,
            &p,
            &breaker,
            Instant::now(),
            None,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.skipped.iter().all(|s| s.cause == Cause::RoleNotAllowed));

        // Explicit role+seat grant bypasses ONLY seat-b, leaving seat-a skipped.
        let rules_seat_b = GrantSelectorRules {
            required_seats: None,
            bypass_roles_allowed_any_seat: false,
            bypass_roles_allowed_seats: std::collections::BTreeSet::from(["seat-b".into()]),
        };
        let sel = select_with_quota_preference_and_grants(
            &chain,
            &p,
            &breaker,
            Instant::now(),
            None,
            None,
            Some(&rules_seat_b),
        )
        .unwrap();
        assert_eq!(sel.seat.name, "seat-b");
        assert_eq!(sel.skipped.len(), 1);
        assert_eq!(sel.skipped[0].seat, "seat-a");
        assert_eq!(sel.skipped[0].cause, Cause::RoleNotAllowed);

        // Explicit role grant without seat allows any seat in the chain.
        let rules_any = GrantSelectorRules {
            required_seats: None,
            bypass_roles_allowed_any_seat: true,
            bypass_roles_allowed_seats: Default::default(),
        };
        let sel_any = select_with_quota_preference_and_grants(
            &chain,
            &p,
            &breaker,
            Instant::now(),
            None,
            None,
            Some(&rules_any),
        )
        .unwrap();
        assert_eq!(sel_any.seat.name, "seat-a");
    }

    #[test]
    fn grant_required_seats_skips_non_target_without_triggering_early_stop_and_keeps_safety_checks()
    {
        let seat_a = seat("seat-a", "pool-a");
        let mut seat_b = seat("seat-b", "pool-b");
        seat_b.roles_allowed = Some(vec!["scout".into()]);
        let rules = GrantSelectorRules {
            required_seats: Some(std::collections::BTreeSet::from(["seat-b".into()])),
            bypass_roles_allowed_any_seat: false,
            bypass_roles_allowed_seats: std::collections::BTreeSet::from(["seat-b".into()]),
        };
        let breaker = FakeBreaker::new();

        // Even under Warn policy, skipping seat-a (GrantSeatMismatch) does not
        // stop before reaching the granted seat-b.
        let sel = select_with_quota_preference_and_grants(
            &[seat_a.clone(), seat_b.clone()],
            &params(&[], FallbackPolicy::Warn),
            &breaker,
            Instant::now(),
            None,
            None,
            Some(&rules),
        )
        .unwrap();
        assert_eq!(sel.seat.name, "seat-b");
        assert_eq!(sel.skipped[0].cause, Cause::GrantSeatMismatch);

        // Per-seat cap is still enforced on seat-b (never falls back to seat-a).
        let mut capped_b = seat_b.clone();
        capped_b.cap = Some(1);
        capped_b.open_count = Some(1);
        let err = select_with_quota_preference_and_grants(
            &[seat_a.clone(), capped_b],
            &params(&[], FallbackPolicy::Degrade),
            &breaker,
            Instant::now(),
            None,
            None,
            Some(&rules),
        )
        .unwrap_err();
        assert_eq!(err.skipped[0].cause, Cause::GrantSeatMismatch);
        assert_eq!(err.skipped[1].cause, Cause::AtCapacity);

        // Open breaker on seat-b is still enforced.
        let mut open_breaker = FakeBreaker::new();
        open_breaker.statuses.insert(
            "pool-b".into(),
            BreakerStatus {
                open: true,
                half_open: false,
                reset_at: ResetAt::NoAutomaticReset,
                reset_display: None,
                trial_claimed_by: None,
            },
        );
        let err = check_seat_with_quota_and_grants(
            &seat_b,
            &params(&[], FallbackPolicy::Degrade),
            &open_breaker,
            Instant::now(),
            None,
            Some(&rules),
        )
        .unwrap_err();
        assert_eq!(err.cause, Cause::Unavailable);

        // Fleet quota floor is still enforced on seat-b.
        let mut draining_b = seat_b.clone();
        draining_b.quota_primary_percent = Some(5.0);
        let mut floor_params = params(&[], FallbackPolicy::Degrade);
        floor_params.floors.fleet_min_quota_percent = Some(10.0);
        let err = check_seat_with_quota_and_grants(
            &draining_b,
            &floor_params,
            &breaker,
            Instant::now(),
            None,
            Some(&rules),
        )
        .unwrap_err();
        assert_eq!(err.cause, Cause::Draining);

        // Quota hard ceiling and rate limit are still enforced on seat-b.
        let now = time::OffsetDateTime::now_utc();
        let mut gauges = mv_state::gauge::GaugeMap::new();
        gauges.insert(
            "pool-b".into(),
            mv_state::gauge::GaugeEntry {
                percent_left: Some(2.0),
                observed_at: Some(mv_core::time::format_seconds_utc(now)),
                resets_at: Some(mv_core::time::format_seconds_utc(
                    now + time::Duration::hours(2),
                )),
                ..Default::default()
            },
        );
        let quota = QuotaSnapshot {
            policy: mv_config::load::DispatchQuota::default(),
            gauges,
            breakers: Default::default(),
            now,
        };
        let err = check_seat_with_quota_and_grants(
            &seat_b,
            &params(&[], FallbackPolicy::Degrade),
            &breaker,
            Instant::now(),
            Some(&quota),
            Some(&rules),
        )
        .unwrap_err();
        assert_eq!(err.cause, Cause::Draining);
    }

    #[test]
    fn select_or_wait_keeps_waiting_when_granted_seat_is_at_capacity() {
        let seat_a = seat("seat-a", "pool-a");
        let mut seat_b_full = seat("seat-b", "pool-b");
        seat_b_full.cap = Some(1);
        seat_b_full.open_count = Some(1);
        let mut seat_b_free = seat_b_full.clone();
        seat_b_free.open_count = Some(0);

        let rules = GrantSelectorRules {
            required_seats: Some(std::collections::BTreeSet::from(["seat-b".into()])),
            ..Default::default()
        };
        let mut calls = 0usize;
        let mut sleeper = FakeSleeper { calls: vec![] };
        let mut waited_msgs = Vec::new();
        let opts = WaitOptions {
            timeout: Some(60.0),
            poll_interval: 10.0,
            sleeper: &mut sleeper,
            on_wait: &mut |msg| waited_msgs.push(msg.to_string()),
        };
        let sel = select_or_wait_with_quota_preference_and_grants(
            &params(&[], FallbackPolicy::Degrade),
            &FakeBreaker::new(),
            || {
                calls += 1;
                if calls == 1 {
                    vec![seat_a.clone(), seat_b_full.clone()]
                } else {
                    vec![seat_a.clone(), seat_b_free.clone()]
                }
            },
            opts,
            Instant::now,
            &|| None,
            None,
            Some(&rules),
        )
        .unwrap();
        assert_eq!(sel.seat.name, "seat-b");
        assert_eq!(calls, 2);
        assert_eq!(sleeper.calls.len(), 1);
    }
}
