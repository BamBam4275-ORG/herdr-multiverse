//! Load and validate `config.toml`, honoring `MULTIVERSE_CONFIG` and
//! the config state directory.
//!
//! Scope note: this module implements the schema and cross-cutting
//! checks described in `.multiverse/input/spec-config.md` §B/§C as
//! fully as this lane's budget allowed. It does not implement fleet
//! halt read/write (`FleetHalt`, `write_fleet_halt`/`clear_fleet_halt`)
//! — not named in this task's brief, and arguably a `mv-state`
//! concern since every other fleet-state writer lives there — or the
//! `review_risk_paths` glob-to-regex translator (a review-time
//! concern for whichever crate ends up dispatching Critic, not a
//! load-time validation). Both are called out again in this task's
//! `result.md`.
//!
//! Cutover-parity fixes (task `20261102-fixer-2bc5ba`, from
//! `.multiverse/input/critic-config.md`): per-role `on_exhausted`
//! defaults, a non-empty `review_risk_paths` default, a project's
//! local `.multiverse/roster.toml` merged in at load, a missing (not
//! yet cloned) project path accepted rather than refused, `~`
//! expansion and `abspath` on `MULTIVERSE_CONFIG`/
//! `MULTIVERSE_STATE_DIR`, and three of finding 10's strictness
//! mismatches (empty global chains, empty model strings, a stricter
//! `unavailable_until` parse) brought in line with Python. See this
//! task's `result.md` for the full map.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use toml::Value;

use crate::error::ConfigError;
use crate::placeholder::MaybePlaceholder;
use crate::roles::Role;
use crate::roster::{BlockedRoster, ProjectRoster};

type Table = toml::value::Table;

// ---------------------------------------------------------------------
// Path resolution and the state-dir rule (spec-config.md §C)
// ---------------------------------------------------------------------

/// `~/.config/multiverse/config.toml`, under the given home directory.
///
/// Takes `home` explicitly rather than reading `$HOME` itself so the
/// precedence/canonicalization logic in this module is unit-testable
/// without mutating process-global environment state (`std::env::set_var`
/// is a data race across `cargo test`'s parallel threads). See
/// [`default_config_path_from_env`] for the real-environment wrapper.
pub fn default_config_path(home: &Path) -> PathBuf {
    home.join(".config").join("multiverse").join("config.toml")
}

/// Precedence for which config path to use: an explicit override (the
/// CLI's `--config`) beats `MULTIVERSE_CONFIG`, which beats the
/// default path (`config.py:2829-2835`), with `~`/`~/...` expanded
/// against `home` in every case — Python applies `.expanduser()`
/// unconditionally to whichever of the three it picked
/// (`config.py:2829-2835`), not only to the override.
///
/// Pure: the caller has already read `--config` and `MULTIVERSE_CONFIG`
/// (or passed `None` for either); this function only decides the
/// precedence between values it is handed.
pub fn config_path(
    cli_override: Option<&Path>,
    env_multiverse_config: Option<&Path>,
    home: &Path,
) -> PathBuf {
    let chosen = cli_override
        .or(env_multiverse_config)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_config_path(home));
    expand_user(&chosen, home)
}

/// Python's `Path.expanduser()` (`config.py:2834`, `2846`, `2849`): a
/// bare `~` or a `~/...` prefix becomes `home`. `~other-user/...` is
/// deliberately not supported — no caller here needs someone else's
/// home directory, and resolving one would mean consulting the system
/// user database for what is otherwise pure string handling over a
/// config value.
fn expand_user(path: &Path, home: &Path) -> PathBuf {
    match path.to_str() {
        Some("~") => home.to_path_buf(),
        Some(s) => {
            let rest = s.strip_prefix("~/");
            #[cfg(windows)]
            let rest = rest.or_else(|| s.strip_prefix("~\\"));
            match rest {
                Some(rest) => home.join(rest),
                None => path.to_path_buf(),
            }
        }
        None => path.to_path_buf(),
    }
}

/// `path`, made absolute against `cwd` and lexically normalized —
/// deliberately **not** symlink-resolved (`config.py:2838-2846`,
/// contrasted in spec-config.md §C with `resolve_project_path`, which
/// does follow symlinks). A symlinked config path and its target are
/// different inputs to this function on purpose: [`config_state_dir`]
/// is what reconciles them back into one state directory, not this.
pub fn resolve_config_path(path: &Path, cwd: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    normalize_lexically(&absolute)
}

/// Collapse `.`/`..` components without touching the filesystem (no
/// symlink resolution) — the Rust equivalent of `os.path.abspath`'s
/// normalization step, not `Path::canonicalize`.
fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Four cases: the output so far ends in a real component
                // to cancel against (pop it); it's already at the root
                // (`/..` stays `/`, so drop the `..` silently); it's
                // empty, or it already ends in a kept `..` (nothing to
                // cancel against either way, so keep this `..` literally
                // too — e.g. a relative path that climbs above its own
                // start, where `..` components stack: `../..`, not `..`).
                match out.components().next_back() {
                    Some(Component::RootDir) => {}
                    Some(Component::ParentDir) | None => {
                        out.push(Component::ParentDir.as_os_str());
                    }
                    Some(_) => {
                        out.pop();
                    }
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The canonical fleet state directory for `configured` (an
/// already-[resolved][resolve_config_path] config path), honoring the
/// `a1ced2c` alias rule: a config path that is the *same file* as the
/// canonical default (reached via a symlink, `MULTIVERSE_CONFIG`, or
/// directly) shares the default's state directory, never the alias's
/// own parent — otherwise the same fleet's state silently splits
/// across the two routes (spec-config.md §C, §L.1).
///
/// `default` is `resolve_config_path` applied to the bare default path
/// — i.e. computed the same way `configured` was, so a device/inode
/// comparison between them is meaningful. `state_dir_override` is
/// `MULTIVERSE_STATE_DIR`, which wins outright over this entire rule.
///
/// Pure: takes already-resolved paths and the override value, so the
/// alias/no-alias/override/missing-file branches are all unit-testable
/// against real temporary files and symlinks without touching process
/// environment. On Windows, missing files fall through but other identity
/// errors panic rather than silently splitting fleet state; the infallible
/// signature remains compatible with existing callers.
/// See [`config_state_dir_from_env`] for the wrapper that
/// reads `MULTIVERSE_STATE_DIR`.
pub fn config_state_dir(
    configured: &Path,
    default: &Path,
    state_dir_override: Option<&Path>,
) -> PathBuf {
    if let Some(dir) = state_dir_override {
        return dir.to_path_buf();
    }
    #[cfg(unix)]
    let shares_the_default = same_file(configured, default).unwrap_or(false);
    #[cfg(windows)]
    let shares_the_default = match same_file(configured, default) {
        Ok(same) => same,
        // An absent default/config is normal before first configuration.
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => panic!("cannot compare config file identities: {error}"),
    };
    let parent_of = if shares_the_default {
        default
    } else {
        configured
    };
    parent_of
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| parent_of.to_path_buf())
}

/// Device+inode equality — the same test Python's `Path.samefile` makes,
/// and what actually detects "reached the same file via a symlink".
/// `Err` (most commonly: one side does not exist) is treated by the
/// caller as "not the same file", matching `config_state_dir`'s
/// `OSError` fallthrough (`config.py:2849-2862` step 4).
#[cfg(unix)]
fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let ma = fs::metadata(a)?;
    let mb = fs::metadata(b)?;
    Ok(ma.dev() == mb.dev() && ma.ino() == mb.ino())
}

/// Windows compares volume and 128-bit file ids while both handles remain
/// open. Following the operator's aliases here is deliberate. Query failures
/// propagate; there is no spelling-based fallback.
#[cfg(windows)]
fn same_file(a: &Path, b: &Path) -> io::Result<bool> {
    let a = fs::File::open(a)?;
    let b = fs::File::open(b)?;
    Ok(mv_core::secure_open::file_identity(&a)? == mv_core::secure_open::file_identity(&b)?)
}

fn usable_home(home: &Path) -> bool {
    #[cfg(unix)]
    {
        !home.as_os_str().is_empty()
    }
    #[cfg(windows)]
    {
        home.is_absolute()
    }
}

/// `$HOME` if set to a usable value (absolute on Windows, non-empty on Unix),
/// else the home directory recorded
/// in the OS user-database entry for the running process's uid — the
/// same fallback Python's `Path.home()` takes via `pwd.getpwuid`, so a
/// caller that reaches this instead of a bare `$HOME` read behaves the
/// same whether `$HOME` is set or not. `None` only when neither source
/// resolves (no `$HOME` and no passwd/user-database entry).
///
/// The one home-resolution primitive every crate should call: an
/// `unsafe`-free wrapper over [`dirs::home_dir`], which does the passwd
/// lookup itself (via `dirs-sys`/`libc`) so this crate's own
/// `unsafe_code = "forbid"` lint never has to see the FFI call. A
/// caller that uses the result to build deny-list or allow-list rules
/// (card `20261106-reviewer-abf805`'s finding) must treat `None` as a
/// refusal, not silently fall back to a root-anchored path — see
/// [`home_dir_from_env`] for the one fallback that may still do that.
pub fn resolve_home_dir() -> Option<PathBuf> {
    match std::env::var_os("HOME") {
        Some(home) if usable_home(Path::new(&home)) => Some(PathBuf::from(home)),
        _ => dirs::home_dir(),
    }
}

/// [`resolve_home_dir`], falling back to `/` when neither `$HOME` nor
/// the passwd entry resolves. Only for callers that use `home` for a
/// best-effort path (a default config/project location, a cache
/// override) rather than a security boundary — see
/// [`resolve_home_dir`]'s own doc for the callers that must not use
/// this fallback. On Windows this is reachable only when `HOME` is unusable
/// and the OS profile lookup also fails. `/` is then current-drive rooted:
/// default config, plugin and `home` paths refer to that drive's root, not a
/// user profile. Security-boundary callers must use `resolve_home_dir` instead.
pub fn home_dir_from_env() -> PathBuf {
    resolve_home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// `default_config_path`, reading `$HOME` from the real process
/// environment.
pub fn default_config_path_from_env() -> PathBuf {
    default_config_path(&home_dir_from_env())
}

/// The exact value `.cargo/config.toml` force-sets `MULTIVERSE_CONFIG` to
/// for every `cargo build`/`test`/`run` (card `20261110-b-590e00`, the
/// same mechanism as `20261103-b-1da16f`'s `HERDR_BIN_PATH` clearing). A
/// worker pane's shell now exports the live `MULTIVERSE_CONFIG` into
/// every process it spawns (merged `0f90860`), so a test that forgot an
/// env guard would otherwise silently resolve against the real fleet's
/// config. Cargo's own `[env]` table can force a value but, unlike a
/// shell `unset`, can never clear one — so instead of a separate forbid
/// *flag*, the forced value itself is the refusal signal: a literal no
/// real install would ever choose, checked for exact equality in
/// [`resolve_config_path_from_env`] below. This string must stay
/// byte-identical to the one in `.cargo/config.toml`.
pub const FORBIDDEN_LIVE_CONFIG_SENTINEL: &str = "/MV_TEST_FORBID_REAL_CONFIG";

/// [`FORBIDDEN_LIVE_CONFIG_SENTINEL`], for `MULTIVERSE_STATE_DIR` and
/// [`config_state_dir_from_env`] below.
pub const FORBIDDEN_LIVE_STATE_DIR_SENTINEL: &str = "/MV_TEST_FORBID_REAL_STATE_DIR";

/// `config_path` + `resolve_config_path`, reading `--config` (if any),
/// `$MULTIVERSE_CONFIG`, `$HOME`, and the real current directory. The
/// one entry point in this module mv-cli should call for an ordinary
/// run; everything else here stays pure and takes its inputs
/// explicitly so it can be unit-tested without mutating process state.
///
/// Refuses outright when `cli_override` is absent and `$MULTIVERSE_CONFIG`
/// is exactly [`FORBIDDEN_LIVE_CONFIG_SENTINEL`] (see its doc) — a test
/// that forgot to point this at an isolated temp config fails loudly
/// here instead of silently resolving the real fleet's config path. A
/// present `cli_override` always wins over `$MULTIVERSE_CONFIG` anyway
/// (see `config_path`), so the forced sentinel is never actually used in
/// that case and is not worth refusing.
/// With neither override, refuses legacy fallback when the default Herdr
/// plugin config directory also exists, naming both paths for the caller.
pub fn resolve_config_path_from_env(cli_override: Option<&Path>) -> io::Result<PathBuf> {
    let home = home_dir_from_env();
    let env = std::env::var_os("MULTIVERSE_CONFIG").map(PathBuf::from);
    if cli_override.is_none() && env.as_deref() == Some(Path::new(FORBIDDEN_LIVE_CONFIG_SENTINEL)) {
        return Err(io::Error::other(forbidden_live_env_message(
            "MULTIVERSE_CONFIG",
        )));
    }
    if cli_override.is_none() && env.is_none() {
        check_default_config_fallback(&home)?;
    }
    let chosen = config_path(cli_override, env.as_deref(), &home);
    let cwd = std::env::current_dir()?;
    Ok(resolve_config_path(&chosen, &cwd))
}

/// The config directory Herdr gives this plugin by default, as printed by
/// `herdr plugin config-dir multiverse`.
fn default_plugin_config_dir(home: &Path) -> PathBuf {
    mv_core::path::join(home, ".config/herdr/plugins/config/multiverse")
}

/// The config file and the state directory alerts use, which belong together:
/// see [`alert_paths_from_env`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlertPaths {
    /// The topic and token are beside this `config.toml`. It may not exist.
    pub config: PathBuf,
    /// Where the queue and the send log are. It may not exist.
    pub state_dir: PathBuf,
}

/// Where a phone alert belongs once the default plugin config directory
/// exists, for a caller that must not lose an alert over that question
/// (`notify`, cards `20261229-b-c7d521` and `20261229-b-65bafd`).
/// [`resolve_config_path_from_env`] refuses to choose between that directory
/// and an old default config file; this does choose.
///
/// The plugin's folders win: Herdr runs the fleet from them, so its sweep tick
/// is the one that empties the queue there. They lose only while they have no
/// `config.toml` and the old folder does, since the plugin cannot run a fleet
/// yet then.
///
/// `None`, leaving the choice to [`resolve_config_path_from_env`], when there
/// is a `cli_override` or `$MULTIVERSE_CONFIG`, or no plugin config directory.
/// `$MULTIVERSE_STATE_DIR` still wins for the state directory.
pub fn alert_paths_from_env(cli_override: Option<&Path>) -> Option<AlertPaths> {
    if cli_override.is_some() || std::env::var_os("MULTIVERSE_CONFIG").is_some() {
        return None;
    }
    let mut paths = alert_paths(&home_dir_from_env())?;
    if std::env::var_os("MULTIVERSE_STATE_DIR").is_some() {
        paths.state_dir = config_state_dir_from_env(&paths.config);
    }
    Some(paths)
}

fn alert_paths(home: &Path) -> Option<AlertPaths> {
    let plugin_dir = default_plugin_config_dir(home);
    if !plugin_dir.is_dir() {
        return None;
    }
    let plugin = plugin_dir.join("config.toml");
    let old = default_config_path(home);
    if old.is_file() && !plugin.is_file() {
        let state_dir = config_state_dir(&old, &old, None);
        return Some(AlertPaths {
            config: old,
            state_dir,
        });
    }
    Some(AlertPaths {
        config: plugin,
        state_dir: mv_core::path::join(home, ".local/state/herdr/plugins/multiverse"),
    })
}

fn check_default_config_fallback(home: &Path) -> io::Result<()> {
    let legacy = default_config_path(home);
    let plugin_dir = default_plugin_config_dir(home);
    if legacy.is_file() && plugin_dir.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing legacy config fallback to {}: Herdr plugin config directory {} \
                 also exists; pass --config <path> or set MULTIVERSE_CONFIG explicitly",
                legacy.display(),
                plugin_dir.display(),
            ),
        ));
    }
    Ok(())
}

/// `config_state_dir`, reading `$MULTIVERSE_STATE_DIR` from the real
/// process environment. `configured` must already be resolved (see
/// [`resolve_config_path_from_env`]).
///
/// `MULTIVERSE_STATE_DIR`, like `MULTIVERSE_CONFIG`, gets `~` expanded
/// and is made absolute against the current directory before
/// [`config_state_dir`] sees it (`config.py:2849`: `expanduser()` then
/// `os.path.abspath`) — a relative or `~`-prefixed override must not be
/// taken as relative to wherever the fleet state directory happens to
/// end up being read from next.
///
/// Panics when `$MULTIVERSE_STATE_DIR` is exactly
/// [`FORBIDDEN_LIVE_STATE_DIR_SENTINEL`] — this function has no
/// `cli_override`-style escape hatch (an override always "wins outright",
/// see [`config_state_dir`]), so unlike its `MULTIVERSE_CONFIG` sibling
/// above there is no call shape that can safely let the forced sentinel
/// through. A `panic!` is the only loud failure available without
/// widening this function's return type past `PathBuf`, which every
/// existing `mv-cli` call site already depends on.
pub fn config_state_dir_from_env(configured: &Path) -> PathBuf {
    let home = home_dir_from_env();
    let default = resolve_config_path(&default_config_path(&home), &home);
    let raw = std::env::var_os("MULTIVERSE_STATE_DIR");
    if raw.as_deref() == Some(std::ffi::OsStr::new(FORBIDDEN_LIVE_STATE_DIR_SENTINEL)) {
        panic!("{}", forbidden_live_env_message("MULTIVERSE_STATE_DIR"));
    }
    let over = raw.map(PathBuf::from).map(|p| {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        resolve_config_path(&expand_user(&p, &home), &cwd)
    });
    config_state_dir(configured, &default, over.as_deref())
}

/// The message both refusals above share, naming `var_name`
/// (`MULTIVERSE_CONFIG` or `MULTIVERSE_STATE_DIR`) and what to do about
/// it.
fn forbidden_live_env_message(var_name: &str) -> String {
    format!(
        "{var_name} is still the `.cargo/config.toml`-forced sentinel (card \
         20261110-b-590e00) — this process read it without first overriding it to an \
         isolated temp directory. cargo's [env] table can force a value but never unset \
         one, so the forced sentinel stands in for the live value a worker pane's shell \
         exports and doubles as a refusal: set {var_name} explicitly (e.g. an env guard, \
         or `--config`) before loading config in a test, rather than falling through to \
         the real fleet's config/state."
    )
}

/// The literal project name reserved for the home hub (backlog
/// `20261108-b-81cb2b`). Must stay equal to `mv_state::activity::
/// HUB_PROJECT_NAME` — duplicated here, not imported, because `mv-config`
/// sits below `mv-state` in this workspace's one-way dependency order.
const HUB_PROJECT_NAME: &str = "multiverse";

/// Where `[projects.multiverse]`'s `path` defaults to when the table
/// omits it: a fixed subdirectory of the fleet state directory, so the
/// hub always has a real repository to seed a Nexus into without the
/// user cloning or naming one (decided change 1, `20261108-b-81cb2b`).
/// `start` creates this directory; a missing one still loads, like any
/// other project's not-yet-cloned path (`a_project_path_that_does_not_exist_yet_is_accepted`).
pub fn default_home_path(state_dir: &Path) -> PathBuf {
    state_dir.join("home")
}

// ---------------------------------------------------------------------
// TOML value helpers — the shared "must be a {type}" validators
// (regression `f801276`: one message template, not ad hoc per field).
// ---------------------------------------------------------------------

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::String(_) => "string",
        Value::Integer(_) => "integer",
        Value::Float(_) => "float",
        Value::Boolean(_) => "boolean",
        Value::Datetime(_) => "datetime",
        Value::Array(_) => "array",
        Value::Table(_) => "table",
    }
}

fn bad_type(scope: &str, key: &str, expected: &str, got: &Value) -> ConfigError {
    ConfigError::new(format!(
        "{scope}: {key:?} must be a {expected}, got {value:?} ({actual})",
        value = got,
        actual = type_name(got)
    ))
}

fn optional_str(table: &Table, scope: &str, key: &str) -> Result<Option<String>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(other) => Err(bad_type(scope, key, "string", other)),
    }
}

fn require_str(table: &Table, scope: &str, key: &str) -> Result<String, ConfigError> {
    optional_str(table, scope, key)?
        .ok_or_else(|| ConfigError::new(format!("{scope}: {key:?} is required")))
}

fn optional_bool(table: &Table, scope: &str, key: &str) -> Result<Option<bool>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::Boolean(b)) => Ok(Some(*b)),
        Some(other) => Err(bad_type(scope, key, "boolean", other)),
    }
}

fn bool_with_default(
    table: &Table,
    scope: &str,
    key: &str,
    default: bool,
) -> Result<bool, ConfigError> {
    Ok(optional_bool(table, scope, key)?.unwrap_or(default))
}

/// A bounded, optional non-negative integer: `None` if absent, `Err`
/// if present but not an integer or below `min`.
fn optional_u32(
    table: &Table,
    scope: &str,
    key: &str,
    min: u32,
) -> Result<Option<u32>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::Integer(i)) => {
            if *i < 0 || *i < i64::from(min) {
                Err(ConfigError::new(format!(
                    "{scope}: {key:?} must be an integer >= {min}, got {i}"
                )))
            } else if *i > i64::from(u32::MAX) {
                Err(ConfigError::new(format!(
                    "{scope}: {key:?} must be an integer <= {}, got {i}",
                    u32::MAX
                )))
            } else {
                Ok(Some(*i as u32))
            }
        }
        Some(other) => Err(bad_type(scope, key, "integer", other)),
    }
}

fn u32_with_default(
    table: &Table,
    scope: &str,
    key: &str,
    min: u32,
    default: u32,
) -> Result<u32, ConfigError> {
    Ok(optional_u32(table, scope, key, min)?.unwrap_or(default))
}

fn optional_str_list(
    table: &Table,
    scope: &str,
    key: &str,
) -> Result<Option<Vec<String>>, ConfigError> {
    match table.get(key) {
        None => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => out.push(s.clone()),
                    other => {
                        return Err(ConfigError::new(format!(
                            "{scope}: {key:?} must be a list of strings, got {other:?} in it"
                        )))
                    }
                }
            }
            Ok(Some(out))
        }
        Some(other) => Err(bad_type(scope, key, "array of strings", other)),
    }
}

fn require_table<'a>(value: &'a Value, scope: &str) -> Result<&'a Table, ConfigError> {
    value
        .as_table()
        .ok_or_else(|| ConfigError::new(format!("{scope} must be a table, got {value:?}")))
}

/// `edit_distance(a, b) <= 2`-style fuzzy match used for the
/// unknown-key "did you mean" suggestion (regression `f288e9b`).
fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    // Single-row space-optimized edit-distance DP: `row[j]` holds the
    // distance between `a[..i]` and `b[..j]` for the row currently being
    // computed. `prev` carries the previous row's `row[j-1]` (the
    // diagonal/substitution cost) forward before `row[j-1]` itself gets
    // overwritten with this row's value, since the loop below updates
    // `row` in place rather than keeping two full rows.
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut prev = row[0];
        row[0] = i;
        for j in 1..=b.len() {
            let cur = row[j];
            row[j] = if a[i - 1] == b[j - 1] {
                prev
            } else {
                1 + prev.min(row[j]).min(row[j - 1])
            };
            prev = cur;
        }
    }
    row[b.len()]
}

/// Warn (never refuse) about any key in `table` that is not in `known`,
/// with a "did you mean" suggestion when a known key is close enough.
/// Mirrors `_unknown_key_warnings` (regression `f288e9b`): a misspelled
/// top-level/account/project/role/board/review-policy key still loads.
fn warn_unknown_keys(table: &Table, scope: &str, known: &[&str], warnings: &mut Vec<String>) {
    for key in table.keys() {
        if known.contains(&key.as_str()) {
            continue;
        }
        let suggestion = known
            .iter()
            .map(|k| (*k, levenshtein(key, k)))
            .min_by_key(|(_, dist)| *dist)
            .filter(|(_, dist)| *dist <= 2)
            .map(|(k, _)| k);
        let message = match suggestion {
            Some(s) => format!("{scope}: unknown key {key:?} (did you mean {s:?}?)"),
            None => format!("{scope}: unknown key {key:?}"),
        };
        warnings.push(message);
    }
}

/// Reject a value outside `accepted`, naming the key, the bad value, and
/// the accepted set — with a "did you mean" suggestion (reusing
/// [`levenshtein`]) when a typo or mis-cased value is close to one of them
/// (Scout `e9af11` items 3, 4). Downstream code compares `write_scope` and
/// account `kind` with exact-string equality, so an unvalidated typo or
/// case mismatch silently took the wrong branch instead of erroring; this
/// never normalizes the value itself — `"Claude"` is refused, not quietly
/// rewritten to `"claude"`.
fn require_one_of(
    scope: &str,
    key: &str,
    value: &str,
    accepted: &[&str],
) -> Result<(), ConfigError> {
    if accepted.contains(&value) {
        return Ok(());
    }
    let suggestion = accepted
        .iter()
        .map(|k| (*k, levenshtein(value, k)))
        .min_by_key(|(_, dist)| *dist)
        .filter(|(_, dist)| *dist <= 2)
        .map(|(k, _)| k);
    let hint = match suggestion {
        Some(s) => format!(" (did you mean {s:?}?)"),
        None => String::new(),
    };
    Err(ConfigError::new(format!(
        "{scope}: {key} must be one of {list}; got {value:?}{hint}",
        list = accepted.join(", "),
    )))
}

/// Warn (never refuse) about an `effort`/`review_effort` value outside
/// [`KNOWN_EFFORT_LEVELS`] — same shape as [`warn_unknown_keys`],
/// including the "did you mean" suggestion (reusing [`levenshtein`]): the
/// config still loads and `argv.rs::effort_args` still forwards the value
/// verbatim, since the vendor CLI, not this list, is the authority on
/// what it accepts. `kinds` names the `[roles.<key>.models]` vendor
/// kind(s) that would receive this value, when known; `review_policy`
/// has no `models` table of its own, so its caller passes an empty slice
/// and the warning omits that clause rather than guessing a kind.
fn warn_unrecognized_effort(
    scope: &str,
    key: &str,
    value: &str,
    kinds: &[&str],
    warnings: &mut Vec<String>,
) {
    if KNOWN_EFFORT_LEVELS.contains(&value) {
        return;
    }
    let suggestion = KNOWN_EFFORT_LEVELS
        .iter()
        .map(|k| (*k, levenshtein(value, k)))
        .min_by_key(|(_, dist)| *dist)
        .filter(|(_, dist)| *dist <= 2)
        .map(|(k, _)| k);
    let hint = match suggestion {
        Some(s) => format!(" (did you mean {s:?}?)"),
        None => String::new(),
    };
    let kind_note = if kinds.is_empty() {
        String::new()
    } else {
        format!(" for kind(s) {}", kinds.join(", "))
    };
    warnings.push(format!(
        "{scope}: {key} {value:?} is not one of the values multiverse has seen accepted \
         ({list}){kind_note}{hint}; the vendor CLI is the authority, so the value is still \
         passed through",
        list = KNOWN_EFFORT_LEVELS.join(", "),
    ));
}

// ---------------------------------------------------------------------
// Schema
// ---------------------------------------------------------------------

/// `[accounts.<name>]` (spec-config.md §B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub kind: String,
    pub config_dir_var: String,
    pub config_dir: MaybePlaceholder,
    pub pool: String,
    pub vendor: String,
    pub command: String,
    pub short: String,
    pub model: Option<String>,
    pub health_url: String,
    pub startup_grace_seconds: Option<u32>,
    pub interactive: bool,
    pub available: bool,
    pub unavailable_reason: Option<String>,
    pub unavailable_until: Option<String>,
    pub usage_warn_sessions_per_day: u32,
    pub max_brief_chars: Option<u32>,
    pub roles_allowed: Option<Vec<Role>>,
    pub max_runtime_minutes: Option<u32>,
    pub awaiting_lease_minutes_override: Option<u32>,
    /// How many Nexus panes this seat hosts, counted separately from
    /// `max_agents`/the seat's open-agent cap — card `20261115-b-65fe80`:
    /// worker capacity and Nexus capacity are now reported and checked
    /// independently, so a seat's Nexus pane never eats a worker slot.
    /// `0` (the default) means this seat hosts no Nexus pane.
    pub nexus_slots: u32,
    /// Optional absolute path to a seat-usage JSON file (e.g. Home's
    /// `grok.json`). When unset, falls back to the vendor's environment
    /// override and default path under `<fleet state dir>/home/.multiverse/seat-usage/`.
    pub usage_file: Option<String>,
    /// Explicit provider override; absence retains the builtin vendor reader.
    pub usage: Option<UsageProvider>,
}

/// A usage source. HTTP configuration is accepted ahead of its fetch implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageKind {
    File,
    Command,
    HttpJson,
}

/// Scale of a mapped percentage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageScale {
    Unit,
    Percent,
}

/// Aggregate in the source metric's direction, before converting used to left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageAggregate {
    Max,
    Min,
}

/// RFC 6901 pointers, relative to each row when `rows` is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageMap {
    pub pct_used: Option<String>,
    pub pct_left: Option<String>,
    pub scale: UsageScale,
    pub resets_at: Option<String>,
    /// Pointer to a positive integer duration in minutes.
    pub window: Option<String>,
    pub rows: Option<String>,
    pub aggregate: UsageAggregate,
}

/// `[accounts.<name>.usage]`. Auth fields hold references only, never credentials.
/// `argv` is executed directly, with no shell interpretation. Defaults are a
/// 5-second timeout and a 300-second refresh interval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageProvider {
    pub kind: UsageKind,
    pub path: Option<String>,
    pub argv: Vec<String>,
    pub url: Option<String>,
    pub auth_env: Option<String>,
    pub auth_file: Option<String>,
    pub timeout_ms: u32,
    pub min_interval_s: u32,
    pub map: UsageMap,
}

fn valid_json_pointer(pointer: &str) -> bool {
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return false;
    }
    let mut chars = pointer.chars();
    while let Some(ch) = chars.next() {
        if ch == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return false;
        }
    }
    true
}

fn usage_pointer(table: &Table, scope: &str, key: &str) -> Result<Option<String>, ConfigError> {
    let pointer = optional_str(table, scope, key)?;
    if pointer.as_deref().is_some_and(|p| !valid_json_pointer(p)) {
        return Err(ConfigError::new("invalid JSON pointer"));
    }
    Ok(pointer)
}

fn valid_usage_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) || url.contains(['@', '#', '\\']) {
        return false;
    }
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    let (host_valid, port) = if let Some(ipv6) = authority.strip_prefix('[') {
        let Some((host, suffix)) = ipv6.split_once(']') else {
            return false;
        };
        (host.parse::<std::net::Ipv6Addr>().is_ok(), suffix)
    } else {
        let (host, suffix) = authority
            .find(':')
            .map_or((authority, ""), |i| (&authority[..i], &authority[i..]));
        (
            !host.is_empty()
                && host.split('.').all(|part| {
                    !part.is_empty()
                        && !part.starts_with('-')
                        && !part.ends_with('-')
                        && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }),
            suffix,
        )
    };
    host_valid
        && (port.is_empty()
            || port
                .strip_prefix(':')
                .is_some_and(|p| p.parse::<u16>().is_ok_and(|port| port > 0)))
}

/// Whether `url` is plain `http://` to a host other than this machine, where
/// a bearer token would cross the network unencrypted.
fn plain_http_beyond_loopback(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if let Some(ipv6) = authority.strip_prefix('[') {
        let host = ipv6.split(']').next().unwrap_or_default();
        return !host
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|ip| ip.is_loopback());
    }
    let host = authority.split(':').next().unwrap_or_default();
    !host.eq_ignore_ascii_case("localhost")
        && !host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Maximum allowed `[accounts.<name>.usage] timeout_ms` (20 seconds).
pub const MAX_USAGE_PROVIDER_TIMEOUT_MS: u32 = 20_000;

fn parse_usage_provider(value: &Value, account_scope: &str) -> Result<UsageProvider, ConfigError> {
    let scope = format!("{account_scope}.usage");
    // Do not echo invalid values: an accidentally inlined credential must not
    // escape through a validation error or warning.
    if let Some(timeout) = value.as_table().and_then(|table| table.get("timeout_ms")) {
        let valid = timeout
            .as_integer()
            .is_some_and(|i| (1..=i64::from(MAX_USAGE_PROVIDER_TIMEOUT_MS)).contains(&i));
        if !valid {
            return Err(ConfigError::new(format!(
                "{scope}: \"timeout_ms\" must be an integer in 1..={MAX_USAGE_PROVIDER_TIMEOUT_MS}"
            )));
        }
    }
    // Checked here so the message can name the key and the fix, which the
    // fixed error below would hide.
    if let Some(table) = value.as_table() {
        let auth_key = ["auth_env", "auth_file"]
            .into_iter()
            .find(|key| table.contains_key(*key));
        let plain_http = table
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(plain_http_beyond_loopback);
        if let (Some(key), true) = (auth_key, plain_http) {
            return Err(ConfigError::new(format!(
                "{scope}: \"{key}\" would send its token unencrypted over a plain http:// \
                 \"url\"; use https:// (plain http:// with auth is allowed only for \
                 a loopback address (127.0.0.0/8, ::1 or localhost))"
            )));
        }
    }
    parse_usage_provider_inner(value, &scope)
        .map_err(|_| ConfigError::new(format!("{scope}: invalid usage provider configuration")))
}

