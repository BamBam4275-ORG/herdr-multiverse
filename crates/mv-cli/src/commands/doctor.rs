//! `multiverse doctor`: installation-prerequisite checklist (exit 0 pass,
//! 1 fail). Shells directly to `git` and `$SHELL`, and probes the `herdr`
//! binary itself (`--version`, `plugin config-dir`) — a thin
//! process-probing module, not folded into `herdr_client`. The Herdr
//! probes run through the shared `mv_herdr::run::run` runner
//! ([`super::run_herdr`], card `20261119-b-5f7cf6`) so a transient spawn
//! failure (Linux ETXTBSY on a binary still open for writing) is retried
//! rather than reported as a missing Herdr.
//!
//! Config loading goes through the real `mv_config::load` (merged in from
//! `main` partway through this task, after an earlier version of this file
//! had to hand-roll a line-oriented stand-in because that module was still
//! an empty Wave-0 stub — see `result.md` for this task for that history).
//! `resolve_config_path`/`state_dir_from_config` below are thin
//! wrappers kept in this crate only to add the `(resolved via ...)` source
//! label doctor's own checklist line wants, which `mv_config::load` itself
//! does not track.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use mv_board::layout::{sanitize_field, sanitize_multiline};

use mv_config::load::{Config, Project, UsageKind};

use super::MIGRATE_FIX_LINE;
use crate::exit::{Failure, ERROR};

/// The floor `architecture.md` names for the Herdr plugin contract
/// (`min_herdr_version = "0.9.0"`).
const MIN_HERDR_VERSION: (u32, u32, u32) = (0, 9, 0);

/// Where `config.toml` lives, and the label doctor/check print next to it.
///
/// `explicit` is the global `--config PATH` flag (`args.rs`'s
/// `.arg(value("config", ...).global(true))`), when the caller passed one.
/// Delegates the actual precedence/normalization to
/// `mv_config::load::resolve_config_path_from_env` — "the one entry point
/// in this module mv-cli should call for an ordinary run", per that
/// function's own doc comment — and only adds the source label doctor's
/// checklist prints next to the path.
///
/// Honoring `--config` is not just fidelity to the Python original: a
/// handler that fell back to the real `~/.config/multiverse/config.toml`
/// whenever a test omitted it would read and write this machine's live
/// fleet state during `cargo test` — see `result.md` for this task, which
/// hit exactly that before this function honored `--config`.
pub(crate) fn resolve_config_path(
    explicit: Option<&str>,
) -> Result<(PathBuf, &'static str), Failure> {
    let cli_override = explicit.filter(|value| !value.trim().is_empty());
    let label = if cli_override.is_some() {
        "--config"
    } else if std::env::var("MULTIVERSE_CONFIG").is_ok_and(|value| !value.trim().is_empty()) {
        "$MULTIVERSE_CONFIG"
    } else {
        "default location"
    };
    let path = mv_config::load::resolve_config_path_from_env(cli_override.map(Path::new))
        .map_err(|error| Failure::Config(format!("could not resolve the config path: {error}")))?;
    check_state_dir(&path)?;
    Ok((path, label))
}

/// Refuse a config whose state folder cannot be told. On Windows
/// `mv_config::load::config_state_dir` panics if it cannot compare
/// `config_path` with the default config, for example because that is a folder
/// or locked. So every command that resolves a config path does the same
/// openings first. A missing file is fine there and here.
pub(crate) fn check_state_dir(config_path: &Path) -> Result<(), Failure> {
    #[cfg(windows)]
    {
        let default = mv_config::load::default_config_path_from_env();
        if std::env::var_os("MULTIVERSE_STATE_DIR").is_none() {
            for path in [config_path, default.as_path()] {
                let identity = std::fs::File::open(path)
                    .and_then(|file| mv_core::secure_open::file_identity(&file));
                match identity {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                    Err(error) => {
                        return Err(Failure::Config(format!(
                            "cannot tell whether {} is the default config, which decides the \
                             state directory: {error}; set MULTIVERSE_STATE_DIR",
                            path.display()
                        )));
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    let _ = config_path;
    Ok(())
}

/// The fleet state directory for an already-resolved `config_path`
/// (`mv_config::load::config_state_dir_from_env`) — also where this task's
/// own [`super::halt`] keeps its halt marker, pending `mv-state` landing a
/// real fleet-state-dir consumer for it.
///
/// Card `20261114-b-74029b`: `mv_config::load::config_state_dir_from_env`
/// only refuses the *exact* `.cargo/config.toml`-forced sentinel, and that
/// forcing is `cargo`'s own doing — a compiled test binary invoked
/// directly (`target/debug/deps/mv_cli-<hash>`, skipping `cargo test`)
/// never has it set, so it falls through to whatever `$MULTIVERSE_STATE_DIR`
/// is ambient in the process that launched it, live fleet state dir
/// included. `panic_unless_resolved_under_test_sandbox` below closes
/// that gap one layer up, in a `#[cfg(test)]` check baked into the test
/// binary at compile time regardless of how it is later invoked — unlike
/// `cargo`'s `[env]` forcing, there is no "skip cargo" escape from code
/// compiled into the binary itself.
pub(crate) fn state_dir_from_config(config_path: &Path) -> PathBuf {
    let state_dir = mv_config::load::config_state_dir_from_env(config_path);
    #[cfg(test)]
    panic_unless_resolved_under_test_sandbox(&state_dir);
    state_dir
}

/// Panics when `state_dir` is neither under [`std::env::temp_dir`] nor the
/// `.cargo/config.toml`-forced sentinel
/// (`mv_config::load::FORBIDDEN_LIVE_STATE_DIR_SENTINEL`) — in particular
/// the real, home-rooted XDG state/config locations
/// (`~/.local/state/...`, `~/.config/...`) `config_state_dir_from_env`
/// falls back to when nothing overrides it. Every test-side
/// `StateDirEnvGuard` across this crate already points
/// `$MULTIVERSE_STATE_DIR` at a fresh `tempfile::tempdir()`, which this
/// accepts; a test that forgot to hold one, or a test binary run outside
/// `cargo test` with the live fleet's `$MULTIVERSE_STATE_DIR` inherited
/// from a dispatching pane's shell, does not, and panics here instead of
/// silently resolving (and in a writer's case, mutating) the real path.
#[cfg(test)]
fn panic_unless_resolved_under_test_sandbox(state_dir: &Path) {
    let sentinel = Path::new(mv_config::load::FORBIDDEN_LIVE_STATE_DIR_SENTINEL);
    if state_dir.starts_with(sentinel) {
        return;
    }
    let temp_dir = std::env::temp_dir();
    let resolved_state_dir = super::canonical(state_dir)
        .unwrap_or_else(|_| mv_core::path::plain(state_dir.to_path_buf()));
    // macOS temp paths can use either /var or its canonical /private/var spelling.
    if state_dir.starts_with(&temp_dir)
        || resolved_state_dir.starts_with(&temp_dir)
        || super::canonical(&temp_dir).is_ok_and(|root| resolved_state_dir.starts_with(root))
    {
        return;
    }
    panic!(
        "state_dir_from_config resolved to {} — neither under the test sandbox {} nor the \
         forced sentinel {}. A test must hold a StateDirEnvGuard (or set \
         $MULTIVERSE_STATE_DIR to an explicit temp directory) before reaching this call, \
         rather than letting it fall through to a real, home-rooted fleet state directory \
         (card 20261114-b-74029b: a test binary run outside `cargo test` skips the \
         .cargo/config.toml forcing that would otherwise catch this).",
        state_dir.display(),
        temp_dir.display(),
        sentinel.display(),
    );
}

/// Resolve the token or path used to invoke Herdr: `$HERDR_BIN_PATH` when
/// set and non-blank, else the bare `herdr` token. Duplicates
/// `mv_herdr::argv::herdr_binary`'s exact semantics — `mv-cli` does not
/// depend on `mv-herdr` (see the crate DAG in architecture.md §1: Herdr
/// access is routed through `mv-engine`, never straight from `mv-cli`).
///
/// Test builds never resolve to a real binary, full stop — a `cargo test`
/// run must never shell out to this machine's actual `herdr` install (see
/// `result.md` for this task: `args.rs`'s blanket invocation test calls
/// `doctor::run` end to end, and a dev machine running the live fleet this
/// task was dispatched from has a real `herdr` on `PATH`; an earlier
/// version of this code reached it, read-only but for real, before this
/// guard existed). A future test that wants a scripted fake `herdr` needs
/// its own seam, not `$HERDR_BIN_PATH`, while this guard stands.
#[cfg(not(test))]
fn herdr_binary() -> String {
    match std::env::var("HERDR_BIN_PATH") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => "herdr".to_string(),
    }
}

#[cfg(test)]
fn herdr_binary() -> String {
    "mv-cli-test-herdr-stub-should-never-exist".to_string()
}

/// One Herdr probe through the shared runner. `None` means it could not
/// be run at all (spawn failure after the runner's retries, or its
/// timeout); a signal-killed child reports `-1`, as it always has here.
fn run_herdr(binary: &str, args: &[&str]) -> Option<(i32, String)> {
    let output = super::run_herdr(super::herdr_command(args), binary).ok()?;
    Some((output.returncode, output.stdout))
}

fn parse_herdr_version(stdout: &str) -> Option<(u32, u32, u32)> {
    let token = stdout
        .split_whitespace()
        .find(|token| token.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    // Semver core is MAJOR.MINOR.PATCH; strip +build then -prerelease so a
    // token like `0.9.5-beta` or `0.9.5+exp.sha` still yields (0, 9, 5).
    let numeric = token.split_once('+').map_or(token, |(core, _)| core);
    let numeric = numeric.split_once('-').map_or(numeric, |(core, _)| core);
    let mut parts = numeric.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().unwrap_or(0);
    Some((major, minor, patch))
}

/// Whether `path` is inside a git work tree, via `git -C <path> rev-parse
/// --is-inside-work-tree` (spec-cli.md §4: the same probe doctor's Python
/// original runs).
pub(crate) fn git_is_repo(path: &Path) -> bool {
    std::process::Command::new("git")
        .args([
            "-C",
            &path.to_string_lossy(),
            "rev-parse",
            "--is-inside-work-tree",
        ])
        .output()
        .map(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "true"
        })
        .unwrap_or(false)
}

fn git_config_get(key: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["config", "--get", key])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|value| !value.is_empty())
}

/// `git config user.name`/`user.email`, read from the process's current
/// directory (not a configured project) — the same way the conformance
/// fixture's single "git user configured" line is satisfied by the repo
/// `multiverse doctor` happens to be invoked from.
fn git_user_configured() -> bool {
    git_config_get("user.name").is_some() && git_config_get("user.email").is_some()
}

/// Days-since-epoch to a proleptic-Gregorian (year, month, day), Howard
/// Hinnant's `civil_from_days`. No external time crate is a declared
/// `mv-cli` dependency (`mv-core::time` exists on `main` now, per
/// `mv-core-partial.patch`, but `mv-cli` does not depend on `mv-core`'s
/// `time` module directly — only `mv-config`/`mv-engine`/`mv-board` are in
/// its `Cargo.toml` — so [`utc_timestamp`] below keeps its own small
/// calendar math rather than adding that dependency for one function).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

/// `now`, formatted the way every writer in this fleet stamps a record:
/// UTC, second precision, a numeric `+00:00` offset, never `Z`
/// (`mv-core-partial.patch`'s `time::format_seconds_utc`, mirroring
/// `datetime.now(timezone.utc).isoformat(timespec="seconds")`).
pub(crate) fn utc_timestamp() -> String {
    let total_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}+00:00",
        secs_of_day / 3_600,
        (secs_of_day % 3_600) / 60,
        secs_of_day % 60,
    )
}

