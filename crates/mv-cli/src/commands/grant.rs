//! `multiverse grant <project> [--lanes N] [--seat S] [--for 2h] [--role R]
//! [--reason TEXT] [--card CARD_ID] [--brief PATH]`, `grant --list [PROJECT]`,
//! `grant --revoke ID`, and `grant --notify ID`.
//!
//! The authoritative reservation lives in `mv_state::grant_store`, under the
//! fleet `dispatch.lock` in the same state directory dispatch resolves
//! ([`state_dir_from_config`] of the loaded config's source path). Every
//! argument is validated before that lock is taken. Creation commits the
//! grant first and only then attempts its two notices, each as its own
//! claim → send → complete sequence so a notice failure never rolls the
//! grant back and a second run can never duplicate a delivery:
//!
//! - **mail**: a system-generated activity message from the hub into the
//!   target project's log, keyed by [`mail_id`] (derived from the grant id),
//!   so the log's own append-if-absent dedupe backs the store's claim.
//! - **nudge**: the same exact text typed into the project's live Nexus pane,
//!   using `activity nudge`'s safety rules: a blocked agent or a pane whose
//!   text reads as a dialog/menu/trust prompt is never typed into; a working
//!   agent receives one unverifiable prompt; a delivery that may have landed
//!   but was not confirmed is left in flight and never retyped.
//!
//! Notice text follows what the operator specified: `--card` names that open
//! card with `--covers-card` (with `--brief` if both were given) so a merge
//! closes it; `--brief` alone names the brief path; a non-default `--reason`
//! with neither card nor brief quotes the reason without auto-suggesting any
//! backlog card; only when none of those were given does the notice suggest
//! the project's top READY backlog card (open, not linked to a task, ordered
//! by `backlog list`'s `(priority, created_at)`), also with `--covers-card`.
//! While the fleet is halted, or when the fallback has no READY card (or a
//! granted `--card` is no longer open at `--notify` time), nothing is claimed
//! or sent; the notices stay pending for `grant --notify ID`, which also
//! spends the one retry the store allows after a known failure. A nudge held
//! back because the Nexus's input line holds text spends nothing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::ArgMatches;
use mv_board::layout::sanitize_title;
use mv_config::load::Config;
use mv_engine::fleet_start::{find_nexus_target, FleetState, LiveAgent};
use mv_engine::input_line::{self, Sending, Target};
use mv_engine::mv_herdr::argv;
use mv_engine::runner::{
    deliver_prompt_to, dialog_or_menu_reason, Herdr, ProcessHerdr, RunnerError, Timing,
};
use mv_state::activity::{self, ProjectLog, SendOutcome};
use mv_state::backlog::{self, BacklogItem};
use mv_state::grant_store::{
    self, Grant, GrantState, GrantStatus, NewGrant, NoticeAttempt, NoticeChannel, NoticeStatus,
    StoreError,
};

use crate::exit::Failure;

use super::doctor::state_dir_from_config;
use super::load_config;

/// `--lanes` when omitted.
const DEFAULT_LANES: u32 = 1;
/// `--for` when omitted — the design's own example duration.
const DEFAULT_DURATION: &str = "2h";
/// `--reason` when omitted.
const DEFAULT_REASON: &str = "operator grant";
/// A reason is a one-line note, not a document.
const MAX_REASON_CHARS: usize = 200;
/// Bounded single-line path for `--brief`.
const MAX_BRIEF_CHARS: usize = 1024;
/// Grants are reservations measured in hours or days; a longer `--for` is
/// almost certainly a typo, and an unbounded one is not "finite".
const MAX_DURATION_SECONDS: i64 = 30 * 24 * 60 * 60;

/// Routes `--list`/`--revoke`/`--notify` (clap keeps them mutually
/// exclusive with each other and with the create-only flags) and falls
/// through to creating a grant.
pub fn run(args: &ArgMatches) -> Result<(), Failure> {
    let config = load_config(args)?;
    let state_dir = state_dir_from_config(&config.source_path);
    if args.get_flag("list") {
        let filter = match args.get_one::<String>("project") {
            Some(token) => Some(resolve_project(&config, token)?.0),
            None => None,
        };
        return list(&config, &state_dir, filter.as_deref());
    }
    if let Some(id) = args.get_one::<String>("revoke") {
        return revoke(&state_dir, id);
    }
    if let Some(id) = args.get_one::<String>("notify") {
        return renotify(&config, &state_dir, id);
    }
    create(&config, &state_dir, args)
}

/// Everything `create` needs, validated before the fleet lock is taken.
#[derive(Debug, PartialEq, Eq)]
struct GrantRequest {
    project: String,
    root: PathBuf,
    lanes: u32,
    duration_seconds: i64,
    seat: Option<String>,
    role: Option<String>,
    reason: String,
    card: Option<String>,
    brief: Option<String>,
}

fn validate_request(config: &Config, args: &ArgMatches) -> Result<GrantRequest, Failure> {
    let token = args
        .get_one::<String>("project")
        .expect("clap requires PROJECT unless --list/--revoke/--notify");
    let (project, root) = resolve_project(config, token)?;
    let lanes = parse_lanes(args.get_one::<String>("lanes").map(String::as_str))?;
    let duration_seconds = parse_duration(
        args.get_one::<String>("for")
            .map(String::as_str)
            .unwrap_or(DEFAULT_DURATION),
    )?;
    let seat = args
        .get_one::<String>("seat")
        .map(|raw| resolve_seat(config, raw))
        .transpose()?;
    let role = args
        .get_one::<String>("role")
        .map(|raw| {
            // `commands::validate` already refused anything outside
            // `WORKER_ROLES`; this is the store's own spelling check, run
            // here so a mismatch is a needs-config refusal before the lock.
            mv_config::roles::Role::from_config_key(raw)
                .map(|_| raw.clone())
                .map_err(|_| Failure::UnknownRole(format!("unknown role {raw:?}")))
        })
        .transpose()?;
    let reason = normalize_reason(args.get_one::<String>("reason").map(String::as_str))?;
    let card = args
        .get_one::<String>("card")
        .map(|raw| resolve_open_card(&root, raw))
        .transpose()?;
    let brief = args
        .get_one::<String>("brief")
        .map(|raw| normalize_brief(raw))
        .transpose()?;
    Ok(GrantRequest {
        project,
        root,
        lanes,
        duration_seconds,
        seat,
        role,
        reason,
        card,
        brief,
    })
}

/// A configured project by name, `.`, or path (the same resolver `backlog
/// list` and `activity nudge` use), with its configured root.
fn resolve_project(config: &Config, token: &str) -> Result<(String, PathBuf), Failure> {
    let cwd = std::env::current_dir().ok();
    let project =
        super::backlog::resolve_named_project(config, cwd.as_deref(), token).ok_or_else(|| {
            if let Some(err) = super::renamed_project_error(config, token) {
                return err;
            }
            let mut known: Vec<&str> = config.projects.keys().map(String::as_str).collect();
            known.sort_unstable();
            Failure::Config(format!(
                "no such project: {token}; configured: {} (see `multiverse projects`)",
                if known.is_empty() {
                    "(none)".to_string()
                } else {
                    known.join(", ")
                }
            ))
        })?;
    let root = project.path.value().map(PathBuf::from).ok_or_else(|| {
        Failure::Config(format!(
            "project {:?} has an unfilled path placeholder",
            project.name
        ))
    })?;
    Ok((project.name, root))
}

fn parse_lanes(raw: Option<&str>) -> Result<u32, Failure> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_LANES);
    };
    match raw.trim().parse::<u32>() {
        Ok(lanes) if lanes > 0 => Ok(lanes),
        _ => Err(Failure::Operation(format!(
            "--lanes must be a positive whole number, got {raw:?}"
        ))),
    }
}

/// `--for`: one or more `<whole number><unit>` segments, units `s`, `m`,
/// `h`, `d` (`90m`, `2h`, `1h30m`, `1d`). A bare number is refused rather
/// than guessed as seconds or hours; zero and anything past
/// [`MAX_DURATION_SECONDS`] are refused too.
fn parse_duration(raw: &str) -> Result<i64, Failure> {
    let refuse = || {
        Failure::Operation(format!(
            "--for must be a positive duration such as 30m, 2h, 1h30m, or 1d (at most 30d), \
             got {raw:?}"
        ))
    };
    let text = raw.trim();
    if text.is_empty() {
        return Err(refuse());
    }
    let mut total: i64 = 0;
    let mut digits = String::new();
    for c in text.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit: i64 = match c.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 60 * 60,
            'd' => 24 * 60 * 60,
            _ => return Err(refuse()),
        };
        if digits.is_empty() {
            return Err(refuse());
        }
        let amount: i64 = digits.parse().map_err(|_| refuse())?;
        digits.clear();
        total = amount
            .checked_mul(unit)
            .and_then(|seconds| total.checked_add(seconds))
            .ok_or_else(refuse)?;
    }
    if !digits.is_empty() || total <= 0 || total > MAX_DURATION_SECONDS {
        return Err(refuse());
    }
    Ok(total)
}