fn parse_usage_provider_inner(value: &Value, scope: &str) -> Result<UsageProvider, ConfigError> {
    let table = require_table(value, scope)?;
    let keys = [
        "kind",
        "path",
        "argv",
        "url",
        "auth_env",
        "auth_file",
        "timeout_ms",
        "min_interval_s",
        "map",
    ];
    if table.keys().any(|key| !keys.contains(&key.as_str())) {
        return Err(ConfigError::new("unknown usage key"));
    }
    let kind = match require_str(table, scope, "kind")?.as_str() {
        "file" => UsageKind::File,
        "command" => UsageKind::Command,
        "http-json" => UsageKind::HttpJson,
        _ => return Err(ConfigError::new("unknown usage kind")),
    };
    let path = optional_str(table, scope, "path")?;
    let argv_configured = table.contains_key("argv");
    let argv = optional_str_list(table, scope, "argv")?.unwrap_or_default();
    let url = optional_str(table, scope, "url")?;
    let auth_env = optional_str(table, scope, "auth_env")?;
    let auth_file = optional_str(table, scope, "auth_file")?;
    if auth_env.is_some() && auth_file.is_some() {
        return Err(ConfigError::new("conflicting auth references"));
    }
    if let Some(name) = &auth_env {
        if name.is_empty()
            || !name
                .bytes()
                .enumerate()
                .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
        {
            return Err(ConfigError::new("invalid auth environment name"));
        }
    }
    for (key, path) in [("path", &path), ("auth_file", &auth_file)] {
        if let Some(path) = path {
            validate_absolute_usable_string(scope, key, path)?;
        }
    }
    #[cfg(unix)]
    if let Some(path) = &auth_file {
        use std::os::unix::fs::PermissionsExt;
        // Inspect metadata only. Fetching (and opening the credential safely at
        // use time) belongs to the HTTP implementation, never config loading.
        if let Ok(metadata) = fs::metadata(path) {
            if !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
                return Err(ConfigError::new("auth file must be owner-only"));
            }
        }
    }
    #[cfg(windows)]
    if let Some(path) = &auth_file {
        // Check the stored owner/list on an opened handle, without reading the
        // credential. Missing credentials can still be provisioned later.
        match mv_core::secure_open::open_private_regular(Path::new(path)) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(ConfigError::new("auth file must be owner-only")),
        }
    }
    match kind {
        UsageKind::File
            if path.is_some()
                && !argv_configured
                && url.is_none()
                && auth_env.is_none()
                && auth_file.is_none() => {}
        UsageKind::Command
            if path.is_none()
                && !argv.is_empty()
                && url.is_none()
                && auth_env.is_none()
                && auth_file.is_none() =>
        {
            if argv[0].trim().is_empty() || argv.iter().any(|arg| arg.contains('\0')) {
                return Err(ConfigError::new("invalid argv"));
            }
        }
        UsageKind::HttpJson if path.is_none() && !argv_configured && url.is_some() => {
            let url = url.as_deref().unwrap();
            if !valid_usage_url(url) {
                return Err(ConfigError::new("invalid HTTP URL"));
            }
        }
        _ => return Err(ConfigError::new("invalid fields for usage kind")),
    }
    let timeout_ms = u32_with_default(table, scope, "timeout_ms", 1, 5000)?;
    if timeout_ms > MAX_USAGE_PROVIDER_TIMEOUT_MS {
        return Err(ConfigError::new("timeout_ms exceeds cap"));
    }
    let min_interval_s = u32_with_default(table, scope, "min_interval_s", 0, 300)?;
    let map = table
        .get("map")
        .ok_or_else(|| ConfigError::new("map required"))?;
    let map = require_table(map, scope)?;
    let keys = [
        "pct_used",
        "pct_left",
        "scale",
        "resets_at",
        "window",
        "rows",
        "aggregate",
    ];
    if map.keys().any(|key| !keys.contains(&key.as_str())) {
        return Err(ConfigError::new("unknown map key"));
    }
    let pct_used = usage_pointer(map, scope, "pct_used")?;
    let pct_left = usage_pointer(map, scope, "pct_left")?;
    if pct_used.is_some() == pct_left.is_some() {
        return Err(ConfigError::new("map needs exactly one percentage"));
    }
    let scale = match require_str(map, scope, "scale")?.as_str() {
        "unit" => UsageScale::Unit,
        "percent" => UsageScale::Percent,
        _ => return Err(ConfigError::new("invalid scale")),
    };
    let aggregate = match optional_str(map, scope, "aggregate")?
        .as_deref()
        .unwrap_or("max")
    {
        "max" => UsageAggregate::Max,
        "min" => UsageAggregate::Min,
        _ => return Err(ConfigError::new("invalid aggregate")),
    };
    Ok(UsageProvider {
        kind,
        path,
        argv,
        url,
        auth_env,
        auth_file,
        timeout_ms,
        min_interval_s,
        map: UsageMap {
            pct_used,
            pct_left,
            scale,
            aggregate,
            resets_at: usage_pointer(map, scope, "resets_at")?,
            window: usage_pointer(map, scope, "window")?,
            rows: usage_pointer(map, scope, "rows")?,
        },
    })
}

/// The provider selected in a Codex seat's own `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeatProvider {
    pub name: String,
    pub base_url: Option<String>,
    pub auth_env_key: Option<String>,
}

/// Read only the selected provider's public connection metadata. Missing,
/// unreadable, or malformed seat config leaves provider information unknown.
/// Environment key names are reported; credentials are never read.
pub fn seat_provider(account: &Account) -> Option<SeatProvider> {
    if account.kind != "codex" {
        return None;
    }
    let dir = account.config_dir.value()?;
    let content = fs::read_to_string(Path::new(dir).join("config.toml")).ok()?;
    let config: toml::Table = content.parse().ok()?;
    let name = config.get("model_provider")?.as_str()?.to_string();
    let provider = config.get("model_providers")?.get(&name)?.as_table()?;
    Some(SeatProvider {
        name,
        base_url: provider
            .get("base_url")
            .and_then(Value::as_str)
            .map(str::to_owned),
        auth_env_key: provider
            .get("env_key")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

const ACCOUNT_KEYS: &[&str] = &[
    "kind",
    "config_dir_var",
    "config_dir",
    "pool",
    "vendor",
    "command",
    "short",
    "model",
    "health_url",
    "startup_grace_seconds",
    "interactive",
    "available",
    "unavailable_reason",
    "unavailable_until",
    "usage_warn_sessions_per_day",
    "max_brief_chars",
    "roles_allowed",
    "max_runtime_minutes",
    "awaiting_lease_minutes_override",
    "nexus_slots",
    "usage_file",
    "usage",
];

/// The agent kinds Multiverse understands. Anything else is a config
/// error at load time (Scout `e9af11` item 4): `runner.rs`, `limits.rs`,
/// and `argv.rs` all gate vendor-specific behavior on an exact-lowercase
/// match against one of these, so a typo'd or mis-cased `kind` that loaded
/// unchecked would silently skip that handling instead of erroring.
const ACCOUNT_KINDS: &[&str] = &["claude", "codex", "grok", "antigravity", "local"];

/// The vendor families Multiverse understands. Anything else is a config
/// error at load time (Scout `342332` item 5, mirroring item 4's `kind`
/// check above): `selector.rs`, `limits.rs`, `accounts.rs`, and
/// `sweep_nudges.rs` all gate vendor-specific behavior on an exact-lowercase
/// match against one of these, so a typo'd or mis-cased explicit `vendor`
/// would silently skip that handling instead of erroring. Only an
/// explicitly written `vendor` is checked against this set — the default
/// derived from `pool`'s prefix is the loader's own convention-following
/// value, not user input, and `pool` is free-form grouping that need not
/// resemble a vendor name (e.g. a shared quota pool named for its purpose).
const KNOWN_VENDORS: &[&str] = &["claude", "codex", "grok", "chatgpt", "antigravity", "local"];

/// The reasoning-effort levels Multiverse has seen accepted; the vendor
/// CLI is the authority. Rework of `8174085`, which validated
/// `roles.<key>.effort`/`review_policy.review_effort` against a closed
/// set and refused anything outside it (exit code 3): `argv.rs::effort_args`
/// forwards the value verbatim as `--effort`/`--reasoning-effort`/
/// `-c model_reasoning_effort=` to whichever vendor CLI (`claude`, `codex`,
/// `grok`) a seat runs, and those vendors accept different sets this repo
/// cannot state as one closed list — Claude Code and codex accept
/// `"xhigh"`, codex also accepts `"minimal"` but does not take `"max"` — so
/// a hard error here would break a working config on a vendor-CLI upgrade.
/// One `effort` string still covers every `kind` a role's
/// `[roles.<key>.models]` table names (Q14 retired a per-kind value here
/// along with the old single `model` scalar), so this set is intentionally
/// not split by `kind` the way `ACCOUNT_KINDS`/`KNOWN_VENDORS` are.
const KNOWN_EFFORT_LEVELS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

/// The env var each known `kind` must select its account with
/// (`config.py:328-332`). `antigravity` (`agy`) has none: `agy --help`
/// advertises no config-dir variable, and the CLI keeps login state in
/// `~/.gemini`. The schema still requires `config_dir_var`/`config_dir`;
/// they are injected into the pane environment but do not select the
/// login.
fn expected_config_dir_var(kind: &str) -> Option<&'static str> {
    match kind {
        "claude" => Some("CLAUDE_CONFIG_DIR"),
        "codex" => Some("CODEX_HOME"),
        "grok" => Some("GROK_HOME"),
        _ => None,
    }
}

fn parse_account(
    name: &str,
    value: &Value,
    warnings: &mut Vec<String>,
) -> Result<Account, ConfigError> {
    let scope = format!("accounts.{name}");
    let table = require_table(value, &scope)?;
    warn_unknown_keys(table, &scope, ACCOUNT_KEYS, warnings);

    let kind = require_str(table, &scope, "kind")?;
    require_one_of(&scope, "kind", &kind, ACCOUNT_KINDS)?;
    let config_dir_var = require_str(table, &scope, "config_dir_var")?;
    let config_dir_raw = require_str(table, &scope, "config_dir")?;
    let config_dir = MaybePlaceholder::parse(config_dir_raw);
    if let Some(path) = config_dir.value() {
        validate_absolute_usable_string(&scope, "config_dir", path)?;
    }
    if let Some(expected) = expected_config_dir_var(&kind) {
        if config_dir_var != expected {
            return Err(ConfigError::new(format!(
                "{scope}: kind {kind:?} selects its account via {expected}, not {config_dir_var:?}"
            )));
        }
    }

    let pool = optional_str(table, &scope, "pool")?.unwrap_or_else(|| name.to_string());
    let vendor_explicit = optional_str(table, &scope, "vendor")?;
    if let Some(ref v) = vendor_explicit {
        require_one_of(&scope, "vendor", v, KNOWN_VENDORS)?;
    }
    let vendor =
        vendor_explicit.unwrap_or_else(|| pool.split(':').next().unwrap_or(&pool).to_string());
    let command = optional_str(table, &scope, "command")?.unwrap_or_default();
    let short = optional_str(table, &scope, "short")?
        .unwrap_or_else(|| name.chars().take(2).collect::<String>().to_lowercase());
    let model = optional_str(table, &scope, "model")?.filter(|s| !s.is_empty());
    let health_url = optional_str(table, &scope, "health_url")?.unwrap_or_default();
    let startup_grace_seconds = optional_u32(table, &scope, "startup_grace_seconds", 0)?;
    let interactive = bool_with_default(table, &scope, "interactive", false)?;
    let available = bool_with_default(table, &scope, "available", true)?;
    let unavailable_reason = optional_str(table, &scope, "unavailable_reason")?;
    let unavailable_until = optional_str(table, &scope, "unavailable_until")?;
    if let Some(ref ts) = unavailable_until {
        validate_timestamp(&scope, "unavailable_until", ts)?;
    }
    let usage_warn_sessions_per_day =
        u32_with_default(table, &scope, "usage_warn_sessions_per_day", 1, 60)?;
    let max_brief_chars = optional_u32(table, &scope, "max_brief_chars", 1)?;
    let roles_allowed = match optional_str_list(table, &scope, "roles_allowed")? {
        None => None,
        Some(keys) => {
            let mut roles = Vec::with_capacity(keys.len());
            for key in keys {
                if is_retired_role_key(&key) {
                    return Err(ConfigError::new(format!(
                        "{scope}: roles_allowed: {key:?} is a retired role key; run the config \
                         migrator (`multiverse config migrate`) before loading this file"
                    )));
                }
                roles.push(
                    Role::from_config_key(&key)
                        .map_err(|e| ConfigError::new(format!("{scope}: roles_allowed: {e}")))?,
                );
            }
            Some(roles)
        }
    };
    let max_runtime_minutes = optional_u32(table, &scope, "max_runtime_minutes", 1)?;
    let awaiting_lease_minutes_override =
        optional_u32(table, &scope, "awaiting_lease_minutes_override", 1)?;
    let nexus_slots = u32_with_default(table, &scope, "nexus_slots", 0, 0)?;
    let usage_file = optional_str(table, &scope, "usage_file")?;
    if let Some(ref path) = usage_file {
        validate_absolute_usable_string(&scope, "usage_file", path)?;
    }

    if interactive && kind == "claude" && command.trim().is_empty() {
        return Err(ConfigError::new(format!(
            "{scope}: interactive claude accounts need a non-empty command"
        )));
    }

    Ok(Account {
        name: name.to_string(),
        kind,
        config_dir_var,
        config_dir,
        pool,
        vendor,
        command,
        short,
        model,
        health_url,
        startup_grace_seconds,
        interactive,
        available,
        unavailable_reason,
        unavailable_until,
        usage_warn_sessions_per_day,
        max_brief_chars,
        roles_allowed,
        max_runtime_minutes,
        awaiting_lease_minutes_override,
        nexus_slots,
        usage_file,
        usage: table
            .get("usage")
            .map(|value| parse_usage_provider(value, &scope))
            .transpose()?,
    })
}

/// Rejects empty/whitespace, relative, `~`-prefixed, and
/// NUL-containing strings (`test_configured_paths_require_absolute_usable_strings`).
fn validate_absolute_usable_string(scope: &str, key: &str, value: &str) -> Result<(), ConfigError> {
    if value.trim().is_empty() {
        return Err(ConfigError::new(format!(
            "{scope}: {key:?} must not be empty"
        )));
    }
    if value.contains('\0') {
        return Err(ConfigError::new(format!(
            "{scope}: {key:?} must not contain a NUL byte"
        )));
    }
    if value.starts_with('~') {
        return Err(ConfigError::new(format!(
            "{scope}: {key:?} must be an absolute path, not {value:?} (~ is not expanded)"
        )));
    }
    if !Path::new(value).is_absolute() {
        return Err(ConfigError::new(format!(
            "{scope}: {key:?} must be an absolute path, got {value:?}"
        )));
    }
    Ok(())
}

/// Accepts an RFC-3339 timestamp (with offset, or trailing `Z`) or a
/// naive one with no offset at all — Python's `datetime.fromisoformat`
/// reads both, treating a naive value as UTC.
fn validate_timestamp(scope: &str, key: &str, value: &str) -> Result<(), ConfigError> {
    if is_valid_isoformat_timestamp(value) {
        return Ok(());
    }
    Err(ConfigError::new(format!(
        "{scope}: {key:?} is not a valid ISO-8601 timestamp: {value:?}"
    )))
}

/// Python's `datetime.fromisoformat` (3.11+, `config.py:1771-1779`) is
/// more permissive than RFC-3339 in two ways finding 10 calls out: it
/// accepts a space in place of the `T` date/time separator, and a
/// fractional-seconds component with no offset at all. Tries RFC-3339
/// first (handles `Z`/offset forms), then a naive `T`-separated form
/// with and without fractional seconds — each tried once on the
/// original string and once more with a single space normalized to
/// `T`, since Python treats either separator identically.
fn is_valid_isoformat_timestamp(value: &str) -> bool {
    use time::format_description::well_known::Rfc3339;

    let normalized = value.replacen(' ', "T", 1);
    for candidate in [value, normalized.as_str()] {
        if time::OffsetDateTime::parse(candidate, &Rfc3339).is_ok() {
            return true;
        }
        let seconds_only =
            time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");
        if time::PrimitiveDateTime::parse(candidate, seconds_only).is_ok() {
            return true;
        }
        let with_fraction = time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond]"
        );
        if time::PrimitiveDateTime::parse(candidate, with_fraction).is_ok() {
            return true;
        }
    }
    false
}

/// `[roles.<key>]` (spec-config.md §B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSettings {
    pub role: Role,
    pub models: BTreeMap<String, String>,
    pub write_scope: String,
    pub effort: Option<String>,
    pub on_exhausted: FallbackPolicy,
    pub skills: Vec<String>,
}

const ROLE_KEYS: &[&str] = &["models", "write_scope", "effort", "on_exhausted", "skills"];

/// The `write_scope` values Multiverse understands. Anything else is a
/// config error at load time (Scout `e9af11` item 3): `trust.rs` and
/// `brief.rs` both gate the write-deny rules on an exact `== "none"`
/// match, so a typo'd or mis-cased value that loaded unchecked would
/// silently fall into the writer branch instead of erroring.
const WRITE_SCOPES: &[&str] = &["none", "declared"];

/// `on_exhausted` (spec-config.md §B).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackPolicy {
    Degrade,
    DegradeOnce,
    Queue,
    Warn,
    Shrink,
}

impl FallbackPolicy {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "degrade" => Some(Self::Degrade),
            "degrade_once" => Some(Self::DegradeOnce),
            "queue" => Some(Self::Queue),
            "warn" => Some(Self::Warn),
            "shrink" => Some(Self::Shrink),
            _ => None,
        }
    }

    /// The exact `on_exhausted` spelling this variant was (or would be)
    /// parsed from — the inverse of `parse` above — for callers that need
    /// to show or re-emit a resolved policy in its config-file form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Degrade => "degrade",
            Self::DegradeOnce => "degrade_once",
            Self::Queue => "queue",
            Self::Warn => "warn",
            Self::Shrink => "shrink",
        }
    }
}

/// `DEFAULT_POLICY`'s per-role default for `on_exhausted`
/// (`config.py:246,652-668`): most roles degrade quietly, but Nexus
/// never swaps seats (it holds the whole session's context), Seer and
/// Critic queue rather than hand a hard question or a same-vendor
/// review to a worse seat, Council shrinks its own candidate pool
/// instead of substituting a seat into it, and the two writer roles
/// degrade once before giving up outright.
fn default_on_exhausted(role: Role) -> FallbackPolicy {
    match role {
        Role::Nexus => FallbackPolicy::Warn,
        Role::Seer | Role::Critic => FallbackPolicy::Queue,
        Role::Council => FallbackPolicy::Shrink,
        Role::Builder | Role::Artisan => FallbackPolicy::DegradeOnce,
        Role::Scout | Role::Archivist | Role::Watcher => FallbackPolicy::Degrade,
    }
}

fn parse_role_settings(
    role: Role,
    value: &Value,
    warnings: &mut Vec<String>,
) -> Result<RoleSettings, ConfigError> {
    let scope = format!("roles.{}", role.config_key());
    let table = require_table(value, &scope)?;

    // Q14 retired this role's `kind`/`model` scalars in favor of
    // `[roles.<key>.models]` keyed by kind (`config.py:1905-1946`):
    // `kind` now belongs to the account, and a single `model` can't say
    // which vendor it is for once a chain spans vendors. Checked before
    // `warn_unknown_keys` so these name the Q14 fix instead of reading
    // as an ordinary unknown-key typo.
    if table.contains_key("kind") {
        return Err(ConfigError::new(format!(
            "{scope}: declares `kind`, which now belongs to the account (Q14); move it to \
             each [accounts.<name>] this role routes to, and replace `model` here with a \
             [{scope}.models] table keyed by kind"
        )));
    }
    if table.contains_key("model") {
        return Err(ConfigError::new(format!(
            "{scope}: declares a single `model`, which no longer says enough (Q14); replace \
             it with a [{scope}.models] table, e.g.\n    [{scope}.models]\n    <kind> = \"<model>\""
        )));
    }

    warn_unknown_keys(table, &scope, ROLE_KEYS, warnings);

    let models_value = table
        .get("models")
        .ok_or_else(|| ConfigError::new(format!("{scope}: models is required")))?;
    let models_table = require_table(models_value, &format!("{scope}.models"))?;
    if models_table.is_empty() {
        return Err(ConfigError::new(format!(
            "{scope}: models must name at least one agent kind"
        )));
    }
    let mut models = BTreeMap::new();
    for (kind, model_value) in models_table {
        let model = match model_value {
            Value::String(s) => s.clone(),
            other => return Err(bad_type(&format!("{scope}.models"), kind, "string", other)),
        };
        if model.is_empty() {
            return Err(ConfigError::new(format!(
                "{scope}.models.{kind} must be a non-empty string"
            )));
        }
        models.insert(kind.clone(), model);
    }

    let write_scope =
        optional_str(table, &scope, "write_scope")?.unwrap_or_else(|| "none".to_string());
    require_one_of(&scope, "write_scope", &write_scope, WRITE_SCOPES)?;
    let effort = optional_str(table, &scope, "effort")?;
    if let Some(ref level) = effort {
        if level.is_empty() {
            return Err(ConfigError::new(format!(
                "{scope}: effort must be a non-empty string, got \"\""
            )));
        }
        let kinds: Vec<&str> = models.keys().map(String::as_str).collect();
        warn_unrecognized_effort(&scope, "effort", level, &kinds, warnings);
    }
    let on_exhausted = match optional_str(table, &scope, "on_exhausted")? {
        None => default_on_exhausted(role),
        Some(s) => FallbackPolicy::parse(&s).ok_or_else(|| {
            ConfigError::new(format!(
                "{scope}: on_exhausted must be one of degrade, degrade_once, queue, warn, shrink; got {s:?}"
            ))
        })?,
    };
    let skills = optional_str_list(table, &scope, "skills")?.unwrap_or_default();

    Ok(RoleSettings {
        role,
        models,
        write_scope,
        effort,
        on_exhausted,
        skills,
    })
}

/// `[projects.<name>]` (spec-config.md §B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub name: String,
    /// Override the fleet's accident guard for lane remote runs.
    pub lane_remote: Option<LaneRemote>,
    /// Hosts that no lane of any project may reach by ssh: names, ssh
    /// aliases or IP addresses, without a user or a port.
    pub production_hosts: Vec<String>,
    pub path: MaybePlaceholder,
    pub chains: BTreeMap<Role, Vec<String>>,
    pub short: Option<String>,
    pub lane_setup: Option<String>,
    pub min_slots: u32,
    pub max_slots: Option<u32>,
    pub autostart: bool,
    /// Historical names this project previously held before `projects rename`.
    /// Append-only logs are not rewritten on rename; readers match these names
    /// to attach pre-rename history to the current project and report a clear
    /// `renamed to <new>` error on old-name lookups.
    pub previous_names: Vec<String>,
}

const PROJECT_KEYS: &[&str] = &[
    "lane_remote",
    "production_hosts",
    "path",
    "chains",
    "short",
    "lane_setup",
    "lane_env_file",
    "min_slots",
    "max_slots",
    "autostart",
    "previous_names",
    // Single-seat placement keys, parsed by `parse_project_placement`.
    "seat",
    "queue",
    "max_lanes",
    "seat_caps",
    "borrow_critic",
    // How `worktrees --merge` lands a lane; parsed by `parse_project_placement`.
    "merge",
    // OS sandbox for critic and scout lanes; parsed by `parse_project_placement`.
    "reader_sandbox",
    // Optional GitHub freshness target, parsed by `parse_project_github`.
    "github",
];

/// `^[a-z][a-z0-9_-]{1,3}$` — 2 to 4 characters (`PROJECT_SHORT_RE`).
fn is_valid_project_short(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes.len() > 4 {
        return false;
    }
    let first_ok = bytes[0].is_ascii_lowercase();
    let rest_ok = bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-');
    first_ok && rest_ok
}

fn parse_project(
    name: &str,
    value: &Value,
    warnings: &mut Vec<String>,
    hub_default_path: Option<&Path>,
) -> Result<Project, ConfigError> {
    let scope = format!("projects.{name}");
    let table = require_table(value, &scope)?;
    warn_unknown_keys(table, &scope, PROJECT_KEYS, warnings);

    // Only `[projects.multiverse]` may omit `path` (decided change 1,
    // `20261108-b-81cb2b`): every other project still requires it exactly
    // as before. `hub_default_path` is `Some` only when the caller has
    // already resolved `<state dir>/home` for this project.
    let path_raw = if name == HUB_PROJECT_NAME {
        optional_str(table, &scope, "path")?
    } else {
        Some(require_str(table, &scope, "path")?)
    };
    let path = match path_raw {
        Some(raw) => MaybePlaceholder::parse(raw),
        None => {
            let default = hub_default_path.expect(
                "load_config_str resolves hub_default_path whenever projects.multiverse omits path",
            );
            MaybePlaceholder::parse(default.to_string_lossy().into_owned())
        }
    };
    if let Some(p) = path.value() {
        validate_absolute_usable_string(&scope, "path", p)?;
    }

    let mut chains = BTreeMap::new();
    if let Some(chains_value) = table.get("chains") {
        let chains_table = require_table(chains_value, &format!("{scope}.chains"))?;
        for (key, list_value) in chains_table {
            if is_retired_role_key(key) {
                return Err(ConfigError::new(format!(
                    "{scope}.chains: {key:?} is a retired role key; run the config migrator \
                     (`multiverse config migrate`) before adding new chains"
                )));
            }
            let role = Role::from_config_key(key)
                .map_err(|e| ConfigError::new(format!("{scope}.chains: {e}")))?;
            let accounts = match list_value {
                Value::Array(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        match item {
                            Value::String(s) => out.push(s.clone()),
                            other => {
                                return Err(bad_type(
                                    &format!("{scope}.chains"),
                                    key,
                                    "array of strings",
                                    other,
                                ))
                            }
                        }
                    }
                    out
                }
                other => {
                    return Err(bad_type(
                        &format!("{scope}.chains"),
                        key,
                        "array of strings",
                        other,
                    ))
                }
            };
            // An empty global chain is stored as-is, matching Python
            // (`config.py:2065-2071` only refuses an empty chain in a
            // project-local `roster.toml`, not here) — finding 10.
            chains.insert(role, accounts);
        }
    }

    let short = optional_str(table, &scope, "short")?;
    if let Some(ref s) = short {
        if !is_valid_project_short(s) {
            return Err(ConfigError::new(format!(
                "{scope}: short {s:?} must match ^[a-z][a-z0-9_-]{{1,3}}$"
            )));
        }
    }
    let lane_setup = optional_str(table, &scope, "lane_setup")?;
    let min_slots = u32_with_default(table, &scope, "min_slots", 0, 0)?;
    let max_slots = optional_u32(table, &scope, "max_slots", 1)?;
    if let Some(max) = max_slots {
        if max < min_slots {
            return Err(ConfigError::new(format!(
                "{scope}: max_slots ({max}) must be >= min_slots ({min_slots})"
            )));
        }
    }
    // Read-only: `start --all` consults this to skip a project; `start
    // <name>` still starts it. No writer edits this key.
    let autostart = bool_with_default(table, &scope, "autostart", true)?;
    let previous_names = optional_str_list(table, &scope, "previous_names")?.unwrap_or_default();
    let mut seen_prev = std::collections::BTreeSet::new();
    for prev in &previous_names {
        if !mv_core::id::is_valid_identifier(prev) {
            return Err(ConfigError::new(format!(
                "{scope}: previous_names entry {prev:?} is not a valid project identifier"
            )));
        }
        if prev == name {
            return Err(ConfigError::new(format!(
                "{scope}: previous_names must not include the project's own current name {name:?}"
            )));
        }
        if !seen_prev.insert(prev.as_str()) {
            return Err(ConfigError::new(format!(
                "{scope}: previous_names contains duplicate entry {prev:?}"
            )));
        }
    }

    Ok(Project {
        name: name.to_string(),
        lane_remote: parse_lane_remote(table, &scope)?,
        production_hosts: parse_production_hosts(table, &scope)?,
        path,
        chains,
        short,
        lane_setup,
        min_slots,
        max_slots,
        autostart,
        previous_names,
    })
}

// ---------------------------------------------------------------------
// Single-seat projects, own queues, and per-project seat caps
// (card `20261207-b-540d0a`). Parsed apart from `parse_project` so
// `Project` itself stays unchanged.
// ---------------------------------------------------------------------

/// Which concurrency budget a project's lanes draw on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectQueue {
    /// The fleet-wide `max_concurrent` budget (the default).
    #[default]
    Fleet,
    /// The project's own `max_lanes`; its lanes never count toward, or are
    /// refused by, the fleet's `max_concurrent`.
    Own,
}

impl ProjectQueue {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fleet => "fleet",
            Self::Own => "own",
        }
    }
}

/// How `worktrees --merge` lands a lane onto the project's current HEAD.
///
/// Parsed from `[projects.<name>] merge`; unknown values are a config
/// error. The default when the key is omitted is [`Self::NoFf`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectMerge {
    /// `git merge --no-ff -m "Merge lane <task-id>"` (the default).
    #[default]
    NoFf,
    /// `git merge --ff-only` when the lane branch is a descendant of
    /// HEAD; otherwise the same no-ff merge as [`Self::NoFf`].
    Ff,
}

impl ProjectMerge {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoFf => "no-ff",
            Self::Ff => "ff",
        }
    }
}

/// Default own-queue lane ceiling when `queue = "own"` omits `max_lanes`.
pub const DEFAULT_OWN_QUEUE_MAX_LANES: u32 = 2;

/// The placement keys of one `[projects.<name>]` table.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectPlacement {
    /// `seat`: when set, every role's chain for this project resolves to
    /// this one configured account, with no fallback to another seat.
    pub seat: Option<String>,
    /// `queue`: defaults to [`ProjectQueue::Own`] when `seat` is set,
    /// otherwise [`ProjectQueue::Fleet`].
    pub queue: ProjectQueue,
    /// `max_lanes`: the own-queue lane ceiling. Always `Some` for an
    /// own-queue project ([`DEFAULT_OWN_QUEUE_MAX_LANES`] when omitted),
    /// always `None` for a fleet-queue one.
    pub max_lanes: Option<u32>,
    /// `seat_caps`: this project's own ceiling on each named seat.
    pub seat_caps: BTreeMap<String, u32>,
    /// `borrow_critic`: lets a pinned project's Critic run on another
    /// vendor when dispatched with `--exclude-vendor` naming the pinned
    /// seat's vendor.
    pub borrow_critic: bool,
    /// `merge`: how `worktrees --merge` lands a lane. Defaults to
    /// [`ProjectMerge::NoFf`].
    pub merge: ProjectMerge,
    /// `reader_sandbox`: run critic and scout lanes inside an OS sandbox
    /// that keeps the project read-only except `.multiverse/`. Off by
    /// default; a launch that cannot be sandboxed is refused when it is on.
    pub reader_sandbox: bool,
}

impl ProjectPlacement {
    pub fn is_own_queue(&self) -> bool {
        self.queue == ProjectQueue::Own
    }

    /// A pinned project whose Critic may not borrow another vendor reviews
    /// on the same vendor that authored the work.
    pub fn single_vendor_review(&self) -> bool {
        self.seat.is_some() && !self.borrow_critic
    }
}

/// `[seats.<seat>]`: operator ceilings that apply to a seat fleet-wide.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SeatSettings {
    /// `max_lanes`: the most worker lanes this seat may hold across every
    /// project. Combined with the state-file cap (`accounts limit`) by
    /// taking the lower of the two.
    pub max_lanes: Option<u32>,
}

const SEAT_KEYS: &[&str] = &["max_lanes"];

fn require_known_seat(
    scope: &str,
    key: &str,
    seat: &str,
    accounts: &BTreeMap<String, Account>,
) -> Result<(), ConfigError> {
    if accounts.contains_key(seat) {
        return Ok(());
    }
    let known: Vec<&str> = accounts.keys().map(String::as_str).collect();
    let suggestion = known
        .iter()
        .map(|k| (*k, levenshtein(seat, k)))
        .min_by_key(|(_, dist)| *dist)
        .filter(|(_, dist)| *dist <= 2)
        .map(|(k, _)| format!(" (did you mean {k:?}?)"))
        .unwrap_or_default();
    Err(ConfigError::new(format!(
        "{scope}: {key} {seat:?} is not a configured seat; known seats: {}{suggestion}",
        if known.is_empty() {
            "(none)".to_string()
        } else {
            known.join(", ")
        }
    )))
}