/// A project's configured path, or `None` while it is still a
/// `<<PLACEHOLDER: ...>>`.
pub(crate) fn project_path(project: &Project) -> Option<&Path> {
    project.path.value().map(Path::new)
}

/// Read-only diagnostic summary for one configured `[accounts.<name>.usage]`
/// table, shared by `doctor` and `check`.
///
/// Inspects only filesystem metadata, `PATH` resolution, environment-variable
/// presence (never value), and the fixed `last_error` kind in
/// `gauge-state.json`. Never spawns a provider or `curl`, never reads
/// `auth_file` or `path` contents, and never writes `gauge-state.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UsageProviderDiagnostic {
    pub(crate) account: String,
    pub(crate) kind: &'static str,
    pub(crate) summary: String,
    pub(crate) fixes: Vec<String>,
    pub(crate) has_issue: bool,
}

fn usage_provider_lines(diag: &UsageProviderDiagnostic) -> Vec<String> {
    let marker = if diag.has_issue {
        "\u{2717}"
    } else {
        "\u{2713}"
    };
    let mut lines = vec![format!(
        "{marker} usage provider {} ({}): {}",
        sanitize_field(&diag.account),
        diag.kind,
        sanitize_field(&diag.summary),
    )];
    if diag.has_issue {
        lines.extend(
            diag.fixes
                .iter()
                .map(|fix| format!("  Fix: {}", sanitize_field(fix))),
        );
    }
    lines
}

struct UsageProviderSpec<'a> {
    account: &'a str,
    pool: &'a str,
    kind: UsageKind,
    path: Option<&'a str>,
    argv0: Option<&'a str>,
    auth_env: Option<&'a str>,
    auth_file: Option<&'a str>,
    /// True only in the raw-TOML fallback when an auth field is present but
    /// fails basic shape validation (reported without echoing its raw value).
    invalid_auth_ref: bool,
}

struct OwnedUsageProviderSpec {
    account: String,
    pool: String,
    kind: UsageKind,
    path: Option<String>,
    argv0: Option<String>,
    auth_env: Option<String>,
    auth_file: Option<String>,
    invalid_auth_ref: bool,
}

impl OwnedUsageProviderSpec {
    fn as_spec(&self) -> UsageProviderSpec<'_> {
        UsageProviderSpec {
            account: &self.account,
            pool: &self.pool,
            kind: self.kind,
            path: self.path.as_deref(),
            argv0: self.argv0.as_deref(),
            auth_env: self.auth_env.as_deref(),
            auth_file: self.auth_file.as_deref(),
            invalid_auth_ref: self.invalid_auth_ref,
        }
    }
}

fn is_valid_env_var_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