/// `--seat` names a configured account; its `short` is accepted and stored
/// as the account name, which is what dispatch selects by.
fn resolve_seat(config: &Config, raw: &str) -> Result<String, Failure> {
    if config.accounts.contains_key(raw) {
        return Ok(raw.to_string());
    }
    if let Some(account) = config.accounts.values().find(|a| a.short == raw) {
        return Ok(account.name.clone());
    }
    let mut known: Vec<&str> = config.accounts.keys().map(String::as_str).collect();
    known.sort_unstable();
    Err(Failure::Config(format!(
        "no such seat: {raw}; configured: {}",
        if known.is_empty() {
            "(none)".to_string()
        } else {
            known.join(", ")
        }
    )))
}

/// Redacted before it is stored (the store's own contract), folded to one
/// line, and bounded.
fn normalize_reason(raw: Option<&str>) -> Result<String, Failure> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_REASON.to_string());
    };
    let folded = sanitize_title(raw);
    let folded = folded.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.is_empty() {
        return Err(Failure::Operation(
            "--reason must not be empty; omit it to use the default".into(),
        ));
    }
    if folded.chars().count() > MAX_REASON_CHARS {
        return Err(Failure::Operation(format!(
            "--reason must be at most {MAX_REASON_CHARS} characters"
        )));
    }
    Ok(mv_core::redact::redact_text(&folded))
}

/// `--card`: resolves an exact card id or unique prefix against the project's
/// backlog and verifies that the card is currently open.
fn resolve_open_card(project_root: &Path, token: &str) -> Result<String, Failure> {
    let items = backlog::read_items_checked(project_root, false)
        .map_err(|error| Failure::Operation(error.to_string()))?;
    let ids: Vec<&str> = items.iter().map(|item| item.item.as_str()).collect();
    let id =
        backlog::resolve_item_id(ids, token).map_err(|e| Failure::ItemLookup(e.to_string()))?;
    let item = items
        .into_iter()
        .find(|item| item.item == id)
        .ok_or_else(|| {
            Failure::ItemLookup(format!("no backlog item '{id}' found in this project"))
        })?;
    if !item.is_open() {
        return Err(Failure::ItemLookup(format!(
            "backlog item '{}' is '{}', not open",
            item.item, item.state
        )));
    }
    Ok(item.item)
}