fn parse_project_placement(
    name: &str,
    table: &Table,
    accounts: &BTreeMap<String, Account>,
) -> Result<ProjectPlacement, ConfigError> {
    let scope = format!("projects.{name}");
    let seat = optional_str(table, &scope, "seat")?;
    if let Some(seat) = &seat {
        require_known_seat(&scope, "seat", seat, accounts)?;
    }
    let queue = match optional_str(table, &scope, "queue")? {
        Some(raw) => {
            require_one_of(&scope, "queue", &raw, &["own", "fleet"])?;
            if raw == "own" {
                ProjectQueue::Own
            } else {
                ProjectQueue::Fleet
            }
        }
        None if seat.is_some() => ProjectQueue::Own,
        None => ProjectQueue::Fleet,
    };
    let max_lanes = optional_u32(table, &scope, "max_lanes", 1)?;
    let max_lanes = match queue {
        ProjectQueue::Own => Some(max_lanes.unwrap_or(DEFAULT_OWN_QUEUE_MAX_LANES)),
        ProjectQueue::Fleet => {
            if max_lanes.is_some() {
                return Err(ConfigError::new(format!(
                    "{scope}: \"max_lanes\" is the own-queue lane ceiling and needs \
                     queue = \"own\" (this project uses the fleet queue; use max_slots \
                     to cap it there)"
                )));
            }
            None
        }
    };
    let mut seat_caps = BTreeMap::new();
    if let Some(value) = table.get("seat_caps") {
        let caps_scope = format!("{scope}.seat_caps");
        let caps = value
            .as_table()
            .ok_or_else(|| bad_type(&scope, "seat_caps", "table of seat = integer", value))?;
        for (cap_seat, _) in caps {
            require_known_seat(&caps_scope, "seat", cap_seat, accounts)?;
            let cap = optional_u32(caps, &caps_scope, cap_seat, 1)?
                .expect("key present in the table it was read from");
            seat_caps.insert(cap_seat.clone(), cap);
        }
    }
    let borrow_critic = bool_with_default(table, &scope, "borrow_critic", false)?;
    let merge = match optional_str(table, &scope, "merge")? {
        Some(raw) => {
            require_one_of(&scope, "merge", &raw, &["no-ff", "ff"])?;
            if raw == "ff" {
                ProjectMerge::Ff
            } else {
                ProjectMerge::NoFf
            }
        }
        None => ProjectMerge::NoFf,
    };
    let reader_sandbox = bool_with_default(table, &scope, "reader_sandbox", false)?;
    Ok(ProjectPlacement {
        seat,
        queue,
        max_lanes,
        seat_caps,
        borrow_critic,
        merge,
        reader_sandbox,
    })
}

/// Every configured project's [`ProjectPlacement`], keyed by project name.
fn parse_project_placements(
    root: &Table,
    accounts: &BTreeMap<String, Account>,
) -> Result<BTreeMap<String, ProjectPlacement>, ConfigError> {
    let mut placements = BTreeMap::new();
    let Some(projects) = root.get("projects").and_then(Value::as_table) else {
        return Ok(placements);
    };
    for (name, value) in projects {
        let Some(table) = value.as_table() else {
            continue;
        };
        placements.insert(
            name.clone(),
            parse_project_placement(name, table, accounts)?,
        );
    }
    Ok(placements)
}

/// `[seats.<seat>]` tables, each naming a configured account.
fn parse_seat_settings(
    root: &Table,
    accounts: &BTreeMap<String, Account>,
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<String, SeatSettings>, ConfigError> {
    let mut seats = BTreeMap::new();
    let Some(value) = root.get("seats") else {
        return Ok(seats);
    };
    let table = require_table(value, "seats")?;
    for (seat, value) in table {
        let scope = format!("seats.{seat}");
        require_known_seat("seats", "table", seat, accounts)?;
        let settings = require_table(value, &scope)?;
        warn_unknown_keys(settings, &scope, SEAT_KEYS, warnings);
        seats.insert(
            seat.clone(),
            SeatSettings {
                max_lanes: optional_u32(settings, &scope, "max_lanes", 1)?,
            },
        );
    }
    Ok(seats)
}

/// `[projects.<name>.github]`: the optional GitHub freshness target for
/// one project. Absence of the table is not stored here — the probe then
/// mirrors `origin`/`main` when that remote exists, otherwise reports
/// "none". Parsed apart from [`Project`] the same way placement keys are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectGithub {
    /// Remote name in the project repo, or a URL/path. Default `"origin"`.
    pub remote: String,
    /// Remote branch. Default `"main"`.
    pub branch: String,
    /// Optional glob, e.g. `"v*-source"`, for projects with an intentionally
    /// separate source checkout/history whose GitHub remote does not share
    /// local `main`'s history. Counts source commits after the highest matching
    /// local tag. This repository's direct-push releases do not use this mode.
    pub source_tag: Option<String>,
    /// `false` reports "no GitHub target" without probing.
    pub enabled: bool,
}

const GITHUB_KEYS: &[&str] = &["remote", "branch", "source_tag", "enabled"];

fn parse_project_github(
    name: &str,
    table: &Table,
    warnings: &mut Vec<String>,
) -> Result<Option<ProjectGithub>, ConfigError> {
    let Some(value) = table.get("github") else {
        return Ok(None);
    };
    let scope = format!("projects.{name}.github");
    let github = require_table(value, &scope)?;
    warn_unknown_keys(github, &scope, GITHUB_KEYS, warnings);
    let remote = optional_str(github, &scope, "remote")?.unwrap_or_else(|| "origin".to_string());
    let branch = optional_str(github, &scope, "branch")?.unwrap_or_else(|| "main".to_string());
    let source_tag = optional_str(github, &scope, "source_tag")?;
    let enabled = bool_with_default(github, &scope, "enabled", true)?;
    Ok(Some(ProjectGithub {
        remote,
        branch,
        source_tag,
        enabled,
    }))
}

/// Every configured project's optional [`ProjectGithub`], keyed by project
/// name. A project with no `[projects.<name>.github]` table is omitted.
fn parse_project_github_tables(
    root: &Table,
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<String, ProjectGithub>, ConfigError> {
    let mut github = BTreeMap::new();
    let Some(projects) = root.get("projects").and_then(Value::as_table) else {
        return Ok(github);
    };
    for (name, value) in projects {
        let Some(table) = value.as_table() else {
            continue;
        };
        if let Some(entry) = parse_project_github(name, table, warnings)? {
            github.insert(name.clone(), entry);
        }
    }
    Ok(github)
}

impl Config {
    /// `project`'s placement; a `previous_names` alias resolves to the
    /// renamed project's placement, and a name with no `[projects.<name>]`
    /// table reads as an unpinned fleet-queue project.
    pub fn placement(&self, project: &str) -> ProjectPlacement {
        let name = self.canonical_project_name(project).unwrap_or(project);
        self.placements.get(name).cloned().unwrap_or_default()
    }

    /// `project`'s `[projects.<name>.github]` table, if declared. A
    /// `previous_names` alias resolves to the renamed project's table.
    /// Absence means the probe uses origin/main when that remote exists.
    pub fn github(&self, project: &str) -> Option<&ProjectGithub> {
        let name = self.canonical_project_name(project).unwrap_or(project);
        self.github.get(name)
    }

    /// The account `project`'s Nexus runs on: its `seat` pin when set —
    /// even a non-interactive seat — otherwise the interactive account. A
    /// `previous_names` alias resolves like the renamed project. `None`
    /// when the project is unpinned and no account is interactive: then
    /// `start` opens no Nexus for it.
    pub fn nexus_account(&self, project: &str) -> Option<&Account> {
        let name = self.canonical_project_name(project).unwrap_or(project);
        match self.placements.get(name).and_then(|p| p.seat.as_deref()) {
            Some(seat) => self.accounts.get(seat),
            None => self.accounts.values().find(|account| account.interactive),
        }
    }

    /// `[seats.<seat>] max_lanes`, when configured.
    pub fn seat_max_lanes(&self, seat: &str) -> Option<u32> {
        self.seats.get(seat).and_then(|s| s.max_lanes)
    }

    /// Whether any project has its own queue, a seat pin, or seat caps, or
    /// any `[seats.<seat>]` ceiling exists — reports add their new sections
    /// only then, so a config without these keys reads exactly as before.
    pub fn has_seat_placement(&self) -> bool {
        self.placements
            .values()
            .any(|p| p.seat.is_some() || p.is_own_queue() || !p.seat_caps.is_empty())
            || self.seats.values().any(|s| s.max_lanes.is_some())
    }
}

/// Recovers `[projects.<name>]`'s declaration order from the raw
/// `content`, since `projects` itself (a `BTreeMap`, like the
/// `toml::Table` it was parsed from — this crate does not enable
/// `toml`'s `preserve_order` feature) always iterates alphabetically
/// and has already lost that order by the time this runs.
///
/// Scans line by line for a top-level project table header — not a
/// nested one like `[projects.<name>.chains]` — in the order those
/// headers appear in the file (`config.toml`'s declaration order is
/// what `project_order` promises). Any project present in `projects`
/// but never matched by this textual scan (for example one assembled
/// only from dotted keys, `projects.name.path = "..."`, which this
/// scan does not attempt to parse) is appended afterward in `projects`'
/// own order, so every key in `projects` still appears here exactly
/// once.
fn project_declaration_order(content: &str, projects: &BTreeMap<String, Project>) -> Vec<String> {
    table_declaration_order(content, "projects", projects)
}

/// `[<head>.<name>]` keys of `tables` in the order `content` declares
/// them, then any key never spelled as a header (an inline table)
/// in `tables`' own order — [`project_declaration_order`]'s scan, for any
/// top-level table of named tables.
fn table_declaration_order<T>(
    content: &str,
    head_key: &str,
    tables: &BTreeMap<String, T>,
) -> Vec<String> {
    let mut order = Vec::with_capacity(tables.len());
    let mut seen = BTreeMap::new();
    for line in content.lines() {
        let line = line.trim();
        if !line.starts_with('[') || !line.ends_with(']') || line.starts_with("[[") {
            continue;
        }
        let inner = &line[1..line.len() - 1];
        // `splitn(3, '.')` so a third segment (`[projects.<name>.chains]`)
        // leaves something in `parts` after taking `head`/`name` — that's
        // the signal below to skip a nested table rather than mistake it
        // for a second top-level declaration of the same project.
        let mut parts = inner.splitn(3, '.');
        let (Some(head), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if head.trim() != head_key || parts.next().is_some() {
            continue;
        }
        // TOML allows a quoted table-header segment; strip matching quotes
        // so `[projects."my-project"]` and `[projects.my-project]` name
        // the same key this scan compares against `tables`.
        let name = name.trim().trim_matches(['"', '\'']).to_string();
        if tables.contains_key(&name) && seen.insert(name.clone(), ()).is_none() {
            order.push(name);
        }
    }
    for name in tables.keys() {
        if seen.insert(name.clone(), ()).is_none() {
            order.push(name.clone());
        }
    }
    order
}

/// `[review_policy]` (spec-config.md §B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewPolicy {
    pub require_cross_vendor_for: Vec<String>,
    pub rereview: String,
    pub batch_low_risk: bool,
    pub batch_max_lanes: u32,
    pub max_rereviews: u32,
    pub scope: String,
    pub max_diff_lines: u32,
    pub effort: String,
    pub output: String,
    pub timeout_minutes: u32,
    pub min_quota_percent: u32,
    pub run_tests: bool,
    pub risk_paths: BTreeMap<String, Vec<String>>,
    pub budget_per_window: u32,
}

const DEFAULT_CROSS_VENDOR_RISK_AREAS: &[&str] = &[
    "security",
    "auth",
    "migration",
    "deletion",
    "secrets",
    "release",
];

impl Default for ReviewPolicy {
    fn default() -> Self {
        Self {
            require_cross_vendor_for: DEFAULT_CROSS_VENDOR_RISK_AREAS
                .iter()
                .map(|s| s.to_string())
                .collect(),
            rereview: "diff".to_string(),
            batch_low_risk: true,
            batch_max_lanes: 6,
            max_rereviews: 2,
            scope: "diff".to_string(),
            max_diff_lines: 1500,
            effort: "medium".to_string(),
            output: "terse".to_string(),
            timeout_minutes: 30,
            min_quota_percent: 20,
            run_tests: false,
            risk_paths: default_risk_paths(),
            budget_per_window: 3,
        }
    }
}

/// `DEFAULT_RISK_RULES`' path-glob half (`config.py:864-927`), applied
/// only when `[review_policy.review_risk_paths]` is absent entirely —
/// present means replace the whole table, never merge
/// (`config.py:1155-1157`).
fn default_risk_paths() -> BTreeMap<String, Vec<String>> {
    let areas: [(&str, &[&str]); 6] = [
        (
            "migration",
            &["migrations/**", "**/migrations/**", "prisma/migrations/**"],
        ),
        ("auth", &["**/auth/**"]),
        ("mcp", &["**/mcp/**", "**/*mcp*"]),
        ("deletion", &["**/*delete*", "**/*retire*"]),
        ("secrets", &["**/*secret*", "**/.env*", "**/*env*"]),
        (
            "release",
            &[
                "deploy/**",
                "**/deploy/**",
                "**/*deploy*",
                "**/*release*",
                "**/*rollback*",
            ],
        ),
    ];
    areas
        .into_iter()
        .map(|(area, globs)| {
            (
                area.to_string(),
                globs.iter().map(|g| g.to_string()).collect(),
            )
        })
        .collect()
}

const REVIEW_POLICY_KEYS: &[&str] = &[
    "require_cross_vendor_for",
    "rereview",
    "batch_low_risk",
    "batch_max_lanes",
    "max_rereviews",
    "review_scope",
    "review_max_diff_lines",
    "review_effort",
    "review_output",
    "review_timeout_minutes",
    "review_min_quota_percent",
    "review_run_tests",
    "review_risk_paths",
    "review_budget_per_window",
];

fn parse_review_policy(
    value: &Value,
    warnings: &mut Vec<String>,
) -> Result<ReviewPolicy, ConfigError> {
    let scope = "review_policy";
    let table = require_table(value, scope)?;
    warn_unknown_keys(table, scope, REVIEW_POLICY_KEYS, warnings);

    let defaults = ReviewPolicy::default();

    let require_cross_vendor_for = optional_str_list(table, scope, "require_cross_vendor_for")?
        .unwrap_or(defaults.require_cross_vendor_for);
    if require_cross_vendor_for.iter().any(String::is_empty) {
        return Err(ConfigError::new(format!(
            "{scope}: require_cross_vendor_for must be a list of non-empty strings"
        )));
    }
    for area in &require_cross_vendor_for {
        if !DEFAULT_CROSS_VENDOR_RISK_AREAS.contains(&area.as_str()) {
            warnings.push(format!(
                "{scope}: require_cross_vendor_for names an unrecognized risk area {area:?}"
            ));
        }
    }

    let rereview = optional_str(table, scope, "rereview")?.unwrap_or(defaults.rereview);
    if rereview != "diff" && rereview != "full" {
        return Err(ConfigError::new(format!(
            "{scope}: rereview must be \"diff\" or \"full\", got {rereview:?}"
        )));
    }
    let batch_low_risk =
        bool_with_default(table, scope, "batch_low_risk", defaults.batch_low_risk)?;
    let batch_max_lanes =
        u32_with_default(table, scope, "batch_max_lanes", 1, defaults.batch_max_lanes)?;
    let max_rereviews = u32_with_default(table, scope, "max_rereviews", 0, defaults.max_rereviews)?;
    let review_scope = optional_str(table, scope, "review_scope")?.unwrap_or(defaults.scope);
    if review_scope != "diff" && review_scope != "repo" {
        return Err(ConfigError::new(format!(
            "{scope}: review_scope must be \"diff\" or \"repo\", got {review_scope:?}"
        )));
    }
    let max_diff_lines = u32_with_default(
        table,
        scope,
        "review_max_diff_lines",
        1,
        defaults.max_diff_lines,
    )?;
    let effort = match optional_str(table, scope, "review_effort")? {
        None => defaults.effort,
        Some(s) if s.is_empty() => {
            return Err(ConfigError::new(format!(
                "{scope}: review_effort must be a non-empty string, got \"\""
            )))
        }
        Some(s) => {
            warn_unrecognized_effort(scope, "review_effort", &s, &[], warnings);
            s
        }
    };
    let output = optional_str(table, scope, "review_output")?.unwrap_or(defaults.output);
    if output != "terse" && output != "full" {
        return Err(ConfigError::new(format!(
            "{scope}: review_output must be \"terse\" or \"full\", got {output:?}"
        )));
    }
    let timeout_minutes = u32_with_default(
        table,
        scope,
        "review_timeout_minutes",
        1,
        defaults.timeout_minutes,
    )?;
    let min_quota_percent = u32_with_default(
        table,
        scope,
        "review_min_quota_percent",
        0,
        defaults.min_quota_percent,
    )?;
    if min_quota_percent > 100 {
        return Err(ConfigError::new(format!(
            "{scope}: review_min_quota_percent must be 0-100, got {min_quota_percent}"
        )));
    }
    let run_tests = bool_with_default(table, scope, "review_run_tests", defaults.run_tests)?;

    let risk_paths = if let Some(rp_value) = table.get("review_risk_paths") {
        let rp_table = require_table(rp_value, &format!("{scope}.review_risk_paths"))?;
        let mut parsed = BTreeMap::new();
        for (area, globs_value) in rp_table {
            let globs = match globs_value {
                Value::Array(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        match item {
                            Value::String(s) => out.push(s.clone()),
                            other => {
                                return Err(bad_type(
                                    &format!("{scope}.review_risk_paths"),
                                    area,
                                    "array of strings",
                                    other,
                                ))
                            }
                        }
                    }
                    out
                }
                other => {
                    return Err(bad_type(
                        &format!("{scope}.review_risk_paths"),
                        area,
                        "array of strings",
                        other,
                    ))
                }
            };
            parsed.insert(area.clone(), globs);
        }
        parsed
    } else {
        // Present means replace; absent means the documented defaults
        // apply (`config.py:1155-1157`) — finding 2.
        defaults.risk_paths.clone()
    };

    let budget_per_window = u32_with_default(
        table,
        scope,
        "review_budget_per_window",
        0,
        defaults.budget_per_window,
    )?;

    Ok(ReviewPolicy {
        require_cross_vendor_for,
        rereview,
        batch_low_risk,
        batch_max_lanes,
        max_rereviews,
        scope: review_scope,
        max_diff_lines,
        effort,
        output,
        timeout_minutes,
        min_quota_percent,
        run_tests,
        risk_paths,
        budget_per_window,
    })
}

/// `[secrets_scan]`: the gitleaks/trufflehog gate `multiverse worktrees
/// <path> --merge <task>` runs before landing a lane (card
/// `20261114-b-069836` option (a)). `allowlist` is a path relative to
/// *each* project's own root, not a per-project table — one scan
/// configuration, applied against whichever project is being merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretsScan {
    /// A bare command (resolved against `PATH`) or an explicit path.
    pub gitleaks: String,
    /// Same shape as `gitleaks`; `None` skips the trufflehog pass entirely.
    pub trufflehog: Option<String>,
    /// Missing or non-executable `gitleaks` (or an explicitly configured
    /// `trufflehog`) blocks the merge (exit 3) rather than skipping the scan
    /// silently when true (the default); `false` only warns.
    pub required: bool,
    /// Project-relative global gitleaks allowlist file. Read from the trunk
    /// commit, never the lane; absent is allowed.
    /// Only allowlists are imported, always extending the built-in rules.
    pub allowlist: String,
}

impl Default for SecretsScan {
    fn default() -> Self {
        Self {
            gitleaks: "gitleaks".to_string(),
            trufflehog: None,
            required: true,
            allowlist: ".gitleaks.toml".to_string(),
        }
    }
}

const SECRETS_SCAN_KEYS: &[&str] = &["gitleaks", "trufflehog", "required", "allowlist"];

fn parse_secrets_scan(
    value: &Value,
    warnings: &mut Vec<String>,
) -> Result<SecretsScan, ConfigError> {
    let scope = "secrets_scan";
    let table = require_table(value, scope)?;
    warn_unknown_keys(table, scope, SECRETS_SCAN_KEYS, warnings);

    let defaults = SecretsScan::default();
    let gitleaks = optional_str(table, scope, "gitleaks")?.unwrap_or(defaults.gitleaks);
    if gitleaks.trim().is_empty() {
        return Err(ConfigError::new(format!(
            "{scope}: gitleaks must not be empty"
        )));
    }
    let trufflehog = optional_str(table, scope, "trufflehog")?;
    if trufflehog.as_deref().is_some_and(str::is_empty) {
        return Err(ConfigError::new(format!(
            "{scope}: trufflehog must not be empty"
        )));
    }
    let required = bool_with_default(table, scope, "required", defaults.required)?;
    let allowlist = optional_str(table, scope, "allowlist")?.unwrap_or(defaults.allowlist);
    if allowlist.trim().is_empty() {
        return Err(ConfigError::new(format!(
            "{scope}: allowlist must not be empty"
        )));
    }
    Ok(SecretsScan {
        gitleaks,
        trufflehog,
        required,
        allowlist,
    })
}

/// `dashboard_tab` is `bool | list[str]` (spec-config.md §B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashboardTab {
    Enabled(bool),
    Projects(Vec<String>),
}

impl Default for DashboardTab {
    /// Empty, not `["multiverse"]` (decided change 3, `20261108-b-81cb2b`):
    /// the hub's board is now a split pane `start.rs` opens directly, not a
    /// dashboard tab, so no project opens one by default.
    fn default() -> Self {
        Self::Projects(Vec::new())
    }
}

/// `[board]` (spec-config.md §B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Board {
    pub refresh_seconds: u32,
    pub dashboard_tab: DashboardTab,
    /// Force board SGR on (`--color always`), including inside a Herdr pane.
    pub color: bool,
    /// Whether `dashboard_tab` was written explicitly in `[board]`,
    /// as opposed to falling back to [`DashboardTab::default`]. Python
    /// (`config.py:2482-2503`) only validates `dashboard_tab` project
    /// names when the key is present in the raw table; see
    /// [`validate_dashboard_tab_projects`].
    dashboard_tab_explicit: bool,
}

impl Default for Board {
    fn default() -> Self {
        Self {
            refresh_seconds: 300,
            dashboard_tab: DashboardTab::default(),
            color: false,
            dashboard_tab_explicit: false,
        }
    }
}

const BOARD_KEYS: &[&str] = &["refresh_seconds", "dashboard_tab", "color"];

fn parse_board(value: &Value, warnings: &mut Vec<String>) -> Result<Board, ConfigError> {
    let scope = "board";
    let table = require_table(value, scope)?;
    warn_unknown_keys(table, scope, BOARD_KEYS, warnings);

    let defaults = Board::default();
    let refresh_seconds =
        u32_with_default(table, scope, "refresh_seconds", 1, defaults.refresh_seconds)?;
    let color = bool_with_default(table, scope, "color", false)?;
    let dashboard_tab_explicit = table.get("dashboard_tab").is_some();
    let dashboard_tab = match table.get("dashboard_tab") {
        None => defaults.dashboard_tab,
        Some(Value::Boolean(b)) => DashboardTab::Enabled(*b),
        Some(Value::Array(_)) => DashboardTab::Projects(
            optional_str_list(table, scope, "dashboard_tab")?
                .expect("matched Array above so the list is present"),
        ),
        Some(other) => {
            return Err(bad_type(
                scope,
                "dashboard_tab",
                "boolean or array of strings",
                other,
            ))
        }
    };

    Ok(Board {
        refresh_seconds,
        dashboard_tab,
        color,
        dashboard_tab_explicit,
    })
}

/// `[activity]` only ever reads `pairs` (Scout `342332` item 3): every
/// other section calls `warn_unknown_keys` against its own `*_KEYS` const,
/// but this one and `[mail]` below had none, so a typo like `piars` loaded
/// silently with `activity_pairs` left empty and no warning at all.
const ACTIVITY_KEYS: &[&str] = &["pairs"];

/// `[mail]`'s sibling of [`ACTIVITY_KEYS`] — same gap, same fix.
const MAIL_KEYS: &[&str] = &["pairs"];

fn parse_pairs(value: &Value, scope: &str) -> Result<BTreeMap<String, Vec<String>>, ConfigError> {
    let table = require_table(value, scope)?;
    let mut pairs = BTreeMap::new();
    for (sender, recipients_value) in table {
        let recipients = match recipients_value {
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item {
                        Value::String(s) => out.push(s.clone()),
                        other => return Err(bad_type(scope, sender, "array of strings", other)),
                    }
                }
                out
            }
            other => return Err(bad_type(scope, sender, "array of strings", other)),
        };
        pairs.insert(sender.clone(), recipients);
    }
    Ok(pairs)
}

const TOP_LEVEL_KEYS: &[&str] = &[
    "accounts",
    "roles",
    "projects",
    "lend_interactive_to_workers",
    "max_concurrent",
    "awaiting_lease_minutes",
    "start_screen_wait_seconds",
    "liveness_check_after_minutes",
    "dispatch_min_quota_percent",
    "dispatch_quota",
    "quota_wrap_percent_used",
    "quota_backup_accounts",
    "heavy",
    "docker",
    "host_disk_warn_gb",
    "host_disk_critical_gb",
    "board",
    "review_policy",
    "secrets_scan",
    "queue",
    "activity",
    "mail",
    "seats",
];

/// Quota pacing for dispatch; percentages are percent *used*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchQuota {
    pub enabled: bool,
    pub soft_ceiling_percent: u32,
    pub hard_ceiling_percent: u32,
    pub at_ceiling_limit: u32,
}

impl Default for DispatchQuota {
    fn default() -> Self {
        Self {
            enabled: true,
            soft_ceiling_percent: 88,
            hard_ceiling_percent: 93,
            at_ceiling_limit: 1,
        }
    }
}

fn parse_dispatch_quota(
    root: &Table,
    warnings: &mut Vec<String>,
) -> Result<DispatchQuota, ConfigError> {
    let defaults = DispatchQuota::default();
    let Some(value) = root.get("dispatch_quota") else {
        return Ok(defaults);
    };
    let table = value
        .as_table()
        .ok_or_else(|| bad_type("<config>", "dispatch_quota", "table", value))?;
    warn_unknown_keys(
        table,
        "dispatch_quota",
        &[
            "enabled",
            "soft_ceiling_percent",
            "hard_ceiling_percent",
            "at_ceiling_limit",
        ],
        warnings,
    );
    let policy = DispatchQuota {
        enabled: bool_with_default(table, "dispatch_quota", "enabled", defaults.enabled)?,
        soft_ceiling_percent: u32_with_default(
            table,
            "dispatch_quota",
            "soft_ceiling_percent",
            1,
            defaults.soft_ceiling_percent,
        )?,
        hard_ceiling_percent: u32_with_default(
            table,
            "dispatch_quota",
            "hard_ceiling_percent",
            1,
            defaults.hard_ceiling_percent,
        )?,
        at_ceiling_limit: u32_with_default(
            table,
            "dispatch_quota",
            "at_ceiling_limit",
            1,
            defaults.at_ceiling_limit,
        )?,
    };
    if policy.soft_ceiling_percent > policy.hard_ceiling_percent
        || policy.hard_ceiling_percent > 100
    {
        return Err(ConfigError::new(
            "dispatch_quota requires 1 <= soft_ceiling_percent <= hard_ceiling_percent <= 100",
        ));
    }
    Ok(policy)
}

/// Inclusive upper bound for `[heavy]` pool capacities, per-project caps, and
/// the extra slots of a `heavy grant`.
pub const HEAVY_SLOT_CAPACITY_MAX: u32 = 8;

/// Accident guard for remote `heavy run` calls from dispatched lanes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LaneRemote {
    #[default]
    Allow,
    Refuse,
}

/// `production_hosts` guards lanes, so an entry that could never match a
/// connection is an error instead of a host that is silently left open.
fn parse_production_hosts(table: &Table, scope: &str) -> Result<Vec<String>, ConfigError> {
    let hosts = optional_str_list(table, scope, "production_hosts")?.unwrap_or_default();
    for host in &hosts {
        // An IPv6 address has two colons or more; a single one is a port.
        if host.is_empty()
            || host.starts_with('-')
            || host.matches(':').count() == 1
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:%".contains(&b))
        {
            return Err(ConfigError::new(format!(
                "{scope}: production_hosts entry {host:?} must be a host name, an ssh alias or \
                 an IP address using letters, digits, '.', '_', '-', ':' or '%', without a user \
                 or a port; every port is covered"
            )));
        }
    }
    Ok(hosts)
}

fn parse_lane_remote(table: &Table, scope: &str) -> Result<Option<LaneRemote>, ConfigError> {
    optional_str(table, scope, "lane_remote")?
        .map(|raw| match raw.as_str() {
            "allow" => Ok(LaneRemote::Allow),
            "refuse" => Ok(LaneRemote::Refuse),
            _ => Err(ConfigError::new(format!(
                "{scope}: lane_remote must be \"allow\" or \"refuse\", got {raw:?}"
            ))),
        })
        .transpose()
}

/// Heavy command admission. Capacity per pool is `0..=8`; `0` disables the pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heavy {
    /// Fleet default; a project's `lane_remote` overrides it.
    pub lane_remote: LaneRemote,
    pub local_slots: u32,
    pub remote_slots: u32,
    pub per_project_held: u32,
    pub per_project_waiting: u32,
    /// Operator-owned SSH alias; never emitted in status output.
    pub build_host: Option<String>,
    /// Optional cross-state-directory lock; off by default.
    pub host_lock: Option<PathBuf>,
    pub default_wait: std::time::Duration,
    /// Optional local-pool free-space floor in bytes. `None` is unset/`off`.
    pub local_min_free: Option<u64>,
    /// Optional wall-clock bound for an admitted remote run. `None` is unset/`off`.
    pub remote_max_runtime: Option<std::time::Duration>,
    /// When true, probe `build_host` reachability before enqueueing a remote run.
    pub remote_probe: bool,
    /// Optional 5-minute load limit on `build_host`, checked before a remote
    /// `heavy run` takes its slot. `None` is unset/`off`.
    pub remote_max_load: Option<u32>,
    /// Opt-in operator-owned scripts, keyed by registered project name.
    pub suites: BTreeMap<String, PathBuf>,
    /// Fixed fleet queue location for the privileged suite broker.
    pub suite_state_dir: Option<PathBuf>,
}

impl Default for Heavy {
    fn default() -> Self {
        Self {
            lane_remote: LaneRemote::Allow,
            local_slots: 1,
            remote_slots: 1,
            per_project_held: 1,
            per_project_waiting: 1,
            build_host: None,
            host_lock: None,
            default_wait: std::time::Duration::from_secs(30 * 60),
            local_min_free: None,
            remote_max_runtime: None,
            remote_probe: false,
            remote_max_load: None,
            suites: BTreeMap::new(),
            suite_state_dir: None,
        }
    }
}

/// Parse a finite, positive heavy wait: integer s/m/h/d components, at most 30d.
/// Shared by `[heavy] default_wait` and the CLI's `--wait`.
pub fn heavy_wait_duration(raw: &str) -> Result<std::time::Duration, ConfigError> {
    let invalid = || {
        ConfigError::new(
            "heavy wait must be a positive duration such as 30m, 2h, or 1h30m (at most 30d)",
        )
    };
    let mut rest = raw;
    let mut seconds = 0u64;
    while !rest.is_empty() {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 || digits == rest.len() {
            return Err(invalid());
        }
        let number = rest[..digits].parse::<u64>().map_err(|_| invalid())?;
        let unit = match rest.as_bytes()[digits] {
            b's' => 1,
            b'm' => 60,
            b'h' => 3600,
            b'd' => 86_400,
            _ => return Err(invalid()),
        };
        seconds = number
            .checked_mul(unit)
            .and_then(|n| seconds.checked_add(n))
            .ok_or_else(invalid)?;
        if seconds > 30 * 86_400 {
            return Err(invalid());
        }
        rest = &rest[digits + 1..];
    }
    if seconds == 0 {
        return Err(invalid());
    }
    Ok(std::time::Duration::from_secs(seconds))
}

/// Parse a positive `[heavy] local_min_free` size: whole 1024-based
/// `B`/`K`/`M`/`G`/`T` units, such as `20G`. `"off"` is handled by the caller.
pub fn heavy_size_bytes(raw: &str) -> Result<u64, ConfigError> {
    let invalid = || {
        ConfigError::new(
            "heavy local_min_free must be a positive size such as 20G, 512M, or 1T (1024-based B/K/M/G/T), or \"off\"",
        )
    };
    let bytes = raw.as_bytes();
    let (digits, unit) = match bytes.split_last() {
        Some((unit, digits)) if !digits.is_empty() && digits.iter().all(u8::is_ascii_digit) => {
            (digits, *unit)
        }
        _ => return Err(invalid()),
    };
    let number = std::str::from_utf8(digits)
        .ok()
        .and_then(|digits| digits.parse::<u64>().ok())
        .ok_or_else(invalid)?;
    let shift = match unit {
        b'B' | b'b' => 0,
        b'K' | b'k' => 10,
        b'M' | b'm' => 20,
        b'G' | b'g' => 30,
        b'T' | b't' => 40,
        _ => return Err(invalid()),
    };
    let scale = 1u64.checked_shl(shift).ok_or_else(invalid)?;
    let bytes = number.checked_mul(scale).ok_or_else(invalid)?;
    if bytes == 0 {
        return Err(invalid());
    }
    Ok(bytes)
}

/// Format a byte count using the same 1024-based units [`heavy_size_bytes`]
/// accepts, picking the largest unit that divides evenly.
pub fn format_heavy_size(bytes: u64) -> String {
    const UNITS: [(u32, char); 5] = [(40, 'T'), (30, 'G'), (20, 'M'), (10, 'K'), (0, 'B')];
    for (shift, letter) in UNITS {
        let unit = 1u64 << shift;
        if bytes >= unit && bytes.is_multiple_of(unit) {
            return format!("{}{letter}", bytes / unit);
        }
    }
    format!("{bytes}B")
}