fn is_safe_absolute_path(path: &str) -> bool {
    Path::new(path).is_absolute() && !path.chars().any(char::is_control)
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Whether Windows starts `path`, with or without its `.exe`. The engine
/// refuses a `.cmd` or `.bat` file, so that is none.
#[cfg(windows)]
fn is_executable_file(path: &Path) -> bool {
    let is_program = |path: &Path| {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
            && path.is_file()
    };
    let mut with_exe = path.as_os_str().to_owned();
    with_exe.push(".exe");
    is_program(path) || is_program(Path::new(&with_exe))
}

pub(crate) fn command_resolvable(program: &str, path_env: Option<&OsStr>) -> bool {
    if program.is_empty() {
        return false;
    }
    if program.contains(std::path::is_separator) {
        return is_executable_file(Path::new(program));
    }
    path_env.is_some_and(|paths| {
        std::env::split_paths(paths).any(|dir| is_executable_file(&dir.join(program)))
    })
}

fn usage_kind_label(kind: UsageKind) -> &'static str {
    match kind {
        UsageKind::File => "file",
        UsageKind::Command => "command",
        UsageKind::HttpJson => "http-json",
    }
}

/// What is wrong with `auth_file`, and the fix for it. Only metadata is
/// inspected: the file is never opened or read.
#[cfg(unix)]
fn auth_file_state(auth_path: &str) -> (String, Option<String>) {
    use std::os::unix::fs::PermissionsExt;

    match std::fs::metadata(auth_path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (
            "auth_file missing".to_string(),
            Some(format!(
                "Create {auth_path} with owner-only permissions (`chmod 600`)."
            )),
        ),
        Err(_) => (
            "auth_file unreadable".to_string(),
            Some(format!(
                "Ensure {auth_path} exists and is readable only by its owner (`chmod 600`)."
            )),
        ),
        Ok(meta) if !meta.is_file() => (
            "auth_file is not a regular file".to_string(),
            Some(
                "Point `auth_file` at a regular file with owner-only permissions (`chmod 600`)."
                    .to_string(),
            ),
        ),
        Ok(meta) if meta.permissions().mode() & 0o077 != 0 => {
            let mode = meta.permissions().mode() & 0o777;
            (
                format!("auth_file not owner-only (mode {mode:04o})"),
                Some(format!(
                    "Restrict auth_file permissions: `chmod 600 {auth_path}`."
                )),
            )
        }
        Ok(meta) if meta.permissions().mode() & 0o400 == 0 => {
            let mode = meta.permissions().mode() & 0o777;
            (
                format!("auth_file not owner-readable (mode {mode:04o})"),
                Some(format!(
                    "Make auth_file owner-readable: `chmod 600 {auth_path}`."
                )),
            )
        }
        Ok(_) => ("auth_file exists (owner-only)".to_string(), None),
    }
}

/// What is wrong with `auth_file`, and the fix for it. The file is opened to
/// look at its access list; no byte of it is read.
#[cfg(windows)]
fn auth_file_state(auth_path: &str) -> (String, Option<String>) {
    match mv_core::secure_open::open_private_regular(Path::new(auth_path)) {
        Ok(_) => ("auth_file exists (owner-only)".to_string(), None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (
            "auth_file missing".to_string(),
            Some(format!(
                "Create {auth_path} so that only you, SYSTEM and Administrators may open it."
            )),
        ),
        Err(error) => (
            format!("auth_file refused: {error}"),
            Some(format!(
                "Make {auth_path} a regular file that only you, SYSTEM and Administrators may open."
            )),
        ),
    }
}

fn diagnose_spec(
    spec: &UsageProviderSpec<'_>,
    stored_gauges: &mv_state::gauge::GaugeMap,
    path_env: Option<&OsStr>,
    lookup_env: &dyn Fn(&str) -> Option<OsString>,
) -> UsageProviderDiagnostic {
    let mut parts = Vec::new();
    let mut fixes = Vec::new();
    let mut has_issue = false;

    match spec.kind {
        UsageKind::HttpJson => {
            if command_resolvable("curl", path_env) {
                parts.push("curl on PATH".to_string());
            } else {
                parts.push("curl missing from PATH".to_string());
                fixes.push("Install `curl` and ensure it is on PATH.".to_string());
                has_issue = true;
            }
            if spec.invalid_auth_ref {
                parts.push("auth reference invalid".to_string());
                fixes.push(
                    "Fix `auth_env` or `auth_file` in `[accounts.<name>.usage]` (never inline credentials)."
                        .to_string(),
                );
                has_issue = true;
            } else if spec.auth_env.is_some() && spec.auth_file.is_some() {
                parts.push("conflicting auth_env and auth_file".to_string());
                fixes.push("Configure at most one of `auth_env` or `auth_file`.".to_string());
                has_issue = true;
            } else if let Some(var_name) = spec.auth_env {
                // Only inspect presence/non-emptiness; never store or print the value.
                let is_set_and_non_empty = lookup_env(var_name)
                    .map(|val| !val.to_str().is_some_and(|s| s.trim().is_empty()));
                match is_set_and_non_empty {
                    Some(true) => parts.push(format!("auth_env {var_name} set")),
                    Some(false) => {
                        parts.push(format!("auth_env {var_name} empty"));
                        fixes.push(format!(
                            "Set {var_name} to a non-empty token before running refresh paths."
                        ));
                        has_issue = true;
                    }
                    None => {
                        parts.push(format!("auth_env {var_name} unset"));
                        fixes.push(format!(
                            "Export {var_name} in the environment before running refresh paths."
                        ));
                        has_issue = true;
                    }
                }
            } else if let Some(auth_path) = spec.auth_file {
                let (state, fix) = auth_file_state(auth_path);
                parts.push(state);
                has_issue |= fix.is_some();
                fixes.extend(fix);
            } else {
                parts.push("auth=none".to_string());
            }
        }
        UsageKind::Command => match spec.argv0 {
            Some(program) if command_resolvable(program, path_env) => {
                parts.push(format!("argv[0] ({program}) resolvable"));
            }
            Some(program) => {
                parts.push(format!("argv[0] ({program}) not resolvable"));
                fixes.push(format!(
                    "Ensure `{program}` exists and is executable (or on PATH)."
                ));
                has_issue = true;
            }
            None => {
                parts.push("argv[0] missing".to_string());
                fixes.push(
                    "Configure a non-empty `argv` array for this command usage provider."
                        .to_string(),
                );
                has_issue = true;
            }
        },
        UsageKind::File => match spec.path {
            Some(file_path) => match std::fs::metadata(file_path) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    parts.push("path missing".to_string());
                    fixes.push(format!(
                        "Ensure usage file {file_path} exists and is readable."
                    ));
                    has_issue = true;
                }
                Err(_) => {
                    parts.push("path unreadable".to_string());
                    fixes.push(format!("Ensure usage file {file_path} is readable."));
                    has_issue = true;
                }
                Ok(meta) if !meta.is_file() => {
                    parts.push("path is not a regular file".to_string());
                    fixes.push("Point `path` at a regular JSON file.".to_string());
                    has_issue = true;
                }
                Ok(_) => match std::fs::File::open(file_path) {
                    // Open only to test OS read permission; never read contents.
                    Ok(_file) => parts.push("path readable".to_string()),
                    Err(_) => {
                        parts.push("path unreadable".to_string());
                        fixes.push(format!("Ensure usage file {file_path} is readable."));
                        has_issue = true;
                    }
                },
            },
            None => {
                parts.push("path missing".to_string());
                fixes
                    .push("Configure an absolute `path` for this file usage provider.".to_string());
                has_issue = true;
            }
        },
    }

    let last_error = stored_gauges
        .get(spec.pool)
        .and_then(mv_engine::usage::usage_provider_last_error);
    match last_error {
        Some(kind) => {
            parts.push(format!("last_error={kind}"));
            fixes.push(format!(
                "Last provider refresh failed ({kind}); fix the underlying issue and refresh (e.g. `multiverse status --write`)."
            ));
            has_issue = true;
        }
        None => parts.push("last_error=none".to_string()),
    }

    UsageProviderDiagnostic {
        account: spec.account.to_string(),
        kind: usage_kind_label(spec.kind),
        summary: parts.join(", "),
        fixes,
        has_issue,
    }
}

