//! `multiverse notify`: adapt CLI requests to the shared rate-limited sender.
//! Delivery errors are advisory: send/flush I/O and network failure exit 0
//! (Python `cmd_notify`). Missing `--project`/`--title`/`--message` without
//! `--flush` is a usage error and exits 2. Missing topic configuration
//! never starts a subprocess or network request.
//!
//! Card `20261229-b-d0ff99`: "sent" means the server answered 2xx with a
//! message id, which is printed and kept in the state folder's send log
//! ([`notify::SEND_LOG_FILENAME`]). A 2xx without a readable id is not queued
//! again, since it would arrive twice. Every failure is named
//! ([`PushFailure`]). `sweep --tick` empties the queue a few alerts at a time
//! ([`replay_on_tick`]), and `--check` asks the server what it holds. A replay
//! never pushes an alert older than [`notify::EXPIRE_AFTER`]: the hub gets one
//! mail about those. A tick without a topic pushes nothing but lets them expire
//! all the same. Every sender takes its topic, token and state folder from
//! [`resolve_paths`], or from the config a sweep already loaded.

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use clap::ArgMatches;
use mv_state::notify::{
    self, NotifyError, Outcome, Priority, Push, QueuedNotification, SendResult,
};
use serde_json::Value;
use time::OffsetDateTime;

use super::doctor::{resolve_config_path, state_dir_from_config};
use crate::exit::{Failure, UNKNOWN};

fn curl_quote(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\r', "\\r")
        .replace('\n', "\\n")
}

/// `notify.py`'s `_ntfy_url` (`notify.py:321-324`): `MULTIVERSE_NTFY_URL`,
/// else the default ntfy server, slash-stripped. Empty is treated as unset,
/// same posture as [`resolve_topic`]/[`resolve_token`].
fn ntfy_url() -> String {
    ntfy_url_from(std::env::var("MULTIVERSE_NTFY_URL").ok().as_deref())
}

fn ntfy_url_from(raw: Option<&str>) -> String {
    let base = match raw.map(str::trim) {
        Some(value) if !value.is_empty() => value,
        _ => "https://ntfy.sh",
    };
    base.trim_end_matches('/').to_string()
}

/// ntfy's own error code for "daily message quota reached". Every other 429
/// is a shorter-lived limit.
const NTFY_DAILY_QUOTA_CODE: u64 = 42908;

/// Most queued alerts one `sweep --tick` pushes.
const TICK_REPLAY_MAX: usize = 5;

/// Why a request to the ntfy server came to nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushFailure {
    /// No topic configured; nothing was attempted.
    NoTopic,
    /// `curl` could not be found on `PATH`.
    CurlMissing,
    /// 429, and the server says the day's messages are used up.
    DailyLimit,
    /// Any other 429.
    RateLimit,
    /// 401 or 403.
    Refused(u16),
    /// 5xx.
    Server(u16),
    /// Any other answer that is not 2xx, e.g. a request ntfy cannot read.
    Status(u16),
    Timeout,
    /// The server's name did not resolve or nothing accepted the connection.
    NoNetwork,
    /// `curl` failed some other way before an answer, with its exit code.
    Curl(Option<i32>),
}

impl PushFailure {
    /// Whether the next queued alert would meet the same failure. Only an
    /// answer about this one message is worth trying the next one after. A
    /// missing topic costs nothing to repeat.
    fn stops_replay(self) -> bool {
        !matches!(self, Self::NoTopic | Self::Status(_))
    }
}

impl fmt::Display for PushFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoTopic => write!(f, "no ntfy topic is configured"),
            Self::CurlMissing => write!(f, "curl was not found on PATH"),
            Self::DailyLimit => write!(f, "ntfy daily message limit reached (HTTP 429)"),
            Self::RateLimit => write!(f, "ntfy rate limit reached (HTTP 429)"),
            Self::Refused(status) => write!(f, "ntfy refused the request (HTTP {status})"),
            Self::Server(status) => write!(f, "ntfy server error (HTTP {status})"),
            Self::Status(status) => write!(f, "ntfy did not accept the request (HTTP {status})"),
            Self::Timeout => write!(f, "ntfy timed out"),
            Self::NoNetwork => write!(f, "no network connection to ntfy"),
            Self::Curl(Some(code)) => write!(f, "curl failed (exit {code})"),
            Self::Curl(None) => write!(f, "curl failed"),
        }
    }
}

/// The server's proof that it took a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Receipt {
    /// `None` when the reply had no readable id.
    id: Option<String>,
    /// The server's own time for the message, else when the reply was read.
    time: String,
    status: u16,
}

impl Receipt {
    fn from_reply(reply: &Reply) -> Self {
        let body: Value = serde_json::from_slice(&reply.body).unwrap_or_default();
        Self {
            id: body["id"]
                .as_str()
                .filter(|id| is_message_id(id))
                .map(str::to_string),
            time: body["time"]
                .as_i64()
                .and_then(stamp)
                .unwrap_or_else(mv_core::time::now_stamp),
            status: reply.status,
        }
    }
}

impl fmt::Display for Receipt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.id {
            Some(id) => write!(f, "sent id={id}")?,
            None => write!(f, "accepted, no id")?,
        }
        write!(f, " time={} status={}", self.time, self.status)
    }
}

/// ntfy ids are short and alphanumeric. Anything else is not one, and must
/// not reach a terminal or the send log.
fn is_message_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn stamp(unix_seconds: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(unix_seconds)
        .ok()
        .map(mv_core::time::format_seconds_utc)
}

/// What one push came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// The server answered 2xx, with or without a readable id.
    Accepted(Receipt),
    Failed(PushFailure),
}