fn parse_heavy(
    root: &Table,
    projects: &BTreeMap<String, Project>,
    warnings: &mut Vec<String>,
) -> Result<Heavy, ConfigError> {
    let Some(value) = root.get("heavy") else {
        return Ok(Heavy::default());
    };
    let table = require_table(value, "heavy")?;
    warn_unknown_keys(
        table,
        "heavy",
        &[
            "local_slots",
            "remote_slots",
            "lane_remote",
            "per_project_held",
            "per_project_waiting",
            "build_host",
            "host_lock",
            "default_wait",
            "local_min_free",
            "remote_max_runtime",
            "remote_probe",
            "remote_max_load",
            "suites",
            "suite_state_dir",
        ],
        warnings,
    );
    let local_slots = u32_with_default(table, "heavy", "local_slots", 0, 1)?;
    let remote_slots = u32_with_default(table, "heavy", "remote_slots", 0, 1)?;
    if local_slots > HEAVY_SLOT_CAPACITY_MAX || remote_slots > HEAVY_SLOT_CAPACITY_MAX {
        return Err(ConfigError::new(format!(
            "heavy: local_slots and remote_slots must be 0..={HEAVY_SLOT_CAPACITY_MAX}"
        )));
    }
    let per_project_held = u32_with_default(table, "heavy", "per_project_held", 0, 1)?;
    let per_project_waiting = u32_with_default(table, "heavy", "per_project_waiting", 0, 1)?;
    if per_project_held > HEAVY_SLOT_CAPACITY_MAX || per_project_waiting > HEAVY_SLOT_CAPACITY_MAX {
        return Err(ConfigError::new(format!(
            "heavy: per_project_held and per_project_waiting must be 0..={HEAVY_SLOT_CAPACITY_MAX}"
        )));
    }
    let build_host = optional_str(table, "heavy", "build_host")?;
    if build_host.as_deref().is_some_and(|alias| {
        alias.is_empty()
            || alias.starts_with('-')
            || !alias
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }) {
        return Err(ConfigError::new(
            "heavy: build_host must be an SSH alias using letters, digits, '.', '_', or '-'",
        ));
    }
    let host_lock = optional_str(table, "heavy", "host_lock")?.map(PathBuf::from);
    if host_lock.as_ref().is_some_and(|path| !path.is_absolute()) {
        return Err(ConfigError::new(
            "heavy: host_lock must be an absolute path",
        ));
    }
    let suite_state_dir = optional_str(table, "heavy", "suite_state_dir")?.map(PathBuf::from);
    if suite_state_dir.as_ref().is_some_and(|path| {
        !path.is_absolute()
            || path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
    }) {
        return Err(ConfigError::new(
            "heavy: suite_state_dir must be an absolute path with no '..' components",
        ));
    }
    let default_wait = optional_str(table, "heavy", "default_wait")?
        .map(|raw| heavy_wait_duration(&raw))
        .transpose()?
        .unwrap_or_else(|| Heavy::default().default_wait);
    let local_min_free = match optional_str(table, "heavy", "local_min_free")? {
        None => None,
        Some(raw) if raw.eq_ignore_ascii_case("off") => None,
        Some(raw) => Some(heavy_size_bytes(&raw)?),
    };
    let remote_max_runtime = match optional_str(table, "heavy", "remote_max_runtime")? {
        None => None,
        Some(raw) if raw.eq_ignore_ascii_case("off") => None,
        Some(raw) => Some(heavy_wait_duration(&raw)?),
    };
    let remote_probe = bool_with_default(table, "heavy", "remote_probe", false)?;
    let remote_max_load = match table.get("remote_max_load") {
        None => None,
        Some(Value::String(raw)) if raw.eq_ignore_ascii_case("off") => None,
        Some(value) => Some(
            value
                .as_integer()
                .and_then(|limit| u32::try_from(limit).ok())
                .filter(|limit| *limit > 0)
                .ok_or_else(|| {
                    ConfigError::new(
                        "heavy: remote_max_load must be a positive whole number such as 48, or \"off\"",
                    )
                })?,
        ),
    };
    let mut suites = BTreeMap::new();
    if let Some(value) = table.get("suites") {
        for (name, value) in require_table(value, "heavy.suites")? {
            let scope = format!("heavy.suites.{name}");
            if !projects.contains_key(name) {
                return Err(ConfigError::new(format!(
                    "{scope}: unknown project {name:?}"
                )));
            }
            let suite = require_table(value, &scope)?;
            warn_unknown_keys(suite, &scope, &["script"], warnings);
            let script = PathBuf::from(require_str(suite, &scope, "script")?);
            if script.as_os_str().is_empty()
                || script.is_absolute()
                || script
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
            {
                return Err(ConfigError::new(format!("{scope}: script must be relative beneath the main checkout with no '..' components")));
            }
            suites.insert(name.clone(), script);
        }
    }
    Ok(Heavy {
        lane_remote: parse_lane_remote(table, "heavy")?.unwrap_or_default(),
        local_slots,
        remote_slots,
        per_project_held,
        per_project_waiting,
        build_host,
        host_lock,
        default_wait,
        local_min_free,
        remote_max_runtime,
        remote_probe,
        remote_max_load,
        suites,
        suite_state_dir,
    })
}

/// `[docker]`: configuration for read-only Docker probes (`dockerreport`,
/// `hostdisk`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Docker {
    /// Docker context name passed as `--context <name>` to every read-only
    /// `docker` probe. `None` (absent or empty) disables Docker probes
    /// rather than falling back to the default context.
    pub context: Option<String>,
}

const DOCKER_KEYS: &[&str] = &["context"];

fn parse_docker(root: &Table, warnings: &mut Vec<String>) -> Result<Docker, ConfigError> {
    let Some(value) = root.get("docker") else {
        return Ok(Docker::default());
    };
    let table = require_table(value, "docker")?;
    warn_unknown_keys(table, "docker", DOCKER_KEYS, warnings);
    let context = optional_str(table, "docker", "context")?
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    Ok(Docker { context })
}

/// `[queue]`: the fleet dispatch queue (card `20261208-b-b9ced6`,
/// `docs/proposals/dispatch-queue.md` §2.4). The table is optional; a
/// config without it gets [`QueueSettings::default`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueSettings {
    /// When true (the default), a `dispatch --yes` at fleet, project, or
    /// own-queue cap parks a frozen ticket instead of refusing, and `sweep`
    /// and `tasks --reconcile` start it once there is room. `false` (or
    /// `dispatch --no-queue`) restores the refusal.
    pub enabled: bool,
    /// Running fleet workers one project may hold before its later fleet
    /// tickets yield to another project's. `0` disables that skip.
    pub max_per_project: u32,
    /// After starting one project's ticket, prefer another project's.
    pub round_robin: bool,
    /// Ticket order. Only `"fifo"` is accepted in v1.
    pub tie_order: String,
}

impl Default for QueueSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            max_per_project: 1,
            round_robin: true,
            tie_order: "fifo".to_string(),
        }
    }
}

const QUEUE_KEYS: &[&str] = &["enabled", "max_per_project", "round_robin", "tie_order"];

fn parse_queue(root: &Table, warnings: &mut Vec<String>) -> Result<QueueSettings, ConfigError> {
    let Some(value) = root.get("queue") else {
        return Ok(QueueSettings::default());
    };
    let scope = "queue";
    let table = require_table(value, scope)?;
    warn_unknown_keys(table, scope, QUEUE_KEYS, warnings);
    let defaults = QueueSettings::default();
    let enabled = bool_with_default(table, scope, "enabled", defaults.enabled)?;
    let max_per_project =
        u32_with_default(table, scope, "max_per_project", 0, defaults.max_per_project)?;
    let round_robin = bool_with_default(table, scope, "round_robin", defaults.round_robin)?;
    let tie_order = optional_str(table, scope, "tie_order")?.unwrap_or(defaults.tie_order);
    if tie_order != "fifo" {
        return Err(ConfigError::new(format!(
            "{scope}: tie_order must be \"fifo\", got {tie_order:?}"
        )));
    }
    Ok(QueueSettings {
        enabled,
        max_per_project,
        round_robin,
        tie_order,
    })
}

/// The whole loaded, validated `config.toml` (spec-config.md §B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub accounts: BTreeMap<String, Account>,
    pub roles: BTreeMap<Role, RoleSettings>,
    pub projects: BTreeMap<String, Project>,
    /// Projects whose own `.multiverse/roster.toml` still names a retired
    /// role key, keyed by project name. Such a project's `chains` hold only
    /// what `config.toml` says, without its unread overrides, so nothing may
    /// be dispatched on them — see [`Config::blocked_project_refusal`].
    pub blocked_projects: BTreeMap<String, BlockedRoster>,
    /// The `config.toml` chains a project's own `.multiverse/roster.toml`
    /// replaced, keyed by project name. A role `config.toml` gives no chain,
    /// or an empty one, is absent. For diagnosis only: dispatch reads
    /// [`Project::chains`]. See [`crate::roster::vendors_outside_fleet_chain`].
    pub replaced_chains: BTreeMap<String, BTreeMap<Role, Vec<String>>>,
    /// `projects`' keys in the order `[projects.<name>]` tables were
    /// declared in `config.toml`, not `projects`' own alphabetical
    /// `BTreeMap` order. Python iterates `config.projects` in
    /// declaration order for fleet-wide views (e.g. `backlog list`
    /// across every project); a caller that needs that order — rather
    /// than alphabetical — should iterate this `Vec` and index into
    /// `projects`, instead of calling `projects.values()`.
    pub project_order: Vec<String>,
    /// Optional worker environment paths, parsed apart from `Project` like
    /// placement settings so existing project construction stays compatible.
    pub lane_env_files: BTreeMap<String, PathBuf>,
    pub lend_interactive_to_workers: bool,
    pub max_concurrent: u32,
    pub awaiting_lease_minutes: u32,
    /// How much longer, once per dispatch, a start check waits for a pane
    /// still at a folder-trust or permission screen when its wait ends.
    /// Default 120; `0` turns that wait off.
    pub start_screen_wait_seconds: u32,
    /// Minutes after launch before `sweep` and `workers` read a running
    /// lane's screen for a shell, a `quote>` line, an unanswered prompt or
    /// an empty pane. At least 1, default 5. Report only.
    pub liveness_check_after_minutes: u32,
    pub dispatch_min_quota_percent: u32,
    pub dispatch_quota: DispatchQuota,
    /// Weekly-window percent *used* at or above which `sweep --tick` parks
    /// every project whose Nexus runs on that pool (card
    /// `20261130-b-f39dae`). 1-100, default 90. Separate from
    /// [`Config::dispatch_min_quota_percent`], which is a percent-*left*
    /// floor for new dispatch, not a wrap.
    pub quota_wrap_percent_used: u32,
    /// Accounts a quota-parked Nexus may resume on immediately, in the
    /// order `sweep --tick` tries them (card `20261130-b-f39dae`, slice 4).
    /// Resolved at load: an unset `quota_backup_accounts` defaults to every
    /// other account of the interactive seat's `kind`, in `config.toml`
    /// declaration order; an explicit empty list disables backups. Never
    /// names the interactive seat itself.
    pub quota_backup_accounts: Vec<String>,
    pub heavy: Heavy,
    pub docker: Docker,
    pub host_disk_warn_gb: u32,
    pub host_disk_critical_gb: u32,
    pub board: Board,
    pub review_policy: ReviewPolicy,
    pub secrets_scan: SecretsScan,
    /// `[queue]`: the fleet dispatch queue.
    pub queue: QueueSettings,
    pub activity_pairs: BTreeMap<String, Vec<String>>,
    pub mail_pairs: BTreeMap<String, Vec<String>>,
    /// Each project's single-seat placement keys (`seat`, `queue`,
    /// `max_lanes`, `seat_caps`, `borrow_critic`), keyed by project name —
    /// read through [`Config::placement`].
    pub placements: BTreeMap<String, ProjectPlacement>,
    /// Each project's optional `[projects.<name>.github]` table, keyed by
    /// project name — read through [`Config::github`]. A missing table is
    /// omitted; the probe then mirrors `origin`/`main` when that remote
    /// exists.
    pub github: BTreeMap<String, ProjectGithub>,
    /// `[seats.<seat>]` operator ceilings, keyed by account name.
    pub seats: BTreeMap<String, SeatSettings>,
    /// Unknown-key and non-default-risk-area warnings collected while
    /// loading — never fatal, matching `Config.config_warnings`
    /// (regression `f288e9b`).
    pub warnings: Vec<String>,
    pub source_path: PathBuf,
}

/// Reads and validates the config at `path`. Refuses with a
/// [`ConfigError`] naming `path` if it is missing or malformed
/// (`config.py:2875-2895`).
pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
    let content = fs::read_to_string(path).map_err(|e| {
        ConfigError::at(
            path,
            format!(
                "could not read config (see config.example.toml, or set MULTIVERSE_CONFIG): {e}"
            ),
        )
    })?;
    load_config_str(&content, path)
}

/// Whether `key` is a retired spelling only. `council`'s key is both legacy
/// and current (the rename left it unchanged), so `is_legacy_key` alone
/// would wrongly read it as retired.
pub(crate) fn is_retired_role_key(key: &str) -> bool {
    Role::is_legacy_key(key) && Role::from_config_key(key).is_err()
}

/// Checks a rewritten config or roster for valid TOML and remaining retired
/// role keys. This does not validate settings, read environment variables, or
/// access the filesystem, so incomplete configurations can still be migrated.
pub fn validate_role_key_rewrite(content: &str, path: &Path) -> Result<(), ConfigError> {
    let root: Table = content
        .parse()
        .map_err(|e| ConfigError::at(path, format!("malformed TOML: {e}")))?;
    let check_key = |key: &str, scope: &str| {
        if is_retired_role_key(key) {
            Err(ConfigError::at(
                path,
                format!(
                    "{scope}: {key:?} is a retired role key; run the config migrator \
                     (`multiverse config migrate`) before loading this file"
                ),
            ))
        } else {
            Ok(())
        }
    };
    let check_table = |table: Option<&Table>, scope: &str| -> Result<(), ConfigError> {
        if let Some(table) = table {
            for key in table.keys() {
                check_key(key, scope)?;
            }
        }
        Ok(())
    };

    check_table(root.get("roles").and_then(Value::as_table), "roles")?;
    check_table(root.get("chains").and_then(Value::as_table), "chains")?;
    if let Some(projects) = root.get("projects").and_then(Value::as_table) {
        for (name, project) in projects {
            check_table(
                project.get("chains").and_then(Value::as_table),
                &format!("projects.{name}.chains"),
            )?;
        }
    }
    if let Some(accounts) = root.get("accounts").and_then(Value::as_table) {
        for (name, account) in accounts {
            if let Some(keys) = account.get("roles_allowed").and_then(Value::as_array) {
                for key in keys.iter().filter_map(Value::as_str) {
                    check_key(key, &format!("accounts.{name}.roles_allowed"))?;
                }
            }
        }
    }
    Ok(())
}

/// `load_config`'s parse/validate core, given the file's contents
/// directly — split out so tests do not need a real file on disk for
/// every case.
pub fn load_config_str(content: &str, path: &Path) -> Result<Config, ConfigError> {
    let root: Table = content
        .parse()
        .map_err(|e| ConfigError::at(path, format!("malformed TOML: {e}")))?;

    let mut warnings = Vec::new();
    warn_unknown_keys(&root, "<config>", TOP_LEVEL_KEYS, &mut warnings);

    let mut accounts = BTreeMap::new();
    if let Some(accounts_value) = root.get("accounts") {
        let accounts_table = require_table(accounts_value, "accounts")
            .map_err(|e| ConfigError::at(path, e.message()))?;
        for (name, value) in accounts_table {
            let account = parse_account(name, value, &mut warnings)
                .map_err(|e| ConfigError::at(path, e.message()))?;
            accounts.insert(name.clone(), account);
        }
    }

    let mut roles = BTreeMap::new();
    if let Some(roles_value) = root.get("roles") {
        let roles_table =
            require_table(roles_value, "roles").map_err(|e| ConfigError::at(path, e.message()))?;
        for (key, value) in roles_table {
            if is_retired_role_key(key) {
                return Err(ConfigError::at(
                    path,
                    format!(
                        "roles.{key}: {key:?} is a retired role key; run the config migrator \
                         (`multiverse config migrate`) to rewrite it before loading this file"
                    ),
                ));
            }
            let role = Role::from_config_key(key)
                .map_err(|e| ConfigError::at(path, format!("roles.{key}: {e}")))?;
            let settings = parse_role_settings(role, value, &mut warnings)
                .map_err(|e| ConfigError::at(path, e.message()))?;
            roles.insert(role, settings);
        }
    }

    let mut projects = BTreeMap::new();
    let mut lane_env_files = BTreeMap::new();
    if let Some(projects_value) = root.get("projects") {
        let projects_table = require_table(projects_value, "projects")
            .map_err(|e| ConfigError::at(path, e.message()))?;
        // Resolved once, only when `[projects.multiverse]` is present and
        // omits `path` — `config_state_dir_from_env` reads real process
        // environment, so this stays untouched for every config that
        // either has no hub project or gives it an explicit `path`.
        let hub_default_path = projects_table
            .get(HUB_PROJECT_NAME)
            .and_then(Value::as_table)
            .filter(|t| !t.contains_key("path"))
            .map(|_| default_home_path(&config_state_dir_from_env(path)));
        for (name, value) in projects_table {
            let hub_default = (name == HUB_PROJECT_NAME)
                .then_some(hub_default_path.as_deref())
                .flatten();
            let project = parse_project(name, value, &mut warnings, hub_default)
                .map_err(|e| ConfigError::at(path, e.message()))?;
            let table = value.as_table().expect("parse_project checked the table");
            if let Some(raw) = optional_str(table, &format!("projects.{name}"), "lane_env_file")
                .map_err(|e| ConfigError::at(path, e.message()))?
            {
                let env_path = PathBuf::from(raw);
                if !env_path.is_absolute()
                    || env_path
                        .components()
                        .any(|c| c == std::path::Component::ParentDir)
                {
                    return Err(ConfigError::at(path, format!(
                        "projects.{name}.lane_env_file: must be an absolute path without .. components"
                    )));
                }
                lane_env_files.insert(name.clone(), env_path);
            }
            projects.insert(name.clone(), project);
        }
    }
    let project_order = project_declaration_order(content, &projects);

    let lend_interactive_to_workers =
        bool_with_default(&root, "<config>", "lend_interactive_to_workers", false)
            .map_err(|e| ConfigError::at(path, e.message()))?;
    let max_concurrent = u32_with_default(&root, "<config>", "max_concurrent", 1, 3)
        .map_err(|e| ConfigError::at(path, e.message()))?;
    let awaiting_lease_minutes =
        u32_with_default(&root, "<config>", "awaiting_lease_minutes", 1, 60)
            .map_err(|e| ConfigError::at(path, e.message()))?;
    let start_screen_wait_seconds =
        u32_with_default(&root, "<config>", "start_screen_wait_seconds", 0, 120)
            .map_err(|e| ConfigError::at(path, e.message()))?;
    let liveness_check_after_minutes =
        u32_with_default(&root, "<config>", "liveness_check_after_minutes", 1, 5)
            .map_err(|e| ConfigError::at(path, e.message()))?;
    let dispatch_min_quota_percent =
        u32_with_default(&root, "<config>", "dispatch_min_quota_percent", 0, 5)
            .map_err(|e| ConfigError::at(path, e.message()))?;
    if dispatch_min_quota_percent > 100 {
        return Err(ConfigError::at(
            path,
            format!("dispatch_min_quota_percent must be 0-100, got {dispatch_min_quota_percent}"),
        ));
    }
    let dispatch_quota = parse_dispatch_quota(&root, &mut warnings)
        .map_err(|e| ConfigError::at(path, e.message()))?;
    let quota_wrap_percent_used =
        u32_with_default(&root, "<config>", "quota_wrap_percent_used", 1, 90)
            .map_err(|e| ConfigError::at(path, e.message()))?;
    if quota_wrap_percent_used > 100 {
        return Err(ConfigError::at(
            path,
            format!("quota_wrap_percent_used must be 1-100, got {quota_wrap_percent_used}"),
        ));
    }
    let quota_backup_accounts = optional_str_list(&root, "<config>", "quota_backup_accounts")
        .map_err(|e| ConfigError::at(path, e.message()))?;
    let quota_backup_accounts =
        resolve_quota_backup_accounts(content, &accounts, quota_backup_accounts)
            .map_err(|e| ConfigError::at(path, e.message()))?;
    let heavy = parse_heavy(&root, &projects, &mut warnings)
        .map_err(|e| ConfigError::at(path, e.message()))?;
    let docker =
        parse_docker(&root, &mut warnings).map_err(|e| ConfigError::at(path, e.message()))?;
    let host_disk_warn_gb = u32_with_default(&root, "<config>", "host_disk_warn_gb", 1, 30)
        .map_err(|e| ConfigError::at(path, e.message()))?;
    let host_disk_critical_gb = u32_with_default(&root, "<config>", "host_disk_critical_gb", 1, 15)
        .map_err(|e| ConfigError::at(path, e.message()))?;
    if host_disk_critical_gb >= host_disk_warn_gb {
        return Err(ConfigError::at(
            path,
            format!(
                "host_disk_critical_gb ({host_disk_critical_gb}) must be < host_disk_warn_gb ({host_disk_warn_gb})"
            ),
        ));
    }

    let board = match root.get("board") {
        Some(v) => parse_board(v, &mut warnings).map_err(|e| ConfigError::at(path, e.message()))?,
        None => Board::default(),
    };

    let review_policy = match root.get("review_policy") {
        Some(v) => {
            parse_review_policy(v, &mut warnings).map_err(|e| ConfigError::at(path, e.message()))?
        }
        None => ReviewPolicy::default(),
    };

    let secrets_scan = match root.get("secrets_scan") {
        Some(v) => {
            parse_secrets_scan(v, &mut warnings).map_err(|e| ConfigError::at(path, e.message()))?
        }
        None => SecretsScan::default(),
    };

    let queue =
        parse_queue(&root, &mut warnings).map_err(|e| ConfigError::at(path, e.message()))?;

    let activity_pairs = match root.get("activity") {
        Some(v) => {
            let t = require_table(v, "activity").map_err(|e| ConfigError::at(path, e.message()))?;
            warn_unknown_keys(t, "activity", ACTIVITY_KEYS, &mut warnings);
            match t.get("pairs") {
                Some(p) => parse_pairs(p, "activity.pairs")
                    .map_err(|e| ConfigError::at(path, e.message()))?,
                None => BTreeMap::new(),
            }
        }
        None => BTreeMap::new(),
    };
    let mail_pairs = match root.get("mail") {
        Some(v) => {
            let t = require_table(v, "mail").map_err(|e| ConfigError::at(path, e.message()))?;
            warn_unknown_keys(t, "mail", MAIL_KEYS, &mut warnings);
            match t.get("pairs") {
                Some(p) => {
                    parse_pairs(p, "mail.pairs").map_err(|e| ConfigError::at(path, e.message()))?
                }
                None => BTreeMap::new(),
            }
        }
        None => BTreeMap::new(),
    };

    let placements = parse_project_placements(&root, &accounts)
        .map_err(|e| ConfigError::at(path, e.message()))?;
    let github = parse_project_github_tables(&root, &mut warnings)
        .map_err(|e| ConfigError::at(path, e.message()))?;
    let seats = parse_seat_settings(&root, &accounts, &mut warnings)
        .map_err(|e| ConfigError::at(path, e.message()))?;

    let config = Config {
        accounts,
        roles,
        projects,
        blocked_projects: BTreeMap::new(),
        replaced_chains: BTreeMap::new(),
        project_order,
        lane_env_files,
        lend_interactive_to_workers,
        max_concurrent,
        awaiting_lease_minutes,
        start_screen_wait_seconds,
        liveness_check_after_minutes,
        dispatch_min_quota_percent,
        dispatch_quota,
        quota_wrap_percent_used,
        quota_backup_accounts,
        heavy,
        docker,
        host_disk_warn_gb,
        host_disk_critical_gb,
        board,
        review_policy,
        secrets_scan,
        queue,
        activity_pairs,
        mail_pairs,
        placements,
        github,
        seats,
        warnings,
        source_path: path.to_path_buf(),
    };

    validate_cross_cutting(config, path)
}

/// Everything that needs the whole config parsed first
/// (spec-config.md §B, "cross-cutting checks").
fn validate_cross_cutting(mut config: Config, path: &Path) -> Result<Config, ConfigError> {
    at(validate_account_shorts(&config), path)?;
    at(validate_pool_config_dir_collapse(&config), path)?;
    at(validate_interactive_seats(&config), path)?;
    at(validate_project_paths_and_shorts(&config), path)?;
    at(validate_project_previous_names(&config), path)?;
    merge_project_rosters(&mut config)?;
    merge_hub_activity_pairs(&mut config);
    at(validate_chains(&config), path)?;
    at(validate_slots(&config), path)?;
    at(validate_activity_mail_referential(&config), path)?;
    at(validate_dashboard_tab_projects(&config, path), path)?;
    Ok(config)
}

/// Decided change 2 (`20261108-b-81cb2b`): a configured `multiverse`
/// project is implicitly paired with every other project for activity —
/// `<project> -> multiverse` and `multiverse -> <project>` both permitted
/// without the user writing either direction in `[activity.pairs]`.
/// Merged into whatever the user did write, never replacing it: an
/// explicit pair naming the hub is left as configured (this only adds a
/// missing direction, it never removes one), and a pair between two
/// ordinary projects is untouched — deny-by-default still holds there.
/// `mail_pairs` is not touched; this task's brief scopes the implicit
/// pairing to activity only.
fn merge_hub_activity_pairs(config: &mut Config) {
    if !config.projects.contains_key(HUB_PROJECT_NAME) {
        return;
    }
    let others: Vec<String> = config
        .projects
        .keys()
        .filter(|name| name.as_str() != HUB_PROJECT_NAME)
        .cloned()
        .collect();
    for other in &others {
        let recipients = config.activity_pairs.entry(other.clone()).or_default();
        if !recipients.iter().any(|r| r == HUB_PROJECT_NAME) {
            recipients.push(HUB_PROJECT_NAME.to_string());
        }
    }
    let from_hub = config
        .activity_pairs
        .entry(HUB_PROJECT_NAME.to_string())
        .or_default();
    for other in &others {
        if !from_hub.contains(other) {
            from_hub.push(other.clone());
        }
    }
}

/// Merges each project's `<path>/.multiverse/roster.toml` chain
/// overrides into that project's global `chains`, **replacing** a
/// named role's chain entirely rather than merging the two lists
/// (finding 4; Python's `_load_local_chain_overrides` +
/// `chains.update(local_overrides)`, `config.py:2004-2071,2396-2402`).
/// Runs before [`validate_chains`] so a locally overridden chain is
/// checked by the exact same referential/interactive-seat rule a
/// global one is, with the exact same message
/// ([`crate::roster`]'s module docs). A project with a placeholder
/// path is skipped — there is no real directory to read a roster
/// from — and a project with no roster file, or no override for a
/// given role, is unaffected for that role. A roster with a retired role
/// key blocks its own project ([`Config::blocked_projects`]) and leaves the
/// rest of the fleet loadable; any other roster error refuses the config,
/// including when the same file also names a retired key.
fn merge_project_rosters(config: &mut Config) -> Result<(), ConfigError> {
    let names: Vec<String> = config.projects.keys().cloned().collect();
    for name in names {
        let raw = match config.projects[&name].path.value() {
            Some(raw) => raw.to_string(),
            None => continue,
        };
        let roster_path = Path::new(&raw).join(".multiverse").join("roster.toml");
        match crate::roster::load_project_roster(&roster_path, config, &name)? {
            ProjectRoster::Absent => {}
            ProjectRoster::Loaded(roster) => {
                let chains = &mut config
                    .projects
                    .get_mut(&name)
                    .expect("name was just read from this map's own keys")
                    .chains;
                let mut replaced = BTreeMap::new();
                for (role, chain) in roster.chains {
                    if let Some(fleet) = chains.insert(role, chain).filter(|c| !c.is_empty()) {
                        replaced.insert(role, fleet);
                    }
                }
                if !replaced.is_empty() {
                    config.replaced_chains.insert(name, replaced);
                }
            }
            ProjectRoster::Blocked(blocked) => {
                config.blocked_projects.insert(name, blocked);
            }
        }
    }
    Ok(())
}

fn at(result: Result<(), ConfigError>, path: &Path) -> Result<(), ConfigError> {
    result.map_err(|e| ConfigError::at(path, e.message()))
}

fn validate_account_shorts(config: &Config) -> Result<(), ConfigError> {
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for account in config.accounts.values() {
        if let Some(prior) = seen.insert(&account.short, &account.name) {
            return Err(ConfigError::new(format!(
                "accounts {prior:?} and {:?} both resolve to short {:?}",
                account.name, account.short
            )));
        }
    }
    Ok(())
}

fn validate_pool_config_dir_collapse(config: &Config) -> Result<(), ConfigError> {
    let mut pool_dirs: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    for account in config.accounts.values() {
        let dir = account.config_dir.as_raw();
        if let Some((prior_name, prior_dir)) = pool_dirs.insert(&account.pool, (&account.name, dir))
        {
            if prior_dir != dir {
                return Err(ConfigError::new(format!(
                    "accounts {prior_name:?} and {:?} share pool {:?} but point at different config_dir values",
                    account.name, account.pool
                )));
            }
        }
    }
    Ok(())
}

/// `quota_backup_accounts`, resolved: `configured` minus the interactive
/// seat and any repeat, or — when unset — every other account of the
/// interactive seat's `kind` in declaration order. An unknown name is a
/// load error, so a typo cannot silently disable a backup.
fn resolve_quota_backup_accounts(
    content: &str,
    accounts: &BTreeMap<String, Account>,
    configured: Option<Vec<String>>,
) -> Result<Vec<String>, ConfigError> {
    let seat = accounts.values().find(|account| account.interactive);
    let names = match configured {
        Some(names) => {
            if let Some(unknown) = names.iter().find(|name| !accounts.contains_key(*name)) {
                return Err(ConfigError::new(format!(
                    "quota_backup_accounts: {unknown:?} is not a configured account"
                )));
            }
            names
        }
        None => {
            let Some(seat) = seat else {
                return Ok(Vec::new());
            };
            table_declaration_order(content, "accounts", accounts)
                .into_iter()
                .filter(|name| accounts[name].kind == seat.kind)
                .collect()
        }
    };
    let mut resolved: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let is_seat = seat.is_some_and(|seat| seat.name == name);
        if !is_seat && !resolved.contains(&name) {
            resolved.push(name);
        }
    }
    Ok(resolved)
}

fn validate_interactive_seats(config: &Config) -> Result<(), ConfigError> {
    let interactive: Vec<&Account> = config.accounts.values().filter(|a| a.interactive).collect();
    if interactive.len() > 1 {
        let names: Vec<&str> = interactive.iter().map(|a| a.name.as_str()).collect();
        return Err(ConfigError::new(format!(
            "only one account may be interactive; got {}",
            names.join(", ")
        )));
    }
    Ok(())
}

fn validate_project_paths_and_shorts(config: &Config) -> Result<(), ConfigError> {
    let mut seen_paths: BTreeMap<PathBuf, &str> = BTreeMap::new();
    let mut seen_shorts: BTreeMap<&str, &str> = BTreeMap::new();
    for project in config.projects.values() {
        if let Some(short) = &project.short {
            if let Some(prior) = seen_shorts.insert(short, &project.name) {
                return Err(ConfigError::new(format!(
                    "projects {prior:?} and {:?} both use short {:?}",
                    project.name, short
                )));
            }
        }
        if let Some(raw) = project.path.value() {
            let resolved = resolve_project_path(raw);
            // A path that exists and is not a directory cannot be a
            // repo root; a path that does not exist yet is allowed — a
            // repo may simply not be cloned yet (`config.py:2642-2650`,
            // finding 3).
            if let Ok(meta) = fs::metadata(&resolved) {
                if !meta.is_dir() {
                    return Err(ConfigError::new(format!(
                        "projects.{}: path {:?} is not a directory",
                        project.name, raw
                    )));
                }
            }
            if let Some(prior) = seen_paths.insert(resolved.clone(), &project.name) {
                return Err(ConfigError::new(format!(
                    "projects {prior:?} and {:?} resolve to the same path {:?}",
                    project.name, resolved
                )));
            }
        }
    }
    Ok(())
}

/// Best-effort equivalent of Python's `Path(path).resolve()`
/// (`config.py:1666-1678`, called without `expanduser()` here since
/// `raw` is already required to be absolute by
/// [`validate_absolute_usable_string`]): symlink-resolved and
/// normalized when `raw` exists, otherwise just lexically normalized —
/// there is no filesystem entry left to resolve symlinks against, the
/// same case Python's `Path.resolve(strict=False)` falls back to.
fn resolve_project_path(raw: &str) -> PathBuf {
    let path = Path::new(raw);
    fs::canonicalize(path).unwrap_or_else(|_| normalize_lexically(path))
}

fn validate_project_previous_names(config: &Config) -> Result<(), ConfigError> {
    let mut seen_aliases: BTreeMap<&str, &str> = BTreeMap::new();
    for project in config.projects.values() {
        for prev in &project.previous_names {
            if config.projects.contains_key(prev) {
                return Err(ConfigError::new(format!(
                    "projects.{}: previous_names entry {:?} collides with active project {:?}",
                    project.name, prev, prev
                )));
            }
            if let Some(prior) = seen_aliases.insert(prev.as_str(), project.name.as_str()) {
                return Err(ConfigError::new(format!(
                    "projects {prior:?} and {:?} both claim previous_names entry {:?}",
                    project.name, prev
                )));
            }
        }
    }
    Ok(())
}

fn validate_chains(config: &Config) -> Result<(), ConfigError> {
    for project in config.projects.values() {
        for (role, accounts) in &project.chains {
            let scope = format!("projects.{}.chains.{}", project.name, role.config_key());
            validate_chain_entry(config, &scope, *role, accounts)?;
        }
    }
    Ok(())
}