fn diagnose_configured_usage_providers_with(
    config: &Config,
    stored_gauges: &mv_state::gauge::GaugeMap,
    path_env: Option<&OsStr>,
    lookup_env: &dyn Fn(&str) -> Option<OsString>,
) -> Vec<UsageProviderDiagnostic> {
    let mut diagnostics = Vec::new();
    for account in config.accounts.values() {
        let Some(provider) = account.usage.as_ref() else {
            continue;
        };
        let spec = UsageProviderSpec {
            account: &account.name,
            pool: &account.pool,
            kind: provider.kind,
            path: provider.path.as_deref(),
            argv0: provider.argv.first().map(String::as_str),
            auth_env: provider.auth_env.as_deref(),
            auth_file: provider.auth_file.as_deref(),
            invalid_auth_ref: false,
        };
        diagnostics.push(diagnose_spec(&spec, stored_gauges, path_env, lookup_env));
    }
    diagnostics
}

/// Diagnose every `[accounts.<name>.usage]` table on a loaded config.
pub(crate) fn diagnose_configured_usage_providers(
    config: &Config,
    stored_gauges: &mv_state::gauge::GaugeMap,
) -> Vec<UsageProviderDiagnostic> {
    let path_env = std::env::var_os("PATH");
    diagnose_configured_usage_providers_with(config, stored_gauges, path_env.as_deref(), &|name| {
        std::env::var_os(name)
    })
}

/// Best-effort raw TOML extractor for `[accounts.<name>.usage]` tables when
/// `mv_config::load::load_config` fails (for example, because `auth_file` has
/// group-readable permissions, which `mv-config` rejects with a deliberately
/// generic message so invalid values never leak). Never stores or echoes
/// unknown kinds or malformed auth references.
fn extract_raw_usage_providers(config_path: &Path) -> Vec<OwnedUsageProviderSpec> {
    let Ok(text) = std::fs::read_to_string(config_path) else {
        return Vec::new();
    };
    let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
        return Vec::new();
    };
    let Some(accounts) = doc.get("accounts").and_then(|item| item.as_table()) else {
        return Vec::new();
    };
    let mut entries: Vec<(&str, &toml_edit::Table)> = accounts
        .iter()
        .filter_map(|(name, item)| item.as_table().map(|table| (name, table)))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));

    let mut specs = Vec::new();
    for (account_name, account_table) in entries {
        let Some(usage) = account_table.get("usage").and_then(|item| item.as_table()) else {
            continue;
        };
        let Some(kind) = usage
            .get("kind")
            .and_then(|item| item.as_str())
            .and_then(|k| match k {
                "file" => Some(UsageKind::File),
                "command" => Some(UsageKind::Command),
                "http-json" => Some(UsageKind::HttpJson),
                _ => None,
            })
        else {
            continue;
        };
        let pool = account_table
            .get("pool")
            .and_then(|item| item.as_str())
            .unwrap_or(account_name)
            .to_string();
        let path = usage
            .get("path")
            .and_then(|item| item.as_str())
            .filter(|s| is_safe_absolute_path(s))
            .map(str::to_string);
        let argv0 = usage
            .get("argv")
            .and_then(|item| item.as_array())
            .and_then(|arr| arr.get(0))
            .and_then(|item| item.as_str())
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
            .map(str::to_string);
        let mut invalid_auth_ref = false;
        let auth_env = match usage.get("auth_env") {
            Some(item) => match item.as_str().filter(|s| is_valid_env_var_name(s)) {
                Some(name) => Some(name.to_string()),
                None => {
                    invalid_auth_ref = true;
                    None
                }
            },
            None => None,
        };
        let auth_file = match usage.get("auth_file") {
            Some(item) => match item.as_str().filter(|s| is_safe_absolute_path(s)) {
                Some(path) => Some(path.to_string()),
                None => {
                    invalid_auth_ref = true;
                    None
                }
            },
            None => None,
        };
        specs.push(OwnedUsageProviderSpec {
            account: account_name.to_string(),
            pool,
            kind,
            path,
            argv0,
            auth_env,
            auth_file,
            invalid_auth_ref,
        });
    }
    specs
}

pub(crate) fn has_raw_usage_providers(config_path: &Path) -> bool {
    !extract_raw_usage_providers(config_path).is_empty()
}

/// Diagnose `[accounts.<name>.usage]` tables directly from a raw `config.toml`
/// when `load_config` rejected the file (e.g., group-readable `auth_file`).
pub(crate) fn diagnose_raw_usage_providers(
    config_path: &Path,
    stored_gauges: &mv_state::gauge::GaugeMap,
) -> Vec<UsageProviderDiagnostic> {
    let path_env = std::env::var_os("PATH");
    extract_raw_usage_providers(config_path)
        .iter()
        .map(|owned| {
            diagnose_spec(
                &owned.as_spec(),
                stored_gauges,
                path_env.as_deref(),
                &|name| std::env::var_os(name),
            )
        })
        .collect()
}

/// A warning and its fix for each vendor a project's `roster.toml` keeps in a
/// role chain after `config.toml` left it out. Never counted as an issue: the
/// override may be deliberate.
fn roster_vendor_warnings(config: &Config) -> Vec<String> {
    let mut lines = Vec::new();
    for found in mv_config::roster::vendors_outside_fleet_chain(config) {
        let roster = project_path(&config.projects[&found.project])
            .map(|path| mv_core::path::join(path, ".multiverse/roster.toml"))
            .unwrap_or_default();
        let role = found.role.config_key();
        lines.push(format!(
            "warning: project {}: roster.toml puts vendor {} in the {role} chain, which \
             config.toml's {role} chain leaves out",
            sanitize_field(&found.project),
            sanitize_field(&found.vendor),
        ));
        lines.push(format!(
            "  Fix: Remove {} from `{role}` under [chains] in {}, or add it to `{role}` under \
             [projects.{}.chains] in {}.",
            sanitize_field(&found.seats.join(", ")),
            sanitize_field(&roster.display().to_string()),
            sanitize_field(&found.project),
            sanitize_field(&config.source_path.display().to_string()),
        ));
    }
    lines
}