/// Push `record` once. Curl configuration goes over stdin so message/topic
/// data is absent from the process argv. This adapter owns I/O;
/// rate/dedup/outbox rules live in state.
fn deliver(
    topic: Option<&str>,
    token: Option<&str>,
    record: &QueuedNotification,
    priority: &str,
    tags: &[String],
) -> Delivery {
    let Some(topic) = topic else {
        return Delivery::Failed(PushFailure::NoTopic);
    };
    match curl(&curl_config(
        &ntfy_url(),
        topic,
        token,
        record,
        priority,
        tags,
    )) {
        Ok(reply) => Delivery::Accepted(Receipt::from_reply(&reply)),
        Err(failure) => Delivery::Failed(failure),
    }
}

/// [`deliver`], keeping an accepted push in `state_dir`'s send log. A log
/// that cannot be written is only a warning: the alert itself went out.
pub(crate) fn deliver_recorded(
    state_dir: &Path,
    topic: Option<&str>,
    token: Option<&str>,
    record: &QueuedNotification,
    priority: &str,
    tags: &[String],
) -> Delivery {
    let delivery = deliver(topic, token, record, priority, tags);
    if let Delivery::Accepted(receipt) = &delivery {
        let kept = notify::record_sent(
            state_dir,
            record,
            receipt.id.as_deref(),
            &receipt.time,
            receipt.status,
        );
        if let Err(error) = kept {
            eprintln!(
                "notify: could not add this send to {}: {error}",
                notify::SEND_LOG_FILENAME
            );
        }
    }
    delivery
}

/// An HTTP answer with a 2xx status.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reply {
    status: u16,
    body: Vec<u8>,
    /// Whether `curl` read the body to its end.
    complete: bool,
}

/// The `curl` on `PATH`. For the bare name Windows would look into its own
/// folder first, and so start another one than `doctor` reports.
fn curl_program() -> Option<PathBuf> {
    if cfg!(windows) {
        mv_engine::usage::curl_program(std::env::var_os("PATH").as_deref())
    } else {
        Some(PathBuf::from("curl"))
    }
}

/// Run one `curl` request described by `config`, a `curl -K -` text.
fn curl(config: &str) -> Result<Reply, PushFailure> {
    let program = curl_program().ok_or(PushFailure::CurlMissing)?;
    let mut child = match Command::new(program)
        .args([
            "--silent",
            "--max-time",
            "10",
            // `read_reply` takes the status from the last line.
            "--write-out",
            "\\n%{http_code}",
            "-K",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(PushFailure::CurlMissing);
        }
        Err(_) => return Err(PushFailure::Curl(None)),
    };
    if let Some(mut stdin) = child.stdin.take() {
        // A `curl` that stopped reading says why through its exit code.
        let _ = stdin.write_all(config.as_bytes());
    }
    match child.wait_with_output() {
        Ok(output) => read_reply(output.status.code(), &output.stdout),
        Err(_) => Err(PushFailure::Curl(None)),
    }
}

/// Split `curl`'s output into the body and the status line after it, and name
/// the failure if the answer was not 2xx. The status decides before the exit
/// code does: a 2xx whose body was cut short was still accepted.
fn read_reply(exit: Option<i32>, stdout: &[u8]) -> Result<Reply, PushFailure> {
    let stdout = stdout.trim_ascii_end();
    let (body, status) = match stdout.iter().rposition(|byte| *byte == b'\n') {
        Some(at) => (&stdout[..at], &stdout[at + 1..]),
        None => (&stdout[..0], stdout),
    };
    let status = std::str::from_utf8(status)
        .ok()
        .and_then(|status| status.trim().parse::<u16>().ok())
        .unwrap_or(0);
    if (200..300).contains(&status) {
        return Ok(Reply {
            status,
            body: body.to_vec(),
            complete: exit == Some(0),
        });
    }
    Err(match status {
        429 => {
            let error: Value = serde_json::from_slice(body).unwrap_or_default();
            if error["code"].as_u64() == Some(NTFY_DAILY_QUOTA_CODE) {
                PushFailure::DailyLimit
            } else {
                PushFailure::RateLimit
            }
        }
        401 | 403 => PushFailure::Refused(status),
        500..=599 => PushFailure::Server(status),
        100.. => PushFailure::Status(status),
        // `curl` prints 000 when no answer came.
        _ => match exit {
            Some(28) => PushFailure::Timeout,
            // Could not resolve the proxy, resolve the host, or connect.
            Some(5..=7) => PushFailure::NoNetwork,
            exit => PushFailure::Curl(exit),
        },
    })
}

/// What a notify-hook attempt actually did, for a caller that needs to name
/// the failure precisely (card `20261115-b-51cb75`: `activity send --ask`
/// must tell the operator the notify hook itself was missing, not just that
/// nothing happened).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushOutcome {
    /// No topic configured; nothing was attempted.
    NoTopic,
    /// The notify hook (`curl`) itself could not be found on `PATH`.
    HookMissing,
    /// The hook ran but did not report success (network, auth, ...).
    Failed,
    /// The server answered 2xx, with or without a readable message id.
    Sent,
}