/// The rule every chain entry must satisfy, wherever it is declared:
/// the global `[projects.<name>.chains]` table or a project-local
/// `.multiverse/roster.toml` override ([`crate::roster`]). Shared so
/// the two call sites cannot drift (spec-config.md §B: "Every refusal
/// above still applies to a local chain").
pub(crate) fn validate_chain_entry(
    config: &Config,
    scope: &str,
    role: Role,
    accounts: &[String],
) -> Result<(), ConfigError> {
    // No emptiness check here: an empty *global* chain is allowed
    // (finding 10, matching Python), and an empty *roster* chain is
    // already refused at `roster::load_roster_str`'s own parse step,
    // before a roster override ever reaches this shared validator.
    let role_settings = config.roles.get(&role);
    for account_name in accounts {
        let account = config.accounts.get(account_name).ok_or_else(|| {
            ConfigError::new(format!("{scope}: unknown account {account_name:?}"))
        })?;
        if let Some(settings) = role_settings {
            if !settings.models.contains_key(&account.kind) {
                return Err(ConfigError::new(format!(
                    "{scope}: account {account_name:?} is kind {:?}, which role {role} has no model for",
                    account.kind
                )));
            }
        }
        if account.interactive && role != Role::Nexus && !config.lend_interactive_to_workers {
            return Err(ConfigError::new(format!(
                "{scope}: {account_name:?} is the interactive seat; set lend_interactive_to_workers \
                 = true to let a worker role use it"
            )));
        }
    }
    Ok(())
}

fn validate_slots(config: &Config) -> Result<(), ConfigError> {
    // Summed as u64: a u32 total can wrap past the limit it is checked against.
    let summed: u64 = config
        .projects
        .values()
        .map(|p| u64::from(p.min_slots))
        .sum();
    if summed > u64::from(config.max_concurrent) {
        return Err(ConfigError::new(format!(
            "projects' min_slots sum to {summed}, which exceeds max_concurrent ({})",
            config.max_concurrent
        )));
    }
    Ok(())
}

fn validate_activity_mail_referential(config: &Config) -> Result<(), ConfigError> {
    for (label, pairs) in [
        ("activity.pairs", &config.activity_pairs),
        ("mail.pairs", &config.mail_pairs),
    ] {
        for (sender, recipients) in pairs {
            if !config.projects.contains_key(sender) {
                return Err(ConfigError::new(format!(
                    "{label}: unknown sender project {sender:?}"
                )));
            }
            for recipient in recipients {
                if !config.projects.contains_key(recipient) {
                    return Err(ConfigError::new(format!(
                        "{label}: {sender:?} names unknown recipient project {recipient:?}"
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Refuses a `dashboard_tab` entry naming a project this config does
/// not have — but only when `dashboard_tab` was written explicitly.
///
/// Python (`config.py:2482-2503`) hard-refuses with a `ConfigError` only
/// when `dashboard_tab` is present in the raw `[board]` table and names
/// an unknown project; when the key is absent, Python's own default
/// (`dashboard_tab = ["multiverse"]`) is never validated at all.
/// `Board::default()` here now defaults to an empty project list instead
/// (decided change 3, `20261108-b-81cb2b`: the hub's board is a split
/// pane `start.rs` opens, not a dashboard tab), so the default case is
/// harmless either way — skipping it entirely (no warning, no error)
/// still matches Python's "never validate an unset key" rule, while an
/// explicit, wrong `dashboard_tab` still fails loudly.
fn validate_dashboard_tab_projects(config: &Config, _path: &Path) -> Result<(), ConfigError> {
    if !config.board.dashboard_tab_explicit {
        return Ok(());
    }
    if let DashboardTab::Projects(names) = &config.board.dashboard_tab {
        if let Some(name) = names
            .iter()
            .find(|name| !config.projects.contains_key(*name))
        {
            return Err(ConfigError::new(format!(
                "board.dashboard_tab names unknown project {name:?}"
            )));
        }
    }
    Ok(())
}

impl Config {
    /// The refusal for starting any agent in `project` while its roster
    /// still names a retired role key, or `None` when it is not blocked.
    pub fn blocked_project_refusal(&self, project: &str) -> Option<String> {
        self.blocked_projects
            .get(project)
            .map(|blocked| format!("project {project:?} is blocked: {}", blocked.error))
    }

    /// If `old_name` is recorded in some configured project's `previous_names`
    /// (and is not itself an active project name), returns that project's
    /// current name.
    pub fn renamed_to(&self, old_name: &str) -> Option<&str> {
        if self.projects.contains_key(old_name) {
            return None;
        }
        self.projects.values().find_map(|project| {
            project
                .previous_names
                .iter()
                .any(|prev| prev == old_name)
                .then_some(project.name.as_str())
        })
    }

    /// Resolve a project name (either current or a recorded `previous_names`
    /// alias) to the active configured project's canonical name.
    pub fn canonical_project_name<'a>(&'a self, name: &'a str) -> Option<&'a str> {
        if self.projects.contains_key(name) {
            Some(name)
        } else {
            self.renamed_to(name)
        }
    }

    /// Recorded historical names (`previous_names`) for `project_name`, or an
    /// empty slice when none are configured.
    pub fn project_aliases(&self, project_name: &str) -> &[String] {
        self.projects
            .get(project_name)
            .map(|project| project.previous_names.as_slice())
            .unwrap_or(&[])
    }

    /// Mapping from every historical alias (`previous_names` entry) to the
    /// active project's current name.
    pub fn alias_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for project in self.projects.values() {
            for prev in &project.previous_names {
                map.insert(prev.clone(), project.name.clone());
            }
        }
        map
    }
}

impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Config({} accounts, {} roles, {} projects, from {})",
            self.accounts.len(),
            self.roles.len(),
            self.projects.len(),
            self.source_path.display()
        )
    }
}

#[cfg(test)]
fn native_fixture(text: &str) -> String {
    // Only synthetic, rooted fixture paths need a drive on Windows. JSON
    // pointers, relative paths and operator/native temporary paths stay exact.
    #[cfg(windows)]
    {
        let mut text = text.to_owned();
        for key in [
            "path",
            "config_dir",
            "usage_file",
            "auth_file",
            "lane_env_file",
            "host_lock",
            "suite_state_dir",
        ] {
            for quote in ['\'', '"'] {
                text = text.replace(&format!("{key} = {quote}/"), &format!("{key} = {quote}C:/"));
            }
        }
        text
    }
    #[cfg(unix)]
    {
        text.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_validation_accepts_incomplete_settings_without_resolving_paths() {
        let text = "[roles.builder]\nwrite_scope = 42\n\
                    [accounts.seat]\nroles_allowed = ['builder', 'council']\n\
                    [projects.multiverse]\n\
                    [projects.absent]\npath = '/does-not-exist'\n\
                    [projects.absent.chains]\nbuilder = []\n\
                    [chains]\ncouncil = 42\n";
        validate_role_key_rewrite(text, Path::new("not-present/config.toml")).unwrap();
    }

    #[test]
    fn rewrite_validation_refuses_retired_keys_in_each_role_surface() {
        let path = Path::new("not-present/config.toml");
        for role in Role::ALL {
            let old = role.legacy_config_key();
            if old == role.config_key() {
                continue;
            }
            for (text, scope) in [
                (format!("[roles.{old}]\n"), "roles"),
                (format!("roles = {{ {old} = {{}} }}\n"), "roles"),
                (format!("[chains]\n{old} = []\n"), "chains"),
                (
                    format!("projects.sample.chains.{old} = []\n"),
                    "projects.sample.chains",
                ),
                (
                    format!("accounts = {{ seat = {{ roles_allowed = ['{old}'] }} }}\n"),
                    "accounts.seat.roles_allowed",
                ),
            ] {
                let error = validate_role_key_rewrite(&text, path).unwrap_err();
                let message = error.to_string();
                assert!(message.contains("retired role key"), "{message}");
                assert!(message.contains(old), "{message}");
                assert!(message.contains(scope), "{message}");
                assert!(message.contains("not-present/config.toml"), "{message}");
            }
        }
    }

    #[test]
    fn rewrite_validation_checks_toml_but_leaves_unrelated_words_alone() {
        let path = Path::new("not-present/config.toml");
        let text = "# fixer\nmodel = 'explorer'\n\
                    [roles.council]\nnote = 'librarian'\n\
                    [projects.fixer.chains]\nbuilder = ['reviewer']\n\
                    [accounts.oracle]\nroles_allowed = ['council']\n";
        validate_role_key_rewrite(text, path).unwrap();
        let error = validate_role_key_rewrite("roles = [", path).unwrap_err();
        assert!(error.to_string().contains("malformed TOML"), "{error}");
    }

    #[test]
    fn lane_env_file_load_accepts_an_absolute_path_without_opening_it() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        let text =
            "[projects.example]\npath = '/example'\nlane_env_file = '/does-not-exist/lane.env'\n";
        let config = load_config_str(text, Path::new("/config.toml")).unwrap();
        assert_eq!(
            config.lane_env_files["example"],
            Path::new(if cfg!(windows) {
                "C:/does-not-exist/lane.env"
            } else {
                "/does-not-exist/lane.env"
            })
        );
        assert!(config.warnings.is_empty());
    }

    #[test]
    fn lane_env_file_load_refuses_relative_parent_and_non_string() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        for value in ["'relative.env'", "'/tmp/../lane.env'", "42"] {
            let text = format!("[projects.example]\npath = '/example'\nlane_env_file = {value}\n");
            let error = load_config_str(&text, Path::new("/config.toml")).unwrap_err();
            assert!(error.to_string().contains("lane_env_file"));
        }
    }

    fn usage_config(text: &str) -> Result<UsageProvider, ConfigError> {
        let table: Table = native_fixture(text).parse().unwrap();
        parse_usage_provider(&Value::Table(table), "accounts.sample")
    }

    #[test]
    fn usage_provider_parses_kinds_defaults_and_strict_pointers() {
        let file = usage_config(
            r#"kind = "file"
path = "/capacity.json"
[map]
pct_used = "/five_hour/used"
scale = "unit"
rows = "/accounts"
resets_at = "/five_hour/reset"
window = "/five_hour/minutes"
"#,
        )
        .unwrap();
        assert_eq!(file.kind, UsageKind::File);
        assert_eq!(file.timeout_ms, 5000);
        assert_eq!(file.min_interval_s, 300);
        assert_eq!(file.map.aggregate, UsageAggregate::Max);
        let command = usage_config(
            r#"kind = "command"
argv = ["capacity", "--json", "literal; $(text)"]
timeout_ms = 250
min_interval_s = 0
[map]
pct_left = ""
scale = "percent"
aggregate = "min"
"#,
        )
        .unwrap();
        assert_eq!(command.kind, UsageKind::Command);
        assert_eq!(command.map.pct_left.as_deref(), Some(""));
        assert_eq!(command.map.aggregate, UsageAggregate::Min);
        let http = usage_config(
            r#"kind = "http-json"
url = "https://example.invalid/capacity"
auth_env = "CAPACITY_TOKEN"
[map]
pct_used = "/a~1b/~0key"
scale = "percent"
"#,
        )
        .unwrap();
        assert_eq!(http.kind, UsageKind::HttpJson);
        assert_eq!(http.auth_env.as_deref(), Some("CAPACITY_TOKEN"));
    }

    #[test]
    fn usage_provider_rejects_invalid_fields_without_echoing_values() {
        let valid = "kind = \"file\"\npath = \"/capacity.json\"\n[map]\npct_used = \"/used\"\nscale = \"unit\"\n";
        for invalid in [
            valid.replace("kind = \"file\"", "kind = \"unknown\""),
            valid.replace("/capacity.json", "relative"),
            valid.replace("path =", "argv ="),
            valid.replace("/used", "/bad~2escape"),
            valid.replace("/used", "missing-slash"),
            valid.replace("scale = \"unit\"", "scale = \"other\""),
            valid.replace("[map]", "timeout_ms = 0\n[map]"),
            valid.replace("[map]", "min_interval_s = -1\n[map]"),
            valid.replace("[map]", "auth_env = \"TOKEN\"\n[map]"),
            valid.replace("pct_used =", "misspelled ="),
            valid.replace("[map]", "[map]\npct_left = \"/left\""),
            valid.replace("[map]", "[map]\naggregate = \"average\""),
            valid.replace("[map]", "[map]\nrows = false"),
            "kind = \"command\"\nargv = []\n[map]\npct_left = \"\"\nscale = \"percent\"".to_owned(),
        ] {
            assert!(
                usage_config(&invalid).is_err(),
                "accepted invalid config: {invalid}"
            );
        }
        let credential = "credential-canary";
        let invalid = valid.replace("[map]", &format!("auth_env = {credential:?}\n[map]"));
        assert!(!usage_config(&invalid)
            .unwrap_err()
            .to_string()
            .contains(credential));
    }

    #[test]
    fn usage_provider_timeout_ms_cap_rejects_above_20000_without_echoing_secrets() {
        let valid = "kind = \"file\"\npath = \"/capacity.json\"\n[map]\npct_used = \"/used\"\nscale = \"unit\"\n";
        let at_cap = usage_config(&valid.replace(
            "[map]",
            &format!("timeout_ms = {MAX_USAGE_PROVIDER_TIMEOUT_MS}\n[map]"),
        ))
        .unwrap();
        assert_eq!(at_cap.timeout_ms, MAX_USAGE_PROVIDER_TIMEOUT_MS);

        for bad in [
            format!("timeout_ms = {}", MAX_USAGE_PROVIDER_TIMEOUT_MS + 1),
            "timeout_ms = 5000000000".to_owned(),
            "timeout_ms = 0".to_owned(),
            "timeout_ms = \"secret-timeout-canary\"".to_owned(),
        ] {
            let err = usage_config(&valid.replace("[map]", &format!("{bad}\n[map]")))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("timeout_ms"),
                "error must name timeout_ms for `{bad}`; got: {err}"
            );
            assert!(
                !err.contains("secret-timeout-canary"),
                "error must never echo secret values; got: {err}"
            );
        }
    }

    // Unix mode assertions; Windows checks stored lists in its counterpart.
    #[cfg(unix)]
    #[test]
    fn usage_http_validates_url_auth_and_private_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let base = "kind = \"http-json\"\nurl = \"https://example.invalid/capacity\"\n[map]\npct_left = \"/left\"\nscale = \"percent\"";
        for url in [
            "file:///capacity",
            "https://",
            "https://:80",
            "https://host:bad",
            "https://user:credential@example.invalid",
            "https://host/has space",
        ] {
            assert!(usage_config(&base.replace("https://example.invalid/capacity", url)).is_err());
        }
        for auth in [
            "auth_env = \"\"",
            "auth_env = \"9TOKEN\"",
            "auth_env = \"TOKEN\"\nauth_file = \"/token\"",
            "auth_file = \"relative\"",
        ] {
            assert!(usage_config(&base.replace("[map]", &format!("{auth}\n[map]"))).is_err());
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        fs::write(&path, "credential-canary").unwrap();
        let config = base.replace(
            "[map]",
            &format!("auth_file = {:?}\n[map]", path.to_str().unwrap()),
        );
        for mode in [0o640, 0o604, 0o644] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(usage_config(&config).is_err());
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let parsed = usage_config(&config).unwrap();
        assert!(!format!("{parsed:?}").contains("credential-canary"));
    }

    /// Finding A18: a bearer token goes over plain http only to this machine.
    #[test]
    fn usage_http_auth_over_plain_http_is_refused_unless_the_host_is_loopback() {
        let config = |url: &str, auth: &str| {
            usage_config(&format!(
                "kind = \"http-json\"\nurl = \"{url}\"\n{auth}\n[map]\n\
                 pct_left = \"/left\"\nscale = \"percent\""
            ))
        };
        // Never opened: config load only stats a token file, and tolerates a
        // missing one.
        for (key, auth) in [
            ("auth_env", "auth_env = \"TOKEN\""),
            ("auth_file", "auth_file = \"/does-not-exist/token\""),
        ] {
            for url in [
                "http://host-canary.invalid/capacity",
                "http://host-canary.invalid:8080",
                "http://192.0.2.1/capacity",
                "http://0.0.0.0/capacity",
                "http://localhost.host-canary.invalid/",
                "http://127.0.0.1.host-canary.invalid/",
                "http://[2001:db8::1]:8080/capacity",
            ] {
                let error = config(url, auth).unwrap_err().to_string();
                assert!(
                    error.contains(&format!("accounts.sample.usage: \"{key}\"")),
                    "{url}: {error}"
                );
                assert!(error.contains("use https://"), "{url}: {error}");
                assert!(!error.contains("canary"), "{url}: {error}");
            }
            for url in [
                "https://host-canary.invalid/capacity",
                "http://127.0.0.1/capacity",
                "http://127.0.0.1:8080?q=1",
                "http://127.0.0.2/capacity",
                "http://127.255.255.254:8080/capacity",
                "http://[::1]:8080/capacity",
                "http://localhost",
                "http://LOCALHOST:8080/capacity",
            ] {
                assert!(config(url, auth).is_ok(), "{url} with {key}");
            }
        }
        // Without auth there is no token to expose.
        assert!(config("http://host-canary.invalid/capacity", "").is_ok());
    }

    #[test]
    fn usage_account_and_comment_round_trip_preserve_legacy_file() {
        let config = r#"# Configuration comment
[accounts.sample]
kind = "local"
config_dir_var = "LOCAL_HOME"
config_dir = "<<PLACEHOLDER: config directory>>"
usage_file = "/legacy.json" # Legacy fallback
[accounts.sample.usage] # Provider comment
kind = "file"
path = "/capacity.json"
[accounts.sample.usage.map]
pct_left = "/summary/left" # Mapping comment
scale = "percent"
"#;
        let config = native_fixture(config);
        let mut doc: toml_edit::DocumentMut = config.parse().unwrap();
        crate::edit::append_account(&mut doc, "other", &[("kind", "local")]).unwrap();
        assert!(doc.to_string().starts_with(&config));
        let root: Table = doc.to_string().parse().unwrap();
        let account =
            parse_account("sample", &root["accounts"]["sample"], &mut Vec::new()).unwrap();
        assert_eq!(
            account.usage_file.as_deref(),
            Some(if cfg!(windows) {
                "C:/legacy.json"
            } else {
                "/legacy.json"
            })
        );
        assert_eq!(
            account.usage.unwrap().map.pct_left.as_deref(),
            Some("/summary/left")
        );
        let legacy: Table = config
            .split("[accounts.sample.usage]")
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            parse_account("sample", &legacy["accounts"]["sample"], &mut Vec::new())
                .unwrap()
                .usage
                .is_none()
        );
    }

    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as symlink;
    use tempfile::tempdir;

    #[test]
    fn seat_provider_reads_only_the_selected_codex_provider_metadata() {
        let dir = tempdir().unwrap();
        let config = load_config_str(&format!(
            "[accounts.local]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = {:?}\n",
            dir.path().to_str().unwrap()
        ), Path::new("config.toml")).unwrap();
        let account = &config.accounts["local"];
        fs::write(
            dir.path().join("config.toml"),
            r#"
            model_provider = "local"
            [model_providers.local]
            name = "A display label"
            base_url = "http://localhost:1234/v1"
            env_key = "LOCAL_API_KEY"
            [model_providers.other]
            base_url = "http://localhost:9999/v1"
        "#,
        )
        .unwrap();
        assert_eq!(
            seat_provider(account),
            Some(SeatProvider {
                name: "local".into(),
                base_url: Some("http://localhost:1234/v1".into()),
                auth_env_key: Some("LOCAL_API_KEY".into()),
            })
        );
        let mut other_kind = account.clone();
        other_kind.kind = "claude".into();
        assert_eq!(seat_provider(&other_kind), None);
    }

    #[test]
    fn seat_provider_tolerates_missing_malformed_and_partial_seat_config() {
        let dir = tempdir().unwrap();
        let config = load_config_str(&format!(
            "[accounts.local]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = {:?}\n",
            dir.path().to_str().unwrap()
        ), Path::new("config.toml")).unwrap();
        let account = &config.accounts["local"];
        assert_eq!(seat_provider(account), None);
        for content in ["[", "", "model_provider = 3", "model_provider = \"absent\""] {
            fs::write(dir.path().join("config.toml"), content).unwrap();
            assert_eq!(seat_provider(account), None);
        }
        fs::write(
            dir.path().join("config.toml"),
            "model_provider = \"local\"\n[model_providers.local]\n",
        )
        .unwrap();
        assert_eq!(
            seat_provider(account),
            Some(SeatProvider {
                name: "local".into(),
                base_url: None,
                auth_env_key: None,
            })
        );
        let mut placeholder = account.clone();
        placeholder.config_dir = MaybePlaceholder::parse("<<PLACEHOLDER: config dir>>");
        assert_eq!(seat_provider(&placeholder), None);
    }

    /// The shipped `config.example.toml` must load cleanly with zero
    /// edits — it is what a brand-new install points at before the user
    /// fills in a single placeholder (this task's brief: "Done: load
    /// `config.example.toml`").
    #[test]
    fn the_shipped_example_config_loads() {
        // An absolute `config_path` — not the relative literal this test
        // used before decided change 1 (`20261108-b-81cb2b`) added
        // `[projects.multiverse]`: resolving its default `<state
        // dir>/home` path needs an absolute `path` argument to be
        // absolute in turn (`validate_absolute_usable_string`), and a
        // bare relative literal has no real parent directory to anchor
        // that resolution to.
        let dir = tempdir().unwrap();
        // `[projects.multiverse]` omitting `path` makes `load_config_str`
        // call `config_state_dir_from_env` for real (see its own comment
        // a few lines down from here); under cargo that now reads the
        // `.cargo/config.toml`-forced sentinel (card `20261110-b-590e00`)
        // and panics unless something overrides it first, same as the
        // hub-default test below.
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let _state = StateDirEnvGuard::set(&state_dir);
        let config_path = dir.path().join("config.example.toml");
        let content = include_str!("../../../config.example.toml");
        let config = load_config_str(content, &config_path).unwrap();

        assert_eq!(config.accounts.len(), 6);
        assert!(config.accounts["claude-personal"]
            .config_dir
            .is_placeholder());
        assert_eq!(config.accounts["agy"].kind, "antigravity");
        assert_eq!(config.roles.len(), 1);
        assert!(config.roles.contains_key(&Role::Scout));
        assert_eq!(config.projects.len(), 2);
        assert!(config.projects["example"].path.is_placeholder());
        assert_eq!(
            config.projects["example"].chains.get(&Role::Scout),
            Some(&vec!["claude-personal".to_string()])
        );
        // `[projects.multiverse]` ships with no `path` line (decided
        // change 1): it resolves to `<state dir>/home` rather than
        // staying a placeholder, and is implicitly paired with `example`
        // for activity (decided change 2) with no `[activity.pairs]`
        // table in the shipped example at all.
        assert!(!config.projects["multiverse"].path.is_placeholder());
        assert_eq!(config.projects["multiverse"].short.as_deref(), Some("mv"));
        assert_eq!(
            config.activity_pairs.get("example"),
            Some(&vec!["multiverse".to_string()])
        );
        assert_eq!(
            config.activity_pairs.get("multiverse"),
            Some(&vec!["example".to_string()])
        );
        // The default `dashboard_tab` is now empty (decided change 3), so
        // there is no default project name to validate against this
        // example's projects at all, and no `[board]` table is present
        // either way — `validate_dashboard_tab_projects` never runs.
        assert_eq!(config.warnings, Vec::<String>::new());
    }

    /// An *explicit* `dashboard_tab` naming an unknown project is a
    /// hard refusal, not a warning — unlike the default case above
    /// (Python `config.py:2482-2503`: the `if "dashboard_tab" in
    /// board_table` guard only fires when the key was actually
    /// written).
    #[test]
    fn explicit_dashboard_tab_naming_an_unknown_project_is_refused() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root).replacen(
            "dashboard_tab = false",
            "dashboard_tab = [\"nonexistent\"]",
            1,
        );
        let config_path = dir.path().join("config.toml");

        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(
            err.message().contains("board.dashboard_tab")
                && err.message().contains("\"nonexistent\""),
            "unexpected message: {}",
            err.message()
        );
    }

    #[test]
    fn board_color_true_loads_and_a_non_boolean_is_refused() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let config_path = dir.path().join("config.toml");

        let enabled = minimal_config(&project_root).replacen(
            "[board]\ndashboard_tab = false",
            "[board]\ndashboard_tab = false\ncolor = true",
            1,
        );
        let config = load_config_str(&enabled, &config_path).unwrap();
        assert!(config.board.color);
        assert!(
            config.warnings.iter().all(|w| !w.contains("color")),
            "{:?}",
            config.warnings
        );

        let defaulted = load_config_str(&minimal_config(&project_root), &config_path).unwrap();
        assert!(!defaulted.board.color);

        let refused = minimal_config(&project_root).replacen(
            "[board]\ndashboard_tab = false",
            "[board]\ndashboard_tab = false\ncolor = \"always\"",
            1,
        );
        let err = load_config_str(&refused, &config_path).unwrap_err();
        assert!(err.message().contains("color"), "{}", err.message());
        assert!(
            err.message().contains("must be a boolean"),
            "{}",
            err.message()
        );
    }

    // -- path resolution --------------------------------------------

    #[test]
    fn default_config_path_is_under_dot_config() {
        let home = Path::new("/home/user");
        assert_eq!(
            default_config_path(home),
            PathBuf::from("/home/user/.config/multiverse/config.toml")
        );
    }

    #[test]
    fn default_config_fallback_refuses_only_a_legacy_file_with_a_plugin_directory() {
        let home = tempdir().unwrap();
        let legacy = default_config_path(home.path());
        let plugin_dir =
            mv_core::path::join(home.path(), ".config/herdr/plugins/config/multiverse");
        check_default_config_fallback(home.path()).unwrap();

        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "legacy config").unwrap();
        check_default_config_fallback(home.path()).unwrap();

        fs::create_dir_all(plugin_dir.parent().unwrap()).unwrap();
        fs::write(&plugin_dir, "not a directory").unwrap();
        check_default_config_fallback(home.path()).unwrap();

        fs::remove_file(&plugin_dir).unwrap();
        fs::create_dir(&plugin_dir).unwrap();
        let err = check_default_config_fallback(home.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains(&legacy.display().to_string()));
        assert!(err.to_string().contains(&plugin_dir.display().to_string()));

        fs::remove_file(&legacy).unwrap();
        check_default_config_fallback(home.path()).unwrap();
    }

    /// Cards `20261229-b-c7d521` and `20261229-b-65bafd`: every combination of
    /// the two folders. Revert that fails it: return `None` whenever the old
    /// config file exists.
    #[test]
    fn alert_paths_choose_one_place_for_every_combination() {
        // Old config.toml, plugin folder, plugin config.toml; the plugin's
        // place is expected (`None`: no choice to make).
        for (old_config, plugin_folder, plugin_config, plugin_wins) in [
            (false, false, false, None),
            (true, false, false, None),
            (false, true, false, Some(true)),
            (false, true, true, Some(true)),
            (true, true, false, Some(false)),
            (true, true, true, Some(true)),
        ] {
            let home = tempdir().unwrap();
            let old = default_config_path(home.path());
            let old_dir = old.parent().unwrap().to_path_buf();
            let plugin_dir = home.path().join(".config/herdr/plugins/config/multiverse");
            fs::create_dir_all(&old_dir).unwrap();
            fs::write(old_dir.join("config.toml.legacy-1"), "old").unwrap();
            if old_config {
                fs::write(&old, "old config").unwrap();
            }
            if plugin_folder {
                fs::create_dir_all(&plugin_dir).unwrap();
            }
            if plugin_config {
                fs::write(plugin_dir.join("config.toml"), "plugin config").unwrap();
            }
            let expected = plugin_wins.map(|plugin_wins| {
                if plugin_wins {
                    AlertPaths {
                        config: plugin_dir.join("config.toml"),
                        state_dir: home.path().join(".local/state/herdr/plugins/multiverse"),
                    }
                } else {
                    AlertPaths {
                        config: old,
                        state_dir: old_dir,
                    }
                }
            });
            assert_eq!(
                alert_paths(home.path()),
                expected,
                "old config {old_config}, plugin folder {plugin_folder}, \
                 plugin config {plugin_config}"
            );
        }
    }

    #[test]
    fn default_config_fallback_ignores_the_plugin_state_dir_tail() {
        let home = tempdir().unwrap();
        let legacy = default_config_path(home.path());
        let state_tail = home.path().join(".config/herdr/plugins/multiverse");
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, "legacy config").unwrap();
        fs::create_dir_all(&state_tail).unwrap();
        check_default_config_fallback(home.path()).unwrap();
    }

    #[test]
    fn config_path_precedence_cli_beats_env_beats_default() {
        let home = Path::new("/home/user");
        let cli = Path::new("/explicit/config.toml");
        let env = Path::new("/env/config.toml");
        assert_eq!(config_path(Some(cli), Some(env), home), cli);
        assert_eq!(config_path(None, Some(env), home), env);
        assert_eq!(config_path(None, None, home), default_config_path(home));
    }

    #[test]
    fn resolve_config_path_is_absolute_and_lexically_normalized() {
        let cwd = Path::new(if cfg!(windows) {
            "C:/home/user/project"
        } else {
            "/home/user/project"
        });
        assert_eq!(
            resolve_config_path(Path::new("relative/config.toml"), cwd),
            cwd.join("relative/config.toml")
        );
        assert_eq!(
            resolve_config_path(
                Path::new(if cfg!(windows) {
                    "C:/a/b/../c/./config.toml"
                } else {
                    "/a/b/../c/./config.toml"
                }),
                cwd
            ),
            PathBuf::from(if cfg!(windows) {
                "C:/a/c/config.toml"
            } else {
                "/a/c/config.toml"
            })
        );
    }

    #[test]
    fn normalize_lexically_keeps_leading_parent_dir_components() {
        assert_eq!(
            normalize_lexically(Path::new("../../x")),
            PathBuf::from("../../x")
        );
        assert_eq!(
            normalize_lexically(Path::new("a/../../x")),
            PathBuf::from("../x")
        );
        assert_eq!(
            normalize_lexically(Path::new("/a/../..")),
            PathBuf::from("/")
        );
        assert_eq!(
            normalize_lexically(Path::new("a/b/../c")),
            PathBuf::from("a/c")
        );
    }

    #[test]
    fn resolve_config_path_does_not_follow_symlinks() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("real.toml");
        fs::write(&target, "").unwrap();
        let link = dir.path().join("alias.toml");
        symlink(&target, &link).unwrap();

        let resolved = resolve_config_path(&link, Path::new("/"));
        // Lexically normalized, not canonicalized: the symlink's own
        // path comes back, not its target.
        assert_eq!(resolved, link);
    }

    #[test]
    fn state_dir_for_the_bare_default_path_is_its_own_parent() {
        let default = Path::new("/home/user/.config/multiverse/config.toml");
        let dir = config_state_dir(default, default, None);
        assert_eq!(dir, PathBuf::from("/home/user/.config/multiverse"));
    }

    #[test]
    fn state_dir_for_a_symlinked_default_matches_the_canonical_default() {
        let dir = tempdir().unwrap();
        let config_home = dir.path().join("config-home");
        fs::create_dir_all(&config_home).unwrap();
        let default = config_home.join("config.toml");
        fs::write(&default, "").unwrap();

        let alias_home = dir.path().join("alias-home");
        fs::create_dir_all(&alias_home).unwrap();
        let alias = alias_home.join("config.toml");
        symlink(&default, &alias).unwrap();

        let state_dir = config_state_dir(&alias, &default, None);
        assert_eq!(state_dir, config_home);
    }

    #[test]
    fn state_dir_for_an_unrelated_config_is_its_own_parent() {
        let dir = tempdir().unwrap();
        let default = dir.path().join("default/config.toml");
        fs::create_dir_all(default.parent().unwrap()).unwrap();
        fs::write(&default, "").unwrap();

        let other = dir.path().join("other/config.toml");
        fs::create_dir_all(other.parent().unwrap()).unwrap();
        fs::write(&other, "").unwrap();

        let state_dir = config_state_dir(&other, &default, None);
        assert_eq!(state_dir, other.parent().unwrap());
    }

    #[test]
    fn state_dir_override_wins_outright() {
        let default = Path::new("/home/user/.config/multiverse/config.toml");
        let over = Path::new("/elsewhere/state");
        let dir = config_state_dir(default, default, Some(over));
        assert_eq!(dir, over);
    }

    #[test]
    fn state_dir_falls_through_to_configured_parent_when_default_is_missing() {
        let dir = tempdir().unwrap();
        let configured = dir.path().join("configured/config.toml");
        fs::create_dir_all(configured.parent().unwrap()).unwrap();
        fs::write(&configured, "").unwrap();
        let missing_default = dir.path().join("nope/config.toml");

        let state_dir = config_state_dir(&configured, &missing_default, None);
        assert_eq!(state_dir, configured.parent().unwrap());
    }

    // -- schema / validation -----------------------------------------

    fn minimal_config(project_path: &Path) -> String {
        format!(
            r#"
[board]
dashboard_tab = false

[accounts.claude-personal]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: absolute path to the personal Claude config dir>>"

[roles.scout]
write_scope = "none"
[roles.scout.models]
claude = "<<PLACEHOLDER: model id>>"

[projects.example]
path = '{path}'

[projects.example.chains]
scout = ["claude-personal"]
"#,
            path = project_path.display()
        )
    }

    #[test]
    fn loads_a_minimal_config_like_the_example() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root);
        let config_path = dir.path().join("config.toml");

        let config = load_config_str(&content, &config_path).unwrap();
        assert_eq!(config.accounts.len(), 1);
        assert_eq!(config.roles.len(), 1);
        assert_eq!(config.projects.len(), 1);
        assert!(config.warnings.is_empty());

        let account = &config.accounts["claude-personal"];
        assert!(account.config_dir.is_placeholder());
        assert_eq!(account.pool, "claude-personal");
        assert_eq!(account.vendor, "claude-personal");
        assert_eq!(account.short, "cl");

        let project = &config.projects["example"];
        assert_eq!(
            project.chains.get(&Role::Scout),
            Some(&vec!["claude-personal".to_string()])
        );
    }

    #[test]
    fn unknown_top_level_key_warns_rather_than_refuses() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        // Prepended, not appended: a bare key after the last `[table]`
        // header would parse as belonging to that table instead of the
        // document root.
        let content = format!("max_concurrennt = 5\n{}", minimal_config(&project_root));
        let config_path = dir.path().join("config.toml");

        let config = load_config_str(&content, &config_path).unwrap();
        assert_eq!(config.warnings.len(), 1);
        assert!(config.warnings[0].contains("max_concurrennt"));
        assert!(config.warnings[0].contains("max_concurrent"));
    }

    /// Card `20261115-b-65fe80`, proof (c): `nexus_slots` is an optional
    /// per-account integer, defaulting to `0` when absent.
    #[test]
    fn nexus_slots_defaults_to_zero() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root);
        let config_path = dir.path().join("config.toml");

        let config = load_config_str(&content, &config_path).unwrap();
        assert!(config.warnings.is_empty());
        assert_eq!(config.accounts["claude-personal"].nexus_slots, 0);
    }

    /// Card `20261115-b-65fe80`, proof (c): `nexus_slots` parses a
    /// positive integer with no warning.
    #[test]
    fn nexus_slots_parses_a_configured_value() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root).replacen(
            "[accounts.claude-personal]\nkind = \"claude\"",
            "[accounts.claude-personal]\nnexus_slots = 2\nkind = \"claude\"",
            1,
        );
        let config_path = dir.path().join("config.toml");

        let config = load_config_str(&content, &config_path).unwrap();
        assert!(
            config.warnings.is_empty(),
            "unexpected warnings: {:?}",
            config.warnings
        );
        assert_eq!(config.accounts["claude-personal"].nexus_slots, 2);
    }

    /// Card `20261115-b-65fe80`, proof (c): a negative `nexus_slots` is
    /// refused, the same as every other bounded account integer.
    #[test]
    fn nexus_slots_rejects_a_negative_value() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root).replacen(
            "[accounts.claude-personal]\nkind = \"claude\"",
            "[accounts.claude-personal]\nnexus_slots = -1\nkind = \"claude\"",
            1,
        );
        let config_path = dir.path().join("config.toml");

        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("nexus_slots"), "{}", err.message());
    }

    /// Card `20261115-b-65fe80`, proof (c): an unrecognized account key —
    /// including a `nexus_slots` typo — is a warning, not a refusal, same
    /// as every other account key.
    #[test]
    fn an_unknown_account_key_near_nexus_slots_warns_rather_than_refuses() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root).replacen(
            "[accounts.claude-personal]\nkind = \"claude\"",
            "[accounts.claude-personal]\nnexus_slot = 1\nkind = \"claude\"",
            1,
        );
        let config_path = dir.path().join("config.toml");

        let config = load_config_str(&content, &config_path).unwrap();
        assert_eq!(config.warnings.len(), 1);
        assert!(config.warnings[0].contains("nexus_slot"));
        assert!(config.warnings[0].contains("nexus_slots"));
    }

    #[test]
    fn account_usage_file_defaults_to_none_and_accepts_absolute_path() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let config_path = dir.path().join("config.toml");

        let default_cfg = load_config_str(&minimal_config(&project_root), &config_path).unwrap();
        assert_eq!(default_cfg.accounts["claude-personal"].usage_file, None);

        let usage_path = dir.path().join("grok.json");
        let content = minimal_config(&project_root).replacen(
            "[accounts.claude-personal]\nkind = \"claude\"",
            &format!(
                "[accounts.claude-personal]\nusage_file = {:?}\nkind = \"claude\"",
                usage_path.display().to_string()
            ),
            1,
        );
        let configured = load_config_str(&content, &config_path).unwrap();
        assert!(configured.warnings.is_empty(), "{:?}", configured.warnings);
        assert_eq!(
            configured.accounts["claude-personal"].usage_file.as_deref(),
            Some(usage_path.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn account_usage_file_rejects_relative_or_empty_paths() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let config_path = dir.path().join("config.toml");

        for bad in ["relative/grok.json", "~/grok.json", ""] {
            let content = minimal_config(&project_root).replacen(
                "[accounts.claude-personal]\nkind = \"claude\"",
                &format!("[accounts.claude-personal]\nusage_file = {bad:?}\nkind = \"claude\""),
                1,
            );
            let err = load_config_str(&content, &config_path).unwrap_err();
            assert!(err.message().contains("usage_file"), "{}", err.message());
        }
    }

    /// Scout `e9af11` item 4: a mis-cased `kind` is refused, naming the
    /// key, the bad value, the accepted set, and suggesting the close
    /// match — not silently rewritten to the canonical spelling.
    #[test]
    fn account_kind_rejects_a_mis_cased_value() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root).replacen(
            "[accounts.claude-personal]\nkind = \"claude\"",
            "[accounts.claude-personal]\nkind = \"Claude\"",
            1,
        );
        let config_path = dir.path().join("config.toml");

        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("kind"), "{}", err.message());
        assert!(err.message().contains("\"Claude\""), "{}", err.message());
        assert!(err.message().contains("claude"), "{}", err.message());
        assert!(err.message().contains("codex"), "{}", err.message());
        assert!(
            err.message().contains("did you mean \"claude\""),
            "{}",
            err.message()
        );
    }

    /// Scout `e9af11` item 4: a typo'd `kind` close to a known value
    /// gets a "did you mean" suggestion naming that value.
    #[test]
    fn account_kind_rejects_a_typo_suggesting_the_closest_match() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root).replacen(
            "[accounts.claude-personal]\nkind = \"claude\"",
            "[accounts.claude-personal]\nkind = \"claudee\"",
            1,
        );
        let config_path = dir.path().join("config.toml");

        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(
            err.message().contains("did you mean \"claude\""),
            "{}",
            err.message()
        );
    }

    /// Scout `e9af11` item 4: every `kind` the code really handles —
    /// including `"local"` (gated elsewhere on `vendor == "local"`, not
    /// `kind`, but still a real value the fixture at
    /// `crates/mv-cli/src/commands/accounts.rs` relies on) — still loads.
    #[test]
    fn account_kind_accepts_every_known_value() {
        let cases = [
            ("claude", "CLAUDE_CONFIG_DIR"),
            ("codex", "CODEX_HOME"),
            ("grok", "GROK_HOME"),
            ("antigravity", "ANTIGRAVITY_HOME"),
            ("local", "LOCAL_HOME"),
        ];
        for (kind, config_dir_var) in cases {
            let content = format!(
                r#"
[accounts.a]
kind = "{kind}"
config_dir_var = "{config_dir_var}"
config_dir = "<<PLACEHOLDER: x>>"
"#
            );
            let config_path = Path::new("/tmp/does-not-matter/config.toml");
            let config = load_config_str(&content, config_path)
                .unwrap_or_else(|e| panic!("kind {kind:?} should load: {}", e.message()));
            assert_eq!(config.accounts["a"].kind, kind);
        }
    }

    /// Card `20261204-b-3dbed8`: `kind = "antigravity"` is a real seat
    /// kind (Herdr `--kind agy`). Removing it from `ACCOUNT_KINDS` must
    /// fail this test.
    #[test]
    fn account_kind_accepts_antigravity() {
        let content = r#"
[accounts.a]
kind = "antigravity"
config_dir_var = "ANTIGRAVITY_HOME"
config_dir = "<<PLACEHOLDER: x>>"
pool = "antigravity"
vendor = "antigravity"
"#;
        let config = load_config_str(content, Path::new("/tmp/does-not-matter/config.toml"))
            .unwrap_or_else(|e| panic!("kind antigravity should load: {}", e.message()));
        assert_eq!(config.accounts["a"].kind, "antigravity");
        assert_eq!(config.accounts["a"].vendor, "antigravity");
        assert_eq!(config.accounts["a"].pool, "antigravity");
    }

    /// Scout `342332` item 5: a mis-cased explicit `vendor` is refused,
    /// naming the key, the bad value, the accepted set, and suggesting
    /// the close match — the same shape as `kind`'s check above.
    #[test]
    fn account_vendor_rejects_a_mis_cased_value() {
        let content = r#"
[accounts.a]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: x>>"
vendor = "Grok"
"#;
        let config_path = Path::new("/tmp/does-not-matter/config.toml");
        let err = load_config_str(content, config_path).unwrap_err();
        assert!(err.message().contains("vendor"), "{}", err.message());
        assert!(err.message().contains("\"Grok\""), "{}", err.message());
        assert!(err.message().contains("chatgpt"), "{}", err.message());
        assert!(
            err.message().contains("did you mean \"grok\""),
            "{}",
            err.message()
        );
    }

    /// Scout `342332` item 5: every `vendor` the code really compares
    /// against (`selector.rs`, `limits.rs`, `accounts.rs`,
    /// `sweep_nudges.rs`) still loads when written explicitly.
    #[test]
    fn account_vendor_accepts_every_known_value() {
        for vendor in ["claude", "codex", "grok", "chatgpt", "antigravity", "local"] {
            let content = format!(
                r#"
[accounts.a]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
vendor = "{vendor}"
"#
            );
            let config_path = Path::new("/tmp/does-not-matter/config.toml");
            let config = load_config_str(&content, config_path)
                .unwrap_or_else(|e| panic!("vendor {vendor:?} should load: {}", e.message()));
            assert_eq!(config.accounts["a"].vendor, vendor);
        }
    }

    /// `vendor`'s default is derived from `pool`'s prefix, and `pool` is
    /// free-form grouping (spec-config.md: "Pool and vendor are separate
    /// on purpose") that need not resemble a vendor name — a pool like
    /// `"shared"` grouping two accounts under one quota is valid and must
    /// keep loading. Only an explicitly written `vendor` is checked
    /// against `KNOWN_VENDORS`.
    #[test]
    fn account_vendor_default_derived_from_an_unrecognized_pool_still_loads() {
        let content = r#"
[accounts.a]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
pool = "shared"
"#;
        let config_path = Path::new("/tmp/does-not-matter/config.toml");
        let config = load_config_str(content, config_path).unwrap();
        assert_eq!(config.accounts["a"].vendor, "shared");
    }

    /// Scout `e9af11` item 3: a mis-cased `write_scope` is refused,
    /// naming the key, the bad value, the accepted set, and suggesting
    /// the close match — not silently rewritten to the canonical
    /// spelling.
    #[test]
    fn write_scope_rejects_a_mis_cased_value() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root).replacen(
            "write_scope = \"none\"",
            "write_scope = \"None\"",
            1,
        );
        let config_path = dir.path().join("config.toml");

        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("write_scope"), "{}", err.message());
        assert!(err.message().contains("\"None\""), "{}", err.message());
        assert!(err.message().contains("declared"), "{}", err.message());
        assert!(
            err.message().contains("did you mean \"none\""),
            "{}",
            err.message()
        );
    }

    /// Scout `e9af11` item 3: a typo'd `write_scope` close to a known
    /// value gets a "did you mean" suggestion naming that value.
    #[test]
    fn write_scope_rejects_a_typo_suggesting_the_closest_match() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config(&project_root).replacen(
            "write_scope = \"none\"",
            "write_scope = \"declar\"",
            1,
        );
        let config_path = dir.path().join("config.toml");

        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(
            err.message().contains("did you mean \"declared\""),
            "{}",
            err.message()
        );
    }

    /// Scout `e9af11` item 3: both values the code actually treats as
    /// meaningful (`trust.rs`/`brief.rs` compare only against `"none"`;
    /// everything else, including `"declared"`, takes the writer branch)
    /// still load.
    #[test]
    fn write_scope_accepts_every_known_value() {
        for write_scope in ["none", "declared"] {
            let dir = tempdir().unwrap();
            let project_root = dir.path().join("example-project");
            fs::create_dir_all(&project_root).unwrap();
            let content = minimal_config(&project_root).replacen(
                "write_scope = \"none\"",
                &format!("write_scope = \"{write_scope}\""),
                1,
            );
            let config_path = dir.path().join("config.toml");

            let config = load_config_str(&content, &config_path).unwrap_or_else(|e| {
                panic!("write_scope {write_scope:?} should load: {}", e.message())
            });
            assert_eq!(
                config.roles[&Role::Scout].write_scope,
                write_scope,
                "write_scope {write_scope:?}"
            );
        }
    }

    #[test]
    fn malformed_toml_names_the_file() {
        let config_path = Path::new("/tmp/does-not-matter/config.toml");
        let err = load_config_str("not = [valid", config_path).unwrap_err();
        assert!(err
            .message()
            .starts_with("/tmp/does-not-matter/config.toml: malformed TOML:"));
    }

    #[test]
    fn a_retired_role_key_is_refused_naming_the_migrator() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            r#"