/// `multiverse doctor`: no arguments, exit 0 pass / 1 fail.
///
/// Matches `conformance/scenarios/doctor-missing-accounts.json` after
/// normalization. The harness drops Python's successful interpreter check:
/// it describes the oracle's host runtime, which this compiled CLI does
/// not require.
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let (config_path, source_label) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    let state_dir = state_dir_from_config(&config_path);
    let mut lines: Vec<String> = Vec::new();
    let mut issues = 0usize;

    lines.push(sanitize_field(&mv_state::halt::format_halt_line(
        &mv_state::halt::read_halt_state(&state_dir),
    )));

    let config_exists = config_path.is_file();
    if config_exists {
        lines.push(format!(
            "\u{2713} config file found: {} (resolved via {source_label})",
            sanitize_field(&config_path.display().to_string())
        ));
    } else {
        lines.push(format!(
            "\u{2717} config file found: {} (resolved via {source_label})",
            sanitize_field(&config_path.display().to_string())
        ));
        lines.push(
            "  Fix: Create a config file (see config.example.toml) or point $MULTIVERSE_CONFIG at one."
                .to_string(),
        );
        issues += 1;
    }
    // Not a pass/fail check — just makes the fleet state directory
    // discoverable, which otherwise has no `herdr plugin config-dir`-style
    // lookup of its own under a Herdr-managed install (this task's
    // `result.md`: the cutover runbook's gap item 3).
    lines.push(format!(
        "state directory: {}",
        sanitize_field(&state_dir.display().to_string())
    ));
    let config = if config_exists {
        match mv_config::load::load_config(&config_path) {
            Ok(config) => Some(config),
            Err(error) => {
                lines.push(format!(
                    "\u{2717} config parses: {}",
                    sanitize_multiline(&error.to_string())
                ));
                lines.push("  Fix: Fix the error above and re-run doctor.".to_string());
                issues += 1;
                None
            }
        }
    } else {
        None
    };

    let binary = herdr_binary();
    let config_dir_ok = run_herdr(&binary, &["plugin", "config-dir", "multiverse"])
        .is_some_and(|(code, _)| code == 0);
    let version_probe = run_herdr(&binary, &["--version"]);
    match version_probe {
        Some((0, stdout)) => match parse_herdr_version(&stdout) {
            Some(version) if version >= MIN_HERDR_VERSION => {
                lines.push(format!(
                    "\u{2713} herdr {}.{}.{}, minimum {}.{}.{}",
                    version.0,
                    version.1,
                    version.2,
                    MIN_HERDR_VERSION.0,
                    MIN_HERDR_VERSION.1,
                    MIN_HERDR_VERSION.2
                ));
            }
            Some(version) => {
                lines.push(format!(
                    "\u{2717} herdr {}.{}.{}, minimum {}.{}.{}",
                    version.0,
                    version.1,
                    version.2,
                    MIN_HERDR_VERSION.0,
                    MIN_HERDR_VERSION.1,
                    MIN_HERDR_VERSION.2
                ));
                lines.push(
                    "  Fix: Upgrade herdr to at least the minimum version above.".to_string(),
                );
                issues += 1;
            }
            None => {
                lines.push("\u{2717} herdr reachable".to_string());
                lines.push("  Fix: Could not parse `herdr --version` output.".to_string());
                issues += 1;
            }
        },
        _ => {
            lines.push("\u{2717} herdr reachable".to_string());
            lines.push(
                "  Fix: Install herdr and ensure it is on PATH, or set $HERDR_BIN_PATH."
                    .to_string(),
            );
            issues += 1;
        }
    }

    if config_dir_ok {
        lines.push("\u{2713} multiverse plugin config-dir".to_string());
    } else {
        lines.push("\u{2717} multiverse plugin config-dir".to_string());
        lines.push(
            "  Fix: Register the multiverse plugin with `herdr plugin install` or `herdr plugin link`, then re-run doctor."
                .to_string(),
        );
        issues += 1;
    }

    let accounts = config.as_ref().map_or(0, |config| config.accounts.len());
    if accounts == 0 {
        lines.push("\u{2717} accounts configured".to_string());
        lines.push("  Fix: Add at least one [accounts.<name>] table to the config.".to_string());
        issues += 1;
    } else {
        lines.push("\u{2713} accounts configured".to_string());
    }

    let stored_gauges = mv_state::gauge::load(&state_dir);
    let usage_diagnostics = match &config {
        Some(config) => diagnose_configured_usage_providers(config, &stored_gauges),
        None if config_exists => diagnose_raw_usage_providers(&config_path, &stored_gauges),
        None => Vec::new(),
    };
    for diag in usage_diagnostics {
        lines.extend(usage_provider_lines(&diag));
        if diag.has_issue {
            issues += 1;
        }
    }

    if let Some(config) = &config {
        let mut projects: Vec<&Project> = config.projects.values().collect();
        projects.sort_by(|a, b| a.name.cmp(&b.name));
        for project in projects {
            match project_path(project) {
                Some(path) if path.exists() => {
                    lines.push(format!(
                        "\u{2713} project {} path exists: {}",
                        sanitize_field(&project.name),
                        sanitize_field(&path.display().to_string())
                    ));
                    if git_is_repo(path) {
                        lines.push(format!(
                            "\u{2713} project {} git repo",
                            sanitize_field(&project.name)
                        ));
                    } else if project.name == mv_state::activity::HUB_PROJECT_NAME {
                        lines.push(format!(
                            "- project {}: not a git repo (home hub)",
                            sanitize_field(&project.name)
                        ));
                    } else {
                        lines.push(format!(
                            "\u{2717} project {} git repo",
                            sanitize_field(&project.name)
                        ));
                        lines.push(format!(
                            "  Fix: Run `git init` in {}.",
                            sanitize_field(&path.display().to_string())
                        ));
                        issues += 1;
                    }
                }
                Some(path) => {
                    lines.push(format!(
                        "\u{2717} project {} path exists: {}",
                        sanitize_field(&project.name),
                        sanitize_field(&path.display().to_string())
                    ));
                    lines.push(
                        "  Fix: Create the project directory, or correct its path in the config."
                            .to_string(),
                    );
                    issues += 1;
                }
                None => {
                    lines.push(format!(
                        "\u{2717} project {} path exists: {}",
                        sanitize_field(&project.name),
                        sanitize_field(project.path.as_raw())
                    ));
                    lines.push(
                        "  Fix: Replace the placeholder path with the project's real location."
                            .to_string(),
                    );
                    issues += 1;
                }
            }
        }
        // Finding A17 follow-up: `load_config` succeeds with a retired
        // roster key. Each blocked project is an issue of its own; any
        // one of them makes doctor exit 1.
        for name in config.blocked_projects.keys() {
            if let Some(refusal) = config.blocked_project_refusal(name) {
                lines.push(format!("\u{2717} {}", sanitize_multiline(&refusal)));
                lines.push(format!("  Fix: {MIGRATE_FIX_LINE}."));
                issues += 1;
            }
        }
        lines.extend(roster_vendor_warnings(config));
    }

    if git_user_configured() {
        lines.push("\u{2713} git user configured".to_string());
    } else {
        lines.push("\u{2717} git user configured".to_string());
        lines.push("  Fix: Set `git config user.name` and `git config user.email`.".to_string());
        issues += 1;
    }

    if cfg!(windows) {
        lines.push("- sweep timer: not supported on Windows yet".to_string());
    }

    let footer = if issues == 0 {
        "All checks passed.".to_string()
    } else {
        format!("Doctor found {issues} issue(s).")
    };
    println!("{}\n\n{footer}", lines.join("\n"));

    if issues == 0 {
        Ok(())
    } else {
        Err(Failure::Reported(ERROR))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::worktrees::herdr_env::HerdrEnvGuard;

    #[test]
    fn doctor_plain_usage_diagnostic_sanitizes_names_and_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage\x1b[31m\r\nVisiblePath.json");
        let spec = UsageProviderSpec {
            account: "seat\x1b[31m\r\nVisibleSeat",
            pool: "test-pool",
            kind: UsageKind::File,
            path: path.to_str(),
            argv0: None,
            auth_env: None,
            auth_file: None,
            invalid_auth_ref: false,
        };
        let diag = diagnose_spec(&spec, &mv_state::gauge::GaugeMap::new(), None, &|_| None);
        assert!(diag.has_issue);
        let lines = usage_provider_lines(&diag);
        assert!(
            lines.iter().all(|line| !line.chars().any(char::is_control)),
            "{lines:?}"
        );
        let output = lines.join("\n");
        assert!(output.contains("seat\\nVisibleSeat"), "{output}");
        assert!(output.contains("usage\\nVisiblePath.json"), "{output}");
        // The shared diagnostic keeps its source values; only terminal rendering escapes them.
        assert!(diag.account.contains('\x1b'));
        assert!(diag.fixes.iter().any(|fix| fix.contains('\x1b')));
    }

    /// Card `20261114-b-74029b`: locks `worktrees::herdr_env`'s
    /// process-wide mutex (the same lock every other `StateDirEnvGuard`
    /// in this crate takes) before pointing `$MULTIVERSE_STATE_DIR` at
    /// `path` directly — standing in for whatever a test, or a dispatched
    /// pane's inherited shell, already had it set to, without this
    /// module's own guard family's usual private tempdir.
    struct SimulatedAmbientStateDirGuard {
        _herdr: HerdrEnvGuard,
        previous: Option<std::ffi::OsString>,
    }

    impl SimulatedAmbientStateDirGuard {
        fn set(path: &Path) -> Self {
            let herdr = HerdrEnvGuard::unreachable();
            let previous = std::env::var_os("MULTIVERSE_STATE_DIR");
            std::env::set_var("MULTIVERSE_STATE_DIR", path);
            Self {
                _herdr: herdr,
                previous,
            }
        }
    }

    impl Drop for SimulatedAmbientStateDirGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("MULTIVERSE_STATE_DIR", value),
                None => std::env::remove_var("MULTIVERSE_STATE_DIR"),
            }
        }
    }

    #[test]
    #[should_panic(expected = "neither under the test sandbox")]
    fn state_dir_from_config_panics_when_the_ambient_state_dir_looks_real() {
        // Not under `std::env::temp_dir()`, not the `.cargo/config.toml`
        // sentinel — the same shape a dispatched pane's inherited *live*
        // `$MULTIVERSE_STATE_DIR` takes (card `20261114-b-74029b`'s
        // incident: a real, home-rooted XDG state directory), stood in
        // for here by a path that is simply never created on disk —
        // `config_state_dir_from_env` never checks existence, only shape.
        let live_like = Path::new("/MV_TEST_SIMULATED_LIVE_STATE_DIR_NOT_A_SENTINEL");
        let _state = SimulatedAmbientStateDirGuard::set(live_like);
        let _ = state_dir_from_config(Path::new("/irrelevant/config.toml"));
    }

    #[test]
    fn state_dir_from_config_still_honors_a_guarded_tempdir_override() {
        // Every real `StateDirEnvGuard` in this crate points
        // `$MULTIVERSE_STATE_DIR` at a fresh `tempfile::tempdir()` — the
        // new check must keep accepting exactly that, not just reject
        // the unguarded case above.
        let dir = tempfile::tempdir().unwrap();
        let _state = SimulatedAmbientStateDirGuard::set(dir.path());
        let resolved = state_dir_from_config(Path::new("/irrelevant/config.toml"));
        assert_eq!(resolved, dir.path());
    }

    #[test]
    fn test_sandbox_guard_accepts_a_raw_temp_path() {
        let dir = tempfile::tempdir().unwrap();
        assert!(dir.path().starts_with(std::env::temp_dir()));
        panic_unless_resolved_under_test_sandbox(dir.path());
    }

    #[test]
    fn test_sandbox_guard_accepts_a_canonical_temp_path() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().canonicalize().unwrap();
        let temp_dir = std::env::temp_dir().canonicalize().unwrap();
        assert!(state_dir.starts_with(temp_dir));
        panic_unless_resolved_under_test_sandbox(&state_dir);
    }

    #[test]
    fn test_sandbox_guard_accepts_a_missing_state_dir_under_a_canonical_temp_path() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().canonicalize().unwrap().join("state");
        assert!(!state_dir.exists());
        assert!(state_dir.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        panic_unless_resolved_under_test_sandbox(&state_dir);
    }

    #[test]
    #[should_panic(expected = "neither under the test sandbox")]
    fn test_sandbox_guard_panics_for_a_path_outside_temp() {
        let state_dir = Path::new("/MV_NOT_TEMP/state");
        let temp_dir = std::env::temp_dir();
        assert!(!state_dir.starts_with(&temp_dir));
        assert!(!state_dir.starts_with(temp_dir.canonicalize().unwrap()));
        panic_unless_resolved_under_test_sandbox(state_dir);
    }

    /// [`ForbiddenConfigEnvGuard`]'s twin for `MULTIVERSE_CONFIG`, so this
    /// test can force `resolve_config_path`'s `--config`-less branch to
    /// hit the sentinel refusal without touching cwd.
    struct ForbiddenConfigEnvGuard {
        _herdr: HerdrEnvGuard,
        previous: Option<std::ffi::OsString>,
    }

    impl ForbiddenConfigEnvGuard {
        fn set() -> Self {
            let herdr = HerdrEnvGuard::unreachable();
            let previous = std::env::var_os("MULTIVERSE_CONFIG");
            std::env::set_var(
                "MULTIVERSE_CONFIG",
                mv_config::load::FORBIDDEN_LIVE_CONFIG_SENTINEL,
            );
            Self {
                _herdr: herdr,
                previous,
            }
        }
    }

    impl Drop for ForbiddenConfigEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("MULTIVERSE_CONFIG", value),
                None => std::env::remove_var("MULTIVERSE_CONFIG"),
            }
        }
    }

    /// Scout finding `20261117-scout-9077fc`#1: `resolve_config_path` used
    /// to map an unresolvable config path to `Failure::Operation` (exit
    /// 1), unlike `migrate.rs`/`review_policy.rs`'s identical failure.
    /// Revert-checked: this failed (`code 1`) while the mapping above was
    /// still `Operation`.
    #[test]
    fn an_unresolvable_config_path_is_needs_config_not_operation() {
        let _guard = ForbiddenConfigEnvGuard::set();
        let err = resolve_config_path(None).unwrap_err();
        assert_eq!(err.code(), 3);
        assert!(err
            .to_string()
            .contains("could not resolve the config path"));
    }

    #[test]
    fn civil_from_days_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(1), (1970, 1, 2));
        // 2026-11-02 is 20,759 days after the epoch.
        assert_eq!(civil_from_days(20_759), (2026, 11, 2));
    }

    #[test]
    fn utc_timestamp_has_the_fleet_shape() {
        let stamp = utc_timestamp();
        assert!(
            regex_shape(&stamp),
            "{stamp:?} does not look like YYYY-MM-DDTHH:MM:SS+00:00"
        );
    }

    fn regex_shape(value: &str) -> bool {
        let bytes = value.as_bytes();
        bytes.len() == 25
            && value.ends_with("+00:00")
            && value.as_bytes()[4] == b'-'
            && value.as_bytes()[7] == b'-'
            && value.as_bytes()[10] == b'T'
    }

    #[test]
    fn parse_herdr_version_reads_the_dotted_token() {
        assert_eq!(parse_herdr_version("herdr 0.9.3\n"), Some((0, 9, 3)));
        assert_eq!(parse_herdr_version("not a version"), None);
    }

    #[test]
    fn parse_herdr_version_strips_prerelease_and_build_suffixes() {
        assert_eq!(parse_herdr_version("herdr 0.9.5-beta\n"), Some((0, 9, 5)));
        assert_eq!(parse_herdr_version("herdr 0.9.0-rc1\n"), Some((0, 9, 0)));
        assert_eq!(parse_herdr_version("herdr 0.8.9-rc1\n"), Some((0, 8, 9)));
        assert_eq!(
            parse_herdr_version("herdr 0.9.5+build.1\n"),
            Some((0, 9, 5))
        );
        assert_eq!(
            parse_herdr_version("herdr 0.9.5-beta.1+exp.sha.5114f85\n"),
            Some((0, 9, 5))
        );
    }

    #[test]
    fn project_path_is_none_for_a_placeholder() {
        let content = "[projects.example]\npath = \"<<PLACEHOLDER: path>>\"\n";
        let config = mv_config::load::load_config_str(content, Path::new("config.toml")).unwrap();
        let project = &config.projects["example"];
        assert_eq!(project_path(project), None);
    }

    #[test]
    fn project_path_is_some_for_a_real_value() {
        // `load_config` validates that a non-placeholder project path
        // exists on disk (`validate_project_paths_and_shorts`), so this
        // needs a real directory, not an arbitrary string.
        let dir = mv_core::test_support::private_tempdir();
        let content = format!("[projects.example]\npath = {:?}\n", dir.path());
        let config = mv_config::load::load_config_str(&content, Path::new("config.toml")).unwrap();
        let project = &config.projects["example"];
        assert_eq!(project_path(project), Some(dir.path()));
    }

    /// Fails if a program is not found by its path or, without its `.exe`, in
    /// `PATH`, or if a missing one is.
    #[test]
    fn a_program_is_found_by_its_path_and_by_its_name() {
        let exe = std::env::current_exe().unwrap();
        let path = exe.parent().map(Path::as_os_str);
        let name = exe.file_stem().unwrap().to_str().unwrap();
        assert!(command_resolvable(exe.to_str().unwrap(), None));
        assert!(command_resolvable(name, path));
        assert!(!command_resolvable(name, None));
        assert!(!command_resolvable("no-such-program", path));
    }

    /// Fails if a private `auth_file` is an issue, or if a missing one or a
    /// folder is none.
    #[test]
    fn an_auth_file_must_be_a_private_file() {
        let dir = mv_core::test_support::private_tempdir();
        let file = dir.path().join("token");
        let state = |path: &Path| auth_file_state(path.to_str().unwrap());
        let (text, fix) = state(&file);
        assert_eq!(text, "auth_file missing");
        assert!(fix.is_some());
        drop(mv_core::private::open_file(&file, false).unwrap());
        assert_eq!(
            state(&file),
            ("auth_file exists (owner-only)".to_string(), None)
        );
        assert!(state(dir.path()).1.is_some());
    }

    /// Card `20261119-b-5f7cf6`: doctor's Herdr probes run through the
    /// shared runner, so a binary briefly held open for writing — exactly
    /// what makes Linux's `execve` return `ExecutableFileBusy` — is
    /// retried rather than reported as a missing Herdr. The write fd closes
    /// on the first retryable spawn error, not on a timer, so the first
    /// attempt always sees the busy binary. Linux-only: macOS `exec`
    /// ignores an open write fd, so this would pass vacuously there.
    #[test]
    #[cfg(target_os = "linux")]
    fn herdr_probe_survives_a_transient_executable_file_busy_on_the_herdr_binary() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("herdr-fake");
        std::fs::write(&fake, "#!/bin/sh\nprintf 'herdr 0.9.5\\n'\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let held_open = std::fs::OpenOptions::new().write(true).open(&fake).unwrap();
        mv_engine::mv_herdr::run::hold_open_until_spawn_retry(fake.to_str().unwrap(), held_open);

        let probe = run_herdr(fake.to_str().unwrap(), &["--version"]);

        assert_eq!(probe, Some((0, "herdr 0.9.5\n".to_string())));
    }

    // Unix only: the fake curl is a shell script.
    #[cfg(unix)]
    #[test]
    fn usage_provider_diagnostics_report_http_json_curl_auth_env_and_never_leak_token() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_curl = bin_dir.join("curl");
        std::fs::write(&fake_curl, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&fake_curl, std::fs::Permissions::from_mode(0o700)).unwrap();

        let toml = r#"