/// Push `record` once, naming *why* no push happened rather than
/// collapsing every non-success into the same `false` — a missing notify
/// hook binary is a different failure than a reachable one that declined
/// the push, and only the first has a precise name worth surfacing. No send
/// log is kept: prefer [`deliver_recorded`].
pub(crate) fn push_with_token_detailed(
    topic: Option<&str>,
    token: Option<&str>,
    record: &QueuedNotification,
    priority: &str,
    tags: &[String],
) -> PushOutcome {
    match deliver(topic, token, record, priority, tags) {
        Delivery::Accepted(_) => PushOutcome::Sent,
        Delivery::Failed(PushFailure::NoTopic) => PushOutcome::NoTopic,
        Delivery::Failed(PushFailure::CurlMissing) => PushOutcome::HookMissing,
        Delivery::Failed(_) => PushOutcome::Failed,
    }
}

/// Whether a sweep's own alert was accepted. A failure is named on stderr;
/// the caller's [`notify::send`] then queues the alert.
pub(crate) fn accepted_or_named(delivery: &Delivery) -> bool {
    match delivery {
        Delivery::Accepted(_) => true,
        Delivery::Failed(failure) => {
            eprintln!("notify: {failure}, queued to outbox");
            false
        }
    }
}

/// The `curl -K -` config text itself, pulled out of [`deliver`] so
/// it can be checked without spawning a real `curl` or reaching any
/// network — this crate never sends a real ntfy push from a test. ntfy's own
/// title/body bounds (`notify.py:403-406`) are applied again here even though
/// [`notify::send`] already bounded the record, since a delivered send's body
/// can grow past the limit again once the suppressed-streak suffix is
/// appended.
fn curl_config(
    ntfy_url: &str,
    topic: &str,
    token: Option<&str>,
    record: &QueuedNotification,
    priority: &str,
    tags: &[String],
) -> String {
    let title = notify::truncate_title(&record.title);
    let message = notify::truncate_body(&record.message);
    let mut config = format!(
        "url = \"{}/{}\"\nheader = \"Title: {}\"\nheader = \"Priority: {}\"\ndata-binary = \"{}\"\n",
        curl_quote(ntfy_url),
        curl_quote(topic),
        curl_quote(&title),
        curl_quote(priority),
        curl_quote(&message),
    );
    if !tags.is_empty() {
        config.push_str(&format!(
            "header = \"Tags: {}\"\n",
            curl_quote(&tags.join(","))
        ));
    }
    if let Some(token) = token {
        config.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            curl_quote(token)
        ));
    }
    config
}