[roles.fixer]
write_scope = "declared"
[roles.fixer.models]
claude = "<<PLACEHOLDER: x>>"

[projects.example]
path = '{path}'
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("fixer"));
        assert!(err.message().contains("migrator"));
        assert!(err.message().contains("multiverse config migrate"));
    }

    #[test]
    fn a_retired_role_key_in_a_chain_is_also_refused() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            r#"
[accounts.a]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"

[projects.example]
path = '{path}'
[projects.example.chains]
fixer = ["a"]
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("fixer"));
        assert!(err.message().contains("migrator"));
        assert!(err.message().contains("multiverse config migrate"));
    }

    #[test]
    fn a_retired_role_key_in_roles_allowed_is_also_refused_naming_the_migrator() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            r#"
[accounts.a]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
roles_allowed = ["fixer"]

[projects.example]
path = '{path}'
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("fixer"));
        assert!(err.message().contains("migrator"));
        assert!(err.message().contains("multiverse config migrate"));
    }

    #[test]
    fn duplicate_account_shorts_are_refused() {
        let dir = tempdir().unwrap();
        let content = r#"
[accounts.alpha]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
short = "ax"

[accounts.beta]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
short = "ax"
"#;
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("ax"));
    }

    /// `optional_u32` cast `i as u32` with no upper bound, so a bounded
    /// integer field silently wrapped mod 2^32 instead of being refused —
    /// a hostile `max_concurrent` far above `u32::MAX` landed on a small,
    /// plausible-looking value rather than failing to load.
    #[test]
    fn an_integer_field_far_above_u32_max_is_refused_not_wrapped() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            "max_concurrent = 4294967297\n{}",
            minimal_config(&project_root)
        );
        let config_path = dir.path().join("config.toml");

        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(
            err.message().contains("max_concurrent"),
            "unexpected message: {}",
            err.message()
        );
    }

    #[test]
    fn two_accounts_sharing_a_pool_need_the_same_config_dir() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        let dir = tempdir().unwrap();
        let content = r#"
[accounts.alpha]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/one"
pool = "shared"

[accounts.beta]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/two"
pool = "shared"
"#;
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("shared"));
    }

    #[test]
    fn only_one_account_may_be_interactive() {
        let dir = tempdir().unwrap();
        let content = r#"
[accounts.alpha]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
command = "claude-interactive"
interactive = true

[accounts.beta]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
command = "claude-interactive"
interactive = true
"#;
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("interactive"));
    }

    #[test]
    fn interactive_claude_account_needs_a_command() {
        let dir = tempdir().unwrap();
        let content = r#"
[accounts.alpha]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
interactive = true
"#;
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("command"));
    }

    #[test]
    fn worker_chain_may_not_name_the_interactive_seat_unless_lending() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            r#"
[accounts.human]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
command = "claude-interactive"
interactive = true

[roles.scout]
[roles.scout.models]
claude = "<<PLACEHOLDER: x>>"

[projects.example]
path = '{path}'
[projects.example.chains]
scout = ["human"]
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("lend_interactive_to_workers"));
    }

    #[test]
    fn lending_allows_a_worker_chain_to_name_the_interactive_seat() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            r#"
lend_interactive_to_workers = true

[accounts.human]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
command = "claude-interactive"
interactive = true

[roles.scout]
[roles.scout.models]
claude = "<<PLACEHOLDER: x>>"

[projects.example]
path = '{path}'
[projects.example.chains]
scout = ["human"]
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();
        assert!(config.lend_interactive_to_workers);
    }

    #[test]
    fn chain_naming_an_unknown_account_is_refused() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            r#"
[projects.example]
path = '{path}'
[projects.example.chains]
scout = ["ghost"]
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("ghost"));
    }

    #[test]
    fn chain_naming_an_account_whose_kind_the_role_cannot_run_is_refused() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            r#"
[accounts.codex-one]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[roles.scout]
[roles.scout.models]
claude = "<<PLACEHOLDER: x>>"

[projects.example]
path = '{path}'
[projects.example.chains]
scout = ["codex-one"]
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("codex"));
    }

    #[test]
    fn summed_min_slots_above_max_concurrent_is_refused() {
        let dir = tempdir().unwrap();
        let project_a = dir.path().join("a");
        let project_b = dir.path().join("b");
        fs::create_dir_all(&project_a).unwrap();
        fs::create_dir_all(&project_b).unwrap();
        let content = format!(
            r#"
max_concurrent = 3

[projects.a]
path = '{a}'
min_slots = 2

[projects.b]
path = '{b}'
min_slots = 2
"#,
            a = project_a.display(),
            b = project_b.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("min_slots"));
    }

    /// Finding A23: `u32::MAX + 2` wraps to 1, which would pass the check.
    #[test]
    fn summed_min_slots_past_u32_max_is_refused_not_wrapped() {
        let dir = tempdir().unwrap();
        let project_a = dir.path().join("a");
        let project_b = dir.path().join("b");
        fs::create_dir_all(&project_a).unwrap();
        fs::create_dir_all(&project_b).unwrap();
        let content = format!(
            r#"
max_concurrent = 3

[projects.a]
path = '{a}'
min_slots = {max}

[projects.b]
path = '{b}'
min_slots = 2
"#,
            a = project_a.display(),
            b = project_b.display(),
            max = u32::MAX
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(
            err.message().contains("min_slots sum to 4294967297"),
            "{}",
            err.message()
        );
    }

    #[test]
    fn summed_min_slots_at_or_below_max_concurrent_is_accepted() {
        let dir = tempdir().unwrap();
        let project_a = dir.path().join("a");
        let project_b = dir.path().join("b");
        fs::create_dir_all(&project_a).unwrap();
        fs::create_dir_all(&project_b).unwrap();
        let content = format!(
            r#"
max_concurrent = 4

[projects.a]
path = '{a}'
min_slots = 2

[projects.b]
path = '{b}'
min_slots = 2
"#,
            a = project_a.display(),
            b = project_b.display()
        );
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();
        assert_eq!(config.projects.len(), 2);
    }

    #[test]
    fn a_project_with_no_autostart_key_defaults_to_true() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let config = load_config_str(
            &minimal_config(&project_root),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        assert!(config.projects["example"].autostart);
    }

    /// Inserts `autostart = {value}` into `minimal_config`'s
    /// `[projects.example]` block — appending it after the whole string
    /// would instead land under the trailing `[projects.example.chains]`
    /// header, since a TOML key always belongs to the table header most
    /// recently seen above it.
    fn minimal_config_with_autostart(project_path: &Path, value: &str) -> String {
        minimal_config(project_path).replacen(
            "[projects.example]\n",
            &format!("[projects.example]\nautostart = {value}\n"),
            1,
        )
    }

    #[test]
    fn autostart_true_is_accepted() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config_with_autostart(&project_root, "true");
        let config = load_config_str(&content, &dir.path().join("config.toml")).unwrap();
        assert!(config.projects["example"].autostart);
    }

    #[test]
    fn autostart_false_is_accepted() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config_with_autostart(&project_root, "false");
        let config = load_config_str(&content, &dir.path().join("config.toml")).unwrap();
        assert!(!config.projects["example"].autostart);
    }

    #[test]
    fn a_non_boolean_autostart_is_refused() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config_with_autostart(&project_root, "\"nope\"");
        let err = load_config_str(&content, &dir.path().join("config.toml")).unwrap_err();
        assert!(err.message().contains("autostart"), "{}", err.message());
        assert!(
            err.message().contains("must be a boolean"),
            "{}",
            err.message()
        );
    }

    /// Inserts `merge = {value}` into `minimal_config`'s `[projects.example]`
    /// block — same placement as [`minimal_config_with_autostart`].
    fn minimal_config_with_merge(project_path: &Path, value: &str) -> String {
        minimal_config(project_path).replacen(
            "[projects.example]\n",
            &format!("[projects.example]\nmerge = {value}\n"),
            1,
        )
    }

    #[test]
    fn a_project_with_no_merge_key_defaults_to_no_ff() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let config = load_config_str(
            &minimal_config(&project_root),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        assert_eq!(config.placement("example").merge, ProjectMerge::NoFf);
    }

    #[test]
    fn merge_no_ff_is_accepted() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config_with_merge(&project_root, "\"no-ff\"");
        let config = load_config_str(&content, &dir.path().join("config.toml")).unwrap();
        assert_eq!(config.placement("example").merge, ProjectMerge::NoFf);
    }

    #[test]
    fn merge_ff_is_accepted() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config_with_merge(&project_root, "\"ff\"");
        let config = load_config_str(&content, &dir.path().join("config.toml")).unwrap();
        assert_eq!(config.placement("example").merge, ProjectMerge::Ff);
    }

    #[test]
    fn a_bad_merge_value_is_a_config_error() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = minimal_config_with_merge(&project_root, "\"squash\"");
        let err = load_config_str(&content, &dir.path().join("config.toml")).unwrap_err();
        assert!(
            err.message().contains("merge must be one of no-ff, ff"),
            "{}",
            err.message()
        );
        assert!(err.message().contains("squash"), "{}", err.message());
    }

    #[test]
    fn two_projects_reaching_the_same_directory_via_a_symlink_collide() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir_all(&real).unwrap();
        let alias = dir.path().join("alias");
        #[cfg(unix)]
        symlink(&real, &alias).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&real, &alias).unwrap();

        let content = format!(
            r#"
[projects.one]
path = '{real}'

[projects.two]
path = '{alias}'
"#,
            real = real.display(),
            alias = alias.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("same path"));
    }

    /// `project_order` must follow the file's own
    /// `[projects.<name>]` order, not `projects`' alphabetical
    /// `BTreeMap` order — the gap this field exists to close.
    #[test]
    fn project_order_follows_declaration_order_not_alphabetical_order() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let content = r#"
[projects.hub]
path = "<<PLACEHOLDER: path>>"

[projects.demo-app]
path = "<<PLACEHOLDER: path>>"

[projects.api-service]
path = "<<PLACEHOLDER: path>>"

[projects.api-service.chains]
"#;

        let config = load_config_str(content, &config_path).unwrap();
        assert_eq!(config.project_order, vec!["hub", "demo-app", "api-service"]);
        // Alphabetical order, for contrast with the assertion above —
        // this is what iterating `projects` directly still gives.
        assert_eq!(
            config.projects.keys().collect::<Vec<_>>(),
            vec!["api-service", "demo-app", "hub"]
        );
    }

    #[test]
    fn a_project_path_that_is_not_a_directory_is_refused() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("not-a-dir");
        fs::write(&file_path, "").unwrap();
        let content = format!(
            r#"
[projects.one]
path = '{path}'
"#,
            path = file_path.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("not-a-dir"));
    }

    #[test]
    fn a_placeholder_project_path_is_skipped_entirely() {
        let dir = tempdir().unwrap();
        let content = r#"
[projects.one]
path = "<<PLACEHOLDER: absolute path to the project root>>"
"#;
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(content, &config_path).unwrap();
        assert!(config.projects["one"].path.is_placeholder());
    }

    #[test]
    fn duplicate_project_shorts_are_refused() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let content = format!(
            r#"
[projects.one]
path = '{a}'
short = "exam"

[projects.two]
path = '{b}'
short = "exam"
"#,
            a = a.display(),
            b = b.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("exam"));
    }

    #[test]
    fn review_policy_defaults_match_the_documented_defaults() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let config = load_config_str("", &config_path).unwrap();
        let rp = config.review_policy;
        assert_eq!(rp.rereview, "diff");
        assert!(rp.batch_low_risk);
        assert_eq!(rp.batch_max_lanes, 6);
        assert_eq!(rp.max_rereviews, 2);
        assert_eq!(rp.scope, "diff");
        assert_eq!(rp.max_diff_lines, 1500);
        assert_eq!(rp.effort, "medium");
        assert_eq!(rp.output, "terse");
        assert_eq!(rp.timeout_minutes, 30);
        assert_eq!(rp.min_quota_percent, 20);
        assert!(!rp.run_tests);
        assert_eq!(rp.budget_per_window, 3);
    }

    #[test]
    fn secrets_scan_defaults_match_the_documented_defaults() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let config = load_config_str("", &config_path).unwrap();
        let scan = config.secrets_scan;
        assert_eq!(scan.gitleaks, "gitleaks");
        assert_eq!(scan.trufflehog, None);
        assert!(scan.required);
        assert_eq!(scan.allowlist, ".gitleaks.toml");
    }

    #[test]
    fn secrets_scan_table_overrides_every_field() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let content = r#"