/// `--brief`: a non-empty, single-line path bounded in length, free of every
/// C0 control character and DEL. Does not require the file to exist on disk
/// so repo-relative or pending brief paths are accepted.
fn normalize_brief(raw: &str) -> Result<String, Failure> {
    if raw.chars().any(|c| c.is_ascii_control()) {
        return Err(Failure::Operation(
            "--brief must be a single-line path without control characters".into(),
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Failure::Operation("--brief must not be empty".into()));
    }
    if trimmed.chars().count() > MAX_BRIEF_CHARS {
        return Err(Failure::Operation(format!(
            "--brief must be at most {MAX_BRIEF_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

/// Who created the grant, for its record. The login name when it is a safe
/// identifier, else a generic label.
fn operator_name() -> String {
    ["USER", "LOGNAME"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|name| mv_core::id::is_valid_identifier(name))
        .unwrap_or_else(|| "operator".to_string())
}

fn now_unix() -> i64 {
    mv_core::time::now_utc().unix_timestamp()
}

fn format_unix(seconds: i64) -> String {
    time::OffsetDateTime::from_unix_timestamp(seconds)
        .map(mv_core::time::format_seconds_utc)
        .unwrap_or_else(|_| seconds.to_string())
}

fn store_failure(error: StoreError) -> Failure {
    Failure::Operation(format!("grant state: {error}"))
}

fn plural(count: u32) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

/// A fresh `YYYYMMDD-grant-<6hex>` id, unique within retained grant state
/// (the store refuses a duplicate either way).
fn mint_grant_id(state: &GrantState, now: i64) -> Result<String, StoreError> {
    let date = time::OffsetDateTime::from_unix_timestamp(now)
        .map(|t| format!("{:04}{:02}{:02}", t.year(), u8::from(t.month()), t.day()))
        .map_err(|_| StoreError::Invalid("clock out of range".into()))?;
    for _ in 0..64 {
        let candidate = format!("{date}-grant-{}", random_hex6());
        if find_grant(state, &candidate).is_none() {
            return Ok(candidate);
        }
    }
    Err(StoreError::Invalid(
        "could not mint a unique grant id".into(),
    ))
}

/// Same construction as `mv_state::backlog`'s own id suffix: OS-seeded
/// `RandomState` keys, the clock, and a call counter. Uniqueness, not
/// secrecy, is what a grant id needs.
fn random_hex6() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    hasher.write_i128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as i128)
            .unwrap_or_default(),
    );
    format!("{:06x}", hasher.finish() & 0x00ff_ffff)
}

fn find_grant<'s>(state: &'s GrantState, id: &str) -> Option<&'s Grant> {
    state
        .active
        .get(id)
        .or_else(|| state.history.iter().find(|grant| grant.id == id))
}

/// Unused lanes currently reserved across the fleet (time-aware).
fn reserved_lanes(state: &GrantState, now: i64) -> u32 {
    state
        .active_at(now)
        .map(|grant| grant.remaining_lanes)
        .sum()
}

/// Reservations may exceed `max_concurrent` on purpose; say so.
fn overage_warning(reserved: u32, max_concurrent: u32) -> Option<String> {
    (reserved > max_concurrent).then(|| {
        format!(
            "warning: {reserved} lane{} now reserved fleet-wide, above max_concurrent \
             ({max_concurrent}); ungranted work waits until reservations are used, revoked, \
             or expire",
            plural(reserved)
        )
    })
}

fn create(config: &Config, state_dir: &Path, args: &ArgMatches) -> Result<(), Failure> {
    let request = validate_request(config, args)?;
    let now = now_unix();
    let operator = operator_name();
    let (grant, reserved) = grant_store::with_locked(state_dir, |store| {
        let id = mint_grant_id(store.snapshot(), now)?;
        let grant = store.create(
            NewGrant {
                id,
                project: request.project.clone(),
                lanes: request.lanes,
                expires_at: now + request.duration_seconds,
                seat: request.seat.clone(),
                role: request.role.clone(),
                operator: operator.clone(),
                reason: request.reason.clone(),
                card: request.card.clone(),
                brief: request.brief.clone(),
            },
            now,
        )?;
        Ok((grant, reserved_lanes(store.snapshot(), now)))
    })
    .map_err(store_failure)?;

    println!(
        "granted {}: {} lane{} for {} until {}{}",
        grant.id,
        grant.remaining_lanes,
        plural(grant.remaining_lanes),
        sanitize_title(&grant.project),
        format_unix(grant.expires_at),
        grant_constraints(&grant)
    );
    if let Some(card) = &grant.card {
        println!("  card: {}", sanitize_title(card));
    }
    if let Some(brief) = &grant.brief {
        println!("  brief: {}", sanitize_title(brief));
    }
    println!("  reason: {}", sanitize_title(&grant.reason));
    if let Some(warning) = overage_warning(reserved, config.max_concurrent) {
        println!("  {warning}");
    }
    let report = notify_live(config, state_dir, &grant, &request.root)?;
    for line in report.lines(&grant.id) {
        println!("  {line}");
    }
    Ok(())
}

fn grant_constraints(grant: &Grant) -> String {
    let mut parts = Vec::new();
    if let Some(seat) = &grant.seat {
        parts.push(format!("seat {}", sanitize_title(seat)));
    }
    if let Some(role) = &grant.role {
        parts.push(format!("role {}", sanitize_title(role)));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

fn grant_target_suffix(grant: &Grant) -> String {
    let mut parts = Vec::new();
    if let Some(card) = &grant.card {
        parts.push(format!("card: {}", sanitize_title(card)));
    }
    if let Some(brief) = &grant.brief {
        parts.push(format!("brief: {}", sanitize_title(brief)));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("  {}", parts.join("  "))
    }
}

fn list(config: &Config, state_dir: &Path, project: Option<&str>) -> Result<(), Failure> {
    let state = grant_store::load(state_dir).map_err(store_failure)?;
    let now = now_unix();
    let lines = list_lines(&state, now, project, config.max_concurrent);
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

/// `--list`'s report: every retained active entry (one past its expiry is
/// shown as awaiting sweep, never as available), then a history count.
fn list_lines(
    state: &GrantState,
    now: i64,
    project: Option<&str>,
    max_concurrent: u32,
) -> Vec<String> {
    let mut lines = Vec::new();
    let matches = |grant: &&Grant| project.is_none_or(|name| grant.project == name);
    let active: Vec<&Grant> = state.active.values().filter(matches).collect();
    if active.is_empty() {
        lines.push(match project {
            Some(name) => format!("no active grants for {}.", sanitize_title(name)),
            None => "no active grants.".to_string(),
        });
    }
    for grant in &active {
        let state_label = if grant.is_active(now) {
            "active"
        } else {
            "expired (awaiting sweep)"
        };
        lines.push(format!(
            "{}  {}  {state_label}  {} of {} lane{} remaining, {} used  expires {}{}",
            grant.id,
            sanitize_title(&grant.project),
            grant.remaining_lanes,
            grant.total_lanes,
            plural(grant.total_lanes),
            grant.consumed_lanes,
            format_unix(grant.expires_at),
            grant_constraints(grant)
        ));
        lines.push(format!(
            "    reason: {}{}  notices: mail {}, nudge {}",
            sanitize_title(&grant.reason),
            grant_target_suffix(grant),
            notice_label(&grant.notice.mail),
            notice_label(&grant.notice.nudge)
        ));
    }
    let history = state.history.iter().filter(matches).count();
    if history > 0 {
        lines.push(format!(
            "{history} finished grant{} retained in history.",
            if history == 1 { "" } else { "s" }
        ));
    }
    if let Some(warning) = overage_warning(reserved_lanes(state, now), max_concurrent) {
        lines.push(warning);
    }
    lines
}

fn notice_label(attempt: &NoticeAttempt) -> &'static str {
    match attempt.status {
        NoticeStatus::Pending => "pending",
        NoticeStatus::InFlight => "unconfirmed",
        NoticeStatus::Delivered => "delivered",
        NoticeStatus::Failed => "failed",
        NoticeStatus::Skipped => "skipped",
    }
}

fn status_label(status: GrantStatus) -> &'static str {
    match status {
        GrantStatus::Active => "active",
        GrantStatus::Exhausted => "exhausted",
        GrantStatus::Revoked => "revoked",
        GrantStatus::Expired => "expired",
    }
}

fn revoke(state_dir: &Path, id: &str) -> Result<(), Failure> {
    if !mv_core::id::is_valid_identifier(id) {
        return Err(Failure::ItemLookup(format!(
            "no grant {:?}; see `multiverse grant --list`",
            sanitize_title(id)
        )));
    }
    let now = now_unix();
    let (revoked, existing) = grant_store::with_locked(state_dir, |store| {
        let revoked = store.revoke(id, now);
        let existing = find_grant(store.snapshot(), id).cloned();
        Ok((revoked, existing))
    })
    .map_err(store_failure)?;
    match (revoked, existing) {
        (Some(grant), _) => {
            println!(
                "{} {}: released {} unused lane{}; {} used lane{} stay on record. Running \
                 workers are not stopped.",
                status_label(grant.status),
                grant.id,
                grant.released_unused,
                plural(grant.released_unused),
                grant.consumed_lanes,
                plural(grant.consumed_lanes)
            );
            Ok(())
        }
        (None, Some(grant)) => {
            println!(
                "grant {} is already {}; nothing changed.",
                grant.id,
                status_label(grant.status)
            );
            Ok(())
        }
        (None, None) => Err(Failure::ItemLookup(format!(
            "no grant {id:?}; see `multiverse grant --list`"
        ))),
    }
}

/// `--notify ID`: deliver whatever notice is still pending, or spend the
/// one retry the store allows after a known failure. Never resends a
/// delivered or possibly-landed notice.
fn renotify(config: &Config, state_dir: &Path, id: &str) -> Result<(), Failure> {
    let missing = || Failure::ItemLookup(format!("no grant {id:?}; see `multiverse grant --list`"));
    if !mv_core::id::is_valid_identifier(id) {
        return Err(missing());
    }
    let state = grant_store::load(state_dir).map_err(store_failure)?;
    let grant = find_grant(&state, id).cloned().ok_or_else(missing)?;
    if !grant.is_active(now_unix()) {
        return Err(Failure::ItemLookup(format!(
            "grant {id} is {}; no notice was sent",
            if grant.status == GrantStatus::Active {
                "past its expiry"
            } else {
                status_label(grant.status)
            }
        )));
    }
    let (_, root) = resolve_project(config, &grant.project)?;
    let report = notify_live(config, state_dir, &grant, &root)?;
    for line in report.lines(&grant.id) {
        println!("{line}");
    }
    Ok(())
}

fn has_custom_reason(grant: &Grant) -> bool {
    let trimmed = grant.reason.trim();
    !trimmed.is_empty() && trimmed != DEFAULT_REASON
}

/// The exact text both notices carry for a backlog card.
fn notice_text(card: &BacklogItem) -> String {
    format!(
        "You have a granted lane: dispatch {} ({}) --covers-card now",
        sanitize_title(&card.item),
        sanitize_title(&card.title)
    )
}

fn notice_text_for_card_and_brief(card: &BacklogItem, brief: &str) -> String {
    format!(
        "You have a granted lane: dispatch {} ({}) --covers-card using brief {} now",
        sanitize_title(&card.item),
        sanitize_title(&card.title),
        sanitize_title(brief)
    )
}

fn notice_text_for_brief(brief: &str) -> String {
    format!(
        "You have a granted lane: dispatch brief {} now",
        sanitize_title(brief)
    )
}

fn notice_text_for_reason(reason: &str) -> String {
    format!(
        "You have a granted lane: \"{}\" — dispatch now",
        sanitize_title(reason)
    )
}

/// Choose what the grant's mail and Nexus nudge should say.
///
/// Precedence:
/// 1. Explicit `--card` (with optional `--brief`): names that card, provided
///    it still exists and is open.
/// 2. Explicit `--brief` (without `--card`): names the brief path.
/// 3. Non-default `--reason` (without `--card` or `--brief`): quotes the
///    reason and never auto-suggests a backlog card.
/// 4. Default (none of the above): names the project's top READY card, or
///    withholds when none exists.
fn resolve_notice_text(grant: &Grant, project_root: &Path) -> Result<String, Withheld> {
    if let Some(card_id) = grant.card.as_deref() {
        let item = backlog::read_items_checked(project_root, false)
            .map_err(|error| Withheld::HistoryUnreadable(error.to_string()))?
            .into_iter()
            .find(|item| item.item == card_id);
        return match item {
            Some(card) if card.is_open() => Ok(match grant.brief.as_deref() {
                Some(brief) => notice_text_for_card_and_brief(&card, brief),
                None => notice_text(&card),
            }),
            Some(card) => Err(Withheld::CardNotOpen {
                id: card_id.to_string(),
                state: Some(card.state),
            }),
            None => Err(Withheld::CardNotOpen {
                id: card_id.to_string(),
                state: None,
            }),
        };
    }
    if let Some(brief) = grant.brief.as_deref() {
        return Ok(notice_text_for_brief(brief));
    }
    if has_custom_reason(grant) {
        return Ok(notice_text_for_reason(&grant.reason));
    }
    top_ready_card(project_root)?
        .map(|card| notice_text(&card))
        .ok_or(Withheld::NoReadyCard)
}

/// The activity message id for a grant's mail. `Grant::notice_key`
/// (`grant:<id>`) carries a `:`, which the activity identifier grammar
/// refuses, so the same derivation is spelled with `-` here.
fn mail_id(grant_id: &str) -> String {
    format!("grant-{grant_id}")
}

/// The project's top READY card: open (not asked, not done), not already
/// linked to a dispatched task, by `backlog list`'s `(priority,
/// created_at)` order.
fn top_ready_card(project_root: &Path) -> Result<Option<BacklogItem>, Withheld> {
    let mut items: Vec<BacklogItem> = backlog::read_items_checked(project_root, false)
        .map_err(|error| Withheld::HistoryUnreadable(error.to_string()))?
        .into_iter()
        .filter(|item| item.is_open() && item.task_id.is_empty())
        .collect();
    items.sort_by(|a, b| {
        (a.priority.as_str(), a.created_at.as_str())
            .cmp(&(b.priority.as_str(), b.created_at.as_str()))
    });
    Ok(items.into_iter().next())
}

/// Why no notice was attempted this run.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Withheld {
    HistoryUnreadable(String),
    Halted(String),
    NoReadyCard,
    CardNotOpen { id: String, state: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum MailOutcome {
    Sent,
    AlreadySent,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NudgeOutcome {
    /// Typed and confirmed landed.
    Delivered(String),
    /// Prompted once while the agent was working; cannot be confirmed.
    Unverifiable(String),
    /// Nothing was typed (no pane, unreadable pane, dialog/menu/blocked,
    /// Herdr refused); safe to retry once.
    NotTyped(String),
    /// Nothing was typed because the agent's input line holds text or could
    /// not be read. Not an attempt: the claim is given back.
    Held(String),
    /// A send may have landed but was not confirmed; never retyped.
    Unconfirmed(String),
}

/// What one channel did this run.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChannelReport {
    /// The store had no safe attempt left (already delivered, in flight,
    /// skipped, or the one retry already spent).
    NoAttempt(NoticeAttempt),
    Mail(MailOutcome),
    Nudge(NudgeOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NoticeReport {
    Withheld(Withheld),
    Sent {
        text: String,
        mail: ChannelReport,
        nudge: ChannelReport,
    },
}

impl NoticeReport {
    fn lines(&self, grant_id: &str) -> Vec<String> {
        let retry = format!("`multiverse grant --notify {grant_id}`");
        match self {
            NoticeReport::Withheld(Withheld::HistoryUnreadable(error)) => vec![format!(
                "notices withheld: {}; retry with {retry}",
                sanitize_title(error)
            )],
            NoticeReport::Withheld(Withheld::Halted(halt)) => vec![format!(
                "notices withheld: {}; retry with {retry} once the halt is cleared",
                sanitize_title(halt)
            )],
            NoticeReport::Withheld(Withheld::NoReadyCard) => vec![format!(
                "notices withheld: no READY backlog card in this project; add one, then run \
                 {retry}"
            )],
            NoticeReport::Withheld(Withheld::CardNotOpen { id, state }) => vec![match state {
                Some(state) => format!(
                    "notices withheld: granted card {} is '{}', not open",
                    sanitize_title(id),
                    sanitize_title(state)
                ),
                None => format!(
                    "notices withheld: granted card {} was not found in this project's backlog",
                    sanitize_title(id)
                ),
            }],
            NoticeReport::Sent { text, mail, nudge } => {
                let mut lines = vec![format!("notice: {text}")];
                lines.push(format!("mail: {}", channel_line(mail, &retry)));
                lines.push(format!("nudge: {}", channel_line(nudge, &retry)));
                lines
            }
        }
    }
}

fn channel_line(report: &ChannelReport, retry: &str) -> String {
    match report {
        ChannelReport::NoAttempt(attempt) => match attempt.status {
            NoticeStatus::Delivered => "already delivered; not resent".into(),
            NoticeStatus::InFlight => {
                "an earlier attempt may have landed; not resent to avoid a duplicate".into()
            }
            NoticeStatus::Skipped => "skipped earlier; not resent".into(),
            NoticeStatus::Failed => "failed and its one retry is spent; not resent".into(),
            NoticeStatus::Pending => "no attempt available".into(),
        },
        ChannelReport::Mail(MailOutcome::Sent) => "sent".into(),
        ChannelReport::Mail(MailOutcome::AlreadySent) => "already in the project's log".into(),
        ChannelReport::Mail(MailOutcome::Failed(reason)) => {
            format!("failed — {}; retry with {retry}", sanitize_title(reason))
        }
        ChannelReport::Nudge(NudgeOutcome::Delivered(agent)) => {
            format!("delivered to {}", sanitize_title(agent))
        }
        ChannelReport::Nudge(NudgeOutcome::Unverifiable(agent)) => format!(
            "sent once to {} while it was working; cannot be confirmed, not retried",
            sanitize_title(agent)
        ),
        ChannelReport::Nudge(NudgeOutcome::NotTyped(reason)) => format!(
            "not sent — {}; nothing was typed; retry with {retry}",
            sanitize_title(reason)
        ),
        ChannelReport::Nudge(NudgeOutcome::Held(reason)) => format!(
            "not sent — {}; no attempt was used up; retry with {retry}",
            sanitize_title(reason)
        ),
        ChannelReport::Nudge(NudgeOutcome::Unconfirmed(reason)) => format!(
            "unconfirmed — {}; not retried, the prompt may have landed",
            sanitize_title(reason)
        ),
    }
}

/// The live wiring for [`deliver_notices`]: halt marker, notice target,
/// recipient log, and the real Herdr.
fn notify_live(
    config: &Config,
    state_dir: &Path,
    grant: &Grant,
    root: &Path,
) -> Result<NoticeReport, Failure> {
    let halt = mv_state::halt::read_halt_state(state_dir);
    let halted = halt.halted.then(|| mv_state::halt::format_halt_line(&halt));
    let notice = if halted.is_some() {
        Err(Withheld::NoReadyCard)
    } else {
        resolve_notice_text(grant, root)
    };
    deliver_notices(
        state_dir,
        &grant.id,
        halted,
        notice,
        |id, text| send_mail(&grant.project, root, id, text),
        |text| nudge_live(config, &grant.project, root, text),
    )
}

/// The claim → send → complete protocol for both channels. Each store
/// transaction is separate and none is held across external I/O.
fn deliver_notices(
    state_dir: &Path,
    grant_id: &str,
    halted: Option<String>,
    notice: Result<String, Withheld>,
    mail: impl FnOnce(&str, &str) -> MailOutcome,
    nudge: impl FnOnce(&str) -> NudgeOutcome,
) -> Result<NoticeReport, Failure> {
    if let Some(halt) = halted {
        return Ok(NoticeReport::Withheld(Withheld::Halted(halt)));
    }
    let text = match notice {
        Ok(text) => text,
        Err(reason) => return Ok(NoticeReport::Withheld(reason)),
    };

    let mail_report = match claim(state_dir, grant_id, NoticeChannel::Mail)? {
        Err(attempt) => ChannelReport::NoAttempt(attempt),
        Ok(number) => {
            let outcome = mail(&mail_id(grant_id), &text);
            let status = match outcome {
                MailOutcome::Sent | MailOutcome::AlreadySent => NoticeStatus::Delivered,
                MailOutcome::Failed(_) => NoticeStatus::Failed,
            };
            complete(state_dir, grant_id, NoticeChannel::Mail, number, status)?;
            ChannelReport::Mail(outcome)
        }
    };

    let nudge_report = match claim(state_dir, grant_id, NoticeChannel::Nudge)? {
        Err(attempt) => ChannelReport::NoAttempt(attempt),
        Ok(number) => {
            let outcome = nudge(&text);
            if matches!(outcome, NudgeOutcome::Held(_)) {
                release(state_dir, grant_id, NoticeChannel::Nudge, number)?;
            }
            let status = match &outcome {
                NudgeOutcome::Delivered(_) | NudgeOutcome::Unverifiable(_) => {
                    Some(NoticeStatus::Delivered)
                }
                NudgeOutcome::NotTyped(_) => Some(NoticeStatus::Failed),
                // Its claim was given back just above.
                NudgeOutcome::Held(_) => None,
                // Left in flight on purpose: the store never re-claims it.
                NudgeOutcome::Unconfirmed(_) => None,
            };
            if let Some(status) = status {
                complete(state_dir, grant_id, NoticeChannel::Nudge, number, status)?;
            }
            ChannelReport::Nudge(outcome)
        }
    };

    Ok(NoticeReport::Sent {
        text,
        mail: mail_report,
        nudge: nudge_report,
    })
}

/// `Ok(attempt number)` when the store granted a safe attempt, else the
/// channel's current state for the report.
fn claim(
    state_dir: &Path,
    grant_id: &str,
    channel: NoticeChannel,
) -> Result<Result<u8, NoticeAttempt>, Failure> {
    grant_store::with_locked(state_dir, |store| {
        if let Some(number) = store.claim_notice(grant_id, channel)? {
            return Ok(Ok(number));
        }
        let grant = find_grant(store.snapshot(), grant_id)
            .ok_or_else(|| StoreError::Invalid("unknown grant id".into()))?;
        Ok(Err(match channel {
            NoticeChannel::Mail => grant.notice.mail.clone(),
            NoticeChannel::Nudge => grant.notice.nudge.clone(),
        }))
    })
    .map_err(store_failure)
}

fn complete(
    state_dir: &Path,
    grant_id: &str,
    channel: NoticeChannel,
    number: u8,
    status: NoticeStatus,
) -> Result<(), Failure> {
    grant_store::with_locked(state_dir, |store| {
        store.complete_notice(grant_id, channel, number, status)
    })
    .map(|_| ())
    .map_err(store_failure)
}

/// Give one claimed attempt back: nothing was sent.
fn release(
    state_dir: &Path,
    grant_id: &str,
    channel: NoticeChannel,
    number: u8,
) -> Result<(), Failure> {
    grant_store::with_locked(state_dir, |store| {
        store.release_notice(grant_id, channel, number)
    })
    .map(|_| ())
    .map_err(store_failure)
}

/// A system-generated message from the hub into the project's own log.
/// Not a peer send, so `[activity.pairs]` does not gate it.
fn send_mail(project: &str, root: &Path, id: &str, text: &str) -> MailOutcome {
    if !root.exists() {
        return MailOutcome::Failed("the project directory is missing".into());
    }
    let log = ProjectLog::open(project.to_string(), root);
    match activity::send_message(
        &log,
        id,
        activity::HUB_PROJECT_NAME,
        project,
        text,
        false,
        None,
        true,
        &mv_core::redact::redact_text,
    ) {
        Ok(SendOutcome::Sent { .. }) => MailOutcome::Sent,
        Ok(SendOutcome::AlreadySent) => MailOutcome::AlreadySent,
        Err(error) => MailOutcome::Failed(error.to_string()),
    }
}

/// Find the project's live Nexus the way `activity nudge` does (its Nexus
/// seat's naming, [`Config::nexus_account`]) and hand it to [`nudge_nexus`].
fn nudge_live(config: &Config, project: &str, root: &Path, text: &str) -> NudgeOutcome {
    let mut herdr = ProcessHerdr;
    let fleet = match FleetState::fetch(&mut herdr, true) {
        Ok(fleet) => fleet,
        Err(message) => {
            return NudgeOutcome::NotTyped(format!("could not reach Herdr: {message}"));
        }
    };
    let nexus = config.nexus_account(project);
    let seat = nexus.map(|a| a.short.as_str()).unwrap_or("");
    let kind = nexus.map(|a| a.kind.as_str()).unwrap_or("");
    let short = config
        .projects
        .get(project)
        .and_then(|p| p.short.as_deref())
        .unwrap_or("");
    match find_nexus_target(&mut herdr, &fleet, project, root, seat, short, false) {
        Ok(None) => {
            let expected = mv_engine::fleet_start::nexus_agent_name(project, seat, short)
                .unwrap_or_else(|_| format!("{project}-nexu"));
            NudgeOutcome::NotTyped(format!("no live {expected} pane found"))
        }
        Err(count) => NudgeOutcome::NotTyped(format!("no Nexus: {count} unnamed candidates")),
        Ok(Some(target)) => {
            let (agent, live) = (target.agent_name, target.live);
            nudge_nexus(&mut herdr, &agent, &live, kind, text, &Timing::default())
        }
    }
}

/// `activity nudge`'s per-pane rules applied to the grant notice: a working
/// agent gets one unverifiable prompt; a blocked agent, an unreadable pane,
/// or a pane showing a dialog/menu/trust prompt gets no keystrokes at all;
/// otherwise the prompt is delivered with landing confirmation. An input line
/// that already holds text gets nothing in either case ([`input_line`]).
fn nudge_nexus(
    herdr: &mut impl Herdr,
    agent: &str,
    live: &LiveAgent,
    kind: &str,
    text: &str,
    timing: &Timing,
) -> NudgeOutcome {
    if live.is_working() {
        let target = Target {
            name: agent,
            pane: &live.pane_id,
            kind,
        };
        let wait = Duration::from_secs(60);
        let sent = match input_line::send_prompt(herdr, target, text, Sending::ToWorking, wait) {
            Ok(sent) => sent,
            Err(RunnerError::NeedsAttention { reason, .. }) => return NudgeOutcome::Held(reason),
            Err(_) => return NudgeOutcome::Held(format!("{agent}'s pane could not be read")),
        };
        return match sent.reply {
            Ok(result) if result.ok() => NudgeOutcome::Unverifiable(agent.to_string()),
            Ok(result) => NudgeOutcome::NotTyped(result.message()),
            // A transport error can follow a delivered prompt.
            Err(error) => NudgeOutcome::Unconfirmed(error.to_string()),
        };
    }
    if live.is_blocked() {
        return NudgeOutcome::NotTyped(format!("{agent} is parked on a dialog"));
    }
    let pane_text = match herdr.call(
        &argv::agent_read(agent, Some("visible"), None),
        Duration::from_secs(30),
    ) {
        Ok(result) if result.ok() => result.stdout,
        _ => return NudgeOutcome::NotTyped(format!("{agent}'s pane could not be read")),
    };
    if let Some(reason) = dialog_or_menu_reason(&pane_text, kind) {
        return NudgeOutcome::NotTyped(format!("{agent} is parked on a {reason}"));
    }
    match deliver_prompt_to(
        herdr,
        agent,
        &live.pane_id,
        text,
        kind,
        live.state_change_seq,
        timing,
    ) {
        Ok(()) => NudgeOutcome::Delivered(agent.to_string()),
        Err(RunnerError::NeedsAttention { reason, .. })
            if reason == input_line::TYPING || reason == input_line::UNREADABLE =>
        {
            NudgeOutcome::Held(reason)
        }
        // Any other refusal may come before or after typing; it does not say
        // which, so none is retried.
        Err(RunnerError::NeedsAttention { reason, .. }) => NudgeOutcome::Unconfirmed(reason),
        Err(error) => NudgeOutcome::Unconfirmed(
            error
                .to_string()
                .lines()
                .next()
                .unwrap_or("prompt did not land")
                .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_herdr::argv::HerdrCommand;
    use mv_herdr::envelope::{AgentState, CommandResult};
    use std::cell::Cell;

    fn parse(argv: &[&str]) -> Result<ArgMatches, clap::Error> {
        let mut full = vec!["multiverse", "grant"];
        full.extend_from_slice(argv);
        crate::args::command()
            .try_get_matches_from(full)
            .map(|m| m.subcommand_matches("grant").unwrap().clone())
    }

    fn config_with_project(root: &Path) -> Config {
        let toml = format!(
            "[projects.demo]\npath = {:?}\n\n\
             [accounts.claude-a]\nkind = \"claude\"\nshort = \"ca\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = \"/tmp/ca\"\n",
            root.to_str().unwrap()
        );
        crate::commands::load_config_str(&toml, Path::new("config.toml")).unwrap()
    }

    fn create_grant_with(
        state_dir: &Path,
        id: &str,
        project: &str,
        reason: &str,
        card: Option<&str>,
        brief: Option<&str>,
    ) -> Grant {
        let now = now_unix();
        grant_store::with_locked(state_dir, |store| {
            store.create(
                NewGrant {
                    id: id.into(),
                    project: project.into(),
                    lanes: 2,
                    expires_at: now + 3600,
                    seat: None,
                    role: None,
                    operator: "operator".into(),
                    reason: reason.into(),
                    card: card.map(str::to_string),
                    brief: brief.map(str::to_string),
                },
                now,
            )
        })
        .unwrap()
    }

    fn create_grant(state_dir: &Path, id: &str, project: &str) -> Grant {
        create_grant_with(state_dir, id, project, DEFAULT_REASON, None, None)
    }

    fn card(id: &str, title: &str) -> BacklogItem {
        BacklogItem {
            item: id.into(),
            state: "open".into(),
            priority: "P1".into(),
            title: title.into(),
            why: String::new(),
            due: String::new(),
            role: String::new(),
            source: String::new(),
            by: String::new(),
            evidence: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
            annotations: Vec::new(),
            options: Vec::new(),
            recommendation: None,
            task_id: String::new(),
            covers_card: false,
            ordinary: false,
            notes_at_link: 0,
        }
    }

    // -- parser ---------------------------------------------------------

    #[test]
    fn every_flag_form_parses() {
        let m = parse(&[
            "demo",
            "--lanes",
            "3",
            "--seat",
            "ca",
            "--for",
            "90m",
            "--role",
            "builder",
            "--reason",
            "release",
            "--card",
            "20261206-b-abc123",
            "--brief",
            "docs/brief.md",
        ])
        .unwrap();
        assert_eq!(m.get_one::<String>("project").unwrap(), "demo");
        assert_eq!(m.get_one::<String>("lanes").unwrap(), "3");
        assert_eq!(m.get_one::<String>("seat").unwrap(), "ca");
        assert_eq!(m.get_one::<String>("for").unwrap(), "90m");
        assert_eq!(m.get_one::<String>("role").unwrap(), "builder");
        assert_eq!(m.get_one::<String>("reason").unwrap(), "release");
        assert_eq!(m.get_one::<String>("card").unwrap(), "20261206-b-abc123");
        assert_eq!(m.get_one::<String>("brief").unwrap(), "docs/brief.md");

        assert!(parse(&["--list"]).unwrap().get_flag("list"));
        let m = parse(&["--list", "demo"]).unwrap();
        assert_eq!(m.get_one::<String>("project").unwrap(), "demo");
        let m = parse(&["--revoke", "20261206-grant-abc123"]).unwrap();
        assert_eq!(
            m.get_one::<String>("revoke").unwrap(),
            "20261206-grant-abc123"
        );
        let m = parse(&["--notify", "20261206-grant-abc123"]).unwrap();
        assert_eq!(
            m.get_one::<String>("notify").unwrap(),
            "20261206-grant-abc123"
        );
    }

    #[test]
    fn modes_and_create_flags_are_mutually_exclusive() {
        assert!(parse(&[]).is_err(), "create needs a project");
        assert!(parse(&["--list", "--revoke", "x"]).is_err());
        assert!(parse(&["--revoke", "x", "--notify", "y"]).is_err());
        assert!(parse(&["--list", "--lanes", "2"]).is_err());
        assert!(parse(&["--list", "--card", "20261206-b-abc123"]).is_err());
        assert!(parse(&["--list", "--brief", "docs/brief.md"]).is_err());
        assert!(parse(&["demo", "--revoke", "x"]).is_err());
        assert!(parse(&["--revoke", "x", "--card", "20261206-b-abc123"]).is_err());
        assert!(parse(&["--revoke", "x", "--brief", "docs/brief.md"]).is_err());
        assert!(parse(&["--notify", "x", "--reason", "r"]).is_err());
        assert!(parse(&["--notify", "x", "--card", "20261206-b-abc123"]).is_err());
        assert!(parse(&["--notify", "x", "--brief", "docs/brief.md"]).is_err());
    }

    #[test]
    fn lanes_must_be_a_positive_whole_number() {
        assert_eq!(parse_lanes(None).unwrap(), 1);
        assert_eq!(parse_lanes(Some("4")).unwrap(), 4);
        for bad in ["0", "-1", "1.5", "two", "", "99999999999"] {
            let err = parse_lanes(Some(bad)).unwrap_err();
            assert_eq!(err.code(), 1, "{bad:?}");
        }
    }

    #[test]
    fn durations_are_finite_unit_bearing_and_bounded() {
        assert_eq!(parse_duration("2h").unwrap(), 7200);
        assert_eq!(parse_duration("90m").unwrap(), 5400);
        assert_eq!(parse_duration("1h30m").unwrap(), 5400);
        assert_eq!(parse_duration("1d").unwrap(), 86_400);
        assert_eq!(parse_duration("45s").unwrap(), 45);
        assert_eq!(parse_duration("30d").unwrap(), MAX_DURATION_SECONDS);
        for bad in [
            "",
            "2",
            "0h",
            "h",
            "2x",
            "-2h",
            "inf",
            "31d",
            "1.5h",
            "2h3",
            "99999999999999999999d",
        ] {
            let err = parse_duration(bad).unwrap_err();
            assert_eq!(err.code(), 1, "{bad:?}");
        }
    }

    #[test]
    fn reason_is_redacted_folded_and_bounded() {
        assert_eq!(normalize_reason(None).unwrap(), DEFAULT_REASON);
        let redacted = normalize_reason(Some("ship it token=supersecret\nnow")).unwrap();
        assert!(!redacted.contains("supersecret"), "{redacted}");
        assert!(!redacted.contains('\n'), "{redacted}");
        assert!(redacted.starts_with("ship it "), "{redacted}");
        assert_eq!(normalize_reason(Some("   ")).unwrap_err().code(), 1);
        let long = "x".repeat(MAX_REASON_CHARS + 1);
        assert_eq!(normalize_reason(Some(&long)).unwrap_err().code(), 1);
    }

    #[test]
    fn create_validation_resolves_project_seat_and_role_before_any_lock() {
        let dir = mv_core::test_support::private_tempdir();
        let config = config_with_project(dir.path());
        let m = parse(&["demo", "--seat", "ca", "--role", "builder", "--for", "1h"]).unwrap();
        let request = validate_request(&config, &m).unwrap();
        assert_eq!(request.project, "demo");
        assert_eq!(request.lanes, 1);
        assert_eq!(request.duration_seconds, 3600);
        assert_eq!(request.seat.as_deref(), Some("claude-a"));
        assert_eq!(request.role.as_deref(), Some("builder"));

        let unknown_project = validate_request(&config, &parse(&["nope"]).unwrap());
        assert_eq!(unknown_project.unwrap_err().code(), 3);
        let unknown_seat = validate_request(&config, &parse(&["demo", "--seat", "zz"]).unwrap());
        assert_eq!(unknown_seat.unwrap_err().code(), 3);
        let bad_lanes = validate_request(&config, &parse(&["demo", "--lanes", "0"]).unwrap());
        assert_eq!(bad_lanes.unwrap_err().code(), 1);
    }

    #[test]
    fn card_validation_requires_existing_open_card_and_brief_must_be_single_line() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        let config = config_with_project(root);
        let open =
            backlog::add(root, "Open job", "demo", "", None, None, None, "P2", None).unwrap();
        let closed =
            backlog::add(root, "Done job", "demo", "", None, None, None, "P2", None).unwrap();
        backlog::done(root, &closed.item, "finished", None).unwrap();
        let asked = backlog::ask(
            root,
            "Need answer",
            &["Option A".to_string(), "Option B".to_string()],
            1,
            false,
            "demo",
            "",
            None,
            None,
            "P2",
            None,
        )
        .unwrap();

        // Exact card id and unique prefix resolve to canonical open card id.
        let req = validate_request(
            &config,
            &parse(&["demo", "--card", &open.item, "--brief", "docs/job.md"]).unwrap(),
        )
        .unwrap();
        assert_eq!(req.card.as_deref(), Some(open.item.as_str()));
        assert_eq!(req.brief.as_deref(), Some("docs/job.md"));

        let prefix = &open.item[..open.item.len() - 1];
        let via_prefix =
            validate_request(&config, &parse(&["demo", "--card", prefix]).unwrap()).unwrap();
        assert_eq!(via_prefix.card.as_deref(), Some(open.item.as_str()));

        // Missing, closed, and asked cards are refused with exit 3 (ItemLookup).
        let missing = validate_request(
            &config,
            &parse(&["demo", "--card", "20261206-b-000000"]).unwrap(),
        );
        assert_eq!(missing.unwrap_err().code(), 3);
        let done_err =
            validate_request(&config, &parse(&["demo", "--card", &closed.item]).unwrap());
        assert_eq!(done_err.unwrap_err().code(), 3);
        let asked_err =
            validate_request(&config, &parse(&["demo", "--card", &asked.item]).unwrap());
        assert_eq!(asked_err.unwrap_err().code(), 3);

        // Blank, multiline, or overly long brief paths are refused with exit 1.
        assert_eq!(
            validate_request(&config, &parse(&["demo", "--brief", "   "]).unwrap())
                .unwrap_err()
                .code(),
            1
        );
        assert_eq!(
            validate_request(&config, &parse(&["demo", "--brief", "a\nb"]).unwrap())
                .unwrap_err()
                .code(),
            1
        );
        let long = "a".repeat(MAX_BRIEF_CHARS + 1);
        assert_eq!(
            validate_request(&config, &parse(&["demo", "--brief", &long]).unwrap())
                .unwrap_err()
                .code(),
            1
        );
        // Every C0 control character and DEL is refused, not only NUL/CR/LF,
        // including one `trim` would otherwise strip from the end.
        for brief in ["a\tb", "a\u{1b}[31mb", "a\u{7f}b", "docs/job.md\t"] {
            let err = validate_request(&config, &parse(&["demo", "--brief", brief]).unwrap())
                .unwrap_err();
            assert_eq!(err.code(), 1, "{brief:?}");
            assert_eq!(
                err.to_string(),
                "--brief must be a single-line path without control characters",
                "{brief:?}"
            );
        }
    }

    // -- store-backed reporting ----------------------------------------

    #[test]
    fn list_marks_overdue_entries_and_warns_about_overage() {
        let dir = mv_core::test_support::private_tempdir();
        create_grant(dir.path(), "g-one", "demo");
        create_grant_with(
            dir.path(),
            "g-two",
            "other",
            "ship release",
            Some("20261206-b-111111"),
            Some("docs/release.md"),
        );
        let state = grant_store::load(dir.path()).unwrap();
        let now = now_unix();
        let lines = list_lines(&state, now, None, 3);
        assert!(lines.iter().any(|l| l.starts_with("g-one  demo  active")));
        assert!(lines.iter().any(|l| l.contains("above max_concurrent (3)")));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("card: 20261206-b-111111")
                    && l.contains("brief: docs/release.md"))
        );
        let filtered = list_lines(&state, now, Some("demo"), 10);
        assert!(!filtered.iter().any(|l| l.contains("other")));
        assert!(!filtered
            .iter()
            .any(|l| l.contains("card:") || l.contains("brief:")));
        let later = list_lines(&state, now + 7200, None, 10);
        assert!(later.iter().any(|l| l.contains("expired (awaiting sweep)")));
        assert!(!later.iter().any(|l| l.contains("above max_concurrent")));
    }

    #[test]
    fn revoke_releases_once_and_refuses_unknown_ids() {
        let dir = mv_core::test_support::private_tempdir();
        create_grant(dir.path(), "g-one", "demo");
        revoke(dir.path(), "g-one").unwrap();
        let state = grant_store::load(dir.path()).unwrap();
        assert!(state.active.is_empty());
        assert_eq!(state.history[0].released_unused, 2);
        // Repeat is a reported no-op, not an error.
        revoke(dir.path(), "g-one").unwrap();
        assert_eq!(revoke(dir.path(), "g-none").unwrap_err().code(), 3);
        assert_eq!(revoke(dir.path(), "../x").unwrap_err().code(), 3);
    }

    #[test]
    fn mint_grant_id_is_a_valid_store_identifier() {
        let id = mint_grant_id(&GrantState::default(), 1_796_515_200).unwrap();
        assert!(id.starts_with("20261206-grant-"), "{id}");
        assert!(mv_core::id::is_valid_identifier(&id));
        assert!(mv_core::id::is_valid_identifier(&mail_id(&id)));
    }

    // -- notices --------------------------------------------------------

    #[test]
    fn grant_card_readers_refuse_unreadable_history_and_withhold_notices() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let log = root.join(".multiverse").join("routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let error = resolve_open_card(&root, "20261221-b-aaaaaa").unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(
            error.to_string().contains(&log.display().to_string()),
            "{error}"
        );
        let state = mv_core::test_support::private_tempdir();
        for card in [None, Some("20261221-b-aaaaaa")] {
            let id = if card.is_some() { "g-card" } else { "g-ready" };
            let grant = create_grant_with(state.path(), id, "demo", DEFAULT_REASON, card, None);
            let notice = resolve_notice_text(&grant, &root);
            let Err(Withheld::HistoryUnreadable(error)) = &notice else {
                panic!("expected unreadable history: {notice:?}");
            };
            assert!(error.contains(&log.display().to_string()));
            let report = deliver_notices(
                state.path(),
                id,
                None,
                notice,
                |_, _| panic!("mail must be withheld"),
                |_| panic!("nudge must be withheld"),
            )
            .unwrap();
            assert!(report
                .lines(id)
                .join("\n")
                .contains("routing history unreadable"));
        }
    }

    #[test]
    fn top_ready_card_skips_linked_asked_and_done_and_orders_by_priority() {
        let dir = mv_core::test_support::private_tempdir();
        let root = dir.path();
        assert!(top_ready_card(root).unwrap().is_none());
        let add = |title: &str, priority: &str| {
            backlog::add(root, title, "demo", "", None, None, None, priority, None).unwrap()
        };
        let low = add("low", "P3");
        let linked = add("linked", "P1");
        backlog::link_task(root, &linked.item, "20260101-builder-aaaaaa", false, None).unwrap();
        let top = add("top", "P2");
        assert_eq!(top_ready_card(root).unwrap().unwrap().item, top.item);
        backlog::done(root, &top.item, "test", None).unwrap();
        assert_eq!(top_ready_card(root).unwrap().unwrap().item, low.item);
        backlog::record_uncovered_merge(
            root,
            &linked.item,
            "multiverse",
            "20260101-builder-aaaaaa",
            "20260101-builder-aaaaaa",
            "abc1234",
            None,
        )
        .unwrap();
        assert_eq!(
            top_ready_card(root).unwrap().unwrap().item,
            linked.item,
            "an annotated partial card must be eligible for the next lane"
        );
    }

    #[test]
    fn notice_text_forms_match_each_grant_mode() {
        let dir = mv_core::test_support::private_tempdir();
        let state_dir = mv_core::test_support::private_tempdir();
        let root = dir.path();

        // Populate two open cards: top_ready (P1) and specific (P3).
        let top_ready = backlog::add(
            root,
            "Top ready card",
            "demo",
            "",
            None,
            None,
            None,
            "P1",
            None,
        )
        .unwrap();
        let specific = backlog::add(
            root,
            "Specific job",
            "demo",
            "",
            None,
            None,
            None,
            "P3",
            None,
        )
        .unwrap();

        // 1. --card names that card (not the higher-priority top READY card).
        let with_card = create_grant_with(
            state_dir.path(),
            "g-card",
            "demo",
            DEFAULT_REASON,
            Some(&specific.item),
            None,
        );
        assert_eq!(
            resolve_notice_text(&with_card, root).unwrap(),
            format!(
                "You have a granted lane: dispatch {} (Specific job) --covers-card now",
                specific.item
            )
        );

        // 2. --card + --brief names both the card and brief path.
        let with_both = create_grant_with(
            state_dir.path(),
            "g-both",
            "demo",
            DEFAULT_REASON,
            Some(&specific.item),
            Some("docs/job.md"),
        );
        assert_eq!(
            resolve_notice_text(&with_both, root).unwrap(),
            format!(
                "You have a granted lane: dispatch {} (Specific job) --covers-card using brief docs/job.md now",
                specific.item
            )
        );

        // 3. --brief alone names the brief path and does NOT auto-suggest a card.
        let with_brief = create_grant_with(
            state_dir.path(),
            "g-brief",
            "demo",
            DEFAULT_REASON,
            None,
            Some("docs/custom-brief.md"),
        );
        let brief_notice = resolve_notice_text(&with_brief, root).unwrap();
        assert_eq!(
            brief_notice,
            "You have a granted lane: dispatch brief docs/custom-brief.md now"
        );
        assert!(!brief_notice.contains(&top_ready.item));

        // 4. Non-default --reason with neither card nor brief quotes the reason
        //    and does NOT auto-suggest the top READY card.
        let with_reason = create_grant_with(
            state_dir.path(),
            "g-reason",
            "demo",
            "cut the release build",
            None,
            None,
        );
        let reason_notice = resolve_notice_text(&with_reason, root).unwrap();
        assert_eq!(
            reason_notice,
            "You have a granted lane: \"cut the release build\" — dispatch now"
        );
        assert!(!reason_notice.contains(&top_ready.item));
        assert!(!reason_notice.contains("Top ready card"));

        // 5. Default (no card, no brief, default reason) suggests the top READY card.
        let default_grant = create_grant(state_dir.path(), "g-default", "demo");
        assert_eq!(
            resolve_notice_text(&default_grant, root).unwrap(),
            format!(
                "You have a granted lane: dispatch {} (Top ready card) --covers-card now",
                top_ready.item
            )
        );

        // With an empty backlog: --brief and custom --reason still produce a notice,
        // while default withholds with NoReadyCard.
        let empty = mv_core::test_support::private_tempdir();
        assert_eq!(
            resolve_notice_text(&with_brief, empty.path()).unwrap(),
            "You have a granted lane: dispatch brief docs/custom-brief.md now"
        );
        assert_eq!(
            resolve_notice_text(&with_reason, empty.path()).unwrap(),
            "You have a granted lane: \"cut the release build\" — dispatch now"
        );
        assert_eq!(
            resolve_notice_text(&default_grant, empty.path()),
            Err(Withheld::NoReadyCard)
        );

        // If a granted --card is closed before --notify runs, withhold rather than
        // misdirecting Nexus to a closed card.
        backlog::done(root, &specific.item, "done earlier", None).unwrap();
        assert_eq!(
            resolve_notice_text(&with_card, root),
            Err(Withheld::CardNotOpen {
                id: specific.item,
                state: Some("done".into()),
            })
        );
    }

    #[test]
    fn notice_text_is_exact() {
        assert_eq!(
            notice_text(&card("20261206-b-aaaaaa", "Fix the thing")),
            "You have a granted lane: dispatch 20261206-b-aaaaaa (Fix the thing) --covers-card now"
        );
    }

    #[test]
    fn no_ready_card_or_a_halt_withholds_without_claiming() {
        let dir = mv_core::test_support::private_tempdir();
        create_grant(dir.path(), "g-one", "demo");
        let never_mail = |_: &str, _: &str| -> MailOutcome { panic!("must not mail") };
        let never_nudge = |_: &str| -> NudgeOutcome { panic!("must not nudge") };
        let report = deliver_notices(
            dir.path(),
            "g-one",
            None,
            Err(Withheld::NoReadyCard),
            never_mail,
            never_nudge,
        )
        .unwrap();
        assert_eq!(report, NoticeReport::Withheld(Withheld::NoReadyCard));
        let c = card("20261206-b-aaaaaa", "t");
        let report = deliver_notices(
            dir.path(),
            "g-one",
            Some("halted".into()),
            Ok(notice_text(&c)),
            never_mail,
            never_nudge,
        )
        .unwrap();
        assert!(matches!(
            report,
            NoticeReport::Withheld(Withheld::Halted(_))
        ));
        let state = grant_store::load(dir.path()).unwrap();
        assert_eq!(
            state.active["g-one"].notice.mail.status,
            NoticeStatus::Pending
        );
        assert_eq!(
            state.active["g-one"].notice.nudge.status,
            NoticeStatus::Pending
        );
    }

    /// Falsifier for "retries duplicate mail": a second run after a
    /// delivered mail and nudge must reach neither sender, and the
    /// project's log must hold exactly one grant message.
    #[test]
    fn a_retry_never_duplicates_delivered_notices() {
        let state_dir = mv_core::test_support::private_tempdir();
        let project = mv_core::test_support::private_tempdir();
        create_grant(state_dir.path(), "g-one", "demo");
        let c = card("20261206-b-aaaaaa", "Fix it");
        let mails = Cell::new(0);
        let nudges = Cell::new(0);
        for _ in 0..2 {
            deliver_notices(
                state_dir.path(),
                "g-one",
                None,
                Ok(notice_text(&c)),
                |id, text| {
                    mails.set(mails.get() + 1);
                    send_mail("demo", project.path(), id, text)
                },
                |_| {
                    nudges.set(nudges.get() + 1);
                    NudgeOutcome::Delivered("demo-nexu-ca".into())
                },
            )
            .unwrap();
        }
        assert_eq!(mails.get(), 1);
        assert_eq!(nudges.get(), 1);
        let log = ProjectLog::open("demo".to_string(), project.path());
        let first = activity::find_message(&log, 1)
            .unwrap()
            .expect("one message");
        assert!(activity::find_message(&log, 2).unwrap().is_none());
        assert_eq!(first.from_project, activity::HUB_PROJECT_NAME);
        assert_eq!(first.body, notice_text(&c));
    }

    #[test]
    fn a_known_failure_gets_exactly_one_retry_and_unconfirmed_gets_none() {
        let dir = mv_core::test_support::private_tempdir();
        create_grant(dir.path(), "g-one", "demo");
        let c = card("20261206-b-aaaaaa", "t");
        let mails = Cell::new(0);
        let nudges = Cell::new(0);
        for _ in 0..3 {
            deliver_notices(
                dir.path(),
                "g-one",
                None,
                Ok(notice_text(&c)),
                |_, _| {
                    mails.set(mails.get() + 1);
                    MailOutcome::Failed("disk full".into())
                },
                |_| {
                    nudges.set(nudges.get() + 1);
                    NudgeOutcome::Unconfirmed("timed out".into())
                },
            )
            .unwrap();
        }
        assert_eq!(mails.get(), 2, "one attempt plus one retry");
        assert_eq!(nudges.get(), 1, "a possibly-landed nudge is never retyped");
        let state = grant_store::load(dir.path()).unwrap();
        assert_eq!(
            state.active["g-one"].notice.nudge.status,
            NoticeStatus::InFlight
        );
    }

    // -- Nexus pane safety ----------------------------------------------

    /// Answers `agent read` with `pane` and panics on any `agent prompt`,
    /// `send-keys`, or other typing call.
    struct ReadOnlyPane {
        pane: &'static str,
        reads: usize,
    }

    impl Herdr for ReadOnlyPane {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("agent", "read") | ("pane", "read") => {
                    self.reads += 1;
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: self.pane.into(),
                        stderr: String::new(),
                        payload: None,
                        protocol_error: None,
                    })
                }
                other => panic!("typed into a protected pane: {other:?}"),
            }
        }
    }

    fn live(state: AgentState) -> LiveAgent {
        LiveAgent {
            pane_id: "w1:p1".into(),
            state,
            state_change_seq: 1,
        }
    }

    fn zero_timing() -> Timing {
        Timing {
            readiness: Duration::ZERO,
            prompt: Duration::ZERO,
            poll: Duration::ZERO,
        }
    }

    /// Falsifier for "`grant` can type into a protected pane".
    #[test]
    fn dialog_menu_and_blocked_panes_are_never_typed_into() {
        for pane in [
            "Trust this folder?\n› 1. Trust and continue\n2. Cancel\n",
            "earlier scrollback\n\n? Pick one\n> option a\n  option b\n\n\
             Enter to select · Esc to cancel",
            include_str!(
                "../../../../tests/fixtures/sandbox-dialog/codex-directory-trust-prompt.txt"
            ),
        ] {
            let mut herdr = ReadOnlyPane { pane, reads: 0 };
            let outcome = nudge_nexus(
                &mut herdr,
                "demo-nexu-ca",
                &live(AgentState::Idle),
                "claude",
                "You have a granted lane: dispatch x (t) --covers-card now",
                &zero_timing(),
            );
            assert!(matches!(outcome, NudgeOutcome::NotTyped(_)), "{outcome:?}");
            assert_eq!(herdr.reads, 1);
        }
        let mut herdr = ReadOnlyPane {
            pane: "❯ ",
            reads: 0,
        };
        let outcome = nudge_nexus(
            &mut herdr,
            "demo-nexu-ca",
            &live(AgentState::Blocked),
            "claude",
            "text",
            &zero_timing(),
        );
        assert!(matches!(outcome, NudgeOutcome::NotTyped(_)), "{outcome:?}");
        assert_eq!(herdr.reads, 0, "a blocked agent is refused before any read");
    }

    /// Card `20261229-b-39a0c4`: a half-typed line, or a box nobody can
    /// recognise, gets no notice while the Nexus works or sits idle.
    #[test]
    fn a_half_typed_line_is_never_typed_behind() {
        for (pane, reason) in [
            ("────\n❯ half a line\n────\n", input_line::TYPING),
            ("────\n❯ a\n────\n", input_line::TYPING),
            ("no input box here", input_line::UNREADABLE),
        ] {
            for state in [AgentState::Working, AgentState::Idle] {
                let mut herdr = ReadOnlyPane { pane, reads: 0 };
                let outcome = nudge_nexus(
                    &mut herdr,
                    "demo-nexu-ca",
                    &live(state),
                    "claude",
                    "text",
                    &zero_timing(),
                );
                assert_eq!(outcome, NudgeOutcome::Held(reason.into()), "{state}");
            }
        }
    }

    /// A held notice is not an attempt: it still goes out later, with its
    /// one retry intact.
    #[test]
    fn a_held_nudge_uses_up_no_attempt() {
        let dir = mv_core::test_support::private_tempdir();
        create_grant(dir.path(), "g-one", "demo");
        let c = card("20261206-b-aaaaaa", "t");
        let pass = |outcome: NudgeOutcome| {
            let report = deliver_notices(
                dir.path(),
                "g-one",
                None,
                Ok(notice_text(&c)),
                |_, _| MailOutcome::Sent,
                |_| outcome,
            )
            .unwrap();
            let NoticeReport::Sent { nudge, .. } = report else {
                panic!("the notice was withheld");
            };
            nudge
        };
        let nudge_state = || {
            let state = grant_store::load(dir.path()).unwrap();
            state.active["g-one"].notice.nudge.clone()
        };
        for _ in 0..3 {
            let held = NudgeOutcome::Held(input_line::TYPING.into());
            assert!(matches!(
                pass(held),
                ChannelReport::Nudge(NudgeOutcome::Held(_))
            ));
            assert_eq!(nudge_state().status, NoticeStatus::Pending);
            assert_eq!(nudge_state().attempts, 0);
        }
        pass(NudgeOutcome::NotTyped("no pane".into()));
        pass(NudgeOutcome::Held(input_line::TYPING.into()));
        assert_eq!(nudge_state().status, NoticeStatus::Failed);
        assert_eq!(nudge_state().attempts, 1);
        pass(NudgeOutcome::Delivered("demo-nexu-ca".into()));
        assert_eq!(nudge_state().status, NoticeStatus::Delivered);
    }

    #[test]
    fn a_working_nexus_is_prompted_once_and_reported_unverifiable() {
        struct Counting(usize);
        impl Herdr for Counting {
            fn call(
                &mut self,
                command: &HerdrCommand,
                _timeout: Duration,
            ) -> Result<CommandResult, RunnerError> {
                let read = command.argv[1..3] == ["pane", "read"];
                assert!(read || command.argv[1..3] == ["agent", "prompt"]);
                self.0 += usize::from(!read);
                Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: if read { "❯ \n".into() } else { String::new() },
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                })
            }
        }
        let mut herdr = Counting(0);
        let outcome = nudge_nexus(
            &mut herdr,
            "demo-nexu-ca",
            &live(AgentState::Working),
            "claude",
            "text",
            &zero_timing(),
        );
        assert_eq!(outcome, NudgeOutcome::Unverifiable("demo-nexu-ca".into()));
        assert_eq!(herdr.0, 1);
    }
}