/// `MULTIVERSE_NTFY_TOPIC_FILE`, else `<config dir>/ntfy-topic`, trimmed
/// and empty-as-absent. Pulled out of `run` (card `20261103-b-15d3ca`) so
/// `commands::sweep`'s own picker alert — which has no `--topic` CLI flag
/// of its own to read an override from — resolves the topic the same way.
pub(crate) fn resolve_topic(config_path: &Path) -> Option<String> {
    let topic = std::fs::read_to_string(topic_file(config_path)).ok()?;
    let trimmed = topic.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn topic_file(config_path: &Path) -> PathBuf {
    std::env::var_os("MULTIVERSE_NTFY_TOPIC_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| config_path.with_file_name("ntfy-topic"))
}

/// Why [`resolve_topic`] found nothing, naming the file but never what it
/// holds. `None` for a topic file that is simply absent beside a config the
/// caller named: that case has Python's own line in [`outcome`], which the
/// conformance scenarios compare byte for byte.
fn unusable_topic(config_path: &Path, config_was_named: bool) -> Option<String> {
    let path = topic_file(config_path);
    let reason = match std::fs::read_to_string(&path) {
        Ok(topic) if !topic.trim().is_empty() => return None,
        Ok(_) => "the file is empty".to_string(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if config_was_named {
                return None;
            }
            "there is no such file".to_string()
        }
        Err(error) => error.to_string(),
    };
    Some(format!(
        "no usable ntfy topic in {}: {reason}",
        path.display()
    ))
}

/// `MULTIVERSE_NTFY_TOKEN_FILE`, else `<config dir>/ntfy-token`, trimmed and
/// empty-as-absent — `notify.py`'s own `_read_token` (`notify.py:367-375`).
/// `None` means anonymous, the same decision Python documents at
/// `notify.py:399-401`. `pub(crate)`, mirroring [`resolve_topic`], for a
/// future caller outside this module (`commands::sweep`'s own picker alert
/// resolves its topic this same way but is out of this task's write scope —
/// see this task's `result.md`/`revise`).
pub(crate) fn resolve_token(config_path: &Path) -> Option<String> {
    let token_path = std::env::var_os("MULTIVERSE_NTFY_TOKEN_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| config_path.with_file_name("ntfy-token"));
    let token = std::fs::read_to_string(token_path).ok()?;
    let trimmed = token.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// The words for one settled send. Names on stderr why a push that failed is
/// queued.
fn outcome(result: SendResult, delivery: Option<&Delivery>) -> String {
    if result.unreachable {
        match delivery {
            // Python's one line for every failure, still pinned by the
            // conformance scenarios for this case.
            Some(Delivery::Failed(PushFailure::NoTopic)) => {
                eprintln!("notify: ntfy unreachable, queued to outbox");
            }
            Some(Delivery::Failed(failure)) => {
                eprintln!("notify: {failure}, queued to outbox");
            }
            _ => {}
        }
    }
    match (result.outcome, delivery) {
        (Outcome::Sent, Some(Delivery::Accepted(receipt))) => receipt.to_string(),
        (Outcome::Sent, _) => "sent".to_string(),
        (Outcome::Suppressed, _) => "suppressed".to_string(),
        (Outcome::Queued, _) => "queued".to_string(),
        (Outcome::Stale, _) => "stale".to_string(),
        (Outcome::Expired, _) => "expired, not sent".to_string(),
    }
}

/// One settled record of a replay, with what its own push came to (`None`
/// when nothing was pushed for it).
type Replayed = (QueuedNotification, SendResult, Option<Delivery>);

/// The hub's project directory, whose inbox hears about expired alerts. An
/// `Err` says why there is none, and keeps those alerts queued.
fn hub_root(config_path: &Path, state_dir: &Path) -> Result<PathBuf, String> {
    use mv_config::load::{config_state_dir_from_env, default_home_path};

    let root = mv_state::log::resolve_configured_hub_root(Some(config_path))?
        .ok_or("no hub project is configured")?;
    // A hub without a `path` lives in the state folder. The config loader
    // works that folder out from the environment, which does not know about
    // the plugin folders [`resolve_paths`] may have chosen.
    super::doctor::check_state_dir(config_path).map_err(|error| error.to_string())?;
    if root == default_home_path(&config_state_dir_from_env(config_path)) {
        return Ok(default_home_path(state_dir));
    }
    Ok(root)
}

/// Replay the queue through `transport`, at most `max_attempts` pushes and
/// none after a failure the next alert would meet too. `hub` is only asked
/// when an alert expired.
fn replay(
    state_dir: &Path,
    max_attempts: usize,
    hub: &mut dyn FnMut() -> Result<PathBuf, String>,
    transport: &mut impl FnMut(&QueuedNotification) -> Delivery,
) -> Result<Vec<Replayed>, NotifyError> {
    let mut deliveries = Vec::new();
    let results = notify::flush_bounded(
        state_dir,
        max_attempts,
        hub,
        &mut |record: &QueuedNotification| {
            let delivery = transport(record);
            let pushed = match &delivery {
                Delivery::Accepted(_) => Push::Delivered,
                Delivery::Failed(failure) if failure.stops_replay() => Push::Stopped,
                Delivery::Failed(_) => Push::Failed,
            };
            deliveries.push(delivery);
            pushed
        },
    )?;
    // Results come back in push order, with the records nothing was pushed
    // for in between.
    let mut deliveries = deliveries.into_iter();
    Ok(results
        .into_iter()
        .map(|(record, result)| {
            let pushed = result.outcome == Outcome::Sent || result.unreachable;
            let delivery = if pushed { deliveries.next() } else { None };
            (record, result, delivery)
        })
        .collect())
}

/// `sweep --tick`'s own flush: push at most [`TICK_REPLAY_MAX`] queued alerts
/// and return the lines to print. Nothing is touched, and nothing printed,
/// when the queue is empty. Without a topic nothing is pushed, and the queue is
/// only touched when it holds an alert old enough to expire (card
/// `20261230-b-af83a3`).
pub(crate) fn replay_on_tick(config_path: &Path, state_dir: &Path) -> Vec<String> {
    let mut hub = || hub_root(config_path, state_dir);
    let Some(topic) = resolve_topic(config_path) else {
        if !notify::expiry_pending(state_dir) {
            return Vec::new();
        }
        return replay_lines(state_dir, 0, "an ntfy topic", &mut hub, &mut |_| {
            Delivery::Failed(PushFailure::NoTopic)
        });
    };
    if !notify::replay_pending(state_dir) {
        return Vec::new();
    }
    let token = resolve_token(config_path);
    replay_lines(
        state_dir,
        TICK_REPLAY_MAX,
        "a later tick",
        &mut hub,
        &mut |record: &QueuedNotification| {
            deliver_recorded(
                state_dir,
                Some(topic.as_str()),
                token.as_deref(),
                record,
                &record.priority,
                &record.tags,
            )
        },
    )
}

/// [`replay`] at most `max_attempts` pushes and put the outcome in words.
/// `waits_for` is what the alerts still queued afterwards wait for.
fn replay_lines(
    state_dir: &Path,
    max_attempts: usize,
    waits_for: &str,
    hub: &mut dyn FnMut() -> Result<PathBuf, String>,
    transport: &mut impl FnMut(&QueuedNotification) -> Delivery,
) -> Vec<String> {
    let replayed = match replay(state_dir, max_attempts, hub, transport) {
        Ok(replayed) => replayed,
        Err(error) => return vec![format!("notify queue: not replayed: {error}")],
    };
    let mut lines = Vec::new();
    let expired = replayed
        .iter()
        .filter(|(_, result, _)| result.outcome == Outcome::Expired)
        .count();
    if expired > 0 {
        lines.push(format!(
            "notify queue: {expired} older than {} hours expired, not sent; the hub has one mail \
             about them",
            notify::EXPIRE_AFTER.as_secs() / 3600
        ));
    }
    for (record, result, delivery) in &replayed {
        let words = match (result.outcome, delivery) {
            (Outcome::Queued, Some(Delivery::Failed(failure))) => format!("queued ({failure})"),
            // Not tried this time: counted below. Expired: counted above.
            (Outcome::Queued | Outcome::Expired, _) => continue,
            (_, delivery) => outcome(*result, delivery.as_ref()),
        };
        lines.push(format!("notify queue: {}", flush_line(record, &words)));
    }
    let waiting =
        notify::load_outbox(&state_dir.join("notify-outbox.jsonl")).map_or(0, |queue| queue.len());
    if waiting > 0 {
        lines.push(format!("notify queue: {waiting} waiting for {waits_for}"));
    }
    lines
}

/// Queued notifications carry project/title straight from whatever queued
/// them, so sanitize both before they reach the operator's terminal.
fn flush_line(record: &QueuedNotification, outcome_str: &str) -> String {
    format!(
        "{}: {}: {}",
        mv_board::layout::sanitize_title(&record.project),
        mv_board::layout::sanitize_title(&record.title),
        outcome_str
    )
}

fn missing_notify_fields(args: &ArgMatches) -> bool {
    args.get_one::<String>("project").is_none()
        || args.get_one::<String>("title").is_none()
        || args.get_one::<String>("message").is_none()
}

fn usage_missing_fields() -> Failure {
    eprintln!(
        "notify: --project, --title, and --message are all required (or pass --flush or --check \
         on its own)"
    );
    Failure::Reported(UNKNOWN)
}

fn run_with_state(
    args: &ArgMatches,
    state_dir: &Path,
    hub: &mut dyn FnMut() -> Result<PathBuf, String>,
    transport: &mut impl FnMut(&QueuedNotification) -> Delivery,
) -> Result<(), Failure> {
    if args.get_flag("flush") {
        for (record, result, delivery) in replay(state_dir, usize::MAX, hub, transport)
            .map_err(|error| Failure::Operation(error.to_string()))?
        {
            let words = outcome(result, delivery.as_ref());
            println!("{}", flush_line(&record, &words));
        }
        return Ok(());
    }
    let (Some(project), Some(title), Some(message)) = (
        args.get_one::<String>("project"),
        args.get_one::<String>("title"),
        args.get_one::<String>("message"),
    ) else {
        return Err(usage_missing_fields());
    };
    let episode_key = args.get_one::<String>("episode-key").cloned();
    let episode_state = args.get_one::<String>("episode-state").cloned();
    let (episode_key, episode_state) = match (episode_key, episode_state) {
        (Some(key), Some(path)) => (Some(key), Some(path)),
        _ => (None, None),
    };
    let tags: Vec<String> = args
        .get_many::<String>("tag")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    let priority_str = args
        .get_one::<String>("priority")
        .cloned()
        .unwrap_or_else(|| "default".to_string());
    let record = QueuedNotification {
        project: project.clone(),
        title: title.clone(),
        message: message.clone(),
        priority: priority_str,
        dedup_key: episode_key.clone().filter(|key| key != title),
        queued_at: mv_core::time::now_stamp(),
        kind: None,
        subject: None,
        tags,
        episode_key,
        episode_state,
        extra: Default::default(),
    };
    let priority = if args
        .get_one::<String>("priority")
        .is_some_and(|p| p == "urgent")
    {
        Priority::Urgent
    } else {
        Priority::Normal
    };
    let mut delivery = None;
    let result = notify::send(
        state_dir,
        &record,
        priority,
        &mut |record: &QueuedNotification| {
            let pushed = transport(record);
            let accepted = matches!(pushed, Delivery::Accepted(_));
            delivery = Some(pushed);
            accepted
        },
    )
    .map_err(|error| Failure::Operation(error.to_string()))?;
    println!("notify: {}", outcome(result, delivery.as_ref()));
    Ok(())
}

/// The `curl -K -` config text of an authenticated GET.
fn get_config(url: &str, token: Option<&str>) -> String {
    let mut config = format!("url = \"{}\"\n", curl_quote(url));
    if let Some(token) = token {
        config.push_str(&format!(
            "header = \"Authorization: Bearer {}\"\n",
            curl_quote(token)
        ));
    }
    config
}

/// `notify --check`: the lines naming the messages the server holds for
/// `topic` and how many it still takes today. Reads only, from the server and
/// on disk, and never names the topic.
fn check_lines(
    ntfy_url: &str,
    topic: Option<&str>,
    token: Option<&str>,
    fetch: &mut impl FnMut(&str) -> Result<Reply, PushFailure>,
) -> Vec<String> {
    let Some(topic) = topic else {
        return vec!["notify: no ntfy topic is configured".to_string()];
    };
    let mut lines = Vec::new();
    let held_url = format!("{ntfy_url}/{topic}/json?poll=1&since=all");
    match fetch(&get_config(&held_url, token)) {
        Ok(reply) => {
            let held = held_messages(&reply.body);
            lines.push(format!(
                "messages ntfy holds for this topic: {}",
                held.len()
            ));
            lines.extend(held);
            if !reply.complete {
                lines.push("  (the reply was cut short; there may be more)".to_string());
            }
        }
        Err(failure) => lines.push(format!(
            "messages ntfy holds for this topic: unknown ({failure})"
        )),
    }
    let left = match fetch(&get_config(&format!("{ntfy_url}/v1/account"), token)) {
        Ok(reply) => {
            let account: Value = serde_json::from_slice(&reply.body).unwrap_or_default();
            let left = account["stats"]["messages_remaining"].as_i64();
            match (left, account["limits"]["messages"].as_i64()) {
                (Some(left), Some(limit)) => format!("{left} of {limit}"),
                (Some(left), None) => left.to_string(),
                (None, _) => "unknown (the reply has no count)".to_string(),
            }
        }
        Err(failure) => format!("unknown ({failure})"),
    };
    lines.push(format!("messages left today: {left}"));
    lines
}

/// One line per message in an ntfy poll reply, which is one JSON object per
/// line. Other events and lines that do not parse are skipped.
fn held_messages(body: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(body);
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["event"].as_str() == Some("message"))
        .map(|message| {
            let time = message["time"]
                .as_i64()
                .and_then(stamp)
                .unwrap_or_else(|| "unknown time".to_string());
            // ntfy leaves the default priority, 3, out of its replies.
            let priority = match message["priority"].as_i64() {
                Some(1) => "min",
                Some(2) => "low",
                Some(4) => "high",
                Some(5) => "urgent",
                _ => "default",
            };
            let title = message["title"].as_str().unwrap_or("(no title)");
            let title = mv_board::layout::sanitize_title(title);
            format!("  {time}  {priority:<7}  {title}")
        })
        .collect()
}

/// The non-blank `--config` value.
fn given_config(args: &ArgMatches) -> Option<&str> {
    args.get_one::<String>("config")
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
}

/// The config path (for the topic and token beside it) and the state folder:
/// the one answer for every alert that has no loaded config to take them from.
/// Other commands refuse to choose between the old default folder and the
/// Herdr plugin's, or find no config at all (cards `20261229-b-65bafd` and
/// `20261229-b-c7d521`). An alert must not be lost over that:
/// [`mv_config::load::alert_paths_from_env`] chooses, and this says so.
pub(crate) fn resolve_paths(args: &ArgMatches) -> Result<(PathBuf, PathBuf), Failure> {
    let explicit = args.get_one::<String>("config").map(String::as_str);
    if given_config(args).is_none() && std::env::var_os("MULTIVERSE_CONFIG").is_none() {
        super::doctor::check_state_dir(&mv_config::load::default_config_path_from_env())?;
    }
    if let Some(paths) = mv_config::load::alert_paths_from_env(given_config(args).map(Path::new)) {
        eprintln!(
            "notify: no config was named and the Herdr plugin's folder exists; using config {} \
             and state folder {}",
            paths.config.display(),
            paths.state_dir.display()
        );
        return Ok((paths.config, paths.state_dir));
    }
    let (config_path, _) = resolve_config_path(explicit)?;
    let state_dir = state_dir_from_config(&config_path);
    Ok((config_path, state_dir))
}

/// The `multiverse notify` entry point: validates the field trio (or
/// `--flush`/`--check`) before touching config, then resolves the topic/token
/// and delegates to [`run_with_state`] with a transport closure that posts
/// through [`deliver_recorded`]. Delivery/network/I/O failures are
/// swallowed to stderr and exit 0, per this module's own doc comment —
/// only a usage refusal propagates as an `Err`.
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    // Usage is decided before config: Python `cmd_notify` never calls
    // `_load(args)`, and a missing trio must exit 2 even when no fleet
    // config exists. Delivery/network/I/O stay exit 0.
    let check = args.get_flag("check");
    if !check && !args.get_flag("flush") && missing_notify_fields(args) {
        return Err(usage_missing_fields());
    }
    // Notify accepts a bare project string and does not load project config.
    let result = (|| {
        let (config_path, state_dir) = resolve_paths(args)?;
        let topic = resolve_topic(&config_path);
        let token = resolve_token(&config_path);
        if check {
            for line in check_lines(&ntfy_url(), topic.as_deref(), token.as_deref(), &mut curl) {
                println!("{line}");
            }
            return Ok(());
        }
        let config_was_named =
            given_config(args).is_some() || std::env::var_os("MULTIVERSE_CONFIG").is_some();
        if let Some(reason) = unusable_topic(&config_path, config_was_named) {
            eprintln!("notify: {reason}");
        }
        let tags: Vec<String> = args
            .get_many::<String>("tag")
            .map(|values| values.cloned().collect())
            .unwrap_or_default();
        let hub = &mut || hub_root(&config_path, &state_dir);
        run_with_state(args, &state_dir, hub, &mut |record: &QueuedNotification| {
            // A flushed record carries its own originally-chosen priority
            // (`record.priority`); a fresh (non-flush) send's record was
            // just built from this same `args`, so reading it back off the
            // record rather than `args` again is the one priority source
            // both paths share (`notify.py`'s own `record.get("priority",
            // "default")` replay, `notify.py:1139`).
            let tags = if record.tags.is_empty() {
                tags.as_slice()
            } else {
                record.tags.as_slice()
            };
            deliver_recorded(
                &state_dir,
                topic.as_deref(),
                token.as_deref(),
                record,
                &record.priority,
                tags,
            )
        })
    })();
    match result {
        Err(error @ Failure::Reported(_)) => Err(error),
        Err(error) => {
            eprintln!("notify: {error}");
            Ok(())
        }
        Ok(()) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{Delivery, PushFailure, Receipt, Reply};
    use crate::args;

    const OFFLINE: Delivery = Delivery::Failed(PushFailure::NoNetwork);

    /// For a run in which no alert is old enough to ask for the hub.
    fn no_hub() -> Result<std::path::PathBuf, String> {
        panic!("nothing expired")
    }

    fn reply(body: &str) -> Reply {
        Reply {
            status: 200,
            body: body.as_bytes().to_vec(),
            complete: true,
        }
    }

    /// Card `20261229-b-d0ff99`: each failure has its own name. Revert that
    /// fails it: any one arm of `read_reply`.
    #[test]
    fn read_reply_names_each_failure() {
        let daily = r#"{"code":42908,"http":429,"error":"limit reached"}"#;
        for (exit, stdout, expected) in [
            (0, format!("{daily}\n429"), PushFailure::DailyLimit),
            (0, "{\"code\":42901}\n429".into(), PushFailure::RateLimit),
            (0, "not json\n429".into(), PushFailure::RateLimit),
            (0, "{}\n401".into(), PushFailure::Refused(401)),
            (0, "{}\n403".into(), PushFailure::Refused(403)),
            (0, "\n503".into(), PushFailure::Server(503)),
            (0, "\n301".into(), PushFailure::Status(301)),
            (0, "{}\n400".into(), PushFailure::Status(400)),
            (28, "\n000".into(), PushFailure::Timeout),
            (6, "\n000".into(), PushFailure::NoNetwork),
            (7, "\n000".into(), PushFailure::NoNetwork),
            (35, "\n000".into(), PushFailure::Curl(Some(35))),
            (2, String::new(), PushFailure::Curl(Some(2))),
        ] {
            assert_eq!(
                super::read_reply(Some(exit), stdout.as_bytes()),
                Err(expected),
                "exit {exit}, output {stdout:?}"
            );
        }
        // Accepted before the time ran out: sending again would ring twice.
        let cut = super::read_reply(Some(28), b"{\"id\":\"ab\n200").unwrap();
        assert_eq!((cut.status, cut.complete), (200, false));
    }

    #[test]
    fn a_receipt_needs_a_readable_id() {
        let sent = Receipt::from_reply(&reply(
            r#"{"id":"hwQ2YpKdmg","time":1798578000,"topic":"private-topic"}"#,
        ));
        assert_eq!(
            sent.to_string(),
            "sent id=hwQ2YpKdmg time=2026-12-29T21:00:00+00:00 status=200"
        );
        for body in [
            "",
            "<html>",
            "[]",
            "{}",
            r#"{"id":""}"#,
            r#"{"id":7}"#,
            r#"{"id":"a\u001b[2J"}"#,
        ] {
            let accepted = Receipt::from_reply(&reply(body));
            assert_eq!(accepted.id, None, "{body}");
            assert!(accepted.to_string().starts_with("accepted, no id"));
        }
    }

    /// Card `20261229-b-d0ff99`: an accepted message without an id would
    /// arrive twice if it were queued. Revert that fails it: treat a missing
    /// id as a failed push.
    #[test]
    fn an_accepted_send_without_an_id_is_not_queued() {
        let state = mv_core::test_support::private_tempdir();
        let matches = args::command()
            .try_get_matches_from([
                "multiverse",
                "notify",
                "--project",
                "p",
                "--title",
                "t",
                "--message",
                "m",
            ])
            .unwrap();
        let sub = matches.subcommand_matches("notify").unwrap();
        super::run_with_state(sub, state.path(), &mut no_hub, &mut |_| {
            Delivery::Accepted(Receipt::from_reply(&reply("")))
        })
        .unwrap();
        assert!(!mv_state::notify::replay_pending(state.path()));
    }

    /// Card `20261229-b-d0ff99`: `--check` shows time, priority and title,
    /// never the topic or a body.
    #[test]
    fn check_lists_held_messages_and_the_number_left() {
        let held = concat!(
            r#"{"id":"a1","time":1798578000,"event":"message","topic":"private-topic","title":"disk low","message":"private body","priority":5}"#,
            "\n",
            r#"{"id":"a2","time":1798578060,"event":"message","topic":"private-topic","message":"private body"}"#,
            "\n",
            r#"{"id":"a3","time":1798578060,"event":"message_delete","topic":"private-topic"}"#,
            "\n",
        );
        let account = r#"{"limits":{"messages":250},"stats":{"messages_remaining":243}}"#;
        let mut configs = Vec::new();
        let lines = super::check_lines(
            "https://ntfy.example.com",
            Some("private-topic"),
            Some("private-token"),
            &mut |config: &str| {
                configs.push(config.to_string());
                Ok(reply(if configs.len() == 1 { held } else { account }))
            },
        );
        assert_eq!(
            lines,
            [
                "messages ntfy holds for this topic: 2",
                "  2026-12-29T21:00:00+00:00  urgent   disk low",
                "  2026-12-29T21:01:00+00:00  default  (no title)",
                "messages left today: 243 of 250",
            ]
        );
        assert!(configs[0].contains("/private-topic/json?poll=1&since=all\""));
        assert!(configs[1].contains("https://ntfy.example.com/v1/account\""));
        assert!(configs
            .iter()
            .all(|config| config.contains("Bearer private-token") && !config.contains("data")));

        let failed = super::check_lines("https://ntfy.example.com", Some("t"), None, &mut |_| {
            Err(PushFailure::Timeout)
        });
        assert_eq!(
            failed,
            [
                "messages ntfy holds for this topic: unknown (ntfy timed out)",
                "messages left today: unknown (ntfy timed out)",
            ]
        );
    }

    #[test]
    fn notify_queues_and_flushes_in_isolated_state() {
        let state = mv_core::test_support::private_tempdir();
        for argv in [
            vec!["notify", "--project", "p", "--title", "t", "--message", "m"],
            vec!["notify", "--flush"],
        ] {
            let matches = args::command()
                .try_get_matches_from(std::iter::once("multiverse").chain(argv))
                .unwrap();
            let sub = matches.subcommand_matches("notify").unwrap();
            assert!(
                super::run_with_state(sub, state.path(), &mut no_hub, &mut |_| OFFLINE).is_ok()
            );
        }
        let queued =
            mv_state::notify::load_outbox(&state.path().join("notify-outbox.jsonl")).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].project, "p");
        assert_eq!(queued[0].title, "t");
        assert_eq!(queued[0].message, "m");
    }

    #[test]
    fn missing_project_title_or_message_is_usage_exit_two() {
        let matches = args::command()
            .try_get_matches_from(["multiverse", "notify"])
            .unwrap();
        let sub = matches.subcommand_matches("notify").unwrap();
        let error = super::run(sub).expect_err("bare notify must not exit 0");
        assert!(matches!(
            error,
            crate::exit::Failure::Reported(crate::exit::UNKNOWN)
        ));
        assert_eq!(error.code(), 2);

        let state = mv_core::test_support::private_tempdir();
        let error = super::run_with_state(sub, state.path(), &mut no_hub, &mut |_| OFFLINE)
            .expect_err("run_with_state must refuse the missing trio");
        assert!(matches!(
            error,
            crate::exit::Failure::Reported(crate::exit::UNKNOWN)
        ));
    }

    #[test]
    fn no_topic_does_not_invoke_the_transport() {
        let record = mv_state::notify::QueuedNotification {
            project: "p".into(),
            title: "t".into(),
            message: "m".into(),
            priority: "default".into(),
            dedup_key: None,
            queued_at: "".into(),
            kind: None,
            subject: None,
            tags: Vec::new(),
            episode_key: None,
            episode_state: None,
            extra: Default::default(),
        };
        assert_eq!(
            super::push_with_token_detailed(None, None, &record, "normal", &[]),
            super::PushOutcome::NoTopic
        );
        assert_eq!(super::curl_quote("a\"\nb\\c\r"), "a\\\"\\nb\\\\c\\r");
    }

    #[test]
    fn flush_line_strips_escape_sequences_from_project_and_title() {
        let record = mv_state::notify::QueuedNotification {
            project: "p\u{1b}]0;pwned\u{7}roject".into(),
            title: "t\u{1b}[2Jitle".into(),
            message: "m".into(),
            priority: "default".into(),
            dedup_key: None,
            queued_at: "".into(),
            kind: None,
            subject: None,
            tags: Vec::new(),
            episode_key: None,
            episode_state: None,
            extra: Default::default(),
        };
        let line = super::flush_line(&record, "sent");
        assert!(!line.contains('\u{1b}'));
        assert_eq!(line, "project: title: sent");
    }

    #[test]
    fn tags_are_repeatable_and_episode_state_requires_the_key() {
        let state = mv_core::test_support::private_tempdir();
        let matches = args::command()
            .try_get_matches_from([
                "multiverse",
                "notify",
                "--project",
                "p",
                "--title",
                "t",
                "--message",
                "m",
                "--tag",
                "a",
                "--tag",
                "b",
                "--episode-key",
                "host-sleep",
                "--episode-state",
                "episodes.json",
            ])
            .unwrap();
        let sub = matches.subcommand_matches("notify").unwrap();
        super::run_with_state(sub, state.path(), &mut no_hub, &mut |_| OFFLINE).unwrap();
        let queued =
            mv_state::notify::load_outbox(&state.path().join("notify-outbox.jsonl")).unwrap();
        assert_eq!(queued[0].tags, vec!["a", "b"]);
        assert_eq!(queued[0].episode_key.as_deref(), Some("host-sleep"));
        assert_eq!(queued[0].episode_state.as_deref(), Some("episodes.json"));

        let state = mv_core::test_support::private_tempdir();
        let matches = args::command()
            .try_get_matches_from([
                "multiverse",
                "notify",
                "--project",
                "p",
                "--title",
                "solo",
                "--message",
                "m",
                "--episode-key",
                "alone",
            ])
            .unwrap();
        let sub = matches.subcommand_matches("notify").unwrap();
        super::run_with_state(sub, state.path(), &mut no_hub, &mut |_| OFFLINE).unwrap();
        let queued =
            mv_state::notify::load_outbox(&state.path().join("notify-outbox.jsonl")).unwrap();
        assert!(queued[0].episode_key.is_none());
        assert!(queued[0].episode_state.is_none());
    }

    fn sample_record() -> mv_state::notify::QueuedNotification {
        mv_state::notify::QueuedNotification {
            project: "p".into(),
            title: "t".into(),
            message: "m".into(),
            priority: "default".into(),
            dedup_key: None,
            queued_at: "".into(),
            kind: None,
            subject: None,
            tags: Vec::new(),
            episode_key: None,
            episode_state: None,
            extra: Default::default(),
        }
    }

    /// Scout gap #20: `notify.py:361-421`'s `_read_token` adds an
    /// `Authorization: Bearer` header when a token is configured.
    #[test]
    fn curl_config_adds_a_bearer_header_only_when_a_token_is_given() {
        let record = sample_record();
        let without_token =
            super::curl_config("https://ntfy.sh", "topic", None, &record, "default", &[]);
        assert!(!without_token.contains("Authorization"));

        let with_token = super::curl_config(
            "https://ntfy.sh",
            "topic",
            Some("secret-token"),
            &record,
            "default",
            &[],
        );
        assert!(with_token.contains("header = \"Authorization: Bearer secret-token\""));
    }

    /// Scout gap #25: `notify.py:321-324`'s `_ntfy_url` honors
    /// `MULTIVERSE_NTFY_URL` instead of the hardcoded default.
    #[test]
    fn ntfy_url_from_honors_an_override_and_strips_a_trailing_slash() {
        assert_eq!(super::ntfy_url_from(None), "https://ntfy.sh");
        assert_eq!(super::ntfy_url_from(Some("")), "https://ntfy.sh");
        assert_eq!(
            super::ntfy_url_from(Some("https://ntfy.example.com/")),
            "https://ntfy.example.com"
        );
    }

    /// Scout gap #21: ntfy's own title/body limits are enforced again at
    /// the push boundary, since a delivered body can grow past them once
    /// the suppressed-streak suffix (`notify.rs`'s own `send`) is appended.
    #[test]
    fn curl_config_truncates_an_oversized_title_and_body() {
        let mut record = sample_record();
        record.title = "x".repeat(mv_state::notify::TITLE_MAX_CHARS + 20);
        record.message = "y".repeat(mv_state::notify::BODY_MAX_BYTES + 20);
        let config = super::curl_config("https://ntfy.sh", "topic", None, &record, "default", &[]);
        assert!(!config.contains(&"x".repeat(mv_state::notify::TITLE_MAX_CHARS + 20)));
        assert!(config.contains("…[truncated]"));
    }
}