[secrets_scan]
gitleaks = "/opt/bin/gitleaks"
trufflehog = "/opt/bin/trufflehog"
required = false
allowlist = "security/.gitleaks.toml"
"#;
        let config = load_config_str(content, &config_path).unwrap();
        let scan = config.secrets_scan;
        assert_eq!(scan.gitleaks, "/opt/bin/gitleaks");
        assert_eq!(scan.trufflehog.as_deref(), Some("/opt/bin/trufflehog"));
        assert!(!scan.required);
        assert_eq!(scan.allowlist, "security/.gitleaks.toml");
    }

    #[test]
    fn secrets_scan_rejects_an_empty_gitleaks_command() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let content = "[secrets_scan]\ngitleaks = \"\"\n";
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(
            err.message().contains("gitleaks must not be empty"),
            "{err}"
        );
    }

    #[test]
    fn secrets_scan_rejects_an_unknown_key() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let content = "[secrets_scan]\nrequierd = true\n";
        let config = load_config_str(content, &config_path).unwrap();
        assert!(
            config
                .warnings
                .iter()
                .any(|w| w.contains("secrets_scan: unknown key \"requierd\"")
                    && w.contains("did you mean \"required\"?")),
            "{:?}",
            config.warnings
        );
    }

    /// Scout `342332` item 3: `[activity]` had no unknown-key checking at
    /// all — a typo like `piars` for `pairs` loaded silently with
    /// `activity_pairs` left empty and no warning. Same message shape as
    /// every other section's `warn_unknown_keys` call (e.g.
    /// `secrets_scan_rejects_an_unknown_key` above).
    #[test]
    fn activity_rejects_an_unknown_key() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let content = "[activity]\npiars = {}\n";
        let config = load_config_str(content, &config_path).unwrap();
        assert!(
            config
                .warnings
                .iter()
                .any(|w| w.contains("activity: unknown key \"piars\"")
                    && w.contains("did you mean \"pairs\"?")),
            "{:?}",
            config.warnings
        );
        assert!(config.activity_pairs.is_empty());
    }

    /// `[mail]`'s sibling of `activity_rejects_an_unknown_key` above —
    /// same gap, same fix, same message shape.
    #[test]
    fn mail_rejects_an_unknown_key() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let content = "[mail]\npiars = {}\n";
        let config = load_config_str(content, &config_path).unwrap();
        assert!(
            config
                .warnings
                .iter()
                .any(|w| w.contains("mail: unknown key \"piars\"")
                    && w.contains("did you mean \"pairs\"?")),
            "{:?}",
            config.warnings
        );
        assert!(config.mail_pairs.is_empty());
    }

    #[test]
    fn dispatch_quota_defaults_overrides_and_validation() {
        let path = Path::new("config.toml");
        assert_eq!(
            load_config_str("", path).unwrap().dispatch_quota,
            DispatchQuota::default()
        );
        let config = load_config_str("[dispatch_quota]\nenabled = false\nsoft_ceiling_percent = 85\nhard_ceiling_percent = 95\nat_ceiling_limit = 2\n", path).unwrap();
        assert_eq!(
            config.dispatch_quota,
            DispatchQuota {
                enabled: false,
                soft_ceiling_percent: 85,
                hard_ceiling_percent: 95,
                at_ceiling_limit: 2
            }
        );
        assert!(config.warnings.is_empty());
        for bad in [
            "enabled = 1",
            "soft_ceiling_percent = 0",
            "hard_ceiling_percent = 101",
            "soft_ceiling_percent = 94",
            "at_ceiling_limit = 0",
            "at_ceiling_limit = \"1\"",
        ] {
            assert!(
                load_config_str(&format!("[dispatch_quota]\n{bad}\n"), path).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn quota_wrap_percent_used_accepts_one_to_one_hundred_only() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let config = load_config_str("quota_wrap_percent_used = 75\n", &config_path).unwrap();
        assert_eq!(config.quota_wrap_percent_used, 75);
        for bad in ["0", "101", "\"90\""] {
            let error =
                load_config_str(&format!("quota_wrap_percent_used = {bad}\n"), &config_path)
                    .unwrap_err()
                    .to_string();
            assert!(error.contains("quota_wrap_percent_used"), "{bad}: {error}");
        }
    }

    #[test]
    fn quota_backup_accounts_defaults_to_the_seats_kind_in_declaration_order() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let account = |name: &str, kind: &str, var: &str, extra: &str| {
            format!(
                "[accounts.{name}]\nkind = \"{kind}\"\nconfig_dir_var = \"{var}\"\n\
                 config_dir = \"/tmp/{name}\"\npool = \"{kind}:{name}\"\n\
                 command = \"{name}\"\n{extra}\n"
            )
        };
        let accounts = [
            account("zulu", "claude", "CLAUDE_CONFIG_DIR", ""),
            account("seat", "claude", "CLAUDE_CONFIG_DIR", "interactive = true"),
            account("cx", "codex", "CODEX_HOME", ""),
            account("alpha", "claude", "CLAUDE_CONFIG_DIR", ""),
        ]
        .concat();
        let config = load_config_str(&accounts, &config_path).unwrap();
        assert_eq!(config.quota_backup_accounts, ["zulu", "alpha"]);

        let explicit = format!("quota_backup_accounts = [\"cx\", \"seat\", \"cx\"]\n{accounts}");
        let config = load_config_str(&explicit, &config_path).unwrap();
        assert_eq!(config.quota_backup_accounts, ["cx"]);

        let disabled = format!("quota_backup_accounts = []\n{accounts}");
        let config = load_config_str(&disabled, &config_path).unwrap();
        assert!(config.quota_backup_accounts.is_empty());

        let typo = format!("quota_backup_accounts = [\"alpah\"]\n{accounts}");
        let error = load_config_str(&typo, &config_path)
            .unwrap_err()
            .to_string();
        assert!(error.contains("quota_backup_accounts"), "{error}");
        assert!(error.contains("alpah"), "{error}");
    }

    #[test]
    fn start_screen_wait_seconds_is_set_or_turned_off_and_never_negative() {
        let path = Path::new("/config.toml");
        for (text, seconds) in [("45", 45), ("0", 0)] {
            let text = format!("start_screen_wait_seconds = {text}\n");
            let config = load_config_str(&text, path).unwrap();
            assert_eq!(config.start_screen_wait_seconds, seconds);
        }
        let error = load_config_str("start_screen_wait_seconds = -1\n", path)
            .unwrap_err()
            .to_string();
        assert!(error.contains("start_screen_wait_seconds"), "{error}");
    }

    #[test]
    fn liveness_check_after_minutes_is_read_and_must_be_at_least_one() {
        let config_path = Path::new("config.toml");
        let config = load_config_str("liveness_check_after_minutes = 12\n", config_path).unwrap();
        assert_eq!(config.liveness_check_after_minutes, 12);
        let error = load_config_str("liveness_check_after_minutes = 0\n", config_path)
            .unwrap_err()
            .to_string();
        assert!(error.contains("liveness_check_after_minutes"), "{error}");
    }

    #[test]
    fn an_empty_config_loads_with_every_default() {
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let config = load_config_str("", &config_path).unwrap();
        assert_eq!(config.max_concurrent, 3);
        assert_eq!(config.awaiting_lease_minutes, 60);
        assert_eq!(config.start_screen_wait_seconds, 120);
        assert_eq!(config.liveness_check_after_minutes, 5);
        assert_eq!(config.dispatch_min_quota_percent, 5);
        assert_eq!(config.quota_wrap_percent_used, 90);
        assert!(config.quota_backup_accounts.is_empty());
        assert_eq!(config.host_disk_warn_gb, 30);
        assert_eq!(config.host_disk_critical_gb, 15);
        assert!(!config.lend_interactive_to_workers);
        assert!(config.accounts.is_empty());
        // Decided change 3 (`20261108-b-81cb2b`): no longer `["multiverse"]`
        // — the hub's board is a split pane `start.rs` opens, not a tab.
        assert_eq!(
            config.board.dashboard_tab,
            DashboardTab::Projects(Vec::new())
        );
        assert!(!config.board.color);
    }

    #[test]
    fn activity_pairs_deny_by_default_and_check_referential_integrity() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        fs::create_dir_all(&a).unwrap();
        let content = format!(
            r#"
[projects.a]
path = '{a}'

[activity]
pairs = {{ a = ["ghost"] }}
"#,
            a = a.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("ghost"));
    }

    // -- decided change 2: implicit hub activity pairing (`20261108-b-81cb2b`) --

    #[test]
    fn a_configured_hub_is_implicitly_paired_with_every_other_project() {
        let dir = tempdir().unwrap();
        let hub = dir.path().join("hub");
        fs::create_dir_all(&hub).unwrap();
        let a = dir.path().join("a");
        fs::create_dir_all(&a).unwrap();
        let content = format!(
            "[projects.multiverse]\npath = '{hub}'\n\n[projects.a]\npath = '{a}'\n",
            hub = hub.display(),
            a = a.display()
        );
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();

        assert_eq!(
            config.activity_pairs.get("a"),
            Some(&vec!["multiverse".to_string()])
        );
        assert_eq!(
            config.activity_pairs.get("multiverse"),
            Some(&vec!["a".to_string()])
        );
    }

    /// The hub pairing never leaks into a pair between two *ordinary*
    /// projects — only the hub gets the implicit grant in either
    /// direction.
    #[test]
    fn hub_pairing_does_not_imply_a_pair_between_two_ordinary_projects() {
        let dir = tempdir().unwrap();
        let mut content = String::new();
        for name in ["a", "b", "multiverse"] {
            let root = dir.path().join(name);
            fs::create_dir_all(&root).unwrap();
            content.push_str(&format!(
                "[projects.{name}]\npath = '{}'\n\n",
                root.display()
            ));
        }
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();

        assert!(config
            .activity_pairs
            .get("a")
            .is_none_or(|to| !to.iter().any(|p| p == "b")));
        assert!(config
            .activity_pairs
            .get("b")
            .is_none_or(|to| !to.iter().any(|p| p == "a")));
    }

    /// The implicit grant merges into whatever `[activity.pairs]` the
    /// user already wrote rather than replacing it.
    #[test]
    fn hub_pairing_merges_into_a_user_configured_pair_without_dropping_it() {
        let dir = tempdir().unwrap();
        let mut roots = Vec::new();
        for name in ["multiverse", "a", "b"] {
            let root = dir.path().join(name);
            fs::create_dir_all(&root).unwrap();
            roots.push((name, root));
        }
        let mut content = String::new();
        for (name, root) in &roots {
            content.push_str(&format!(
                "[projects.{name}]\npath = '{}'\n\n",
                root.display()
            ));
        }
        content.push_str("[activity]\npairs = { a = [\"b\"] }\n");
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();

        // The user's own pair is kept, with the implicit hub grant
        // appended rather than overwriting it.
        assert_eq!(
            config.activity_pairs.get("a"),
            Some(&vec!["b".to_string(), "multiverse".to_string()])
        );
        // The implicit reverse direction, and the other project's own
        // implicit grant, are both still present.
        assert_eq!(
            config.activity_pairs.get("multiverse"),
            Some(&vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(
            config.activity_pairs.get("b"),
            Some(&vec!["multiverse".to_string()])
        );
    }

    #[test]
    fn host_disk_critical_must_be_below_warn() {
        let dir = tempdir().unwrap();
        let content = "host_disk_warn_gb = 10\nhost_disk_critical_gb = 10\n";
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("host_disk_critical_gb"));
    }

    // -- finding 1: per-role `on_exhausted` defaults ------------------

    #[test]
    fn on_exhausted_defaults_match_python_per_role() {
        let dir = tempdir().unwrap();
        let cases: &[(Role, &str, FallbackPolicy)] = &[
            (Role::Nexus, "nexus", FallbackPolicy::Warn),
            (Role::Scout, "scout", FallbackPolicy::Degrade),
            (Role::Builder, "builder", FallbackPolicy::DegradeOnce),
            (Role::Archivist, "archivist", FallbackPolicy::Degrade),
            (Role::Critic, "critic", FallbackPolicy::Queue),
            (Role::Seer, "seer", FallbackPolicy::Queue),
            (Role::Council, "council", FallbackPolicy::Shrink),
            (Role::Artisan, "artisan", FallbackPolicy::DegradeOnce),
            (Role::Watcher, "watcher", FallbackPolicy::Degrade),
        ];
        for (role, key, expected) in cases {
            let content =
                format!("[roles.{key}]\n[roles.{key}.models]\nclaude = \"<<PLACEHOLDER: x>>\"\n");
            let config_path = dir.path().join("config.toml");
            let config = load_config_str(&content, &config_path).unwrap();
            assert_eq!(
                config.roles[role].on_exhausted, *expected,
                "role {role} should default on_exhausted to {expected:?}"
            );
        }
    }

    // -- finding 2: review_risk_paths default -------------------------

    #[test]
    fn review_risk_paths_default_matches_python_when_absent() {
        fn strings(items: &[&str]) -> Vec<String> {
            items.iter().map(|s| s.to_string()).collect()
        }

        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        let config = load_config_str("", &config_path).unwrap();
        let rp = &config.review_policy.risk_paths;
        assert_eq!(
            rp.get("migration"),
            Some(&strings(&[
                "migrations/**",
                "**/migrations/**",
                "prisma/migrations/**"
            ]))
        );
        assert_eq!(rp.get("auth"), Some(&strings(&["**/auth/**"])));
        assert_eq!(rp.get("mcp"), Some(&strings(&["**/mcp/**", "**/*mcp*"])));
        assert_eq!(
            rp.get("deletion"),
            Some(&strings(&["**/*delete*", "**/*retire*"]))
        );
        assert_eq!(
            rp.get("secrets"),
            Some(&strings(&["**/*secret*", "**/.env*", "**/*env*"]))
        );
        assert_eq!(
            rp.get("release"),
            Some(&strings(&[
                "deploy/**",
                "**/deploy/**",
                "**/*deploy*",
                "**/*release*",
                "**/*rollback*"
            ]))
        );
    }

    #[test]
    fn review_risk_paths_present_replaces_rather_than_merges() {
        let dir = tempdir().unwrap();
        let content = "[review_policy.review_risk_paths]\ncustom = [\"**/*weird*\"]\n";
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(content, &config_path).unwrap();
        assert_eq!(
            config.review_policy.risk_paths.keys().collect::<Vec<_>>(),
            vec!["custom"]
        );
    }

    // -- finding 3: a missing project path is allowed, like Python ----

    #[test]
    fn a_project_path_that_does_not_exist_yet_is_accepted() {
        let dir = tempdir().unwrap();
        let not_cloned = dir.path().join("not-cloned-yet");
        let content = format!(
            r#"
[projects.one]
path = '{path}'
"#,
            path = not_cloned.display()
        );
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();
        assert_eq!(
            config.projects["one"].path.value(),
            Some(not_cloned.to_str().unwrap())
        );
    }

    #[test]
    fn two_projects_both_naming_the_same_not_yet_cloned_path_still_collide() {
        let dir = tempdir().unwrap();
        let not_cloned = dir.path().join("not-cloned-yet");
        let content = format!(
            r#"
[projects.one]
path = '{path}'

[projects.two]
path = '{path}'
"#,
            path = not_cloned.display()
        );
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(&content, &config_path).unwrap_err();
        assert!(err.message().contains("same path"));
    }

    // -- decided change 1: the hub project's default path (`20261108-b-81cb2b`) --

    /// Guards `MULTIVERSE_STATE_DIR` for
    /// [`the_hub_projects_path_defaults_to_state_dir_slash_home`] (a lock
    /// plus restore-on-drop, same shape as `HomeEnvGuard` below) — kept
    /// local since no other test in this file touches this variable.
    struct StateDirEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl StateDirEnvGuard {
        fn set(value: &Path) -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::var_os("MULTIVERSE_STATE_DIR");
            std::env::set_var("MULTIVERSE_STATE_DIR", value);
            Self {
                previous,
                _lock: held,
            }
        }
    }

    impl Drop for StateDirEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("MULTIVERSE_STATE_DIR", value),
                None => std::env::remove_var("MULTIVERSE_STATE_DIR"),
            }
        }
    }

    #[test]
    fn the_hub_projects_path_defaults_to_state_dir_slash_home() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let _state = StateDirEnvGuard::set(&state_dir);

        let a = dir.path().join("a");
        fs::create_dir_all(&a).unwrap();
        let content = format!(
            "[projects.multiverse]\n\n[projects.a]\npath = '{a}'\n",
            a = a.display()
        );
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();

        // `<state dir>/home` itself does not exist — the same tolerance
        // `a_project_path_that_does_not_exist_yet_is_accepted` already
        // covers for an ordinary project's path.
        assert_eq!(
            config.projects["multiverse"].path.value(),
            Some(state_dir.join("home").to_str().unwrap())
        );
        assert!(!config.projects["multiverse"].path.is_placeholder());
    }

    /// Every other project's missing/placeholder `path` is unaffected —
    /// only a project literally named `multiverse` gets the default.
    #[test]
    fn only_the_project_named_multiverse_gets_the_default_path() {
        let dir = tempdir().unwrap();
        let content = "[projects.not-the-hub]\npath = \"<<PLACEHOLDER: x>>\"\n";
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(content, &config_path).unwrap();
        assert!(config.projects["not-the-hub"].path.is_placeholder());
    }

    #[test]
    fn omitting_path_for_a_non_hub_project_is_still_refused() {
        let dir = tempdir().unwrap();
        let content = "[projects.not-the-hub]\nshort = \"nth\"\n";
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("path"));
    }

    // -- card 20261110-b-590e00: the cargo-forced sentinel is refused ----
    //
    // Worker panes now export the live `MULTIVERSE_STATE_DIR`/
    // `MULTIVERSE_CONFIG` into every process they spawn (merged `0f90860`);
    // `.cargo/config.toml` force-sets both to a reserved sentinel for every
    // `cargo build`/`test`/`run` so that value, not the ambient live path,
    // is what an unguarded read actually sees. These tests cover the
    // refusal logic in isolation, without needing `cargo test` itself to
    // be mid-force: they set the sentinel by hand, the same literal
    // `.cargo/config.toml` would force, and confirm these two env readers
    // refuse it — proof that, pre-fix, nothing here would have stopped an
    // unguarded read from returning whatever `$MULTIVERSE_STATE_DIR`/
    // `$MULTIVERSE_CONFIG` held (these `assert_eq!`/`unwrap()` calls below
    // are exactly what `FORBIDDEN_LIVE_*_SENTINEL`'s doc describes as the
    // hazard, and fail on code from before this card without the
    // `if ... == Some(sentinel)` checks in `resolve_config_path_from_env`/
    // `config_state_dir_from_env`).

    /// [`StateDirEnvGuard`]'s twin for `MULTIVERSE_CONFIG` — no earlier
    /// test in this file touches that variable, so this is the first
    /// guard for it.
    struct ConfigEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl ConfigEnvGuard {
        fn set(value: &std::ffi::OsStr) -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::var_os("MULTIVERSE_CONFIG");
            std::env::set_var("MULTIVERSE_CONFIG", value);
            Self {
                previous,
                _lock: held,
            }
        }
    }

    impl Drop for ConfigEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("MULTIVERSE_CONFIG", value),
                None => std::env::remove_var("MULTIVERSE_CONFIG"),
            }
        }
    }

    #[test]
    fn resolve_config_path_from_env_refuses_the_forced_sentinel_when_unguarded() {
        let _config = ConfigEnvGuard::set(std::ffi::OsStr::new(FORBIDDEN_LIVE_CONFIG_SENTINEL));
        let err = resolve_config_path_from_env(None).unwrap_err();
        assert!(err.to_string().contains("MULTIVERSE_CONFIG"));
    }

    /// A `--config` override always beats `$MULTIVERSE_CONFIG` (`config_path`
    /// above), so the forced sentinel is never actually consulted in this
    /// shape — the same reason `review_policy.rs`'s
    /// `a_missing_config_file_needs_config_not_a_bare_error` can safely
    /// call this with no guard at all, cargo-forced sentinel or not.
    #[test]
    fn resolve_config_path_from_env_lets_a_cli_override_bypass_the_sentinel() {
        let _config = ConfigEnvGuard::set(std::ffi::OsStr::new(FORBIDDEN_LIVE_CONFIG_SENTINEL));
        let dir = tempdir().unwrap();
        let explicit = dir.path().join("config.toml");
        let resolved = resolve_config_path_from_env(Some(&explicit)).unwrap();
        assert_eq!(resolved, explicit);
    }

    /// A test's own guard overriding `$MULTIVERSE_CONFIG` to a real temp
    /// path (not the sentinel) must keep resolving normally — the whole
    /// point is that only the forced sentinel itself is refused.
    #[test]
    fn resolve_config_path_from_env_accepts_a_guarded_override() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("config.toml");
        let _config = ConfigEnvGuard::set(real.as_os_str());
        let resolved = resolve_config_path_from_env(None).unwrap();
        assert_eq!(resolved, real);
    }

    #[test]
    #[should_panic(expected = "MULTIVERSE_STATE_DIR")]
    fn config_state_dir_from_env_panics_on_the_forced_sentinel() {
        let _state = StateDirEnvGuard::set(Path::new(FORBIDDEN_LIVE_STATE_DIR_SENTINEL));
        let _ = config_state_dir_from_env(Path::new("/irrelevant/config.toml"));
    }

    /// Unlike `resolve_config_path_from_env`, this function has no
    /// override parameter of its own to bypass the check on — a guarded,
    /// non-sentinel `$MULTIVERSE_STATE_DIR` is the only way to keep using
    /// it under cargo, and that must still work.
    #[test]
    fn config_state_dir_from_env_still_honors_a_guarded_override() {
        let dir = tempdir().unwrap();
        let state_dir = dir.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let _state = StateDirEnvGuard::set(&state_dir);
        let resolved = config_state_dir_from_env(Path::new("/irrelevant/config.toml"));
        assert_eq!(resolved, state_dir);
    }

    // -- finding 4: a project's local roster.toml is merged in --------

    #[test]
    fn load_config_merges_a_projects_local_roster_toml_chain_override() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        let multiverse_dir = project_root.join(".multiverse");
        fs::create_dir_all(&multiverse_dir).unwrap();
        fs::write(
            multiverse_dir.join("roster.toml"),
            "[chains]\nscout = [\"grok-work\"]\n",
        )
        .unwrap();

        let content = format!(
            r#"
[accounts.claude-personal]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"

[accounts.grok-work]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[roles.scout]
[roles.scout.models]
claude = "<<PLACEHOLDER: x>>"
grok = "<<PLACEHOLDER: x>>"

[projects.example]
path = '{path}'
[projects.example.chains]
scout = ["claude-personal"]
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();

        assert_eq!(
            config.projects["example"].chains.get(&Role::Scout),
            Some(&vec!["grok-work".to_string()])
        );
    }

    #[test]
    fn a_role_not_named_in_the_projects_roster_toml_keeps_the_global_chain() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        let multiverse_dir = project_root.join(".multiverse");
        fs::create_dir_all(&multiverse_dir).unwrap();
        fs::write(multiverse_dir.join("roster.toml"), "[chains]\n").unwrap();

        let content = format!(
            r#"
[accounts.claude-personal]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"

[projects.example]
path = '{path}'
[projects.example.chains]
scout = ["claude-personal"]
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();
        assert_eq!(
            config.projects["example"].chains.get(&Role::Scout),
            Some(&vec!["claude-personal".to_string()])
        );
    }

    /// Two projects, `alpha` and `bravo`, each with its own roster.toml,
    /// loaded as one config.
    fn load_two_rosters(alpha: &str, bravo: &str) -> Result<Config, ConfigError> {
        #[cfg(unix)]
        let dir = mv_core::test_support::private_tempdir();
        #[cfg(windows)]
        let dir = tempdir().unwrap();
        let mut content = String::from(
            r#"
[accounts.codex-seat]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[accounts.grok-seat]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: x>>"
"#,
        );
        for (name, roster) in [("alpha", alpha), ("bravo", bravo)] {
            let root = dir.path().join(name);
            fs::create_dir_all(root.join(".multiverse")).unwrap();
            fs::write(root.join(".multiverse/roster.toml"), roster).unwrap();
            content.push_str(&format!(
                "\n[projects.{name}]\npath = '{}'\n[projects.{name}.chains]\nscout = [\"codex-seat\"]\n",
                root.display()
            ));
        }
        load_config_str(&content, &dir.path().join("config.toml"))
    }

    /// Finding A17: one project's retired key used to refuse every project.
    #[test]
    fn a_retired_role_key_in_one_roster_blocks_only_that_project() {
        let config = load_two_rosters(
            "[chains]\nfixer = [\"grok-seat\"]\nscout = [\"grok-seat\"]\n",
            "[chains]\nscout = [\"grok-seat\"]\n",
        )
        .unwrap();

        let blocked: Vec<&str> = config.blocked_projects.keys().map(String::as_str).collect();
        assert_eq!(blocked, ["alpha"]);
        assert_eq!(config.blocked_projects["alpha"].key, "fixer");
        let refusal = config
            .blocked_project_refusal("alpha")
            .unwrap()
            .replace(std::path::MAIN_SEPARATOR, "/");
        for needle in [
            "project \"alpha\" is blocked",
            "alpha/.multiverse/roster.toml",
            "\"fixer\" is a retired role key",
            "multiverse config migrate",
        ] {
            assert!(refusal.contains(needle), "{needle}: {refusal}");
        }

        assert_eq!(config.blocked_project_refusal("bravo"), None);
        assert_eq!(config.projects["bravo"].chains[&Role::Scout], ["grok-seat"]);
        // No part of the blocked roster is applied.
        assert_eq!(
            config.projects["alpha"].chains[&Role::Scout],
            ["codex-seat"]
        );
    }

    #[test]
    fn a_roster_vendor_the_fleet_chain_leaves_out_is_found() {
        let found = |alpha: &str| {
            let mut config = load_two_rosters(alpha, "[chains]\n").unwrap();
            // A second Codex seat, whose `vendor` defaults to its own name.
            let mut second = config.accounts["codex-seat"].clone();
            second.name = "codex-two".to_owned();
            second.vendor = "codex-two".to_owned();
            config.accounts.insert("codex-two".to_owned(), second);
            let alpha = config.projects.get_mut("alpha").unwrap();
            let scout = alpha.chains.get_mut(&Role::Scout).unwrap();
            scout.push("codex-two".to_owned());
            crate::roster::vendors_outside_fleet_chain(&config)
        };
        assert_eq!(
            found("[chains]\nscout = [\"codex-seat\", \"grok-seat\"]\n"),
            [crate::roster::VendorOutsideFleetChain {
                project: "alpha".to_owned(),
                role: Role::Scout,
                vendor: "grok".to_owned(),
                seats: vec!["grok-seat".to_owned()],
            }]
        );
        // The fleet's own vendor, a role `config.toml` gives no chain, and a
        // roster with no chain of its own.
        for alpha in [
            "[chains]\nscout = [\"codex-seat\"]\n",
            "[chains]\ncritic = [\"grok-seat\"]\n",
            "[chains]\n",
        ] {
            assert!(found(alpha).is_empty(), "{alpha}");
        }
    }

    /// A retired key used to short-circuit the roster parse, so an
    /// unknown table, empty current-role chain, unknown current role, or
    /// unknown account in the same file blocked only that project.
    #[test]
    fn a_retired_role_key_does_not_mask_other_roster_errors() {
        for (alpha, needle) in [
            (
                "[chains]\ncritic = []\nfixer = [\"codex-seat\"]\n",
                "empty chain",
            ),
            (
                "[accounts.sneaky]\n[chains]\nfixer = [\"codex-seat\"]\n",
                "not permitted",
            ),
            (
                "[chains]\nfixer = [\"codex-seat\"]\nscuot = [\"codex-seat\"]\n",
                "unknown role",
            ),
            (
                "[chains]\nfixer = [\"codex-seat\"]\nscout = [\"no-such-seat\"]\n",
                "unknown account",
            ),
        ] {
            let error = load_two_rosters(alpha, "[chains]\n").unwrap_err();
            assert!(error.message().contains(needle), "{alpha}: {error}");
        }
    }

    #[test]
    fn any_other_roster_error_still_refuses_the_whole_config() {
        for (alpha, needle) in [
            ("[chains\n", "malformed TOML"),
            ("[accounts.sneaky]\n", "not permitted"),
            ("[chains]\nscuot = [\"codex-seat\"]\n", "unknown role"),
            ("[chains]\nscout = []\n", "empty chain"),
            ("[chains]\nscout = [\"no-such-seat\"]\n", "unknown account"),
        ] {
            let error = load_two_rosters(alpha, "[chains]\n").unwrap_err();
            assert!(error.message().contains(needle), "{alpha}: {error}");
        }
    }

    #[test]
    fn council_in_a_roster_is_a_current_key_and_blocks_nothing() {
        let config =
            load_two_rosters("[chains]\ncouncil = [\"codex-seat\"]\n", "[chains]\n").unwrap();
        assert!(config.blocked_projects.is_empty());
    }

    // -- finding 6: `~` expansion / abspath on env var overrides ------

    #[test]
    fn config_path_expands_a_tilde_cli_override() {
        let home = Path::new("/home/user");
        assert_eq!(
            config_path(Some(Path::new("~/custom/config.toml")), None, home),
            PathBuf::from("/home/user/custom/config.toml")
        );
    }

    #[test]
    fn config_path_expands_a_tilde_env_override() {
        let home = Path::new("/home/user");
        assert_eq!(
            config_path(None, Some(Path::new("~/env/config.toml")), home),
            PathBuf::from("/home/user/env/config.toml")
        );
    }

    #[test]
    fn config_path_expands_a_bare_tilde() {
        let home = Path::new("/home/user");
        assert_eq!(
            config_path(Some(Path::new("~")), None, home),
            PathBuf::from("/home/user")
        );
    }

    // -- finding 8/9/10/11: schema strictness parity ------------------

    #[test]
    fn stale_q14_kind_key_is_refused_naming_the_fix() {
        let dir = tempdir().unwrap();
        let content = r#"
[roles.scout]
kind = "claude"
[roles.scout.models]
claude = "<<PLACEHOLDER: x>>"
"#;
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("kind"));
        assert!(err.message().contains("Q14"));
    }

    #[test]
    fn stale_q14_model_key_is_refused_naming_the_fix() {
        let dir = tempdir().unwrap();
        let content = r#"
[roles.scout]
model = "<<PLACEHOLDER: x>>"
"#;
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("model"));
        assert!(err.message().contains("Q14"));
    }

    #[test]
    fn an_empty_model_string_is_refused() {
        let dir = tempdir().unwrap();
        let content = r#"
[roles.scout]
[roles.scout.models]
claude = ""
"#;
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("non-empty"));
    }

    #[test]
    fn an_empty_global_chain_is_accepted_like_python() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(&project_root).unwrap();
        let content = format!(
            r#"
[projects.example]
path = '{path}'
[projects.example.chains]
scout = []
"#,
            path = project_root.display()
        );
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(&content, &config_path).unwrap();
        assert_eq!(
            config.projects["example"].chains.get(&Role::Scout),
            Some(&Vec::<String>::new())
        );
    }

    #[test]
    fn unavailable_until_accepts_a_space_separator_and_fractional_seconds() {
        let dir = tempdir().unwrap();
        for value in [
            "2026-11-02 12:00:00",
            "2026-11-02T12:00:00.123456",
            "2026-11-02 12:00:00.5",
        ] {
            let content = format!(
                r#"
[accounts.a]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: x>>"
unavailable_until = "{value}"
"#
            );
            let config_path = dir.path().join("config.toml");
            let config = load_config_str(&content, &config_path)
                .unwrap_or_else(|e| panic!("{value:?} should parse: {e}"));
            assert_eq!(
                config.accounts["a"].unavailable_until.as_deref(),
                Some(value)
            );
        }
    }

    #[test]
    fn require_cross_vendor_for_refuses_an_empty_string() {
        let dir = tempdir().unwrap();
        let content = "[review_policy]\nrequire_cross_vendor_for = [\"\"]\n";
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("non-empty"));
    }

    #[test]
    fn review_effort_refuses_an_empty_string() {
        let dir = tempdir().unwrap();
        let content = "[review_policy]\nreview_effort = \"\"\n";
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("non-empty"));
    }

    /// `"xhigh"` and `"minimal"` (added by the rework in this commit,
    /// since codex accepts `"minimal"` and Claude Code/codex accept
    /// `"xhigh"`) are in [`KNOWN_EFFORT_LEVELS`] along with every level
    /// already documented, so none of them warn.
    #[test]
    fn review_effort_accepts_every_known_level_with_no_warning() {
        for level in KNOWN_EFFORT_LEVELS {
            let dir = tempdir().unwrap();
            let content = format!("[review_policy]\nreview_effort = \"{level}\"\n");
            let config_path = dir.path().join("config.toml");
            let config = load_config_str(&content, &config_path)
                .unwrap_or_else(|e| panic!("{level:?} should parse: {e}"));
            assert_eq!(config.review_policy.effort, *level);
            assert!(
                config.warnings.is_empty(),
                "{level:?} should not warn: {:?}",
                config.warnings
            );
        }
    }

    /// Rework of `8174085`: an unrecognized `review_effort` used to be a
    /// load-time error (exit code 3); it is now exactly one load warning,
    /// and the config still loads with the value passed through
    /// unchanged. Revert check: turning `warn_unrecognized_effort` back
    /// into a `require_one_of` call makes this test fail, since
    /// `load_config_str` would then return `Err` instead of `Ok`.
    #[test]
    fn review_effort_warns_on_an_unrecognized_level_but_still_loads() {
        let dir = tempdir().unwrap();
        let content = "[review_policy]\nreview_effort = \"hihg\"\n";
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(content, &config_path).unwrap();
        assert_eq!(config.review_policy.effort, "hihg");
        assert_eq!(config.warnings.len(), 1);
        assert!(config.warnings[0].contains("hihg"));
    }

    #[test]
    fn role_effort_refuses_an_empty_string() {
        let dir = tempdir().unwrap();
        let content = "[roles.scout]\nwrite_scope = \"none\"\neffort = \"\"\n\n\
             [roles.scout.models]\nclaude = \"m\"\n";
        let config_path = dir.path().join("config.toml");
        let err = load_config_str(content, &config_path).unwrap_err();
        assert!(err.message().contains("non-empty"));
    }

    #[test]
    fn role_effort_accepts_every_known_level_with_no_warning() {
        for level in KNOWN_EFFORT_LEVELS {
            let dir = tempdir().unwrap();
            let content = format!(
                "[roles.scout]\nwrite_scope = \"none\"\neffort = \"{level}\"\n\n\
                 [roles.scout.models]\nclaude = \"m\"\n"
            );
            let config_path = dir.path().join("config.toml");
            let config = load_config_str(&content, &config_path)
                .unwrap_or_else(|e| panic!("{level:?} should parse: {e}"));
            assert_eq!(config.roles[&Role::Scout].effort.as_deref(), Some(*level));
            assert!(
                config.warnings.is_empty(),
                "{level:?} should not warn: {:?}",
                config.warnings
            );
        }
    }

    /// Rework of `8174085`: an unrecognized role `effort` used to be a
    /// load-time error (exit code 3); it is now exactly one load warning
    /// naming the value and the `models` kind(s) it would be forwarded
    /// to, and the config still loads. Revert check: turning
    /// `warn_unrecognized_effort` back into a `require_one_of` call makes
    /// this test fail, since `load_config_str` would then return `Err`.
    #[test]
    fn role_effort_warns_on_an_unrecognized_level_but_still_loads() {
        let dir = tempdir().unwrap();
        let content = "[roles.scout]\nwrite_scope = \"none\"\neffort = \"extreme\"\n\n\
             [roles.scout.models]\nclaude = \"m\"\n";
        let config_path = dir.path().join("config.toml");
        let config = load_config_str(content, &config_path).unwrap();
        assert_eq!(
            config.roles[&Role::Scout].effort.as_deref(),
            Some("extreme")
        );
        assert_eq!(config.warnings.len(), 1);
        assert!(config.warnings[0].contains("extreme"));
        assert!(config.warnings[0].contains("claude"));
    }

    /// Guards `HOME` for [`resolve_home_dir_falls_back_to_the_passwd_home_when_home_is_unset`]
    /// (a lock plus restore-on-drop), kept local since no other test in
    /// this file touches `HOME`.
    struct HomeEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl HomeEnvGuard {
        fn unset() -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::var_os("HOME");
            std::env::remove_var("HOME");
            Self {
                previous,
                _lock: held,
            }
        }
    }

    impl Drop for HomeEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    /// Card `20261106-reviewer-abf805`'s finding: `HOME` unset must not
    /// resolve to `/` — that is what made `dispatch.rs`'s claude deny-list
    /// protect `/.ssh/**`/`/.gitconfig` instead of the real user's home.
    #[test]
    fn resolve_home_dir_falls_back_to_the_passwd_home_when_home_is_unset() {
        let _home = HomeEnvGuard::unset();
        let resolved = resolve_home_dir().expect("the test process must have a passwd entry");
        assert_ne!(resolved, PathBuf::from("/"));
        assert_eq!(home_dir_from_env(), resolved);
    }
}

#[cfg(test)]
mod heavy_tests {
    use super::*;