[accounts.api]
kind = "local"
config_dir_var = "LOCAL_HOME"
config_dir = "/tmp"
pool = "api:main"

[accounts.api.usage]
kind = "http-json"
url = "https://example.invalid/capacity"
auth_env = "API_SECRET_TOKEN"

[accounts.api.usage.map]
pct_left = "/left"
scale = "percent"
"#;
        let config = mv_config::load::load_config_str(toml, Path::new("config.toml")).unwrap();
        let gauges = mv_state::gauge::GaugeMap::new();
        let secret = "CANARY_ENV_TOKEN_987654321";

        let ok = diagnose_configured_usage_providers_with(
            &config,
            &gauges,
            Some(bin_dir.as_os_str()),
            &|name| (name == "API_SECRET_TOKEN").then(|| OsString::from(secret)),
        );
        assert_eq!(ok.len(), 1);
        assert_eq!(ok[0].kind, "http-json");
        assert!(!ok[0].has_issue, "{:?}", ok[0]);
        assert!(ok[0].summary.contains("curl on PATH"), "{}", ok[0].summary);
        assert!(
            ok[0].summary.contains("auth_env API_SECRET_TOKEN set"),
            "{}",
            ok[0].summary
        );
        assert!(
            ok[0].summary.contains("last_error=none"),
            "{}",
            ok[0].summary
        );
        assert!(!ok[0].summary.contains(secret));
        assert!(ok[0].fixes.iter().all(|f| !f.contains(secret)));

        let missing = diagnose_configured_usage_providers_with(
            &config,
            &gauges,
            Some(OsStr::new("")),
            &|_| None,
        );
        assert_eq!(missing.len(), 1);
        assert!(missing[0].has_issue);
        assert!(
            missing[0].summary.contains("curl missing from PATH"),
            "{}",
            missing[0].summary
        );
        assert!(
            missing[0]
                .summary
                .contains("auth_env API_SECRET_TOKEN unset"),
            "{}",
            missing[0].summary
        );
        assert!(!missing[0].summary.contains(secret));

        let empty = diagnose_configured_usage_providers_with(
            &config,
            &gauges,
            Some(bin_dir.as_os_str()),
            &|name| (name == "API_SECRET_TOKEN").then(|| OsString::from("   ")),
        );
        assert!(empty[0].has_issue);
        assert!(
            empty[0].summary.contains("auth_env API_SECRET_TOKEN empty"),
            "{}",
            empty[0].summary
        );
    }

    // Unix only: the fake curl is a shell script, and the message names a Unix mode.
    #[cfg(unix)]
    #[test]
    fn usage_provider_diagnostics_flag_group_readable_and_missing_auth_file_without_reading_contents(
    ) {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let fake_curl = bin_dir.join("curl");
        std::fs::write(&fake_curl, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&fake_curl, std::fs::Permissions::from_mode(0o700)).unwrap();

        let token_path = dir.path().join("token");
        let secret = "CANARY_FILE_SECRET_11223344";
        std::fs::write(&token_path, secret).unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let toml = format!(
            "[accounts.api]\n\
             kind = \"local\"\n\
             config_dir_var = \"LOCAL_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"api:file\"\n\n\
             [accounts.api.usage]\n\
             kind = \"http-json\"\n\
             url = \"https://example.invalid/capacity\"\n\
             auth_file = {:?}\n\n\
             [accounts.api.usage.map]\n\
             pct_left = \"/left\"\n\
             scale = \"percent\"\n",
            token_path.to_str().unwrap()
        );
        let config = mv_config::load::load_config_str(&toml, Path::new("config.toml")).unwrap();
        let gauges = mv_state::gauge::GaugeMap::new();

        let ok = diagnose_configured_usage_providers_with(
            &config,
            &gauges,
            Some(bin_dir.as_os_str()),
            &|_| None,
        );
        assert!(!ok[0].has_issue, "{:?}", ok[0]);
        assert!(
            ok[0].summary.contains("auth_file exists (owner-only)"),
            "{}",
            ok[0].summary
        );
        assert!(!ok[0].summary.contains(secret));

        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let group_readable = diagnose_configured_usage_providers_with(
            &config,
            &gauges,
            Some(bin_dir.as_os_str()),
            &|_| None,
        );
        assert!(group_readable[0].has_issue);
        assert!(
            group_readable[0]
                .summary
                .contains("auth_file not owner-only (mode 0640)"),
            "{}",
            group_readable[0].summary
        );
        assert!(!group_readable[0].summary.contains(secret));
        assert!(group_readable[0].fixes.iter().all(|f| !f.contains(secret)));

        std::fs::remove_file(&token_path).unwrap();
        let missing = diagnose_configured_usage_providers_with(
            &config,
            &gauges,
            Some(bin_dir.as_os_str()),
            &|_| None,
        );
        assert!(missing[0].has_issue);
        assert!(
            missing[0].summary.contains("auth_file missing"),
            "{}",
            missing[0].summary
        );
    }

    // Unix only: a Unix mode decides whether the program can run.
    #[cfg(unix)]
    #[test]
    fn usage_provider_diagnostics_check_command_file_and_last_error_allowlist() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("provider-cmd");
        std::fs::write(&script, "#!/bin/sh\nexit 99\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let payload_file = dir.path().join("usage.json");
        let payload_secret = "CANARY_FILE_PAYLOAD_556677";
        std::fs::write(&payload_file, format!(r#"{{"note":"{payload_secret}"}}"#)).unwrap();

        let toml = format!(
            "[accounts.cmd]\n\
             kind = \"local\"\n\
             config_dir_var = \"LOCAL_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"cmd:pool\"\n\
             [accounts.cmd.usage]\n\
             kind = \"command\"\n\
             argv = [{:?}]\n\
             [accounts.cmd.usage.map]\n\
             pct_left = \"/left\"\n\
             scale = \"percent\"\n\n\
             [accounts.file]\n\
             kind = \"local\"\n\
             config_dir_var = \"LOCAL_HOME\"\n\
             config_dir = \"/tmp\"\n\
             pool = \"file:pool\"\n\
             [accounts.file.usage]\n\
             kind = \"file\"\n\
             path = {:?}\n\
             [accounts.file.usage.map]\n\
             pct_left = \"/left\"\n\
             scale = \"percent\"\n",
            script.to_str().unwrap(),
            payload_file.to_str().unwrap()
        );
        let config = mv_config::load::load_config_str(&toml, Path::new("config.toml")).unwrap();
        let mut gauges = mv_state::gauge::GaugeMap::new();
        let mut cmd_entry = mv_state::gauge::GaugeEntry::default();
        cmd_entry
            .extra
            .insert("last_error".into(), serde_json::Value::from("timeout"));
        gauges.insert("cmd:pool".into(), cmd_entry);

        let mut file_entry = mv_state::gauge::GaugeEntry::default();
        file_entry.extra.insert(
            "last_error".into(),
            serde_json::Value::from("bearer CANARY_POISON_ERR"),
        );
        gauges.insert("file:pool".into(), file_entry);

        let diags = diagnose_configured_usage_providers_with(&config, &gauges, None, &|_| None);
        assert_eq!(diags.len(), 2);

        let cmd = diags.iter().find(|d| d.account == "cmd").unwrap();
        assert_eq!(cmd.kind, "command");
        assert!(cmd.summary.contains("resolvable"), "{}", cmd.summary);
        assert!(
            cmd.summary.contains("last_error=timeout"),
            "{}",
            cmd.summary
        );
        assert!(cmd.has_issue);

        let file = diags.iter().find(|d| d.account == "file").unwrap();
        assert_eq!(file.kind, "file");
        assert!(file.summary.contains("path readable"), "{}", file.summary);
        assert!(
            file.summary.contains("last_error=none"),
            "poisoned last_error must be ignored: {}",
            file.summary
        );
        assert!(!file.has_issue);
        assert!(!file.summary.contains(payload_secret));
        assert!(!file.summary.contains("CANARY_POISON_ERR"));

        // Non-executable argv[0] and missing file must both be flagged.
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(&payload_file).unwrap();
        let broken = diagnose_configured_usage_providers_with(&config, &gauges, None, &|_| None);
        let cmd_broken = broken.iter().find(|d| d.account == "cmd").unwrap();
        assert!(cmd_broken.summary.contains("not resolvable"));
        let file_broken = broken.iter().find(|d| d.account == "file").unwrap();
        assert!(file_broken.summary.contains("path missing"));
        assert!(file_broken.has_issue);
    }

    // Unix only: the message names a Unix mode.
    #[cfg(unix)]
    #[test]
    fn raw_usage_provider_fallback_flags_group_readable_auth_file_without_echoing_secrets() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        let file_secret = "CANARY_RAW_FILE_SECRET";
        let inlined_secret = "sk-CANARY-INLINED-TOKEN";
        std::fs::write(&token_path, file_secret).unwrap();
        std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o640)).unwrap();

        let config_path = dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[accounts.a_file]\n\
                 kind = \"local\"\n\
                 config_dir_var = \"LOCAL_HOME\"\n\
                 config_dir = \"/tmp\"\n\
                 [accounts.a_file.usage]\n\
                 kind = \"http-json\"\n\
                 url = \"https://example.invalid/capacity\"\n\
                 auth_file = {:?}\n\
                 [accounts.a_file.usage.map]\n\
                 pct_left = \"/left\"\n\
                 scale = \"percent\"\n\n\
                 [accounts.b_bad]\n\
                 kind = \"local\"\n\
                 config_dir_var = \"LOCAL_HOME\"\n\
                 config_dir = \"/tmp\"\n\
                 [accounts.b_bad.usage]\n\
                 kind = \"http-json\"\n\
                 url = \"https://example.invalid/capacity\"\n\
                 auth_env = {:?}\n\
                 [accounts.b_bad.usage.map]\n\
                 pct_left = \"/left\"\n\
                 scale = \"percent\"\n",
                token_path.to_str().unwrap(),
                inlined_secret
            ),
        )
        .unwrap();

        assert!(mv_config::load::load_config(&config_path).is_err());
        let gauges = mv_state::gauge::GaugeMap::new();
        let diags = diagnose_raw_usage_providers(&config_path, &gauges);
        assert_eq!(diags.len(), 2);

        let a_file = &diags[0];
        assert_eq!(a_file.account, "a_file");
        assert!(a_file.has_issue);
        assert!(
            a_file
                .summary
                .contains("auth_file not owner-only (mode 0640)"),
            "{}",
            a_file.summary
        );
        assert!(!a_file.summary.contains(file_secret));
        assert!(a_file.fixes.iter().all(|f| !f.contains(file_secret)));

        let b_bad = &diags[1];
        assert_eq!(b_bad.account, "b_bad");
        assert!(b_bad.has_issue);
        assert!(
            b_bad.summary.contains("auth reference invalid"),
            "{}",
            b_bad.summary
        );
        assert!(!b_bad.summary.contains(inlined_secret));
        assert!(b_bad.fixes.iter().all(|f| !f.contains(inlined_secret)));
    }
}