    #[test]
    fn lane_remote_defaults_overrides_and_invalid_values() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        let parse = |s: &str| load_config_str(s, Path::new("config.toml")).unwrap();
        assert_eq!(parse("").heavy.lane_remote, LaneRemote::Allow);
        for (raw, policy) in [("allow", LaneRemote::Allow), ("refuse", LaneRemote::Refuse)] {
            let config = parse(&format!("[heavy]\nlane_remote = '{raw}'\n[projects.example]\npath = '/isolated/project'\nlane_remote = '{raw}'\n"));
            assert_eq!(config.heavy.lane_remote, policy);
            assert_eq!(config.projects["example"].lane_remote, Some(policy));
            assert!(config.warnings.is_empty());
        }
        assert_eq!(
            parse("[projects.example]\npath = '/isolated/project'\n").projects["example"]
                .lane_remote,
            None
        );
        for scope in [
            "[heavy]\n",
            "[projects.example]\npath = '/isolated/project'\n",
        ] {
            for value in ["'deny'", "'ALLOW'", "''", "true", "1", "[]"] {
                let error = load_config_str(
                    &format!("{scope}lane_remote = {value}\n"),
                    Path::new("config.toml"),
                )
                .unwrap_err();
                assert!(error.to_string().contains("lane_remote"), "{error}");
            }
        }
    }

    /// Fails if a valid spelling of a host is refused or warned about, or if
    /// an entry that could never match a connection loads.
    #[test]
    fn production_hosts_accepts_hosts_and_refuses_everything_else() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        let load = |line: &str| {
            load_config_str(
                &format!("[projects.example]\npath = '/isolated/project'\n{line}\n"),
                Path::new("config.toml"),
            )
        };
        let accepted: [(&str, &[&str]); 3] = [
            ("", &[]),
            ("production_hosts = []", &[]),
            (
                "production_hosts = ['db-prod', 'Db_1.example.invalid', '192.0.2.5', '2001:db8::5', 'fe80::1%en0']",
                &["db-prod", "Db_1.example.invalid", "192.0.2.5", "2001:db8::5", "fe80::1%en0"],
            ),
        ];
        for (line, expected) in accepted {
            let config = load(line).unwrap();
            assert_eq!(config.projects["example"].production_hosts, expected);
            assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        }
        for value in [
            "'db-prod'",
            "true",
            "[1]",
            "['db-prod', false]",
            "['']",
            "['-oProxyCommand=x']",
            "['db prod']",
            "[' db-prod']",
            "[\"db-prod\\n\"]",
            "['root@db-prod']",
            "['db-prod:22']",
            "['ssh://db-prod']",
            "['[2001:db8::5]']",
            "['*.example.invalid']",
        ] {
            let error = load(&format!("production_hosts = {value}")).unwrap_err();
            assert!(
                error.to_string().contains("production_hosts"),
                "{value}: {error}"
            );
        }
    }

    #[test]
    fn heavy_defaults_and_operator_settings() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        let parse = |s: &str| load_config_str(s, Path::new("config.toml")).unwrap();
        assert_eq!(parse("").heavy, Heavy::default());
        let config = parse("[heavy]\nlocal_slots = 0\nbuild_host = 'build-alias'\ndefault_wait = '1h30m'\nhost_lock = '/isolated/host.lock'\n");
        assert_eq!(config.heavy.local_slots, 0);
        assert_eq!(config.heavy.remote_slots, 1);
        assert_eq!(config.heavy.build_host.as_deref(), Some("build-alias"));
        assert_eq!(config.heavy.default_wait.as_secs(), 5400);
        assert!(config.warnings.is_empty());
        let remote_disabled = parse("[heavy]\nbuild_host = 'build-alias'\nremote_slots = 0\n");
        assert_eq!(remote_disabled.heavy.remote_slots, 0);
        assert_eq!(parse("[heavy]\nlocal_slots = 8\n").heavy.local_slots, 8);
        assert_eq!(parse("[heavy]\nremote_slots = 8\n").heavy.remote_slots, 8);
        assert_eq!(parse("[heavy]\nlocal_slots = 2\n").heavy.local_slots, 2);
        assert_eq!(parse("").heavy.local_min_free, None);
        assert_eq!(
            parse("[heavy]\nlocal_min_free = 'off'\n")
                .heavy
                .local_min_free,
            None
        );
        assert_eq!(
            parse("[heavy]\nlocal_min_free = 'OFF'\n")
                .heavy
                .local_min_free,
            None
        );
        assert_eq!(
            parse("[heavy]\nlocal_min_free = '20G'\n")
                .heavy
                .local_min_free,
            Some(20 << 30)
        );
        assert_eq!(parse("").heavy.remote_max_runtime, None);
        assert!(!parse("").heavy.remote_probe);
        assert_eq!(
            parse("[heavy]\nremote_max_runtime = 'off'\n")
                .heavy
                .remote_max_runtime,
            None
        );
        assert_eq!(
            parse("[heavy]\nremote_max_runtime = 'OFF'\n")
                .heavy
                .remote_max_runtime,
            None
        );
        assert_eq!(
            parse("[heavy]\nremote_max_runtime = '2h'\n")
                .heavy
                .remote_max_runtime,
            Some(std::time::Duration::from_secs(7200))
        );
        assert_eq!(
            parse("[heavy]\nremote_max_runtime = '1h30m'\n")
                .heavy
                .remote_max_runtime,
            Some(std::time::Duration::from_secs(5400))
        );
        assert!(parse("[heavy]\nremote_probe = true\n").heavy.remote_probe);
        assert!(!parse("[heavy]\nremote_probe = false\n").heavy.remote_probe);
        assert!(parse("[heavy]\nunknown_setting = true\n")
            .warnings
            .iter()
            .any(|w| w.contains("unknown_setting")));
    }

    #[test]
    fn heavy_remote_runtime_and_probe_reject_malformed() {
        for setting in [
            "remote_max_runtime = '0s'",
            "remote_max_runtime = '31d'",
            "remote_max_runtime = 60",
            "remote_max_runtime = true",
            "remote_max_runtime = ''",
            "remote_max_runtime = 'nope'",
            "remote_probe = 'true'",
            "remote_probe = 1",
            "remote_probe = 'off'",
        ] {
            let err = load_config_str(&format!("[heavy]\n{setting}\n"), Path::new("config.toml"))
                .expect_err(setting);
            let text = err.to_string();
            assert!(
                text.contains("remote_max_runtime")
                    || text.contains("remote_probe")
                    || text.contains("heavy wait")
                    || text.contains("boolean")
                    || text.contains("string"),
                "{setting}: {text}"
            );
        }
        let off = load_config_str(
            "[heavy]\nremote_max_runtime = 'off'\nremote_probe = false\n",
            Path::new("config.toml"),
        )
        .unwrap();
        assert_eq!(off.heavy.remote_max_runtime, None);
        assert!(!off.heavy.remote_probe);
        assert!(off.warnings.is_empty(), "{:?}", off.warnings);
    }

    #[test]
    fn heavy_remote_max_load_parses_a_limit_and_rejects_malformed() {
        let parse = |raw: &str| load_config_str(raw, Path::new("config.toml"));
        assert_eq!(parse("").unwrap().heavy.remote_max_load, None);
        for (setting, expected) in [
            ("remote_max_load = 48", Some(48)),
            ("remote_max_load = 'off'", None),
            ("remote_max_load = 'OFF'", None),
        ] {
            let config = parse(&format!("[heavy]\n{setting}\n")).unwrap();
            assert_eq!(config.heavy.remote_max_load, expected, "{setting}");
            assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        }
        for setting in [
            "remote_max_load = 0",
            "remote_max_load = -1",
            "remote_max_load = 4294967296",
            "remote_max_load = 48.5",
            "remote_max_load = '48'",
            "remote_max_load = ''",
            "remote_max_load = true",
        ] {
            let err = parse(&format!("[heavy]\n{setting}\n")).expect_err(setting);
            assert!(err.to_string().contains("remote_max_load"), "{err}");
        }
    }

    #[test]
    fn heavy_local_min_free_parses_sizes_and_rejects_malformed() {
        assert_eq!(heavy_size_bytes("1B").unwrap(), 1);
        assert_eq!(heavy_size_bytes("512M").unwrap(), 512 << 20);
        assert_eq!(heavy_size_bytes("20g").unwrap(), 20 << 30);
        assert_eq!(heavy_size_bytes("1T").unwrap(), 1 << 40);
        assert_eq!(format_heavy_size(20 << 30), "20G");
        assert_eq!(format_heavy_size(1536), "1536B");
        for raw in [
            "",
            "off",
            "0G",
            "0B",
            "20",
            "20GiB",
            "20 G",
            "-1G",
            "1.5G",
            "G",
            "20X",
            "18446744073709551615T",
        ] {
            assert!(heavy_size_bytes(raw).is_err(), "{raw}");
        }
        for setting in [
            "local_min_free = 'nope'",
            "local_min_free = 20",
            "local_min_free = true",
            "local_min_free = '0G'",
            "local_min_free = ''",
        ] {
            let err = load_config_str(&format!("[heavy]\n{setting}\n"), Path::new("config.toml"))
                .expect_err(setting);
            let text = err.to_string();
            assert!(
                text.contains("local_min_free") || text.contains("string"),
                "{setting}: {text}"
            );
        }
        let off = load_config_str(
            "[heavy]\nlocal_min_free = 'off'\n",
            Path::new("config.toml"),
        )
        .unwrap();
        assert_eq!(off.heavy.local_min_free, None);
        assert!(off.warnings.is_empty(), "{:?}", off.warnings);
    }

    #[test]
    fn heavy_per_project_caps_default_validate_and_accept_boundaries() {
        let defaults = load_config_str("", Path::new("config.toml")).unwrap();
        assert_eq!(defaults.heavy.per_project_held, 1);
        assert_eq!(defaults.heavy.per_project_waiting, 1);
        for key in ["per_project_held", "per_project_waiting"] {
            for value in ["0", "8"] {
                let config = load_config_str(
                    &format!("[heavy]\n{key} = {value}\n"),
                    Path::new("config.toml"),
                )
                .unwrap();
                assert!(config.warnings.is_empty());
                let actual = if key == "per_project_held" {
                    config.heavy.per_project_held
                } else {
                    config.heavy.per_project_waiting
                };
                assert_eq!(actual, value.parse::<u32>().unwrap());
            }
            for value in ["9", "-1", "true", "'1'", "1.5"] {
                assert!(
                    load_config_str(
                        &format!("[heavy]\n{key} = {value}\n"),
                        Path::new("config.toml")
                    )
                    .is_err(),
                    "{key} = {value}"
                );
            }
        }
    }

    #[test]
    fn heavy_rejects_bad_types_capacities_and_waits() {
        for setting in [
            "local_slots = 9",
            "remote_slots = 9",
            "remote_slots = -1",
            "local_slots = true",
            "build_host = ''",
            "build_host = '-bad-alias'",
            "build_host = 'user@host'",
            "build_host = 'host:22'",
            "host_lock = 'relative'",
            "default_wait = '0s'",
            "default_wait = 60",
            "remote_max_runtime = '0s'",
            "remote_max_runtime = 60",
            "remote_probe = 1",
        ] {
            let err = load_config_str(&format!("[heavy]\n{setting}\n"), Path::new("config.toml"))
                .expect_err(setting);
            if setting.contains("= 9") {
                assert!(err.to_string().contains("0..=8"), "{setting}: {err}");
            }
        }
        for raw in [
            "",
            "0s",
            "-1s",
            "1",
            "1.5m",
            "NaN",
            "31d",
            "18446744073709551615d",
            "1m2",
            "1秒",
        ] {
            assert!(heavy_wait_duration(raw).is_err(), "{raw}");
        }
        assert_eq!(heavy_wait_duration("1h30m5s").unwrap().as_secs(), 5405);
    }

    #[test]
    fn previous_names_parses_resolves_and_rejects_collisions() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        let toml = r#"
[projects.beta]
path = "/tmp/beta"
previous_names = ["alpha", "alpha-v0"]
"#;
        let config = load_config_str(toml, Path::new("config.toml")).unwrap();
        assert!(
            config.warnings.is_empty(),
            "warnings: {:?}",
            config.warnings
        );
        assert_eq!(
            config.project_aliases("beta"),
            &["alpha".to_string(), "alpha-v0".to_string()]
        );
        assert_eq!(config.renamed_to("alpha"), Some("beta"));
        assert_eq!(config.renamed_to("alpha-v0"), Some("beta"));
        assert_eq!(config.renamed_to("beta"), None);
        assert_eq!(config.renamed_to("gamma"), None);
        assert_eq!(config.canonical_project_name("alpha"), Some("beta"));
        assert_eq!(config.canonical_project_name("beta"), Some("beta"));
        assert_eq!(config.canonical_project_name("gamma"), None);
        assert_eq!(
            config.alias_map().get("alpha").map(String::as_str),
            Some("beta")
        );

        // Self-alias, duplicate, invalid identifier, active collision, and cross-project collision all fail.
        for bad in [
            "[projects.beta]\npath = \"/tmp/beta\"\nprevious_names = [\"beta\"]\n",
            "[projects.beta]\npath = \"/tmp/beta\"\nprevious_names = [\"alpha\", \"alpha\"]\n",
            "[projects.beta]\npath = \"/tmp/beta\"\nprevious_names = [\"../bad\"]\n",
            "[projects.alpha]\npath = \"/tmp/alpha\"\n[projects.beta]\npath = \"/tmp/beta\"\nprevious_names = [\"alpha\"]\n",
            "[projects.beta]\npath = \"/tmp/beta\"\nprevious_names = [\"old\"]\n[projects.gamma]\npath = \"/tmp/gamma\"\nprevious_names = [\"old\"]\n",
        ] {
            assert!(
                load_config_str(bad, Path::new("config.toml")).is_err(),
                "expected error for:\n{bad}"
            );
        }
    }

    #[test]
    fn docker_context_parses_set_empty_absent_comments_and_rejects_bad_types() {
        let path = Path::new("config.toml");

        // Absent [docker] table leaves context unset with no warnings.
        let absent = load_config_str("", path).unwrap();
        assert_eq!(absent.docker, Docker::default());
        assert_eq!(absent.docker.context, None);
        assert!(absent.warnings.is_empty(), "{:?}", absent.warnings);

        // Empty [docker] table also leaves context unset.
        let empty_table = load_config_str("[docker]\n", path).unwrap();
        assert_eq!(empty_table.docker.context, None);
        assert!(
            empty_table.warnings.is_empty(),
            "{:?}",
            empty_table.warnings
        );

        // Configured context with surrounding and inline TOML comments.
        let configured = load_config_str(
            "# top comment\n[docker]\n# target daemon\ncontext = \"build-host\" # remote host\n",
            path,
        )
        .unwrap();
        assert_eq!(configured.docker.context.as_deref(), Some("build-host"));
        assert!(configured.warnings.is_empty(), "{:?}", configured.warnings);

        // Empty or whitespace-only string counts as unset.
        for raw in [
            "[docker]\ncontext = \"\"\n",
            "[docker]\ncontext = \"   \"\n",
        ] {
            let parsed = load_config_str(raw, path).unwrap();
            assert_eq!(parsed.docker.context, None, "for {raw:?}");
            assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
        }

        // Unknown key under [docker] warns with a did-you-mean hint.
        let typo = load_config_str("[docker]\ncontxt = \"build-host\"\n", path).unwrap();
        assert_eq!(typo.docker.context, None);
        assert!(
            typo.warnings
                .iter()
                .any(|w| w.contains("docker: unknown key \"contxt\"") && w.contains("context")),
            "{:?}",
            typo.warnings
        );

        // Wrong types fail at load time.
        for bad in ["docker = \"build-host\"\n", "[docker]\ncontext = 42\n"] {
            assert!(
                load_config_str(bad, path).is_err(),
                "expected config error for {bad:?}"
            );
        }
    }

    #[test]
    fn docker_context_block_and_comments_survive_toml_edit_writers_byte_identical() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        // Revert-mutation: have any toml_edit writer rewrite or drop lines in an untouched block (e.g. [accounts.claude-personal], [docker], or max_concurrent) -> byte-identical span assertion fails.
        let top_block = "\
# Top comment
max_concurrent = 3 # keep me
";
        let docker_block = "\
# Docker host probe settings
[docker] # explicit daemon target
# Never fall back to the default local context.
context = \"build-host\" # remote daemon
";
        let account_block = "\
[accounts.claude-personal]
# Keep account comment
kind = \"claude\"
config_dir_var = \"CLAUDE_CONFIG_DIR\"
config_dir = \"<<PLACEHOLDER: personal claude>>\"
";
        let untouched_prefix = format!("{top_block}\n{docker_block}\n{account_block}");
        let raw = format!(
            "\
{untouched_prefix}
[projects.alpha]
# Keep project comment
path = \"/tmp/alpha\"
"
        );
        let before_spans = [
            ("top-level settings", top_block),
            ("[docker] block", docker_block),
            ("[accounts.claude-personal] block", account_block),
            ("full untouched prefix", untouched_prefix.as_str()),
            ("renamed project comment", "# Keep project comment\n"),
        ];
        for (label, span) in before_spans {
            assert!(
                raw.contains(span),
                "precondition: pre-edit config must contain {label}"
            );
        }

        let mut doc: toml_edit::DocumentMut = raw.parse().unwrap();
        // Exercise the three user-facing toml_edit writers (onboard, add, project rename).
        crate::edit::append_account(
            &mut doc,
            "codex-work",
            &[
                ("kind", "codex"),
                ("config_dir_var", "CODEX_HOME"),
                ("config_dir", "<<PLACEHOLDER: work codex>>"),
            ],
        )
        .unwrap();
        crate::edit::append_project(&mut doc, "beta", &[("path", "/tmp/beta")]).unwrap();
        crate::edit::rename_project(&mut doc, "alpha", "gamma", Some("/tmp/gamma")).unwrap();

        let rendered = doc.to_string();
        for (label, span) in before_spans {
            assert!(
                rendered.contains(span),
                "{label} must stay byte-identical after toml_edit writers:\n{rendered}"
            );
        }
        assert!(
            rendered.starts_with(&untouched_prefix),
            "untouched prefix before edited/appended tables must stay byte-identical:\n{rendered}"
        );

        let reloaded = load_config_str(&rendered, Path::new("config.toml")).unwrap();
        assert_eq!(reloaded.max_concurrent, 3);
        assert_eq!(reloaded.docker.context.as_deref(), Some("build-host"));
        assert!(reloaded.warnings.is_empty(), "{:?}", reloaded.warnings);
        let personal = reloaded
            .accounts
            .get("claude-personal")
            .expect("untouched [accounts.claude-personal] must still load after reload");
        assert_eq!(personal.kind, "claude");
        assert_eq!(personal.config_dir_var, "CLAUDE_CONFIG_DIR");
        assert_eq!(
            personal.config_dir,
            MaybePlaceholder::Placeholder("<<PLACEHOLDER: personal claude>>".into())
        );
        assert!(reloaded.accounts.contains_key("codex-work"));
        assert!(reloaded.projects.contains_key("beta"));
        assert!(reloaded.projects.contains_key("gamma"));
    }
}

#[cfg(test)]
mod placement_tests {
    use super::*;
    use tempfile::tempdir;

    /// Two seats and two projects for the single-seat placement tests
    /// (card `20261207-b-540d0a`); `extra` is appended verbatim.
    fn placement_config(dir: &Path, project_keys: &str, extra: &str) -> String {
        let a = dir.join("project-a");
        let b = dir.join("project-b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        format!(
            r#"
[accounts.seat-one]
kind = "codex"
short = "s1"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[accounts.seat-two]
kind = "codex"
short = "s2"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: y>>"

[projects.alpha]
path = '{a}'
{project_keys}

[projects.beta]
path = '{b}'
{extra}
"#,
            a = a.display(),
            b = b.display(),
        )
    }

    #[test]
    fn placement_defaults_to_an_unpinned_fleet_queue() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &placement_config(dir.path(), "", ""),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        assert_eq!(config.placement("alpha"), ProjectPlacement::default());
        assert_eq!(config.placement("alpha").queue, ProjectQueue::Fleet);
        assert!(!config.has_seat_placement());
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    }

    #[test]
    fn a_pinned_project_defaults_to_its_own_queue_of_two_lanes() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &placement_config(
                dir.path(),
                "seat = \"seat-one\"\nseat_caps = { seat-one = 1 }",
                "[seats.seat-one]\nmax_lanes = 4\n",
            ),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let alpha = config.placement("alpha");
        assert_eq!(alpha.seat.as_deref(), Some("seat-one"));
        assert_eq!(alpha.queue, ProjectQueue::Own);
        assert_eq!(alpha.max_lanes, Some(DEFAULT_OWN_QUEUE_MAX_LANES));
        assert_eq!(alpha.seat_caps.get("seat-one"), Some(&1));
        assert!(alpha.single_vendor_review());
        assert_eq!(config.seat_max_lanes("seat-one"), Some(4));
        assert_eq!(config.seat_max_lanes("seat-two"), None);
        assert_eq!(config.placement("beta").queue, ProjectQueue::Fleet);
        assert!(config.has_seat_placement());
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    }

    #[test]
    fn a_pinned_project_may_stay_on_the_fleet_queue_and_borrow_a_critic() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &placement_config(
                dir.path(),
                "seat = \"seat-one\"\nqueue = \"fleet\"\nborrow_critic = true",
                "queue = \"own\"\nmax_lanes = 5\n",
            ),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let alpha = config.placement("alpha");
        assert_eq!(alpha.queue, ProjectQueue::Fleet);
        assert_eq!(alpha.max_lanes, None);
        assert!(!alpha.single_vendor_review());
        let beta = config.placement("beta");
        assert_eq!(beta.seat, None);
        assert_eq!(beta.queue, ProjectQueue::Own);
        assert_eq!(beta.max_lanes, Some(5));
    }

    /// Off unless a project turns it on, and only for that project.
    #[test]
    fn reader_sandbox_is_off_by_default_and_set_per_project() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &placement_config(dir.path(), "reader_sandbox = true", ""),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        assert!(config.placement("alpha").reader_sandbox);
        assert!(!config.placement("beta").reader_sandbox);
        assert!(!config.has_seat_placement());
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
    }

    #[test]
    fn bad_placement_values_are_config_errors() {
        let dir = tempdir().unwrap();
        for (keys, extra, needle) in [
            ("seat = \"ghost\"", "", "ghost"),
            ("seat = 3", "", "seat"),
            ("queue = \"mine\"", "", "queue must be one of own, fleet"),
            ("max_lanes = 2", "", "needs queue = \"own\""),
            ("queue = \"own\"\nmax_lanes = 0", "", "max_lanes"),
            ("seat_caps = { ghost = 1 }", "", "ghost"),
            ("seat_caps = { seat-one = 0 }", "", "seat-one"),
            ("seat_caps = { seat-one = \"2\" }", "", "seat-one"),
            ("seat_caps = 2", "", "seat_caps"),
            ("borrow_critic = \"yes\"", "", "borrow_critic"),
            ("reader_sandbox = \"yes\"", "", "reader_sandbox"),
            ("", "[seats.ghost]\nmax_lanes = 1\n", "ghost"),
            ("", "[seats.seat-one]\nmax_lanes = 0\n", "max_lanes"),
            ("", "[seats]\nseat-one = 4\n", "seats.seat-one"),
        ] {
            let err = load_config_str(
                &placement_config(dir.path(), keys, extra),
                &dir.path().join("config.toml"),
            )
            .expect_err(keys);
            assert!(
                err.message().contains(needle),
                "{keys:?}/{extra:?}: {}",
                err.message()
            );
        }
    }

    #[test]
    fn an_unknown_seats_key_warns_like_any_other_unknown_key() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &placement_config(dir.path(), "", "[seats.seat-one]\nmax_lane = 4\n"),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        assert!(
            config
                .warnings
                .iter()
                .any(|w| w.contains("seats.seat-one") && w.contains("max_lanes")),
            "{:?}",
            config.warnings
        );
    }

    /// Card `20261207-b-be6aa4`: a pinned project's Nexus runs on its pin,
    /// even a non-interactive seat; an unpinned one on the interactive
    /// account; a `previous_names` alias resolves the same seat.
    #[test]
    fn a_pinned_projects_nexus_runs_on_its_seat_and_an_unpinned_one_on_the_interactive() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &placement_config(
                dir.path(),
                "seat = \"seat-two\"\nprevious_names = [\"old-alpha\"]",
                "",
            )
            .replace(
                "short = \"s1\"\n",
                "short = \"s1\"\ninteractive = true\ncommand = \"codex\"\n",
            ),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let name = |project: &str| config.nexus_account(project).map(|a| a.name.as_str());
        assert_eq!(name("alpha"), Some("seat-two"));
        assert_eq!(name("old-alpha"), Some("seat-two"));
        assert_eq!(name("beta"), Some("seat-one"));
        assert_eq!(name("not-configured"), Some("seat-one"));

        let unseated = load_config_str(
            &placement_config(dir.path(), "seat = \"seat-two\"", ""),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        assert_eq!(
            unseated.nexus_account("alpha").map(|a| a.name.as_str()),
            Some("seat-two")
        );
        assert!(unseated.nexus_account("beta").is_none());
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    /// Revert: default `enabled` back to false and the absent-table
    /// assertion fails; drop `"queue"` from `TOP_LEVEL_KEYS` and the
    /// warning-free assertion fails.
    #[test]
    fn queue_defaults_and_operator_settings() {
        let parse = |s: &str| load_config_str(s, Path::new("config.toml")).unwrap();
        let absent = parse("");
        assert_eq!(absent.queue, QueueSettings::default());
        assert!(absent.queue.enabled);
        assert_eq!(absent.queue.max_per_project, 1);
        assert!(absent.queue.round_robin);
        assert_eq!(absent.queue.tie_order, "fifo");

        let config = parse(
            "[queue]\nenabled = false\nmax_per_project = 0\nround_robin = false\ntie_order = \"fifo\"\n",
        );
        assert!(!config.queue.enabled);
        assert_eq!(config.queue.max_per_project, 0);
        assert!(!config.queue.round_robin);
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);

        assert!(parse("[queue]\nenabeld = true\n")
            .warnings
            .iter()
            .any(|w| w.contains("enabeld")));
    }

    /// Revert: accept any `tie_order` and the `"priority"` case loads.
    #[test]
    fn queue_rejects_an_unknown_tie_order_and_bad_types() {
        let error = load_config_str(
            "[queue]\ntie_order = \"priority\"\n",
            Path::new("config.toml"),
        )
        .unwrap_err();
        assert!(error.message().contains("tie_order"), "{}", error.message());
        for bad in [
            "queue = true\n",
            "[queue]\nenabled = \"yes\"\n",
            "[queue]\nmax_per_project = -1\n",
            "[queue]\nround_robin = 1\n",
            "[queue]\ntie_order = 1\n",
        ] {
            assert!(
                load_config_str(bad, Path::new("config.toml")).is_err(),
                "expected config error for {bad:?}"
            );
        }
    }
}

#[cfg(test)]
mod github_tests {
    use super::*;
    use tempfile::tempdir;

    fn github_config(dir: &Path, project_keys: &str) -> String {
        let project = dir.join("project-a");
        fs::create_dir_all(&project).unwrap();
        format!(
            r#"
[accounts.seat-one]
kind = "codex"
short = "s1"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[projects.alpha]
path = '{project}'
{project_keys}
"#,
            project = project.display(),
        )
    }

    #[test]
    fn missing_github_table_is_omitted() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &github_config(dir.path(), ""),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        assert!(config.github("alpha").is_none());
        assert!(config.github.is_empty());
    }

    #[test]
    fn github_table_defaults_to_origin_main_enabled() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &github_config(dir.path(), "[projects.alpha.github]\n"),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let github = config.github("alpha").expect("table present");
        assert_eq!(github.remote, "origin");
        assert_eq!(github.branch, "main");
        assert_eq!(github.source_tag, None);
        assert!(github.enabled);
    }

    #[test]
    fn github_table_reads_remote_branch_source_tag_and_enabled() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &github_config(
                dir.path(),
                r#"
[projects.alpha.github]
remote = "https://example.invalid/repo.git"
branch = "release"
source_tag = "v*-source"
enabled = true
"#,
            ),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let github = config.github("alpha").expect("table present");
        assert_eq!(github.remote, "https://example.invalid/repo.git");
        assert_eq!(github.branch, "release");
        assert_eq!(github.source_tag.as_deref(), Some("v*-source"));
        assert!(github.enabled);
    }

    #[test]
    fn github_enabled_false_is_stored() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &github_config(dir.path(), "[projects.alpha.github]\nenabled = false\n"),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let github = config.github("alpha").expect("table present");
        assert!(!github.enabled);
        assert_eq!(github.remote, "origin");
        assert_eq!(github.branch, "main");
    }

    #[test]
    fn github_unknown_keys_warn_like_other_project_keys() {
        let dir = tempdir().unwrap();
        let config = load_config_str(
            &github_config(
                dir.path(),
                "[projects.alpha.github]\nreemote = \"origin\"\n",
            ),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        assert!(
            config.warnings.iter().any(|w| w
                .contains("projects.alpha.github: unknown key \"reemote\"")
                && w.contains("remote")),
            "{:?}",
            config.warnings
        );
        assert!(config.github("alpha").is_some());
    }

    #[test]
    fn github_must_be_a_table() {
        let dir = tempdir().unwrap();
        let err = load_config_str(
            &github_config(dir.path(), "github = \"origin\"\n"),
            &dir.path().join("config.toml"),
        )
        .unwrap_err();
        assert!(
            err.message().contains("projects.alpha.github"),
            "{}",
            err.message()
        );
    }
}

#[cfg(test)]
mod heavy_suite_tests {
    use super::*;

    #[test]
    fn suite_state_dir_is_optional_but_must_be_absolute_without_parent_components() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        let path = Path::new("/isolated/config.toml");
        assert!(load_config_str("", path)
            .unwrap()
            .heavy
            .suite_state_dir
            .is_none());
        let config =
            load_config_str("[heavy]\nsuite_state_dir = '/isolated/state'\n", path).unwrap();
        assert_eq!(
            config.heavy.suite_state_dir.as_deref(),
            Some(Path::new(if cfg!(windows) {
                "C:/isolated/state"
            } else {
                "/isolated/state"
            }))
        );
        for value in ["relative", "/isolated/../state", ""] {
            let text = format!("[heavy]\nsuite_state_dir = {value:?}\n");
            assert!(load_config_str(&text, path)
                .unwrap_err()
                .to_string()
                .contains("suite_state_dir"));
        }
    }

    #[test]
    fn registered_suites_are_opt_in_and_name_existing_projects() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        let path = Path::new("config.toml");
        assert!(load_config_str("", path).unwrap().heavy.suites.is_empty());
        let config = load_config_str("[projects.demo]\npath = '/isolated/demo'\n[heavy.suites.demo]\nscript = '.multiverse/suite.sh'\n", path).unwrap();
        assert_eq!(
            config.heavy.suites["demo"],
            Path::new(".multiverse/suite.sh")
        );
        let error =
            load_config_str("[heavy.suites.unknown]\nscript = 'suite.sh'\n", path).unwrap_err();
        assert!(error.to_string().contains("unknown project"));
    }

    #[test]
    fn suite_paths_must_stay_relative_beneath_the_main_root() {
        let load_config_str =
            |text: &str, path: &Path| super::load_config_str(&native_fixture(text), path);
        for script in [
            "''",
            "'/absolute'",
            "'../outside'",
            "'nested/../../outside'",
            "42",
            "true",
        ] {
            let content = format!("[projects.demo]\npath = '/isolated/demo'\n[heavy.suites.demo]\nscript = {script}\n");
            assert!(
                load_config_str(&content, Path::new("config.toml")).is_err(),
                "{script}"
            );
        }
    }
}

#[cfg(all(test, windows))]
pub(crate) fn set_fixture_acl(path: &Path, sddl: &str) {
    // Fixed script, with paths and descriptors supplied as data. Stored ACLs
    // are inspected by mv-core; access probes alone lie on elevated runners.
    let script = r#"$ErrorActionPreference='Stop'; $u=[System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value; $a=New-Object System.Security.AccessControl.FileSecurity; $a.SetSecurityDescriptorSddlForm($env:MV_TEST_SDDL.Replace('@USER@',$u)); [System.IO.File]::SetAccessControl($env:MV_TEST_FILE,$a)"#;
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("MV_TEST_FILE", path)
        .env("MV_TEST_SDDL", sddl)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "setting fixture ACL failed: {output:?}"
    );
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// Fails if an ASCII case alias, a symlink or a hard link splits fleet state.
    /// The open identities are compared, not the strings or their case folds.
    #[test]
    fn aliases_share_the_default_by_identity() {
        let dir = tempfile::tempdir().unwrap();
        let default = dir.path().join("Config.toml");
        fs::write(&default, "config").unwrap();
        let other_dir = dir.path().join("alias");
        fs::create_dir(&other_dir).unwrap();
        let hard = other_dir.join("hard.toml");
        fs::hard_link(&default, &hard).unwrap();
        let link = other_dir.join("link.toml");
        std::os::windows::fs::symlink_file(&default, &link).unwrap();
        let case = dir.path().join("CONFIG.TOML");
        for alias in [&hard, &link, &case] {
            assert!(same_file(alias, &default).unwrap());
            assert_eq!(config_state_dir(alias, &default, None), dir.path());
        }
        let different = other_dir.join("different.toml");
        fs::write(&different, "config").unwrap();
        assert!(!same_file(&different, &default).unwrap());
    }

    /// Fails if an open/query failure is called a different file and selects
    /// the alias's parent. Sharing conflicts apply even to administrators.
    #[test]
    fn an_identity_error_is_never_a_different_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "config").unwrap();
        let _held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(same_file(&path, &path).is_err());
        assert!(std::panic::catch_unwind(|| config_state_dir(&path, &path, None)).is_err());
    }

    /// Fails if native rooted paths are confused with fully qualified paths,
    /// either separator fails, or `..` pops a drive prefix.
    #[test]
    fn native_absolute_paths_and_tilde_separators_are_distinct() {
        for path in [
            r"C:\Users\example",
            "C:/Profiles/example",
            r"\\server\share\example",
        ] {
            assert!(usable_home(Path::new(path)), "{path}");
            validate_absolute_usable_string("test", "path", path).unwrap();
        }
        for path in [
            "",
            "/c/Profiles/example",
            r"\Users\example",
            "C:relative",
            "relative",
            "~/config",
        ] {
            assert!(!usable_home(Path::new(path)), "{path}");
            assert!(
                validate_absolute_usable_string("test", "path", path).is_err(),
                "{path}"
            );
        }
        let home = Path::new(r"C:\Users\example");
        assert_eq!(
            expand_user(Path::new(r"~\config.toml"), home),
            home.join("config.toml")
        );
        assert_eq!(
            expand_user(Path::new("~/config.toml"), home),
            home.join("config.toml")
        );
        assert_eq!(
            normalize_lexically(Path::new(r"C:\a\..\..")),
            PathBuf::from(r"C:\")
        );
    }

    /// Fails if config loading reads credential bytes, accepts a public/null
    /// DACL, follows a credential symlink, or skips a stored ACL check.
    #[test]
    fn auth_file_requires_a_private_owned_handle_without_reading_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        mv_core::atomic::create_owner_read_write_only(&path, b"\xffcredential-canary").unwrap();
        let text = format!("kind='http-json'\nurl='https://example.invalid/capacity'\nauth_file='{}'\n[map]\npct_left='/left'\nscale='percent'\n", path.display());
        let parse = || {
            let table: Table = text.parse().unwrap();
            parse_usage_provider(&Value::Table(table), "accounts.sample")
        };
        assert!(!format!("{:?}", parse().unwrap()).contains("credential-canary"));
        for acl in [
            "O:@USER@D:P(A;;FA;;;@USER@)(A;;FR;;;WD)",
            "O:@USER@D:NO_ACCESS_CONTROL",
        ] {
            set_fixture_acl(&path, acl);
            assert!(parse().is_err());
        }
        set_fixture_acl(&path, "O:@USER@D:P(A;;FA;;;@USER@)");
        assert!(parse().is_ok());
        let link = dir.path().join("link");
        std::os::windows::fs::symlink_file(&path, &link).unwrap();
        let linked = text.replace(path.to_str().unwrap(), link.to_str().unwrap());
        let table: Table = linked.parse().unwrap();
        assert!(parse_usage_provider(&Value::Table(table), "accounts.sample").is_err());
    }

    /// Each invocation gets its own environment. Fails if HOME isolation stops
    /// working or either slash-prefixed cargo sentinel reaches path resolution.
    #[test]
    fn home_and_sentinel_child() {
        const CHILD: &str = "MV_CONFIG_WINDOWS_HOME_CHILD";
        if let Ok(case) = std::env::var(CHILD) {
            let expected = if case == "absolute" {
                Some(PathBuf::from(std::env::var_os("HOME").unwrap()))
            } else {
                dirs::home_dir()
            };
            assert_eq!(resolve_home_dir(), expected);
            assert!(resolve_config_path_from_env(None).is_err());
            let override_path = Path::new("C:/isolated/config.toml");
            assert_eq!(
                resolve_config_path_from_env(Some(override_path)).unwrap(),
                override_path
            );
            assert!(std::panic::catch_unwind(|| config_state_dir_from_env(override_path)).is_err());
            return;
        }
        let home = tempfile::tempdir().unwrap();
        for case in ["absolute", "git-bash", "unset", "empty"] {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "load::windows_tests::home_and_sentinel_child",
                    "--test-threads=1",
                ])
                .env(CHILD, case)
                .env("MULTIVERSE_CONFIG", FORBIDDEN_LIVE_CONFIG_SENTINEL)
                .env("MULTIVERSE_STATE_DIR", FORBIDDEN_LIVE_STATE_DIR_SENTINEL);
            match case {
                "absolute" => {
                    command.env("HOME", home.path());
                }
                "git-bash" => {
                    command.env("HOME", "/c/Profiles/example");
                }
                "empty" => {
                    command.env("HOME", "");
                }
                "unset" => {
                    command.env_remove("HOME");
                }
                _ => unreachable!(),
            }
            let output = command.output().unwrap();
            assert!(output.status.success(), "{case}: {output:?}");
        }
    }
}
