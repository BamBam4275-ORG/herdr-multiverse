//! Configured usage providers and vendor parsers feeding the gauge store.
//!
//! [`normalize_usage_provider`] maps generic JSON into a gauge;
//! [`refresh_usage_provider`] and [`refresh_configured_usage_providers`]
//! explicitly run file/command/HTTP providers and persist the result on write
//! paths (`status --write`, `sweep --tick`, and `dispatch` seat selection).
//! Reads never call providers; builtin vendor readers remain unchanged.
//!
//! Claude: a seat's live weekly and five-hour usage comes from Claude
//! Code's statusLine stdin JSON (`rate_limits.seven_day` /
//! `rate_limits.five_hour`, card `20261203-b-fb7134`). The seat's
//! statusLine command (`multiverse accounts statusline --emit`) hands that
//! JSON to [`claude_statusline_emit`], which keeps only those two windows in
//! a small per-pool sidecar under the fleet state dir
//! ([`claude_usage_sidecar_path`]) and returns the one line the status bar
//! shows; `accounts` reads the sidecar back with
//! [`read_claude_usage_sidecar`]. [`parse_claude_utilization`] is the
//! ported Python parser for `.claude.json`'s `cachedUsageUtilization`
//! block. It is not wired anywhere: that key is not a documented Claude
//! Code source, and the fleet's seat files do not carry it.
//!
//! Separately this module sums token usage out of session transcripts.
//! Those parsers are pure. Every one takes already-read JSON/text, not a
//! path — so the
//! file-walking (enumerating
//! `<config_dir>/projects/*/*.jsonl`) and the separate `usage-cache.json` /
//! `usage-files-cache.json` caches described in `spec-seats-quotas.md` and
//! `audit-dispatch-tasks-seats.md` finding 2 are **not** covered here: no
//! `mv-state` file in this lane's list owns a usage-cache store (only
//! `breaker-state.json`, `seat-state.json`, `gauge-state.json` do), so that
//! caching layer is left for whichever file ends up owning it — see this
//! task's `result.md`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use mv_core::proc::{Capture, ChildStream, ChildStreams, GroupChild, Limits};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

// --- Configured usage providers (status-feed slice 5a) -----------------

/// A provider failure kind. Error text, subprocess stderr and payloads never
/// reach the gauge store or logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UsageProviderError {
    #[error("timeout")]
    Timeout,
    #[error("parse")]
    Parse,
    #[error("spawn")]
    Spawn,
    #[error("http_status")]
    HttpStatus,
    #[error("auth_missing")]
    AuthMissing,
    /// The program is a `.cmd` or `.bat` file, which mv-core refuses to start.
    #[cfg(windows)]
    #[error("cmd_file_not_supported_on_windows_yet")]
    CmdFile,
}

impl UsageProviderError {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Parse => "parse",
            Self::Spawn => "spawn",
            Self::HttpStatus => "http_status",
            Self::AuthMissing => "auth_missing",
            #[cfg(windows)]
            Self::CmdFile => "cmd_file_not_supported_on_windows_yet",
        }
    }
}

/// The configured source identifier, or the unchanged builtin reader.
pub fn usage_provider_source(account: &mv_config::load::Account) -> String {
    use mv_config::load::UsageKind;
    match account.usage.as_ref().map(|usage| usage.kind) {
        None => format!("builtin:{}", account.vendor),
        Some(UsageKind::File) => "provider:file".to_owned(),
        Some(UsageKind::Command) => "provider:command".to_owned(),
        Some(UsageKind::HttpJson) => "provider:http-json".to_owned(),
    }
}

/// Normalize JSON using RFC 6901 pointers. `rows` selects an array; all other
/// pointers are relative to each row. Aggregate the configured metric before
/// converting `pct_used` to percent left. Reset/window metadata travels with
/// the selected row (first row wins ties), never with an unrelated summary.
/// `window` is an integer duration in minutes; reset accepts RFC 3339 or Unix
/// seconds. Invalid/missing mapped fields reject the entire observation.
pub fn normalize_usage_provider(
    payload: &Value,
    map: &mv_config::load::UsageMap,
    vendor: &str,
    observed_at: OffsetDateTime,
) -> Result<mv_state::gauge::GaugeEntry, UsageProviderError> {
    use mv_config::load::{UsageAggregate, UsageScale};
    let bad = UsageProviderError::Parse;
    let rows = match &map.rows {
        Some(pointer) => payload
            .pointer(pointer)
            .and_then(Value::as_array)
            .ok_or(bad)?
            .iter()
            .collect::<Vec<_>>(),
        None => vec![payload],
    };
    let (pointer, used) = match (&map.pct_used, &map.pct_left) {
        (Some(pointer), None) => (pointer, true),
        (None, Some(pointer)) => (pointer, false),
        _ => return Err(bad),
    };
    let ceiling = match map.scale {
        UsageScale::Unit => 1.0,
        UsageScale::Percent => 100.0,
    };
    let mut selected: Option<(f64, mv_state::gauge::GaugeEntry)> = None;
    for row in rows {
        let metric = row.pointer(pointer).and_then(Value::as_f64).ok_or(bad)?;
        if !metric.is_finite() || !(0.0..=ceiling).contains(&metric) {
            return Err(bad);
        }
        let percent = metric * (100.0 / ceiling);
        let resets_at = map
            .resets_at
            .as_ref()
            .map(|pointer| {
                let value = row.pointer(pointer).ok_or(bad)?;
                let instant = if let Some(seconds) = value.as_i64() {
                    OffsetDateTime::from_unix_timestamp(seconds).map_err(|_| bad)?
                } else {
                    OffsetDateTime::parse(
                        value.as_str().ok_or(bad)?,
                        &time::format_description::well_known::Rfc3339,
                    )
                    .map_err(|_| bad)?
                };
                Ok::<_, UsageProviderError>(mv_core::time::format_seconds_utc(instant))
            })
            .transpose()?;
        let window_minutes = map
            .window
            .as_ref()
            .map(|pointer| {
                let minutes = row.pointer(pointer).and_then(Value::as_u64).ok_or(bad)?;
                u32::try_from(minutes)
                    .ok()
                    .filter(|minutes| *minutes > 0)
                    .ok_or(bad)
            })
            .transpose()?;
        let entry = mv_state::gauge::GaugeEntry {
            vendor: Some(vendor.to_owned()),
            percent_left: Some(if used { 100.0 - percent } else { percent }),
            resets_at,
            window_minutes,
            observed_at: Some(mv_core::time::format_seconds_utc(observed_at)),
            ..Default::default()
        };
        let replace = selected
            .as_ref()
            .is_none_or(|(prior, _)| match map.aggregate {
                UsageAggregate::Max => metric > *prior,
                UsageAggregate::Min => metric < *prior,
            });
        if replace {
            selected = Some((metric, entry));
        }
    }
    selected.map(|(_, entry)| entry).ok_or(bad)
}

const PROVIDER_OUTPUT_LIMIT: u64 = 1024 * 1024;

/// Construct a direct command. No auth reference is resolved, no shell is
/// inserted, and neither stdin nor stderr can expose credentials.
fn usage_provider_command(
    provider: &mv_config::load::UsageProvider,
) -> Result<Command, UsageProviderError> {
    let binary = provider
        .argv
        .first()
        .filter(|s| !s.trim().is_empty())
        .ok_or(UsageProviderError::Spawn)?;
    let mut command = Command::new(binary);
    command
        .args(&provider.argv[1..])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    Ok(command)
}

/// Drain output and feed optional stdin together under one deadline. Neither
/// a child that never reads its header nor a full stdout pipe can block us.
#[cfg(unix)]
fn run_usage_provider_process(
    mut command: Command,
    timeout_ms: u32,
    mut input: &[u8],
) -> Result<(Vec<u8>, std::process::ExitStatus), UsageProviderError> {
    use std::io::Write;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::CommandExt;
    // A socket lets this synchronous reader apply a deadline while draining
    // stdout. Waiting before reading deadlocks once the child's pipe fills;
    // a detached reader thread can hang on a grandchild holding stdout open.
    let (mut reader, writer) = UnixStream::pair().map_err(|_| UsageProviderError::Spawn)?;
    reader
        .set_read_timeout(Some(Duration::from_millis(5)))
        .map_err(|_| UsageProviderError::Spawn)?;
    let (mut input_writer, input_reader) =
        UnixStream::pair().map_err(|_| UsageProviderError::Spawn)?;
    input_writer
        .set_nonblocking(true)
        .map_err(|_| UsageProviderError::Spawn)?;
    command.stdin(Stdio::from(OwnedFd::from(input_reader)));
    command.stdout(Stdio::from(OwnedFd::from(writer)));
    let mut child = command
        .process_group(0)
        .spawn()
        .map_err(|_| UsageProviderError::Spawn)?;
    // Command retains its stdout descriptor after spawn; close our copy so
    // EOF means the provider (including any descendants) closed stdout.
    drop(command);
    let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
    let mut output = Vec::new();
    let mut eof = false;
    let mut input_closed = false;
    let result = loop {
        if Instant::now() >= deadline {
            break Err(UsageProviderError::Timeout);
        }
        if !input.is_empty() {
            match input_writer.write(input) {
                Ok(0) => break Err(UsageProviderError::Spawn),
                Ok(size) => input = &input[size..],
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break Err(UsageProviderError::Spawn),
            }
        }
        if input.is_empty() && !input_closed {
            let _ = input_writer.shutdown(std::net::Shutdown::Write);
            input_closed = true;
        }
        if !eof {
            let mut buffer = [0; 8192];
            match reader.read(&mut buffer) {
                Ok(0) => eof = true,
                Ok(size) => {
                    output.extend_from_slice(&buffer[..size]);
                    if output.len() as u64 > PROVIDER_OUTPUT_LIMIT {
                        break Err(UsageProviderError::Parse);
                    }
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break Err(UsageProviderError::Parse),
            }
        }
        // Not `try_wait`: once reaped, the child's group could no longer be
        // signalled safely.
        match mv_core::proc::exit_success(&child) {
            Ok(Some(success)) if !success || eof => break Ok(output),
            Ok(_) => {}
            Err(_) => break Err(UsageProviderError::Spawn),
        }
        if eof {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // Without an end of file, something the provider started may still hold
    // its stdout, so the whole group goes, not only the direct child.
    if result.is_err() || !eof {
        mv_core::proc::kill_unreaped_group(&mut child);
    }
    let status = child.wait().map_err(|_| UsageProviderError::Spawn);
    result.and_then(|output| Ok((output, status?)))
}

/// As on Unix, one deadline and one output limit for all of it. A `.cmd` file
/// gets an error of its own, because npm installs its programs as such.
#[cfg(windows)]
fn run_usage_provider_process(
    mut command: Command,
    timeout_ms: u32,
    input: &[u8],
) -> Result<(Vec<u8>, std::process::ExitStatus), UsageProviderError> {
    if is_cmd_file(Path::new(command.get_program())) {
        return Err(UsageProviderError::CmdFile);
    }
    let streams = ChildStreams {
        stdin: ChildStream::Piped,
        stdout: ChildStream::Piped,
        stderr: ChildStream::Null,
    };
    let limits = Limits {
        stdout: Capture::First(PROVIDER_OUTPUT_LIMIT as usize),
        ..Limits::within(Duration::from_millis(u64::from(timeout_ms)))
    };
    let output = GroupChild::spawn(&mut command, streams)
        .and_then(|child| child.finish(Some(input.to_vec()), limits))
        .map_err(|_| UsageProviderError::Spawn)?;
    if output.truncated {
        return Err(UsageProviderError::Parse);
    }
    let status = output.status.ok_or(UsageProviderError::Timeout)?;
    Ok((output.stdout, status))
}

/// Whether Windows runs `program` with `cmd.exe`.
#[cfg(windows)]
fn is_cmd_file(program: &Path) -> bool {
    program.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
    })
}

/// The file behind a vendor's command such as `grok`, by its full path. A
/// `name` with a folder is that file. A bare one is looked for in `path`,
/// where npm installs `grok.cmd` and no `grok.exe`. Folders that are not
/// absolute are skipped: a repository could put a program of its own there.
///
/// mv-core cannot start a `.cmd` file, and a shell of ours would read the
/// arguments a second time, so such a file is an error that says so.
#[cfg(windows)]
pub(crate) fn vendor_program(
    name: &str,
    path: Option<&std::ffi::OsStr>,
) -> std::io::Result<PathBuf> {
    use std::io::{Error, ErrorKind};
    let program = if name.contains(['\\', '/', ':']) {
        std::path::absolute(name)?
    } else {
        let names = if Path::new(name).extension().is_some() {
            vec![name.to_owned()]
        } else {
            vec![format!("{name}.exe"), format!("{name}.cmd")]
        };
        std::env::split_paths(path.unwrap_or_default())
            .filter(|folder| folder.is_absolute())
            .flat_map(|folder| names.iter().map(move |name| folder.join(name)))
            // Without following a link, so an app alias counts as a file.
            .find(|file| file.symlink_metadata().is_ok_and(|found| !found.is_dir()))
            .ok_or_else(|| Error::new(ErrorKind::NotFound, format!("{name} is not in PATH")))?
    };
    if is_cmd_file(&program) {
        return Err(Error::new(
            ErrorKind::Unsupported,
            format!(
                "starting a .cmd or .bat file is not supported on Windows yet: {}",
                program.display()
            ),
        ));
    }
    Ok(program)
}

fn run_usage_provider_command(
    provider: &mv_config::load::UsageProvider,
) -> Result<Vec<u8>, UsageProviderError> {
    let (bytes, status) =
        run_usage_provider_process(usage_provider_command(provider)?, provider.timeout_ms, &[])?;
    if !status.success() {
        return Err(UsageProviderError::Spawn);
    }
    Ok(bytes)
}

const PROVIDER_AUTH_LIMIT: u64 = 16 * 1024;

/// The file at `path`, if nobody but its owner may read it.
#[cfg(unix)]
fn open_auth_file(path: &str) -> Option<std::fs::File> {
    use std::os::unix::fs::PermissionsExt;
    let is_private = |metadata: std::fs::Metadata| {
        metadata.is_file() && metadata.permissions().mode() & 0o077 == 0
    };
    if !is_private(std::fs::metadata(path).ok()?) {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    is_private(file.metadata().ok()?).then_some(file)
}

/// As above; config loading makes the same check.
#[cfg(windows)]
fn open_auth_file(path: &str) -> Option<std::fs::File> {
    mv_core::secure_open::open_private_regular(Path::new(path)).ok()
}

/// Auth references resolve only on a refresh attempt. Check the opened file's
/// metadata, not just the pathname inspected earlier by config loading.
fn usage_provider_auth(
    provider: &mv_config::load::UsageProvider,
) -> Result<Vec<u8>, UsageProviderError> {
    let bad = UsageProviderError::AuthMissing;
    let token = match (&provider.auth_env, &provider.auth_file) {
        (Some(name), None) => std::env::var(name).map_err(|_| bad)?,
        (None, Some(path)) => {
            let mut token = String::new();
            open_auth_file(path)
                .ok_or(bad)?
                .take(PROVIDER_AUTH_LIMIT + 1)
                .read_to_string(&mut token)
                .map_err(|_| bad)?;
            token
        }
        (None, None) => return Ok(Vec::new()),
        _ => return Err(bad),
    };
    if token.len() as u64 > PROVIDER_AUTH_LIMIT {
        return Err(bad);
    }
    let token = token.trim();
    if token.is_empty() || token.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(bad);
    }
    Ok(format!("Authorization: Bearer {token}\n").into_bytes())
}

/// Whether `url` is plain `http://` to this machine: any 127.0.0.0/8 address,
/// `::1` or `localhost`, the only hosts config loading lets a bearer token
/// reach unencrypted.
fn plain_http_to_loopback(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if let Some(ipv6) = authority.strip_prefix('[') {
        let host = ipv6.split(']').next().unwrap_or_default();
        return host
            .parse::<std::net::Ipv6Addr>()
            .is_ok_and(|ip| ip.is_loopback());
    }
    let host = authority.split(':').next().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn usage_provider_http_command(
    provider: &mv_config::load::UsageProvider,
    curl: &Path,
) -> Result<Command, UsageProviderError> {
    let url = provider.url.as_deref().ok_or(UsageProviderError::Parse)?;
    let mut command = Command::new(curl);
    // -q must be first: never let an ambient .curlrc enable verbose logging,
    // redirects, retries, or additional output files. No redirects are followed.
    command.args([
        "-q",
        "--silent",
        "--globoff",
        "--proto",
        "=http,https",
        "--max-time",
        &format!("{:.3}", f64::from(provider.timeout_ms) / 1000.0),
        "--max-filesize",
        &PROVIDER_OUTPUT_LIMIT.to_string(),
        "--header",
        "@-",
        "--write-out",
        "\n%{http_code}",
        "--url",
        url,
    ]);
    // curl proxies even loopback http:// when http_proxy or ALL_PROXY is set,
    // which would hand the unencrypted token to the proxy. Every other request
    // keeps the user's proxy settings.
    if plain_http_to_loopback(url) {
        command.args(["--noproxy", "*"]);
    }
    // The curl child needs the header only, not a second copy of its token in
    // the environment. Stderr is discarded even when curl fails noisily.
    if let Some(name) = &provider.auth_env {
        command.env_remove(name);
    }
    command.stderr(Stdio::null());
    Ok(command)
}

fn run_usage_provider_http(
    provider: &mv_config::load::UsageProvider,
    curl: &Path,
) -> Result<Vec<u8>, UsageProviderError> {
    let header = usage_provider_auth(provider)?;
    let (mut bytes, status) = run_usage_provider_process(
        usage_provider_http_command(provider, curl)?,
        provider.timeout_ms,
        &header,
    )?;
    match status.code() {
        Some(0) => {}
        Some(28) => return Err(UsageProviderError::Timeout),
        Some(63) => return Err(UsageProviderError::Parse),
        _ => return Err(UsageProviderError::Spawn),
    }
    let split = bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .ok_or(UsageProviderError::Parse)?;
    let status = &bytes[split + 1..];
    if status.len() != 3 || !status.iter().all(u8::is_ascii_digit) {
        return Err(UsageProviderError::Parse);
    }
    if status[0] != b'2' {
        return Err(UsageProviderError::HttpStatus);
    }
    bytes.truncate(split);
    Ok(bytes)
}

/// Whether the system starts the file `path` as a program.
#[cfg(unix)]
pub fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Whether Windows starts `path`, with or without its `.exe`. The engine
/// refuses a `.cmd` or `.bat` file, so that is none.
#[cfg(windows)]
pub fn is_executable_file(path: &Path) -> bool {
    let is_program = |path: &Path| {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
            && path.is_file()
    };
    let mut with_exe = path.as_os_str().to_owned();
    with_exe.push(".exe");
    is_program(path) || is_program(Path::new(&with_exe))
}

/// The `curl` of a provider refresh: the first one in `path`, the value of
/// `PATH`. `check` and `doctor` report on this one.
///
/// Windows would start another one for the bare name, since it looks into its
/// own folder before `PATH`. There, folders that are not absolute are skipped: a
/// repository could put a program of its own into one.
pub fn curl_program(path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let name = if cfg!(windows) { "curl.exe" } else { "curl" };
    program_on_path(name, path)
}

/// The first executable called `name` in `path`. On Windows only absolute
/// folders are searched, so the current directory cannot supply the program.
/// `name` includes the platform's executable suffix.
pub fn program_on_path(name: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .filter(|folder| cfg!(not(windows)) || folder.is_absolute())
        .map(|folder| folder.join(name))
        .find(|file| is_executable_file(file))
}

fn fetch_usage_provider(
    provider: &mv_config::load::UsageProvider,
) -> Result<Value, UsageProviderError> {
    // Unix finds the same one for the bare name.
    let curl = if cfg!(windows) {
        curl_program(std::env::var_os("PATH").as_deref())
    } else {
        Some(PathBuf::from("curl"))
    };
    fetch_usage_provider_with_curl(provider, curl.as_deref())
}

/// `curl` is `None` if there is none, which only an HTTP provider minds.
fn fetch_usage_provider_with_curl(
    provider: &mv_config::load::UsageProvider,
    curl: Option<&Path>,
) -> Result<Value, UsageProviderError> {
    use mv_config::load::UsageKind;
    let started = Instant::now();
    let bytes = match provider.kind {
        UsageKind::File => {
            let path = provider.path.as_ref().ok_or(UsageProviderError::Parse)?;
            if !std::fs::metadata(path)
                .map_err(|_| UsageProviderError::Parse)?
                .is_file()
            {
                return Err(UsageProviderError::Parse);
            }
            let file = std::fs::File::open(path).map_err(|_| UsageProviderError::Parse)?;
            if !file
                .metadata()
                .map_err(|_| UsageProviderError::Parse)?
                .is_file()
            {
                return Err(UsageProviderError::Parse);
            }
            let mut bytes = Vec::new();
            file.take(PROVIDER_OUTPUT_LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| UsageProviderError::Parse)?;
            bytes
        }
        UsageKind::Command => run_usage_provider_command(provider)?,
        UsageKind::HttpJson => {
            run_usage_provider_http(provider, curl.ok_or(UsageProviderError::Spawn)?)?
        }
    };
    if started.elapsed() >= Duration::from_millis(u64::from(provider.timeout_ms)) {
        return Err(UsageProviderError::Timeout);
    }
    if bytes.len() as u64 > PROVIDER_OUTPUT_LIMIT {
        return Err(UsageProviderError::Parse);
    }
    serde_json::from_slice(&bytes).map_err(|_| UsageProviderError::Parse)
}

/// Outcome of an explicit write-path refresh. Builtin readers remain
/// available unchanged, including their `usage_file` fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageRefresh {
    Builtin,
    Throttled,
    Updated,
    Failed(UsageProviderError),
}

/// Fixed error kind recorded by [`refresh_usage_provider`] on failure, or
/// `None` when absent or unrecognized. Never echoes arbitrary text.
pub fn usage_provider_last_error(entry: &mv_state::gauge::GaugeEntry) -> Option<&'static str> {
    match entry.extra.get("last_error").and_then(Value::as_str) {
        Some("timeout") => Some("timeout"),
        Some("http_status") => Some("http_status"),
        Some("parse") => Some("parse"),
        Some("auth_missing") => Some("auth_missing"),
        Some("spawn") => Some("spawn"),
        #[cfg(windows)]
        Some("cmd_file_not_supported_on_windows_yet") => Some(UsageProviderError::CmdFile.kind()),
        _ => None,
    }
}

/// Refresh one configured pool into `<state_dir>/gauge-state.json`, under the
/// existing atomic store lock. This is an explicit write API: read surfaces
/// must not call it. `min_interval_s` throttles attempts, including failures.
/// Provider execution runs outside `gauge-state.lock`; the lock is acquired
/// only to re-read, re-check `min_interval_s`, apply the result, and store.
/// Failure updates only source/error/attempt metadata, retaining every old
/// gauge field and its old `observed_at`. Never persist a provider payload,
/// command, URL, auth reference or error message. Called only from
/// `status --write`, `sweep --tick`, and non-dry-run `dispatch` seat selection.
pub fn refresh_usage_provider(
    account: &mv_config::load::Account,
    state_dir: &Path,
    now: OffsetDateTime,
) -> std::io::Result<UsageRefresh> {
    refresh_usage_provider_with(account, state_dir, now, fetch_usage_provider)
}

/// Refresh every configured seat-usage provider in `accounts` (deterministic
/// account-name order, at most once per pool) into
/// `<state_dir>/gauge-state.json`. Unconfigured seats are untouched, and
/// `state_dir` is created only when at least one seat configures a provider.
/// Call only from write paths (`status --write`, `sweep --tick`, and
/// non-dry-run `dispatch` seat selection).
pub fn refresh_configured_usage_providers<'a>(
    accounts: impl IntoIterator<Item = &'a mv_config::load::Account>,
    state_dir: &Path,
    now: OffsetDateTime,
) {
    let mut configured: Vec<&mv_config::load::Account> = accounts
        .into_iter()
        .filter(|account| account.usage.is_some())
        .collect();
    if configured.is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(state_dir);
    configured.sort_by(|a, b| a.name.cmp(&b.name));
    let mut seen_pools = std::collections::HashSet::new();
    for account in configured {
        if !seen_pools.insert(account.pool.as_str()) {
            continue;
        }
        let _ = refresh_usage_provider(account, state_dir, now);
    }
}

fn usage_provider_throttled(
    entry: Option<&mv_state::gauge::GaugeEntry>,
    min_interval_s: u32,
    now: OffsetDateTime,
) -> bool {
    let Some(entry) = entry else {
        return false;
    };
    let last_attempt = entry
        .extra
        .get("provider_attempted_at")
        .and_then(Value::as_str)
        .or(entry.observed_at.as_deref());
    last_attempt
        .and_then(|stamp| mv_core::time::parse_flexible(stamp).ok())
        .is_some_and(|stamp| (now - stamp).whole_seconds() < i64::from(min_interval_s))
}

fn refresh_usage_provider_with(
    account: &mv_config::load::Account,
    state_dir: &Path,
    now: OffsetDateTime,
    fetch: impl FnOnce(&mv_config::load::UsageProvider) -> Result<Value, UsageProviderError>,
) -> std::io::Result<UsageRefresh> {
    let Some(provider) = &account.usage else {
        return Ok(UsageRefresh::Builtin);
    };
    let current = mv_state::gauge::load(state_dir);
    if usage_provider_throttled(current.get(&account.pool), provider.min_interval_s, now) {
        return Ok(UsageRefresh::Throttled);
    }
    let reading = fetch(provider).and_then(|payload| {
        normalize_usage_provider(&payload, &provider.map, &account.vendor, now)
    });
    mv_state::gauge::with_locked(state_dir, |gauges| {
        if usage_provider_throttled(gauges.get(&account.pool), provider.min_interval_s, now) {
            return UsageRefresh::Throttled;
        }
        let entry = gauges.entry(account.pool.clone()).or_default();
        let outcome = match reading {
            Ok(mut reading) => {
                reading.extra = std::mem::take(&mut entry.extra);
                *entry = reading;
                entry.extra.remove("last_error");
                UsageRefresh::Updated
            }
            Err(error) => {
                entry
                    .extra
                    .insert("last_error".into(), Value::from(error.kind()));
                UsageRefresh::Failed(error)
            }
        };
        entry
            .extra
            .insert("source".into(), Value::from(usage_provider_source(account)));
        entry.extra.insert(
            "provider_attempted_at".into(),
            Value::from(mv_core::time::format_seconds_utc(now)),
        );
        outcome
    })
    .map_err(std::io::Error::other)
}

/// `cachedUsageUtilization.utilization.{five_hour,seven_day}` plus the
/// cache key `cachedUsageUtilization.fetchedAtMs` (epoch milliseconds) —
/// keyed by the payload's own `fetchedAtMs`, **not** `.claude.json`'s file
/// mtime. Keying off mtime was the `53ebe31` regression this must not
/// reintroduce: an unrelated write to `.claude.json` must not look like a
/// fresh usage reading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClaudeUtilization {
    pub five_hour_percent: f64,
    pub seven_day_percent: f64,
    pub fetched_at_ms: i64,
}

/// Parse a `.claude.json`-shaped payload. Returns `None` on any missing or
/// malformed field — fail open, the same posture as every other reader in
/// this subsystem.
pub fn parse_claude_utilization(claude_json: &Value) -> Option<ClaudeUtilization> {
    let node = claude_json.get("cachedUsageUtilization")?;
    let utilization = node.get("utilization")?;
    Some(ClaudeUtilization {
        five_hour_percent: utilization.get("five_hour")?.as_f64()?,
        seven_day_percent: utilization.get("seven_day")?.as_f64()?,
        fetched_at_ms: node.get("fetchedAtMs")?.as_i64()?,
    })
}

// --- Claude Code statusLine sidecar (card `20261203-b-fb7134`) ---------

/// The directory, directly inside the fleet state dir, that holds one
/// statusLine sidecar per pool.
pub const CLAUDE_USAGE_DIR: &str = "claude-usage";

/// What a statusLine command prints when it has nothing to show: stdin
/// that is not JSON, a payload with neither window (before the session's
/// first API response, or a seat without a claude.ai plan), or any other
/// error.
pub const CLAUDE_STATUSLINE_FALLBACK: &str = "usage n/a";

/// One `rate_limits` window from the statusLine stdin JSON, as Claude Code
/// states it: `used_percentage` is 0-100, `resets_at` is Unix seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ClaudeRateWindow {
    pub used_percentage: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

/// One pool's statusLine sidecar: the two windows and when the statusLine
/// command saw them. Nothing else from the stdin payload (session id,
/// cwd, transcript path, model, cost) is kept. Either window may be
/// absent, because Claude Code drops a window once its reset passes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaudeStatusLineUsage {
    /// The pool this reading belongs to, checked on read so two pool names
    /// that sanitize to one file name cannot read each other's reading.
    pub pool: String,
    /// When the statusLine command ran, written by
    /// `mv_core::time::format_seconds_utc`.
    pub observed_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_day: Option<ClaudeRateWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<ClaudeRateWindow>,
}

/// `rate_limits.<name>` out of a statusLine payload. `None` when the
/// window is absent, `used_percentage` is not a number in 0-100 (a JSON
/// boolean is not a number), or the node is malformed. A missing or
/// non-integer `resets_at` keeps the percentage and drops the clock.
fn claude_rate_window(payload: &Value, name: &str) -> Option<ClaudeRateWindow> {
    let window = payload.get("rate_limits")?.get(name)?;
    let used = window.get("used_percentage")?.as_f64()?;
    if !(0.0..=100.0).contains(&used) {
        return None;
    }
    let resets_at = window
        .get("resets_at")
        .and_then(Value::as_i64)
        .filter(|seconds| OffsetDateTime::from_unix_timestamp(*seconds).is_ok());
    Some(ClaudeRateWindow {
        used_percentage: used,
        resets_at,
    })
}

/// Parse one statusLine stdin payload into `pool`'s sidecar reading,
/// stamped `observed_at`. `None` when the payload is not JSON or carries
/// neither window.
pub fn parse_claude_statusline(
    stdin: &str,
    pool: &str,
    observed_at: OffsetDateTime,
) -> Option<ClaudeStatusLineUsage> {
    let payload: Value = serde_json::from_str(stdin).ok()?;
    let seven_day = claude_rate_window(&payload, "seven_day");
    let five_hour = claude_rate_window(&payload, "five_hour");
    if seven_day.is_none() && five_hour.is_none() {
        return None;
    }
    Some(ClaudeStatusLineUsage {
        pool: pool.to_owned(),
        observed_at: mv_core::time::format_seconds_utc(observed_at),
        seven_day,
        five_hour,
    })
}

/// `<state_dir>/claude-usage/<pool>.json`. Any character in `pool` outside
/// `[A-Za-z0-9._-]` becomes `_`; the sidecar's own `pool` field tells
/// apart two pools that map to one name.
pub fn claude_usage_sidecar_path(state_dir: &Path, pool: &str) -> PathBuf {
    let name: String = pool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    state_dir
        .join(CLAUDE_USAGE_DIR)
        .join(format!("{name}.json"))
}

/// Write `usage` to its pool's sidecar atomically, creating the
/// `claude-usage` directory first.
pub fn write_claude_usage_sidecar(
    state_dir: &Path,
    usage: &ClaudeStatusLineUsage,
) -> std::io::Result<()> {
    let path = claude_usage_sidecar_path(state_dir, &usage.pool);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut bytes = serde_json::to_vec_pretty(usage).map_err(std::io::Error::other)?;
    bytes.push(b'\n');
    mv_core::atomic::write_atomic(&path, &bytes)
}

/// `pool`'s sidecar, or `None` when it is missing, unreadable, malformed,
/// or written for a different pool. Never an error: a seat with no
/// sidecar shows no gauge.
pub fn read_claude_usage_sidecar(state_dir: &Path, pool: &str) -> Option<ClaudeStatusLineUsage> {
    let text = std::fs::read_to_string(claude_usage_sidecar_path(state_dir, pool)).ok()?;
    let usage: ClaudeStatusLineUsage = serde_json::from_str(&text).ok()?;
    (usage.pool == pool).then_some(usage)
}

/// The one status-bar line for a reading: the weekly window when present
/// (`wk 42% · resets Thu 17:00 · 5h 12%`), otherwise the five-hour window
/// (`5h 12% · resets Thu 17:00`). `to_local` turns a reset instant into
/// the wall clock to print. When it cannot, the clock prints in UTC with a
/// `UTC` suffix.
pub fn claude_statusline_text(
    usage: &ClaudeStatusLineUsage,
    to_local: impl Fn(OffsetDateTime) -> Option<time::PrimitiveDateTime>,
) -> String {
    let (tag, primary, secondary) = match (usage.seven_day, usage.five_hour) {
        (Some(weekly), session) => ("wk", weekly, session),
        (None, Some(session)) => ("5h", session, None),
        (None, None) => return CLAUDE_STATUSLINE_FALLBACK.to_owned(),
    };
    let mut line = format!("{tag} {:.0}%", primary.used_percentage);
    let reset = primary
        .resets_at
        .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok());
    if let Some(reset) = reset {
        let format = time::macros::format_description!("[weekday repr:short] [hour]:[minute]");
        let clock = match to_local(reset) {
            Some(local) => local.format(&format).ok(),
            None => reset.format(&format).ok().map(|utc| format!("{utc} UTC")),
        };
        if let Some(clock) = clock {
            line.push_str(&format!(" · resets {clock}"));
        }
    }
    if let Some(session) = secondary {
        line.push_str(&format!(" · 5h {:.0}%", session.used_percentage));
    }
    line
}

/// One statusLine refresh for `pool`: parse `stdin`, write the sidecar
/// under `state_dir` when either window is present, and return the line to
/// print. It never fails. A payload with no window, or input that is not
/// JSON, writes nothing and returns [`CLAUDE_STATUSLINE_FALLBACK`]. A
/// failed write still returns the reading's line, because the status bar
/// should not go blank over a full disk.
pub fn claude_statusline_emit(
    stdin: &str,
    pool: &str,
    state_dir: Option<&Path>,
    now: OffsetDateTime,
    to_local: impl Fn(OffsetDateTime) -> Option<time::PrimitiveDateTime>,
) -> String {
    let Some(usage) = parse_claude_statusline(stdin, pool, now) else {
        return CLAUDE_STATUSLINE_FALLBACK.to_owned();
    };
    if let Some(state_dir) = state_dir {
        let _ = write_claude_usage_sidecar(state_dir, &usage);
    }
    claude_statusline_text(&usage, to_local)
}

// --- Claude settings.json statusLine edit (card `20261203-b-fb7134`) --

/// The words every statusLine command `multiverse accounts statusline
/// --install` writes contains. They mark a `statusLine` as Multiverse's
/// own rather than someone else's.
pub const CLAUDE_STATUSLINE_EMIT_MARKER: &str = " accounts statusline --emit ";

/// Whether a `statusLine` value is one this install wrote.
pub fn is_multiverse_statusline(value: &Value) -> bool {
    value
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|command| command.contains(CLAUDE_STATUSLINE_EMIT_MARKER))
}

/// One top-level member of a JSON object's source text, as byte offsets:
/// where its key starts, and where its value starts and ends.
struct JsonMember {
    key: String,
    start: usize,
    value_start: usize,
    value_end: usize,
}

/// The top-level object of `text`: the offsets of its `{` and `}` and its
/// members in source order. `text` must already have parsed as a JSON
/// object, so this scanner only has to find boundaries, not validate.
fn json_object_members(text: &str) -> Option<(usize, usize, Vec<JsonMember>)> {
    let bytes = text.as_bytes();
    let skip_ws = |mut at: usize| {
        while bytes
            .get(at)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\n' | b'\r'))
        {
            at += 1;
        }
        at
    };
    let string_end = |at: usize| {
        let mut at = at + 1;
        while let Some(byte) = bytes.get(at) {
            match byte {
                b'\\' => at += 2,
                b'"' => return Some(at + 1),
                _ => at += 1,
            }
        }
        None
    };
    let value_end = |at: usize| match bytes.get(at)? {
        b'"' => string_end(at),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut at = at;
            while let Some(byte) = bytes.get(at) {
                match byte {
                    b'"' => {
                        at = string_end(at)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(at + 1);
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
            None
        }
        _ => {
            let mut at = at;
            while bytes.get(at).is_some_and(|byte| {
                !matches!(byte, b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
            }) {
                at += 1;
            }
            Some(at)
        }
    };
    let open = skip_ws(0);
    if bytes.get(open) != Some(&b'{') {
        return None;
    }
    let mut members = Vec::new();
    let mut at = skip_ws(open + 1);
    loop {
        match bytes.get(at)? {
            b'}' => return Some((open, at, members)),
            b',' => at = skip_ws(at + 1),
            b'"' => {
                let key_end = string_end(at)?;
                let key: String = serde_json::from_str(&text[at..key_end]).ok()?;
                let colon = skip_ws(key_end);
                if bytes.get(colon) != Some(&b':') {
                    return None;
                }
                let value_start = skip_ws(colon + 1);
                let end = value_end(value_start)?;
                members.push(JsonMember {
                    key,
                    start: at,
                    value_start,
                    value_end: end,
                });
                at = skip_ws(end);
            }
            _ => return None,
        }
    }
}

/// Parse `text` as a JSON object for an edit, refusing anything else.
fn settings_object(text: &str) -> Result<serde_json::Map<String, Value>, String> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err("is not a JSON object; fix it by hand first".to_owned()),
        Err(error) => Err(format!("is not valid JSON ({error}); fix it by hand first")),
    }
}

/// Check an edit before it is written: `after` must parse, hold exactly
/// `status_line` (or no `statusLine` when `None`), and keep every other
/// key of `before` unchanged.
fn verify_statusline_edit(
    before: &serde_json::Map<String, Value>,
    after: &str,
    status_line: Option<&Value>,
) -> Result<(), String> {
    let mut after = settings_object(after)
        .map_err(|_| "the edit would not leave valid JSON; nothing written".to_owned())?;
    let mut before = before.clone();
    let wrote = after.remove("statusLine");
    before.remove("statusLine");
    if wrote.as_ref() != status_line || after != before {
        return Err("the edit would change more than statusLine; nothing written".to_owned());
    }
    Ok(())
}

/// The leading whitespace of the line `at` is on, when that line holds
/// nothing before `at` but whitespace. `None` means the member shares its
/// line with something else, i.e. the object is written on one line.
fn line_indent(text: &str, at: usize) -> Option<&str> {
    let line_start = text[..at].rfind('\n')? + 1;
    let indent = &text[line_start..at];
    indent.chars().all(char::is_whitespace).then_some(indent)
}

/// `{"type": "command", "command": ...}`, laid out to match its
/// surroundings: one line when `indent` is `None`, otherwise one key per
/// line at two levels of `indent`.
fn render_statusline_value(command: &str, indent: Option<&str>) -> String {
    let command = Value::String(command.to_owned()).to_string();
    match indent {
        None => format!("{{\"type\": \"command\", \"command\": {command}}}"),
        Some(indent) => format!(
            "{{\n{indent}{indent}\"type\": \"command\",\n{indent}{indent}\"command\": {command}\n{indent}}}"
        ),
    }
}

/// The `settings.json` text with `statusLine` set to run `command`, or
/// `None` when it already does. Every other byte stays as it was: an
/// existing `statusLine` value is replaced in place, a new one goes after
/// the last key, laid out like its neighbours. A `statusLine` this install
/// did not write is refused unless `force`. `before` of `None` is a
/// missing file, which becomes a new one.
pub fn set_claude_statusline(
    before: Option<&str>,
    command: &str,
    force: bool,
) -> Result<Option<String>, String> {
    let status_line = serde_json::json!({"type": "command", "command": command});
    let Some(before) = before else {
        return Ok(Some(format!(
            "{{\n  \"statusLine\": {}\n}}\n",
            render_statusline_value(command, Some("  "))
        )));
    };
    let object = settings_object(before)?;
    if let Some(existing) = object.get("statusLine") {
        if existing.get("command") == status_line.get("command")
            && existing.get("type") == status_line.get("type")
        {
            return Ok(None);
        }
        if !force && !is_multiverse_statusline(existing) {
            return Err(format!(
                "already has a different statusLine ({existing}); pass --force to replace it"
            ));
        }
    }
    let (open, close, members) = json_object_members(before)
        .ok_or_else(|| "could not be scanned for its keys".to_owned())?;
    let mut ours = members.iter().filter(|member| member.key == "statusLine");
    let (existing, duplicate) = (ours.next(), ours.next());
    if duplicate.is_some() {
        return Err("has more than one statusLine key; fix it by hand first".to_owned());
    }
    let after = if let Some(member) = existing {
        let value = render_statusline_value(command, line_indent(before, member.start));
        format!(
            "{}{value}{}",
            &before[..member.value_start],
            &before[member.value_end..]
        )
    } else if let Some(last) = members.last() {
        let indent = line_indent(before, members[0].start);
        let value = render_statusline_value(command, indent);
        let separator = indent.map_or_else(|| " ".to_owned(), |indent| format!("\n{indent}"));
        format!(
            "{},{separator}\"statusLine\": {value}{}",
            &before[..last.value_end],
            &before[last.value_end..]
        )
    } else {
        format!(
            "{}\n  \"statusLine\": {}\n{}",
            &before[..=open],
            render_statusline_value(command, Some("  ")),
            &before[close..]
        )
    };
    verify_statusline_edit(&object, &after, Some(&status_line))?;
    Ok(Some(after))
}

/// The `settings.json` text without its `statusLine` member, or `None`
/// when it has none (or the file is missing). Removes exactly that member
/// and the comma that joined it. A `statusLine` this install did not
/// write is refused unless `force`.
pub fn remove_claude_statusline(
    before: Option<&str>,
    force: bool,
) -> Result<Option<String>, String> {
    let Some(before) = before else {
        return Ok(None);
    };
    let object = settings_object(before)?;
    let Some(existing) = object.get("statusLine") else {
        return Ok(None);
    };
    if !force && !is_multiverse_statusline(existing) {
        return Err(format!(
            "has a statusLine this install did not write ({existing}); pass --force to remove it"
        ));
    }
    let (open, close, members) = json_object_members(before)
        .ok_or_else(|| "could not be scanned for its keys".to_owned())?;
    let positions: Vec<usize> = members
        .iter()
        .enumerate()
        .filter(|(_, member)| member.key == "statusLine")
        .map(|(index, _)| index)
        .collect();
    let [index] = positions[..] else {
        return Err("has more than one statusLine key; fix it by hand first".to_owned());
    };
    let after = if let Some(next) = members.get(index + 1) {
        format!(
            "{}{}",
            &before[..members[index].start],
            &before[next.start..]
        )
    } else if let Some(previous) = index.checked_sub(1).map(|at| &members[at]) {
        format!(
            "{}{}",
            &before[..previous.value_end],
            &before[members[index].value_end..]
        )
    } else {
        format!("{}{}", &before[..=open], &before[close..])
    };
    verify_statusline_edit(&object, &after, None)?;
    Ok(Some(after))
}

/// Sum every numeric field of one assistant message's `usage` block —
/// matches "sum the usage block" without hardcoding which vendor fields
/// (`input_tokens`, `output_tokens`, cache-creation/read counters, …) a
/// future Claude Code release adds or removes.
fn message_usage_tokens(usage: &Value) -> u64 {
    usage
        .as_object()
        .map(|fields| fields.values().filter_map(Value::as_u64).sum())
        .unwrap_or(0)
}

/// Sum every `assistant` message's `usage` block across one transcript's
/// JSONL lines, filtering to messages timestamped (epoch milliseconds) at
/// or after `since_epoch_ms` — callers pass "24h ago" for the behavior this
/// ports (`_claude_tokens_last_24h`). A line that fails to parse, or that
/// has no `assistant`-typed `message.usage` block, is skipped rather than
/// aborting the whole scan: one corrupt line must not blind the rest of
/// the transcript. A line with no usable `timestamp` field is kept (fail
/// open toward counting it) rather than silently excluded.
pub fn sum_assistant_tokens_since(transcript_jsonl: &str, since_epoch_ms: i64) -> u64 {
    transcript_jsonl
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|record| record.get("type").and_then(Value::as_str) == Some("assistant"))
        .filter(|record| {
            record
                .get("timestamp_ms")
                .and_then(Value::as_i64)
                .is_none_or(|ts| ts >= since_epoch_ms)
        })
        .filter_map(|record| record.get("message")?.get("usage").cloned())
        .map(|usage| message_usage_tokens(&usage))
        .sum()
}

/// Depth-first search for the first `total_token_usage` object — tolerant
/// of whatever envelope wraps it. Real evidence places this at
/// `payload.info.total_token_usage`, but this never assumes that exact
/// path. Mirrors Python's `limits._find_total_token_usage`.
fn find_total_token_usage(value: &Value) -> Option<&Value> {
    match value {
        Value::Object(fields) => {
            if let Some(found) = fields.get("total_token_usage") {
                if found.is_object() {
                    return Some(found);
                }
            }
            fields.values().find_map(find_total_token_usage)
        }
        Value::Array(items) => items.iter().find_map(find_total_token_usage),
        _ => None,
    }
}

/// One Codex session log's cumulative `(input_tokens, output_tokens)` —
/// the LAST `total_token_usage` reading the log's lines hold, read
/// newest-line-first. Mirrors Python's `limits._codex_session_tokens`:
/// a session's `total_token_usage` is already cumulative for the whole
/// session (`input_tokens` already includes `cached_input_tokens`), so the
/// newest reading already *is* the session's running total — never summed
/// a second time across lines within one file. `None` when no line in the
/// log carries a well-formed reading.
pub fn codex_session_tokens(log_jsonl: &str) -> Option<(u64, u64)> {
    for line in log_jsonl.lines().rev() {
        let line = line.trim();
        if line.is_empty() || !line.contains("total_token_usage") {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(usage) = find_total_token_usage(&parsed) else {
            continue;
        };
        let input_tokens = usage.get("input_tokens").and_then(Value::as_u64);
        let output_tokens = usage.get("output_tokens").and_then(Value::as_u64);
        if let (Some(input_tokens), Some(output_tokens)) = (input_tokens, output_tokens) {
            return Some((input_tokens, output_tokens));
        }
    }
    None
}

// --- Antigravity seat-usage file (card `20261204-b-3dbed8`) -----------
//
// Home writes `<fleet state dir>/home/.multiverse/seat-usage/antigravity.json`
// every few minutes. A missing, unreadable, malformed, or stale file is
// no gauge, never an error. The seat's headroom is the lowest `left_pct`
// across `models`, with that model's `reset_utc`. File mtime is
// `observed_at`. Stale means the reset has passed, or the file is older
// than six hours — the same rule `accounts::gauge_is_stale` uses.

/// Window label shown for an Antigravity gauge, the analogue of Claude's
/// `"weekly limit"`.
pub const ANTIGRAVITY_GAUGE_LABEL: &str = "model quota";

/// Default location of Home's Antigravity usage file, relative to the
/// fleet state dir. Override with [`ANTIGRAVITY_USAGE_PATH_ENV`].
pub const ANTIGRAVITY_USAGE_RELATIVE: &str = "home/.multiverse/seat-usage/antigravity.json";

/// Absolute-path override for [`antigravity_usage_path`]. Empty or unset
/// keeps the default under the fleet state dir.
pub const ANTIGRAVITY_USAGE_PATH_ENV: &str = "MULTIVERSE_ANTIGRAVITY_USAGE";

const ANTIGRAVITY_MAX_AGE: time::Duration = time::Duration::hours(6);

/// One fresh Antigravity usage reading.
#[derive(Debug, Clone, PartialEq)]
pub struct AntigravityUsage {
    pub percent_left: f64,
    pub resets_at: String,
    pub observed_at: String,
}

impl AntigravityUsage {
    /// The pool-keyed gauge entry `accounts`, the board, and the selector
    /// consume. Label is always [`ANTIGRAVITY_GAUGE_LABEL`].
    pub fn into_gauge_entry(self) -> mv_state::gauge::GaugeEntry {
        mv_state::gauge::GaugeEntry {
            vendor: Some("antigravity".to_owned()),
            percent_left: Some(self.percent_left),
            label: Some(ANTIGRAVITY_GAUGE_LABEL.to_owned()),
            resets_at: Some(self.resets_at),
            observed_at: Some(self.observed_at),
            ..Default::default()
        }
    }
}

/// `<state_dir>/home/.multiverse/seat-usage/antigravity.json`, or the
/// absolute path in [`ANTIGRAVITY_USAGE_PATH_ENV`] when that is set.
pub fn antigravity_usage_path(state_dir: &Path) -> PathBuf {
    match std::env::var(ANTIGRAVITY_USAGE_PATH_ENV) {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
        _ => mv_core::path::join(state_dir, ANTIGRAVITY_USAGE_RELATIVE),
    }
}

fn offset_from_mtime(mtime: std::time::SystemTime) -> Option<OffsetDateTime> {
    let secs = mtime
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs();
    OffsetDateTime::from_unix_timestamp(secs.try_into().ok()?).ok()
}

/// Parse Home's `antigravity.json` payload. `observed_at` is the file's
/// mtime. `None` on any missing or malformed field, an empty `models`
/// list, a past `reset_utc`, or an observation older than six hours.
pub fn parse_antigravity_usage(
    json: &str,
    observed_at: OffsetDateTime,
    now: OffsetDateTime,
) -> Option<AntigravityUsage> {
    let payload: Value = serde_json::from_str(json).ok()?;
    let models = payload.get("models")?.as_array()?;
    let mut best: Option<(f64, OffsetDateTime)> = None;
    for model in models {
        let Some(left) = model.get("left_pct").and_then(Value::as_f64) else {
            continue;
        };
        if !(0.0..=100.0).contains(&left) {
            continue;
        }
        let Some(raw_reset) = model.get("reset_utc").and_then(Value::as_str) else {
            continue;
        };
        let Some(reset_at) = crate::breaker::parse_stored_timestamp(raw_reset) else {
            continue;
        };
        if best.as_ref().is_none_or(|(best_left, _)| left < *best_left) {
            best = Some((left, reset_at));
        }
    }
    let (percent_left, reset_at) = best?;
    if reset_at <= now || now - observed_at >= ANTIGRAVITY_MAX_AGE {
        return None;
    }
    Some(AntigravityUsage {
        percent_left,
        resets_at: mv_core::time::format_seconds_utc(reset_at),
        observed_at: mv_core::time::format_seconds_utc(observed_at),
    })
}

/// Read [`antigravity_usage_path`] (or `path`) as a gauge. Missing,
/// unreadable, malformed, and stale files all return `None`.
pub fn read_antigravity_usage(path: &Path, now: OffsetDateTime) -> Option<AntigravityUsage> {
    let text = std::fs::read_to_string(path).ok()?;
    let observed_at = std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(offset_from_mtime)?;
    parse_antigravity_usage(&text, observed_at, now)
}

/// The Antigravity gauge for `state_dir`, or `None` when the usage file
/// is missing or stale.
pub fn antigravity_gauge(
    state_dir: &Path,
    now: OffsetDateTime,
) -> Option<mv_state::gauge::GaugeEntry> {
    read_antigravity_usage(&antigravity_usage_path(state_dir), now)
        .map(AntigravityUsage::into_gauge_entry)
}

// --- Grok seat-usage source (card `20261204-b-0fe31d`) ------------------
//
// Preferred source: `grok usage --json` (run with a short timeout; fails
// outside a running grok service today). Fallback: Home's
// `<fleet state dir>/home/.multiverse/seat-usage/grok.json` (or an explicit
// per-account `usage_file` / `MULTIVERSE_GROK_USAGE` override). Missing,
// unreadable, malformed, or stale readings return `None` from the fresh
// gauge entry points — never an error.

/// Window label shown for a Grok weekly gauge, matching `sweep.rs`'s
/// `QUOTA_WEEKLY_LABEL` (`"weekly limit"`).
pub const GROK_GAUGE_LABEL: &str = "weekly limit";

/// Default location of Home's Grok usage file, relative to the fleet state
/// dir. Overridden by `[accounts.<name>].usage_file` or
/// [`GROK_USAGE_PATH_ENV`].
pub const GROK_USAGE_RELATIVE: &str = "home/.multiverse/seat-usage/grok.json";

/// Absolute-path override for [`grok_usage_path`] when the account does not
/// set `usage_file`. Empty or unset keeps the default under the fleet state
/// dir.
pub const GROK_USAGE_PATH_ENV: &str = "MULTIVERSE_GROK_USAGE";

/// Binary override for the preferred `grok usage --json` probe. Unset or
/// empty uses the bare `grok` token in production (never invoked under tests).
pub const GROK_BIN_ENV: &str = "MULTIVERSE_GROK_BIN";

/// Card `20261207-b-5f828f`: test-only timeout override (milliseconds) for
/// [`run_grok_usage_command`] when called through the default `grok` probe.
/// Compiled only under `test` or the `test-support` feature — enabled solely
/// from `mv-cli`'s `[dev-dependencies]`, so release builds never read it and
/// keep the production 2s timeout. Unset, blank, zero, or unparseable values
/// fall back to the production 2s timeout.
#[cfg(any(test, feature = "test-support"))]
pub const GROK_USAGE_TIMEOUT_OVERRIDE_ENV: &str = "MULTIVERSE_TEST_GROK_TIMEOUT_MS";

const GROK_MAX_AGE: time::Duration = time::Duration::hours(6);
const GROK_USAGE_CMD_TIMEOUT: Duration = Duration::from_secs(2);
const GROK_USAGE_STDOUT_LIMIT: usize = 1 << 20;

/// One parsed Grok seat-usage reading (before or after staleness filtering).
#[derive(Debug, Clone, PartialEq)]
pub struct GrokUsage {
    pub percent_left: f64,
    pub label: String,
    pub plan: Option<String>,
    pub resets_at: Option<String>,
    pub observed_at: String,
}

impl GrokUsage {
    /// Whether this reading is stale by the same rule `accounts::gauge_is_stale`
    /// uses: `resets_at` has passed (`<= now`), or `observed_at` is at least
    /// six hours old (`now - observed_at >= 6h`).
    pub fn is_stale(&self, now: OffsetDateTime) -> bool {
        if self
            .resets_at
            .as_deref()
            .and_then(crate::breaker::parse_stored_timestamp)
            .is_some_and(|reset_at| reset_at <= now)
        {
            return true;
        }
        crate::breaker::parse_stored_timestamp(&self.observed_at)
            .is_some_and(|observed_at| now - observed_at >= GROK_MAX_AGE)
    }

    /// The pool-keyed gauge entry `accounts`, the board, and `sweep` consume.
    pub fn into_gauge_entry(self) -> mv_state::gauge::GaugeEntry {
        mv_state::gauge::GaugeEntry {
            vendor: Some("grok".to_owned()),
            percent_left: Some(self.percent_left),
            label: Some(self.label),
            resets_at: self.resets_at,
            observed_at: Some(self.observed_at),
            ..Default::default()
        }
    }
}

/// Resolve the Grok seat-usage file path: explicit per-account `usage_file`
/// first, then [`GROK_USAGE_PATH_ENV`] when non-blank, else
/// `<state_dir>/home/.multiverse/seat-usage/grok.json`.
pub fn grok_usage_path(state_dir: &Path, configured: Option<&Path>) -> PathBuf {
    if let Some(path) = configured {
        return path.to_path_buf();
    }
    match std::env::var(GROK_USAGE_PATH_ENV) {
        Ok(value) if !value.trim().is_empty() => PathBuf::from(value),
        _ => mv_core::path::join(state_dir, GROK_USAGE_RELATIVE),
    }
}

fn parse_grok_utc_timestamp(raw: &str) -> Option<OffsetDateTime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(parsed) = crate::breaker::parse_stored_timestamp(trimmed) {
        return Some(parsed.to_offset(time::UtcOffset::UTC));
    }
    let utc_min = time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]Z");
    if let Ok(naive) = time::PrimitiveDateTime::parse(trimmed, &utc_min) {
        return Some(naive.assume_utc());
    }
    let offset_min = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute][offset_hour sign:mandatory]:[offset_minute]"
    );
    OffsetDateTime::parse(trimmed, &offset_min)
        .ok()
        .map(|instant| instant.to_offset(time::UtcOffset::UTC))
}

fn parse_timestamp_value(value: &Value) -> Option<OffsetDateTime> {
    if let Some(text) = value.as_str() {
        return parse_grok_utc_timestamp(text);
    }
    value
        .as_i64()
        .and_then(|secs| OffsetDateTime::from_unix_timestamp(secs).ok())
}

fn grok_reset_month(name: &str) -> Option<time::Month> {
    use time::Month::*;
    Some(match name.to_ascii_lowercase().as_str() {
        "jan" | "january" => January,
        "feb" | "february" => February,
        "mar" | "march" => March,
        "apr" | "april" => April,
        "may" => May,
        "jun" | "june" => June,
        "jul" | "july" => July,
        "aug" | "august" => August,
        "sep" | "sept" | "september" => September,
        "oct" | "october" => October,
        "nov" | "november" => November,
        "dec" | "december" => December,
        _ => return None,
    })
}

fn grok_local_reset_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:resets\s*:?\s*)?([a-z]+)\s+(\d{1,2})(?:,\s*(\d{4}))?,?\s+(\d{1,2}):(\d{2})(?:\s*(AM|PM))?$",
        )
        .expect("static regex compiles")
    })
}

fn grok_weekly_plan_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)weekly\s+limit\s*\(([^)]+)\)").expect("static regex compiles")
    })
}

/// Invert a `utc -> local` mapping (`mv_core::time::local_datetime` in
/// production, or an injected timezone in tests) to convert a local wall
/// clock into UTC, handling DST offset changes across the lookup.
fn local_to_utc(
    target_local: time::PrimitiveDateTime,
    to_local: &impl Fn(OffsetDateTime) -> Option<time::PrimitiveDateTime>,
) -> Option<OffsetDateTime> {
    let guess = target_local.assume_utc();
    let local_at_guess = to_local(guess)?;
    let offset1 = local_at_guess.assume_utc() - guess;
    let utc1 = target_local.assume_utc() - offset1;
    let local_at_utc1 = to_local(utc1)?;
    if local_at_utc1 == target_local {
        return Some(utc1);
    }
    let offset2 = local_at_utc1.assume_utc() - utc1;
    Some(target_local.assume_utc() - offset2)
}

/// Parse a local-time Grok reset clock — e.g. `"December 6, 15:03"`,
/// `"Resets: Dec 6, 15:03"`, or `"Dec 6, 2026, 3:03 PM"` — and convert it to
/// UTC via `to_local`. When the year is omitted, it is inferred relative to
/// `reference_utc` (typically the reading's `observed_at`) using a ±180-day
/// wrap so year boundaries roll forward while already-passed clocks stay in
/// the past for staleness detection.
pub fn parse_grok_local_reset(
    raw: &str,
    reference_utc: OffsetDateTime,
    to_local: impl Fn(OffsetDateTime) -> Option<time::PrimitiveDateTime>,
) -> Option<OffsetDateTime> {
    let caught = grok_local_reset_re().captures(raw.trim())?;
    let month = grok_reset_month(&caught[1])?;
    let day: u8 = caught[2].parse().ok()?;
    let explicit_year: Option<i32> = caught.get(3).and_then(|m| m.as_str().parse().ok());
    let mut hour: u8 = caught[4].parse().ok()?;
    let minute: u8 = caught[5].parse().ok()?;
    if let Some(meridiem) = caught.get(6) {
        if !(1..=12).contains(&hour) {
            return None;
        }
        let is_pm = meridiem.as_str().eq_ignore_ascii_case("PM");
        hour %= 12;
        if is_pm {
            hour += 12;
        }
    } else if hour > 23 {
        return None;
    }
    let time_of_day = time::Time::from_hms(hour, minute, 0).ok()?;

    let resolve_year = |year: i32| -> Option<OffsetDateTime> {
        let date = time::Date::from_calendar_date(year, month, day).ok()?;
        local_to_utc(date.with_time(time_of_day), &to_local)
    };

    if let Some(year) = explicit_year {
        return resolve_year(year);
    }

    let ref_local = to_local(reference_utc)?;
    let base_year = ref_local.year();
    let half_year = time::Duration::days(180);
    if let Some(candidate) = resolve_year(base_year) {
        if candidate < reference_utc - half_year {
            if let Some(next) = resolve_year(base_year + 1) {
                return Some(next);
            }
        } else if candidate > reference_utc + half_year {
            if let Some(prev) = resolve_year(base_year - 1) {
                return Some(prev);
            }
        }
        return Some(candidate);
    }
    // E.g. Feb 29 when `base_year` is not a leap year: check adjacent years.
    resolve_year(base_year + 1).or_else(|| resolve_year(base_year - 1))
}

fn grok_percent_left_from_object(node: &Value) -> Option<f64> {
    for key in [
        "left_pct",
        "percent_left",
        "remaining_pct",
        "remaining_percent",
        "remaining",
    ] {
        if let Some(left) = node.get(key).and_then(Value::as_f64) {
            if (0.0..=100.0).contains(&left) {
                return Some(left);
            }
            return None;
        }
    }
    for key in ["used_pct", "used_percentage", "percent_used", "used"] {
        if let Some(used) = node.get(key).and_then(Value::as_f64) {
            if (0.0..=100.0).contains(&used) {
                return Some(100.0 - used);
            }
            return None;
        }
    }
    None
}

/// Defensively parse a Grok usage JSON payload (either Home's `grok.json` or
/// `grok usage --json`) without discarding stale readings. Returns `None`
/// only when the payload is malformed, lacks a valid 0-100 percentage, or
/// has no observation timestamp (neither in the payload nor via
/// `fallback_observed_at`).
pub fn parse_grok_usage_raw(
    json: &str,
    fallback_observed_at: Option<OffsetDateTime>,
    to_local: impl Fn(OffsetDateTime) -> Option<time::PrimitiveDateTime>,
) -> Option<GrokUsage> {
    let payload: Value = serde_json::from_str(json).ok()?;
    let (node, percent_left) = if let Some(left) = grok_percent_left_from_object(&payload) {
        (&payload, left)
    } else {
        let nested = payload
            .get("weekly")
            .or_else(|| payload.get("weekly_limit"))
            .or_else(|| payload.get("rate_limits").and_then(|r| r.get("weekly")))?;
        (nested, grok_percent_left_from_object(nested)?)
    };

    let observed_at = [
        "checked_utc",
        "observed_at",
        "updated_at",
        "fetched_at",
        "timestamp",
    ]
    .into_iter()
    .find_map(|key| {
        node.get(key)
            .or_else(|| payload.get(key))
            .and_then(parse_timestamp_value)
    })
    .or(fallback_observed_at)?;

    let resets_at = ["resets_at", "reset_at", "resets_utc", "reset_utc"]
        .into_iter()
        .find_map(|key| {
            node.get(key)
                .or_else(|| payload.get(key))
                .and_then(parse_timestamp_value)
        })
        .or_else(|| {
            ["resets_local", "resets", "reset_local", "reset"]
                .into_iter()
                .find_map(|key| {
                    node.get(key)
                        .or_else(|| payload.get(key))
                        .and_then(Value::as_str)
                        .and_then(|raw| parse_grok_local_reset(raw, observed_at, &to_local))
                })
        })
        .map(mv_core::time::format_seconds_utc);

    let raw_label = node
        .get("label")
        .or_else(|| payload.get("label"))
        .or_else(|| node.get("window"))
        .or_else(|| payload.get("window"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let plan = node
        .get("plan")
        .or_else(|| payload.get("plan"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            raw_label.and_then(|text| {
                grok_weekly_plan_re()
                    .captures(text)
                    .and_then(|caps| caps.get(1))
                    .map(|m| m.as_str().trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
        });

    let label = match raw_label {
        Some(text) if !text.to_ascii_lowercase().starts_with("weekly limit") => text.to_owned(),
        _ => GROK_GAUGE_LABEL.to_owned(),
    };

    Some(GrokUsage {
        percent_left,
        label,
        plan,
        resets_at,
        observed_at: mv_core::time::format_seconds_utc(observed_at),
    })
}

/// Parse a Grok usage JSON payload and enforce staleness (past `resets_at`,
/// or `observed_at` at least six hours before `now`).
pub fn parse_grok_usage(
    json: &str,
    fallback_observed_at: OffsetDateTime,
    now: OffsetDateTime,
    to_local: impl Fn(OffsetDateTime) -> Option<time::PrimitiveDateTime>,
) -> Option<GrokUsage> {
    let usage = parse_grok_usage_raw(json, Some(fallback_observed_at), to_local)?;
    (!usage.is_stale(now)).then_some(usage)
}

/// Run `<binary> usage --json` with a bounded timeout, killing only the
/// process group we spawned it in if it exceeds `timeout`. Returns `Some(stdout)`
/// only on exit 0 with non-empty output.
pub fn run_grok_usage_command(
    binary: &Path,
    config_dir_var: Option<&str>,
    config_dir: Option<&str>,
    timeout: Duration,
) -> Option<String> {
    let mut cmd = Command::new(binary);
    cmd.args(["usage", "--json"]);
    if let (Some(var), Some(dir)) = (config_dir_var, config_dir) {
        if !var.trim().is_empty() && !dir.trim().is_empty() {
            cmd.env(var, dir);
        }
    }
    let streams = ChildStreams {
        stdout: ChildStream::Piped,
        ..ChildStreams::NULL
    };
    let spawned = GroupChild::spawn(&mut cmd, streams);
    #[cfg(test)]
    if let Err(error) = &spawned {
        eprintln!("grok usage spawn failed for {}: {error}", binary.display());
    }
    let limits = Limits {
        stdout: Capture::First(GROK_USAGE_STDOUT_LIMIT),
        ..Limits::within(timeout)
    };
    let output = spawned.ok()?.finish(None, limits).ok()?.finished()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    (!stdout.trim().is_empty()).then_some(stdout)
}

#[cfg(any(test, feature = "test-support"))]
fn grok_usage_timeout_from_env(value: Option<&std::ffi::OsStr>) -> Duration {
    value
        .and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(GROK_USAGE_CMD_TIMEOUT)
}

fn grok_usage_cmd_timeout() -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    {
        grok_usage_timeout_from_env(std::env::var_os(GROK_USAGE_TIMEOUT_OVERRIDE_ENV).as_deref())
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        GROK_USAGE_CMD_TIMEOUT
    }
}

fn default_grok_command_output(
    config_dir_var: Option<&str>,
    config_dir: Option<&str>,
) -> Option<String> {
    let explicit_bin = std::env::var(GROK_BIN_ENV)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let forbid_ambient =
        cfg!(test) || std::env::var("MV_TEST_FORBID_REAL_HERDR").is_ok_and(|value| value == "1");
    let binary = match explicit_bin {
        Some(path) => path,
        None if forbid_ambient => return None,
        None => "grok".to_owned(),
    };
    #[cfg(windows)]
    let binary = match vendor_program(&binary, std::env::var_os("PATH").as_deref()) {
        Ok(program) => program,
        Err(error) => {
            eprintln!("warning: grok usage was not read: {error}");
            return None;
        }
    };
    run_grok_usage_command(
        Path::new(&binary),
        config_dir_var,
        config_dir,
        grok_usage_cmd_timeout(),
    )
}

/// Read Grok seat usage from an injected preferred command (`grok usage
/// --json`), falling back to the seat-usage file at `path` when the command
/// returns `None` or unparseable output. Returns the parsed reading even if
/// stale so callers such as `accounts usage --json` can report `stale: true`.
pub fn read_grok_usage_raw_with(
    command_output: impl FnOnce() -> Option<String>,
    path: &Path,
    now: OffsetDateTime,
    to_local: impl Fn(OffsetDateTime) -> Option<time::PrimitiveDateTime>,
) -> Option<GrokUsage> {
    if let Some(stdout) = command_output() {
        if let Some(usage) = parse_grok_usage_raw(&stdout, Some(now), &to_local) {
            return Some(usage);
        }
    }
    let text = std::fs::read_to_string(path).ok()?;
    let mtime = std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(offset_from_mtime);
    parse_grok_usage_raw(&text, mtime, to_local)
}

/// Read Grok seat usage (preferred `grok usage --json` with fallback to
/// [`grok_usage_path`]) without discarding stale readings. Never spawns an
/// ambient `grok` binary during tests.
pub fn read_grok_usage_raw(
    state_dir: &Path,
    configured_path: Option<&Path>,
    config_dir_var: Option<&str>,
    config_dir: Option<&str>,
    now: OffsetDateTime,
) -> Option<GrokUsage> {
    let path = grok_usage_path(state_dir, configured_path);
    read_grok_usage_raw_with(
        || default_grok_command_output(config_dir_var, config_dir),
        &path,
        now,
        mv_core::time::local_datetime,
    )
}

/// The fresh Grok gauge for `state_dir` (and optional per-account
/// `usage_file`), or `None` when no source is available or the reading is
/// stale.
pub fn grok_gauge(
    state_dir: &Path,
    configured_path: Option<&Path>,
    config_dir_var: Option<&str>,
    config_dir: Option<&str>,
    now: OffsetDateTime,
) -> Option<mv_state::gauge::GaugeEntry> {
    let usage = read_grok_usage_raw(state_dir, configured_path, config_dir_var, config_dir, now)?;
    (!usage.is_stale(now)).then(|| usage.into_gauge_entry())
}

// Unix only: it asks `ps`.
#[cfg(all(test, unix))]
#[path = "../../../tests/support/process_inspection.rs"]
mod process_inspection;

// Unix only: the scripts are POSIX shell.
#[cfg(all(test, unix))]
#[path = "test_scripts.rs"]
pub(crate) mod test_scripts;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use test_scripts::write_script;

    fn capacity_map() -> mv_config::load::UsageMap {
        use mv_config::load::{UsageAggregate, UsageMap, UsageScale};
        UsageMap {
            pct_used: Some("/five_hour/used".into()),
            pct_left: None,
            scale: UsageScale::Unit,
            resets_at: Some("/five_hour/reset".into()),
            window: Some("/five_hour/minutes".into()),
            rows: Some("/accounts".into()),
            aggregate: UsageAggregate::Max,
        }
    }

    fn capacity_fixture() -> Value {
        json!({
            "summary": {"left": 33},
            "accounts": [
                {"five_hour": {"used": 0.2, "reset": "2026-12-07T00:00:00Z", "minutes": 300}, "weekly": {"used": 0.8}},
                {"five_hour": {"used": 0.75, "reset": 1796605200, "minutes": 300}, "weekly": {"used": 0.1}}
            ],
            "authorization": "credential-canary"
        })
    }

    /// An absolute path, as the configuration demands one.
    const LEGACY_USAGE_FILE: &str = if cfg!(windows) {
        r"C:\legacy.json"
    } else {
        "/legacy.json"
    };

    fn capacity_account() -> mv_config::load::Account {
        let config = mv_config::load::load_config_str(
            &format!(
                r#"
[accounts.sample]
kind = "local"
config_dir_var = "LOCAL_HOME"
config_dir = "<<PLACEHOLDER: config directory>>"
vendor = "local"
usage_file = '{LEGACY_USAGE_FILE}'
"#
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        config.accounts["sample"].clone()
    }

    fn capacity_provider(path: &Path) -> mv_config::load::UsageProvider {
        mv_config::load::UsageProvider {
            kind: mv_config::load::UsageKind::File,
            path: Some(path.to_str().unwrap().into()),
            argv: vec![],
            url: None,
            auth_env: None,
            auth_file: None,
            timeout_ms: 2000,
            min_interval_s: 300,
            map: capacity_map(),
        }
    }

    #[test]
    fn usage_provider_normalizes_summary_rows_units_and_metadata() {
        use mv_config::load::{UsageAggregate, UsageScale};
        let now = time::macros::datetime!(2026-12-06 00:00 UTC);
        let payload = capacity_fixture();
        let mut map = capacity_map();
        let max = normalize_usage_provider(&payload, &map, "local", now).unwrap();
        assert_eq!(max.percent_left, Some(25.0));
        assert_eq!(max.window_minutes, Some(300));
        assert_eq!(
            max.resets_at,
            Some(mv_core::time::format_seconds_utc(
                OffsetDateTime::from_unix_timestamp(1796605200).unwrap()
            ))
        );
        assert_eq!(
            max.observed_at.as_deref(),
            Some("2026-12-06T00:00:00+00:00")
        );
        map.aggregate = UsageAggregate::Min;
        let min = normalize_usage_provider(&payload, &map, "local", now).unwrap();
        assert_eq!(min.percent_left, Some(80.0));
        assert_eq!(min.resets_at.as_deref(), Some("2026-12-07T00:00:00+00:00"));
        map.pct_used = Some("/weekly/used".into());
        map.resets_at = None;
        map.window = None;
        assert_eq!(
            normalize_usage_provider(&payload, &map, "local", now)
                .unwrap()
                .percent_left,
            Some(90.0)
        );
        map.rows = None;
        map.pct_used = None;
        map.pct_left = Some("/summary/left".into());
        map.scale = UsageScale::Percent;
        assert_eq!(
            normalize_usage_provider(&payload, &map, "local", now)
                .unwrap()
                .percent_left,
            Some(33.0)
        );
        map.pct_left = Some("/a~1b/~0left".into());
        assert_eq!(
            normalize_usage_provider(&json!({"a/b": {"~left": 42}}), &map, "local", now)
                .unwrap()
                .percent_left,
            Some(42.0)
        );
        map.rows = Some("/accounts".into());
        map.pct_left = Some("/left".into());
        let rows = json!({"accounts": [{"left": 20}, {"left": 80}]});
        assert_eq!(
            normalize_usage_provider(&rows, &map, "local", now)
                .unwrap()
                .percent_left,
            Some(20.0)
        );
        map.aggregate = UsageAggregate::Max;
        assert_eq!(
            normalize_usage_provider(&rows, &map, "local", now)
                .unwrap()
                .percent_left,
            Some(80.0)
        );
    }

    #[test]
    fn usage_provider_rejects_bad_rows_ranges_and_metadata() {
        let now = time::macros::datetime!(2026-12-06 00:00 UTC);
        let map = capacity_map();
        for payload in [json!({}), json!({"accounts": []}), json!({"accounts": {}})] {
            assert_eq!(
                normalize_usage_provider(&payload, &map, "local", now),
                Err(UsageProviderError::Parse)
            );
        }
        for bad in [
            json!(null),
            json!(true),
            json!("0.2"),
            json!(-0.1),
            json!(1.1),
        ] {
            let mut payload = capacity_fixture();
            payload["accounts"][0]["five_hour"]["used"] = bad;
            assert_eq!(
                normalize_usage_provider(&payload, &map, "local", now),
                Err(UsageProviderError::Parse)
            );
        }
        for (field, bad) in [
            ("reset", json!("credential-canary")),
            ("reset", json!(true)),
            ("minutes", json!(0)),
            ("minutes", json!(2.5)),
            ("minutes", json!(u64::MAX)),
        ] {
            let mut payload = capacity_fixture();
            payload["accounts"][0]["five_hour"][field] = bad;
            assert_eq!(
                normalize_usage_provider(&payload, &map, "local", now),
                Err(UsageProviderError::Parse)
            );
        }
    }

    #[test]
    fn usage_provider_file_persists_throttles_and_keeps_failure_observation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capacity.json");
        std::fs::write(&path, capacity_fixture().to_string()).unwrap();
        let mut account = capacity_account();
        account.usage = Some(capacity_provider(&path));
        let now = time::macros::datetime!(2026-12-06 00:00 UTC);
        assert_eq!(
            refresh_usage_provider(&account, dir.path(), now).unwrap(),
            UsageRefresh::Updated
        );
        let gauge = mv_state::gauge::load(dir.path())[&account.pool].clone();
        assert_eq!(gauge.percent_left, Some(25.0));
        assert_eq!(gauge.extra["source"], "provider:file");
        std::fs::write(&path, "credential-canary: invalid JSON").unwrap();
        assert_eq!(
            refresh_usage_provider(&account, dir.path(), now + time::Duration::seconds(299))
                .unwrap(),
            UsageRefresh::Throttled
        );
        assert_eq!(
            refresh_usage_provider(&account, dir.path(), now + time::Duration::seconds(300))
                .unwrap(),
            UsageRefresh::Failed(UsageProviderError::Parse)
        );
        let failed = mv_state::gauge::load(dir.path())[&account.pool].clone();
        assert_eq!(failed.observed_at, gauge.observed_at);
        assert_eq!(failed.percent_left, gauge.percent_left);
        assert_eq!(failed.resets_at, gauge.resets_at);
        assert_eq!(failed.extra["last_error"], "parse");
        assert_eq!(
            refresh_usage_provider(&account, dir.path(), now + time::Duration::seconds(301))
                .unwrap(),
            UsageRefresh::Throttled
        );
        let stored = std::fs::read_to_string(mv_state::gauge::store_path(dir.path())).unwrap();
        assert!(!stored.contains("credential-canary"));
        assert!(!stored.contains("authorization"));
        std::fs::write(&path, capacity_fixture().to_string()).unwrap();
        assert_eq!(
            refresh_usage_provider(&account, dir.path(), now + time::Duration::seconds(600))
                .unwrap(),
            UsageRefresh::Updated
        );
        let recovered = mv_state::gauge::load(dir.path())[&account.pool].clone();
        assert!(!recovered.extra.contains_key("last_error"));
        assert_ne!(recovered.observed_at, gauge.observed_at);
    }

    #[cfg(unix)]
    fn capacity_script(dir: &Path, body: &str) -> PathBuf {
        let script = dir.join("fake-capacity");
        write_script(&script, format!("#!/bin/sh\n{body}\n"), 0o700);
        script
    }

    // Unix only: the provider is a shell script; `windows` has the start there.
    #[cfg(unix)]
    #[test]
    fn usage_provider_command_drains_output_and_passes_literal_argv() {
        let dir = tempfile::tempdir().unwrap();
        let script = capacity_script(dir.path(), "exec cat \"$1\"");
        let path = dir.path().join("capacity.json");
        let mut payload = capacity_fixture();
        payload["padding"] = Value::from("x".repeat(200_000));
        std::fs::write(&path, payload.to_string()).unwrap();
        let mut provider = capacity_provider(&path);
        provider.kind = mv_config::load::UsageKind::Command;
        provider.path = None;
        provider.argv = vec![
            script.to_str().unwrap().into(),
            path.to_str().unwrap().into(),
        ];
        let fetched = fetch_usage_provider(&provider).unwrap();
        assert_eq!(fetched, payload);
        let mut account = capacity_account();
        account.usage = Some(provider.clone());
        assert_eq!(
            refresh_usage_provider(
                &account,
                dir.path(),
                time::macros::datetime!(2026-12-06 00:00 UTC)
            )
            .unwrap(),
            UsageRefresh::Updated
        );
        assert_eq!(
            mv_state::gauge::load(dir.path())[&account.pool].extra["source"],
            "provider:command"
        );
        provider.argv.push("literal; $(text)".into());
        // Constructed Command argv is exactly the configured array. Auth
        // references (even supplied programmatically) are never resolved.
        provider.auth_env = Some("CAPACITY_TOKEN".into());
        let token = dir.path().join("token");
        std::fs::write(&token, "credential-canary").unwrap();
        provider.auth_file = Some(token.to_str().unwrap().into());
        let command = usage_provider_command(&provider).unwrap();
        assert_eq!(command.get_program(), script.as_os_str());
        assert_eq!(command.get_args().last().unwrap(), "literal; $(text)");
        assert!(!format!("{command:?}").contains("credential-canary"));
        assert_eq!(command.get_envs().count(), 0);
        payload["padding"] = Value::from("x".repeat(PROVIDER_OUTPUT_LIMIT as usize));
        std::fs::write(&path, payload.to_string()).unwrap();
        assert_eq!(
            fetch_usage_provider(&provider),
            Err(UsageProviderError::Parse)
        );
    }

    // Unix only: the provider is a shell script.
    #[cfg(unix)]
    #[test]
    fn usage_provider_timeout_keeps_old_value_and_observed_at() {
        let dir = tempfile::tempdir().unwrap();
        // Card `20261212-b-dd1ba7`: the child would run 5s on its own, so
        // the 4s bound below still proves the 50ms timeout killed it, with
        // room for a loaded host.
        let script = capacity_script(dir.path(), "exec sleep 5");
        let mut account = capacity_account();
        let mut provider = capacity_provider(&script);
        provider.kind = mv_config::load::UsageKind::Command;
        provider.path = None;
        provider.argv = vec![script.to_str().unwrap().into()];
        provider.timeout_ms = 50;
        account.usage = Some(provider);
        let now = time::macros::datetime!(2026-12-06 00:00 UTC);
        let old = mv_state::gauge::GaugeEntry {
            percent_left: Some(61.0),
            percent_left_secondary: Some(12.0),
            observed_at: Some(mv_core::time::format_seconds_utc(
                now - time::Duration::hours(1),
            )),
            ..Default::default()
        };
        mv_state::gauge::save(
            dir.path(),
            &std::collections::BTreeMap::from([(account.pool.clone(), old.clone())]),
        )
        .unwrap();
        let started = Instant::now();
        assert_eq!(
            refresh_usage_provider(&account, dir.path(), now).unwrap(),
            UsageRefresh::Failed(UsageProviderError::Timeout)
        );
        assert!(started.elapsed() < Duration::from_secs(4));
        let stored = mv_state::gauge::load(dir.path())[&account.pool].clone();
        assert_eq!(stored.observed_at, old.observed_at);
        assert_eq!(stored.percent_left, old.percent_left);
        assert_eq!(stored.percent_left_secondary, old.percent_left_secondary);
        assert_eq!(stored.extra["last_error"], "timeout");
    }

    fn http_capacity_provider(dir: &Path) -> mv_config::load::UsageProvider {
        let mut provider = capacity_provider(&dir.join("unused"));
        provider.kind = mv_config::load::UsageKind::HttpJson;
        provider.path = None;
        provider.url = Some("https://example.invalid/capacity".into());
        provider
    }

    #[cfg(unix)]
    fn fake_capacity_curl(dir: &Path, body: &str) -> PathBuf {
        let script = capacity_script(
            dir,
            &format!(
                r#"cd "$(dirname "$0")" || exit 1
printf '%s\n' "$@" > argv
cat > stdin
cat stdin >&2
{body}"#
            ),
        );
        std::fs::write(dir.join("response"), capacity_fixture().to_string()).unwrap();
        std::fs::write(dir.join("status"), "200").unwrap();
        script
    }

    #[cfg(unix)]
    const HTTP_RESPONSE: &str = r#"cat response; printf '\n%s' "$(cat status)""#;

    #[cfg(unix)]
    fn refresh_http_capacity(
        account: &mv_config::load::Account,
        dir: &Path,
        now: OffsetDateTime,
        curl: &Path,
    ) -> UsageRefresh {
        refresh_usage_provider_with(account, dir, now, |provider| {
            fetch_usage_provider_with_curl(provider, Some(curl))
        })
        .unwrap()
    }

    /// Card 20261230-b-2b025d. Fails if the refresh, `check` and `doctor` could
    /// mean another `curl` than the first one in `PATH`, or if a refresh without
    /// one looks elsewhere.
    #[test]
    fn curl_is_the_first_program_of_that_name_in_path() {
        let dir = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) { "curl.exe" } else { "curl" };
        let folders = ["none", "folder", "first", "second"].map(|name| dir.path().join(name));
        for folder in &folders {
            std::fs::create_dir(folder).unwrap();
        }
        std::fs::create_dir(folders[1].join(name)).unwrap();
        for folder in &folders[2..] {
            // Any program will do.
            std::fs::copy(std::env::current_exe().unwrap(), folder.join(name)).unwrap();
        }
        let path = std::env::join_paths(&folders).unwrap();
        assert_eq!(curl_program(Some(&path)), Some(folders[2].join(name)));
        let path = std::env::join_paths(&folders[..2]).unwrap();
        assert_eq!(curl_program(Some(&path)), None);
        assert_eq!(curl_program(None), None);

        let provider = http_capacity_provider(dir.path());
        assert_eq!(
            fetch_usage_provider_with_curl(&provider, None),
            Err(UsageProviderError::Spawn)
        );
    }

    /// Card 20261225-b-9d4944: a loopback token never goes through a proxy.
    #[test]
    fn usage_provider_http_bypasses_proxies_only_for_plain_http_loopback() {
        let mut provider = http_capacity_provider(Path::new("/unused"));
        for (url, bypass) in [
            ("http://127.0.0.1/capacity", true),
            ("http://127.0.0.2/capacity", true),
            ("http://127.255.255.254:8080?q=1", true),
            ("http://[::1]/capacity", true),
            ("http://[::1]:8080/capacity", true),
            ("http://localhost", true),
            ("http://LOCALHOST:8080/capacity", true),
            ("https://example.invalid/capacity", false),
            ("https://127.0.0.1/capacity", false),
            ("https://[::1]:8443/capacity", false),
            ("https://localhost/capacity", false),
            ("http://example.invalid/capacity", false),
            ("http://192.0.2.1/capacity", false),
            ("http://[2001:db8::1]:8080/capacity", false),
            ("http://localhost.example.invalid/", false),
            ("http://127.0.0.1.example.invalid/", false),
            ("http://example.invalid/?next=http://127.0.0.1/", false),
        ] {
            provider.url = Some(url.into());
            let command = usage_provider_http_command(&provider, Path::new("curl")).unwrap();
            let argv: Vec<&str> = command
                .get_args()
                .map(|arg| arg.to_str().unwrap())
                .collect();
            assert_eq!(argv[0], "-q", "{url}");
            assert!(argv.windows(2).any(|pair| pair == ["--url", url]), "{url}");
            assert_eq!(
                argv.windows(2).any(|pair| pair == ["--noproxy", "*"]),
                bypass,
                "{url}: {argv:?}"
            );
            assert_eq!(argv.contains(&"--noproxy"), bypass, "{url}: {argv:?}");
        }
    }

    /// Run the auth tests in a separate process so env auth and temporary
    /// HOME/config/state do not race other unit tests or touch ambient state.
    // Unix only: file modes, and curl is a shell script.
    #[cfg(unix)]
    #[test]
    fn usage_provider_http_secrets_stay_on_stdin() {
        const CHILD: &str = "MV_HTTP_AUTH_TEST_CHILD";
        const TOKEN_ENV: &str = "MV_HTTP_AUTH_TEST_TOKEN";
        const TOKEN: &str = "http-credential-canary";
        if std::env::var_os(CHILD).is_none() {
            let dir = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "usage::tests::usage_provider_http_secrets_stay_on_stdin",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(TOKEN_ENV, TOKEN)
                .env("HOME", dir.path())
                .env("HERDR_PLUGIN_CONFIG_DIR", dir.path().join("config"))
                .env("HERDR_PLUGIN_STATE_DIR", dir.path().join("state"))
                .env_remove("HERDR_PANE_ID")
                .env_remove("HERDR_SOCKET_PATH")
                .output()
                .unwrap();
            assert!(!String::from_utf8_lossy(&output.stdout).contains(TOKEN));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(TOKEN));
            assert!(
                output.status.success(),
                "isolated auth assertions failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        for file_auth in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let curl = fake_capacity_curl(dir.path(), HTTP_RESPONSE);
            let mut provider = http_capacity_provider(dir.path());
            let token_file = dir.path().join("token");
            std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
            std::fs::set_permissions(&token_file, std::fs::Permissions::from_mode(0o600)).unwrap();
            if file_auth {
                provider.auth_file = Some(token_file.to_str().unwrap().into());
            } else {
                provider.auth_env = Some(TOKEN_ENV.into());
            }
            let command = usage_provider_http_command(&provider, &curl).unwrap();
            assert!(
                !format!("{command:?}").contains(TOKEN),
                "credential on constructed argv"
            );
            let mut payload = capacity_fixture();
            payload["secret"] = json!(TOKEN);
            std::fs::write(dir.path().join("response"), payload.to_string()).unwrap();
            let mut account = capacity_account();
            account.usage = Some(provider);
            let now = time::macros::datetime!(2026-12-06 00:00 UTC);
            assert_eq!(
                refresh_http_capacity(&account, dir.path(), now, &curl),
                UsageRefresh::Updated
            );
            let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
            assert!(!argv.contains(TOKEN), "credential on recorded argv");
            assert!(argv.starts_with("-q\n"));
            assert!(argv.contains("--header\n@-\n"));
            assert_eq!(
                std::fs::read_to_string(dir.path().join("stdin")).unwrap(),
                format!("Authorization: Bearer {TOKEN}\n")
            );
            let old = mv_state::gauge::load(dir.path())[&account.pool].clone();
            assert_eq!(old.percent_left, Some(25.0));
            assert_eq!(old.window_minutes, Some(300));
            assert_eq!(old.resets_at.as_deref(), Some("2026-12-07T01:00:00+00:00"));
            assert_eq!(old.extra["source"], "provider:http-json");
            // A throttle must not even start curl or re-open auth references.
            std::fs::remove_file(dir.path().join("argv")).unwrap();
            assert_eq!(
                refresh_http_capacity(
                    &account,
                    dir.path(),
                    now + time::Duration::seconds(299),
                    &curl
                ),
                UsageRefresh::Throttled
            );
            assert!(!dir.path().join("argv").exists());
            for (index, status) in ["301", "401", "500"].iter().enumerate() {
                std::fs::write(dir.path().join("status"), status).unwrap();
                let outcome = refresh_http_capacity(
                    &account,
                    dir.path(),
                    now + time::Duration::seconds(300 * (index as i64 + 1)),
                    &curl,
                );
                assert_eq!(
                    outcome,
                    UsageRefresh::Failed(UsageProviderError::HttpStatus)
                );
                assert!(!format!("{outcome:?} {}", UsageProviderError::HttpStatus).contains(TOKEN));
                let stored = mv_state::gauge::load(dir.path())[&account.pool].clone();
                assert_eq!(stored.percent_left, old.percent_left);
                assert_eq!(stored.observed_at, old.observed_at);
                assert_eq!(stored.extra["last_error"], "http_status");
            }
            let state = std::fs::read_to_string(mv_state::gauge::store_path(dir.path())).unwrap();
            for secret in [
                TOKEN,
                "credential-canary",
                TOKEN_ENV,
                "https://example.invalid",
                token_file.to_str().unwrap(),
            ] {
                assert!(!state.contains(secret), "sensitive data in gauge state");
            }
        }
    }

    // Unix only: file modes, and curl is a shell script.
    #[cfg(unix)]
    #[test]
    fn usage_provider_http_auth_revalidates_file_and_rejects_bad_headers() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let curl = fake_capacity_curl(dir.path(), HTTP_RESPONSE);
        let token = dir.path().join("token");
        let mut provider = http_capacity_provider(dir.path());
        provider.auth_file = Some(token.to_str().unwrap().into());
        let now = time::macros::datetime!(2026-12-06 00:00 UTC);
        for (mode, contents) in [
            (0o644, "token"),
            (0o640, "token"),
            (0o604, "token"),
            (0o600, ""),
            (0o600, "token\nX-Header: injected"),
            (0o600, "bad token"),
        ] {
            std::fs::write(&token, "initial-token").unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
            // Load while secure, then change permissions/content before fetch.
            let config = format!(
                r#"
[accounts.sample]
kind = "local"
config_dir_var = "LOCAL_HOME"
config_dir = "<<PLACEHOLDER: config directory>>"
vendor = "local"
[accounts.sample.usage]
kind = "http-json"
url = "https://example.invalid/capacity"
auth_file = {path:?}
min_interval_s = 0
[accounts.sample.usage.map]
pct_left = "/left"
scale = "percent"
"#,
                path = token.to_str().unwrap()
            );
            let account = mv_config::load::load_config_str(&config, Path::new("config.toml"))
                .unwrap()
                .accounts["sample"]
                .clone();
            std::fs::write(&token, contents).unwrap();
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                refresh_http_capacity(&account, dir.path(), now, &curl),
                UsageRefresh::Failed(UsageProviderError::AuthMissing)
            );
            assert!(!dir.path().join("argv").exists());
        }
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&token, "x".repeat(PROVIDER_AUTH_LIMIT as usize + 1)).unwrap();
        assert_eq!(
            usage_provider_auth(&provider),
            Err(UsageProviderError::AuthMissing)
        );
        std::fs::remove_file(&token).unwrap();
        assert_eq!(
            usage_provider_auth(&provider),
            Err(UsageProviderError::AuthMissing)
        );
        std::fs::create_dir(&token).unwrap();
        assert_eq!(
            usage_provider_auth(&provider),
            Err(UsageProviderError::AuthMissing)
        );
        provider.auth_file = None;
        provider.auth_env = Some("INVALID=ENVIRONMENT=NAME".into());
        assert_eq!(
            usage_provider_auth(&provider),
            Err(UsageProviderError::AuthMissing)
        );
        assert!(
            !std::fs::read_to_string(mv_state::gauge::store_path(dir.path()))
                .unwrap()
                .contains("initial-token")
        );
    }

    // Unix only: it is about `ps`.
    #[cfg(unix)]
    #[test]
    fn process_inspection_skip_prints_reason_when_unavailable() {
        let mut skip_line = Vec::new();
        assert!(process_inspection::skip_if_unavailable_into(
            false,
            &mut skip_line
        ));
        assert_eq!(
            std::str::from_utf8(&skip_line).unwrap(),
            "skipping: process inspection unavailable\n"
        );
        skip_line.clear();
        assert!(!process_inspection::skip_if_unavailable_into(
            true,
            &mut skip_line
        ));
        assert!(skip_line.is_empty());
        assert_eq!(
            process_inspection::skip_reason(false),
            Some(process_inspection::SKIP_REASON)
        );
        assert_eq!(process_inspection::skip_reason(true), None);
    }

    // Unix only: it asks `ps`, and curl is a shell script.
    #[cfg(unix)]
    #[test]
    fn usage_provider_http_timeout_kills_child_and_preserves_observation() {
        if process_inspection::skip_if_unavailable() {
            return;
        }
        // Each attempt owns fresh state so provider throttling cannot skip
        // a retry. All budgets remain shorter than the child's ten-second sleep.
        for timeout_ms in [1000, 2000, 4000, 8000] {
            let dir = tempfile::tempdir().unwrap();
            let curl = fake_capacity_curl(dir.path(), "echo $$ > pid; exec sleep 10");
            let mut provider = http_capacity_provider(dir.path());
            provider.timeout_ms = timeout_ms;
            let mut account = capacity_account();
            account.usage = Some(provider);
            let now = time::macros::datetime!(2026-12-06 00:00 UTC);
            let old = mv_state::gauge::GaugeEntry {
                percent_left: Some(61.0),
                percent_left_secondary: Some(12.0),
                observed_at: Some(mv_core::time::format_seconds_utc(
                    now - time::Duration::hours(1),
                )),
                ..Default::default()
            };
            mv_state::gauge::save(
                dir.path(),
                &std::collections::BTreeMap::from([(account.pool.clone(), old.clone())]),
            )
            .unwrap();
            let started = Instant::now();
            assert_eq!(
                refresh_http_capacity(&account, dir.path(), now, &curl),
                UsageRefresh::Failed(UsageProviderError::Timeout)
            );
            let elapsed = started.elapsed();
            // A killed child that never ran cannot prove the kill path. Retry
            // only that unmet precondition, with a doubled scheduling budget.
            let Some(pid) = std::fs::read_to_string(dir.path().join("pid"))
                .ok()
                .and_then(|pid| pid.trim().parse::<u32>().ok())
            else {
                continue;
            };
            assert!(elapsed < Duration::from_secs(9), "timeout took {elapsed:?}");
            let output = Command::new("ps")
                .args(["-p", &pid.to_string()])
                .output()
                .unwrap();
            assert!(
                !output.status.success(),
                "timed-out curl still running: stdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let stored = mv_state::gauge::load(dir.path())[&account.pool].clone();
            assert_eq!(stored.percent_left, old.percent_left);
            assert_eq!(stored.percent_left_secondary, old.percent_left_secondary);
            assert_eq!(stored.observed_at, old.observed_at);
            assert_eq!(stored.extra["last_error"], "timeout");
            assert_eq!(
                refresh_http_capacity(
                    &account,
                    dir.path(),
                    now + time::Duration::seconds(1),
                    &curl
                ),
                UsageRefresh::Throttled
            );
            return;
        }
        panic!("fake curl never recorded its pid, even with an eight-second budget");
    }

    // Unix only: curl is a shell script.
    #[cfg(unix)]
    #[test]
    fn usage_provider_http_caps_output_and_handles_transport_and_parse_failures() {
        let dir = tempfile::tempdir().unwrap();
        let provider = http_capacity_provider(dir.path());
        let curl = fake_capacity_curl(dir.path(), HTTP_RESPONSE);
        for response in [
            "garbage".to_owned(),
            "x".repeat(PROVIDER_OUTPUT_LIMIT as usize + 1),
        ] {
            std::fs::write(dir.path().join("response"), response).unwrap();
            assert_eq!(
                fetch_usage_provider_with_curl(&provider, Some(&curl)),
                Err(UsageProviderError::Parse)
            );
        }
        for (body, expected) in [
            ("exit 28", UsageProviderError::Timeout),
            ("exit 63", UsageProviderError::Parse),
            ("exit 7", UsageProviderError::Spawn),
            ("echo '{}'", UsageProviderError::Parse),
        ] {
            let curl = fake_capacity_curl(dir.path(), body);
            assert_eq!(
                fetch_usage_provider_with_curl(&provider, Some(&curl)),
                Err(expected)
            );
        }
        assert_eq!(
            fetch_usage_provider_with_curl(&provider, Some(&dir.path().join("missing-curl"))),
            Err(UsageProviderError::Spawn)
        );
    }

    #[cfg(windows)]
    mod windows {
        use super::*;

        fn command_provider(argv: &[&str]) -> mv_config::load::UsageProvider {
            let mut provider = capacity_provider(Path::new("unused"));
            provider.kind = mv_config::load::UsageKind::Command;
            provider.path = None;
            provider.argv = argv.iter().map(|word| (*word).to_owned()).collect();
            provider.timeout_ms = 60_000;
            provider
        }

        #[test]
        fn a_provider_program_is_bounded_in_output_and_time() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("capacity.json");
            let mut payload = capacity_fixture();
            payload["padding"] = Value::from("x".repeat(200_000));
            std::fs::write(&path, payload.to_string()).unwrap();
            let shown = command_provider(&["cmd.exe", "/d", "/c", "type", path.to_str().unwrap()]);
            assert_eq!(fetch_usage_provider(&shown), Ok(payload.clone()));

            payload["padding"] = Value::from("x".repeat(PROVIDER_OUTPUT_LIMIT as usize));
            std::fs::write(&path, payload.to_string()).unwrap();
            assert_eq!(fetch_usage_provider(&shown), Err(UsageProviderError::Parse));

            let failing = command_provider(&["cmd.exe", "/d", "/c", "exit", "7"]);
            assert_eq!(
                fetch_usage_provider(&failing),
                Err(UsageProviderError::Spawn)
            );

            let mut slow = command_provider(&["ping.exe", "-n", "60", "127.0.0.1"]);
            slow.timeout_ms = 500;
            assert_eq!(
                fetch_usage_provider(&slow),
                Err(UsageProviderError::Timeout)
            );
        }

        /// Fails if a provider that npm installed looks like one that is
        /// missing.
        #[test]
        fn a_cmd_file_has_an_error_of_its_own() {
            let dir = tempfile::tempdir().unwrap();
            let shim = dir.path().join("capacity.CMD");
            std::fs::write(&shim, "").unwrap();
            let error =
                fetch_usage_provider(&command_provider(&[shim.to_str().unwrap()])).unwrap_err();
            assert_eq!(error, UsageProviderError::CmdFile);
            let mut entry = mv_state::gauge::GaugeEntry::default();
            entry
                .extra
                .insert("last_error".into(), Value::from(error.kind()));
            assert_eq!(usage_provider_last_error(&entry), Some(error.kind()));
        }

        #[test]
        fn a_vendor_program_is_found_as_an_exe_or_refused_as_a_cmd_file() {
            let dir = tempfile::tempdir().unwrap();
            let folder = |name: &str, files: &[&str]| {
                let folder = dir.path().join(name);
                std::fs::create_dir(&folder).unwrap();
                for file in files {
                    std::fs::write(folder.join(file), "").unwrap();
                }
                folder
            };
            let empty = folder("empty", &[]);
            let npm = folder("npm", &["grok", "grok.cmd", "grok.ps1"]);
            let native = folder("native", &["grok.cmd", "grok.exe"]);
            let search = |folders: &[&Path]| {
                let path = std::env::join_paths(folders).unwrap();
                vendor_program("grok", Some(path.as_os_str()))
            };
            assert_eq!(
                search(&[&empty, &native, &npm]).unwrap(),
                native.join("grok.exe")
            );
            // The first match counts, as it does for the user.
            let refused = search(&[&empty, &npm, &native]).unwrap_err();
            assert_eq!(refused.kind(), std::io::ErrorKind::Unsupported);
            let shim = npm.join("grok.cmd").display().to_string();
            for part in [".cmd", "not supported on Windows yet", shim.as_str()] {
                assert!(refused.to_string().contains(part), "{refused}");
            }
            for missing in [search(&[&empty]), search(&[Path::new("native")])] {
                assert_eq!(missing.unwrap_err().kind(), std::io::ErrorKind::NotFound);
            }
            // A configured path is used, and not looked for.
            let configured = native.join("grok.exe");
            assert_eq!(
                vendor_program(configured.to_str().unwrap(), None).unwrap(),
                configured
            );
            assert!(vendor_program(npm.join("grok.cmd").to_str().unwrap(), None).is_err());
        }

        #[test]
        fn an_auth_file_has_to_be_private() {
            let dir = mv_core::test_support::private_tempdir();
            let token = dir.path().join("token");
            let mut provider = http_capacity_provider(dir.path());
            provider.auth_file = Some(token.to_str().unwrap().into());
            assert_eq!(
                usage_provider_auth(&provider),
                Err(UsageProviderError::AuthMissing)
            );
            mv_core::atomic::create_owner_read_write_only(&token, b"canary\n").unwrap();
            assert_eq!(
                usage_provider_auth(&provider),
                Ok(b"Authorization: Bearer canary\n".to_vec())
            );
            let link = dir.path().join("link");
            std::fs::create_dir(dir.path().join("folder")).unwrap();
            mv_core::test_support::link_dir(&dir.path().join("folder"), &link);
            provider.auth_file = Some(link.to_str().unwrap().into());
            assert_eq!(
                usage_provider_auth(&provider),
                Err(UsageProviderError::AuthMissing)
            );
        }
    }

    #[test]
    fn usage_provider_builtin_is_not_executed_or_written() {
        let dir = tempfile::tempdir().unwrap();
        let account = capacity_account();
        let now = time::macros::datetime!(2026-12-06 00:00 UTC);
        assert_eq!(usage_provider_source(&account), "builtin:local");
        assert_eq!(
            refresh_usage_provider(&account, dir.path(), now).unwrap(),
            UsageRefresh::Builtin
        );
        assert!(!mv_state::gauge::store_path(dir.path()).exists());
        assert_eq!(account.usage_file.as_deref(), Some(LEGACY_USAGE_FILE));
    }

    use serde_json::json;

    #[test]
    fn parses_a_well_formed_cached_usage_utilization_block() {
        let payload = json!({
            "cachedUsageUtilization": {
                "fetchedAtMs": 1_700_000_000_000i64,
                "utilization": {"five_hour": 12.5, "seven_day": 44.0},
            }
        });
        let parsed = parse_claude_utilization(&payload).unwrap();
        assert_eq!(parsed.five_hour_percent, 12.5);
        assert_eq!(parsed.seven_day_percent, 44.0);
        assert_eq!(parsed.fetched_at_ms, 1_700_000_000_000);
    }

    #[test]
    fn cache_key_is_fetched_at_ms_not_a_file_mtime() {
        // This module never touches a file mtime at all; the struct's only
        // timestamp field is `fetched_at_ms`, read from the payload itself.
        let payload = json!({
            "cachedUsageUtilization": {
                "fetchedAtMs": 42,
                "utilization": {"five_hour": 1.0, "seven_day": 1.0},
            }
        });
        assert_eq!(
            parse_claude_utilization(&payload).unwrap().fetched_at_ms,
            42
        );
    }

    #[test]
    fn missing_block_fails_open_to_none() {
        assert!(parse_claude_utilization(&json!({})).is_none());
        assert!(parse_claude_utilization(&json!({"cachedUsageUtilization": {}})).is_none());
    }

    #[test]
    fn sums_assistant_usage_tokens_across_lines() {
        let transcript = [
            r#"{"type":"assistant","timestamp_ms":100,"message":{"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            r#"{"type":"user","timestamp_ms":100,"message":{"usage":{"input_tokens":999}}}"#,
            r#"{"type":"assistant","timestamp_ms":200,"message":{"usage":{"input_tokens":3}}}"#,
        ]
        .join("\n");
        assert_eq!(sum_assistant_tokens_since(&transcript, 0), 18);
    }

    #[test]
    fn filters_out_messages_before_the_cutoff() {
        let transcript = [
            r#"{"type":"assistant","timestamp_ms":50,"message":{"usage":{"input_tokens":10}}}"#,
            r#"{"type":"assistant","timestamp_ms":500,"message":{"usage":{"input_tokens":20}}}"#,
        ]
        .join("\n");
        assert_eq!(sum_assistant_tokens_since(&transcript, 100), 20);
    }

    #[test]
    fn a_malformed_line_does_not_abort_the_whole_scan() {
        let transcript = [
            "not json at all",
            r#"{"type":"assistant","timestamp_ms":100,"message":{"usage":{"input_tokens":7}}}"#,
        ]
        .join("\n");
        assert_eq!(sum_assistant_tokens_since(&transcript, 0), 7);
    }

    #[test]
    fn codex_session_tokens_reads_the_newest_total_token_usage_reading() {
        let log = [
            r#"{"type":"event_msg","payload":{"info":{"total_token_usage":{"input_tokens":10,"output_tokens":2}}}}"#,
            r#"{"type":"event_msg","payload":{"info":{"total_token_usage":{"input_tokens":40,"output_tokens":9}}}}"#,
        ]
        .join("\n");
        assert_eq!(codex_session_tokens(&log), Some((40, 9)));
    }

    #[test]
    fn codex_session_tokens_tolerates_a_direct_envelope() {
        let log = r#"{"total_token_usage":{"input_tokens":5,"output_tokens":1}}"#;
        assert_eq!(codex_session_tokens(log), Some((5, 1)));
    }

    #[test]
    fn codex_session_tokens_skips_malformed_lines_and_keeps_scanning() {
        let log = [
            r#"{"type":"event_msg","payload":{"info":{"total_token_usage":{"input_tokens":3,"output_tokens":1}}}}"#,
            "not json at all",
        ]
        .join("\n");
        assert_eq!(codex_session_tokens(&log), Some((3, 1)));
    }

    #[test]
    fn codex_session_tokens_is_none_without_a_usable_reading() {
        assert_eq!(codex_session_tokens(""), None);
        assert_eq!(codex_session_tokens("not json at all"), None);
        assert_eq!(
            codex_session_tokens(r#"{"total_token_usage":{"input_tokens":"not a number"}}"#),
            None
        );
    }

    // --- statusLine sidecar (card `20261203-b-fb7134`) -----------------

    /// A statusLine payload in the documented shape, with the unrelated
    /// fields a real one carries so the tests can check none is kept.
    fn statusline_payload(rate_limits: Value) -> String {
        json!({
            "session_id": "synthetic-session",
            "transcript_path": "/synthetic/transcript.jsonl",
            "cwd": "/synthetic/project",
            "model": {"id": "synthetic-model", "display_name": "Synthetic"},
            "cost": {"total_cost_usd": 1.25},
            "rate_limits": rate_limits,
        })
        .to_string()
    }

    /// 2026-10-19T12:00:00Z, a Monday.
    const RESET_SECONDS: i64 = 1_792_411_200;

    fn observed() -> OffsetDateTime {
        time::macros::datetime!(2026-10-18 09:30:00 UTC)
    }

    fn utc_clock(instant: OffsetDateTime) -> Option<time::PrimitiveDateTime> {
        Some(time::PrimitiveDateTime::new(instant.date(), instant.time()))
    }

    #[test]
    fn statusline_payload_with_both_windows_keeps_both_and_nothing_else() {
        let stdin = statusline_payload(json!({
            "seven_day": {"used_percentage": 41.6, "resets_at": RESET_SECONDS},
            "five_hour": {"used_percentage": 12.5, "resets_at": RESET_SECONDS - 3600},
        }));
        let state = tempfile::tempdir().unwrap();
        let line = claude_statusline_emit(
            &stdin,
            "claude:seat",
            Some(state.path()),
            observed(),
            utc_clock,
        );
        assert_eq!(line, "wk 42% · resets Mon 12:00 · 5h 12%");

        let path = claude_usage_sidecar_path(state.path(), "claude:seat");
        assert_eq!(path, state.path().join("claude-usage/claude_seat.json"));
        let text = std::fs::read_to_string(&path).unwrap();
        for private in [
            "synthetic-session",
            "transcript",
            "/synthetic/project",
            "cost",
        ] {
            assert!(!text.contains(private), "{private} leaked into {text}");
        }
        let usage = read_claude_usage_sidecar(state.path(), "claude:seat").unwrap();
        assert_eq!(usage.observed_at, "2026-10-18T09:30:00+00:00");
        assert_eq!(
            usage.seven_day,
            Some(ClaudeRateWindow {
                used_percentage: 41.6,
                resets_at: Some(RESET_SECONDS),
            })
        );
        assert_eq!(
            usage.five_hour,
            Some(ClaudeRateWindow {
                used_percentage: 12.5,
                resets_at: Some(RESET_SECONDS - 3600),
            })
        );
    }

    #[test]
    fn statusline_payload_missing_a_window_keeps_the_other() {
        let state = tempfile::tempdir().unwrap();
        let weekly_only = statusline_payload(json!({
            "seven_day": {"used_percentage": 42, "resets_at": RESET_SECONDS},
        }));
        let line = claude_statusline_emit(
            &weekly_only,
            "claude:seat",
            Some(state.path()),
            observed(),
            utc_clock,
        );
        assert_eq!(line, "wk 42% · resets Mon 12:00");
        let usage = read_claude_usage_sidecar(state.path(), "claude:seat").unwrap();
        assert!(usage.seven_day.is_some());
        assert_eq!(usage.five_hour, None);
        assert!(
            !std::fs::read_to_string(claude_usage_sidecar_path(state.path(), "claude:seat"))
                .unwrap()
                .contains("five_hour")
        );

        let session_only = statusline_payload(json!({
            "five_hour": {"used_percentage": 7, "resets_at": RESET_SECONDS},
        }));
        let line = claude_statusline_emit(
            &session_only,
            "claude:seat",
            Some(state.path()),
            observed(),
            utc_clock,
        );
        assert_eq!(line, "5h 7% · resets Mon 12:00");
        let usage = read_claude_usage_sidecar(state.path(), "claude:seat").unwrap();
        assert_eq!(usage.seven_day, None);
        assert_eq!(usage.five_hour.unwrap().used_percentage, 7.0);
    }

    #[test]
    fn statusline_without_any_window_or_with_malformed_stdin_writes_nothing_and_falls_back() {
        let state = tempfile::tempdir().unwrap();
        for stdin in [
            String::new(),
            "not json at all".to_owned(),
            "{ truncated".to_owned(),
            "[1, 2]".to_owned(),
            json!({"session_id": "x"}).to_string(),
            statusline_payload(json!({})),
            statusline_payload(json!("nope")),
            statusline_payload(json!({"seven_day": {"used_percentage": 140}})),
            statusline_payload(json!({"seven_day": {"used_percentage": -1}})),
            statusline_payload(json!({"seven_day": {"used_percentage": true}})),
            statusline_payload(json!({"seven_day": {"used_percentage": "42"}})),
            statusline_payload(json!({"five_hour": {"resets_at": RESET_SECONDS}})),
        ] {
            let line = claude_statusline_emit(
                &stdin,
                "claude:seat",
                Some(state.path()),
                observed(),
                utc_clock,
            );
            assert_eq!(line, CLAUDE_STATUSLINE_FALLBACK, "{stdin:?}");
        }
        assert!(!state.path().join(CLAUDE_USAGE_DIR).exists());
    }

    #[test]
    fn statusline_window_without_a_usable_reset_keeps_its_percentage() {
        let stdin = statusline_payload(json!({
            "seven_day": {"used_percentage": 30, "resets_at": "soon"},
        }));
        let usage = parse_claude_statusline(&stdin, "claude:seat", observed()).unwrap();
        assert_eq!(
            usage.seven_day,
            Some(ClaudeRateWindow {
                used_percentage: 30.0,
                resets_at: None,
            })
        );
        assert_eq!(claude_statusline_text(&usage, utc_clock), "wk 30%");
    }

    #[test]
    fn statusline_clock_prints_in_utc_when_no_local_zone_resolves() {
        let stdin = statusline_payload(json!({
            "seven_day": {"used_percentage": 42, "resets_at": RESET_SECONDS},
        }));
        let usage = parse_claude_statusline(&stdin, "claude:seat", observed()).unwrap();
        assert_eq!(
            claude_statusline_text(&usage, |_| None),
            "wk 42% · resets Mon 12:00 UTC"
        );
    }

    #[test]
    fn statusline_still_prints_its_line_when_the_sidecar_cannot_be_written() {
        let state = tempfile::tempdir().unwrap();
        // A file where the `claude-usage` directory would go.
        std::fs::write(state.path().join(CLAUDE_USAGE_DIR), "").unwrap();
        let stdin = statusline_payload(json!({
            "seven_day": {"used_percentage": 42, "resets_at": RESET_SECONDS},
        }));
        let line = claude_statusline_emit(
            &stdin,
            "claude:seat",
            Some(state.path()),
            observed(),
            utc_clock,
        );
        assert_eq!(line, "wk 42% · resets Mon 12:00");
    }

    #[test]
    fn a_sidecar_for_another_pool_or_a_malformed_one_reads_as_none() {
        let state = tempfile::tempdir().unwrap();
        assert!(read_claude_usage_sidecar(state.path(), "claude:seat").is_none());
        let usage = ClaudeStatusLineUsage {
            pool: "claude_seat".into(),
            observed_at: "2026-10-18T09:30:00+00:00".into(),
            seven_day: Some(ClaudeRateWindow {
                used_percentage: 1.0,
                resets_at: None,
            }),
            five_hour: None,
        };
        write_claude_usage_sidecar(state.path(), &usage).unwrap();
        assert_eq!(
            read_claude_usage_sidecar(state.path(), "claude_seat"),
            Some(usage)
        );
        assert!(
            read_claude_usage_sidecar(state.path(), "claude:seat").is_none(),
            "same file name, different pool"
        );
        std::fs::write(
            claude_usage_sidecar_path(state.path(), "claude:seat"),
            "{ truncated",
        )
        .unwrap();
        assert!(read_claude_usage_sidecar(state.path(), "claude:seat").is_none());
    }

    // --- settings.json statusLine edit ---------------------------------

    const OURS: &str =
        "'/bin/multiverse' accounts statusline --emit 'claude:seat' --state-dir '/state'";

    #[test]
    fn set_statusline_creates_a_missing_file() {
        let text = set_claude_statusline(None, OURS, false).unwrap().unwrap();
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            parsed,
            json!({"statusLine": {"type": "command", "command": OURS}})
        );
        assert!(text.starts_with("{\n  \"statusLine\": {\n    \"type\": \"command\",\n"));
    }

    #[test]
    fn set_statusline_appends_in_the_files_own_layout_and_touches_nothing_else() {
        // Strings holding braces, brackets, commas, escaped quotes and a
        // `statusLine` look-alike must not confuse the key scanner.
        let pretty = "{\n    \"note\": \"a } ] , \\\" \\\\ \\\"statusLine\\\": x\",\n    \"nested\": {\"statusLine\": 1, \"list\": [1, {\"a\": [2]}]},\n    \"n\": -1.5e3,\n    \"t\": true\n}\n";
        let after = set_claude_statusline(Some(pretty), OURS, false)
            .unwrap()
            .unwrap();
        let expected_head = "{\n    \"note\": \"a } ] , \\\" \\\\ \\\"statusLine\\\": x\",\n    \"nested\": {\"statusLine\": 1, \"list\": [1, {\"a\": [2]}]},\n    \"n\": -1.5e3,\n    \"t\": true,\n    \"statusLine\": {\n        \"type\": \"command\",\n        \"command\": ";
        assert!(after.starts_with(expected_head), "{after}");
        assert!(after.ends_with("\n    }\n}\n"), "{after}");

        let compact = r#"{"a":1,"b":[1,2]}"#;
        let after = set_claude_statusline(Some(compact), OURS, false)
            .unwrap()
            .unwrap();
        assert!(
            after.starts_with(r#"{"a":1,"b":[1,2], "statusLine": {"type": "command", "command": "#),
            "{after}"
        );
        assert!(after.ends_with("}}"), "{after}");

        for empty in ["{}", "{ }\n", "\n{\n}\n"] {
            let after = set_claude_statusline(Some(empty), OURS, false)
                .unwrap()
                .unwrap();
            let parsed: Value = serde_json::from_str(&after).unwrap();
            assert_eq!(parsed["statusLine"]["command"], OURS, "{empty:?}");
        }
    }

    #[test]
    fn set_statusline_replaces_its_own_value_in_place_and_leaves_a_match_alone() {
        let older = "{\n  \"statusLine\": {\"type\": \"command\", \"command\": \"'/old/multiverse' accounts statusline --emit 'claude:seat' --state-dir '/state'\"},\n  \"theme\": \"dark\"\n}\n";
        let after = set_claude_statusline(Some(older), OURS, false)
            .unwrap()
            .unwrap();
        assert!(
            after.starts_with("{\n  \"statusLine\": {\n    \"type\": \"command\",\n"),
            "{after}"
        );
        assert!(
            after.ends_with("\n  },\n  \"theme\": \"dark\"\n}\n"),
            "{after}"
        );
        assert_eq!(
            set_claude_statusline(Some(&after), OURS, false).unwrap(),
            None
        );
    }

    #[test]
    fn set_statusline_refuses_a_foreign_value_unless_forced() {
        let foreign = r#"{"statusLine": {"type": "command", "command": "echo hi"}, "x": 1}"#;
        let error = set_claude_statusline(Some(foreign), OURS, false).unwrap_err();
        assert!(
            error.contains("--force") && error.contains("echo hi"),
            "{error}"
        );
        let forced = set_claude_statusline(Some(foreign), OURS, true)
            .unwrap()
            .unwrap();
        let parsed: Value = serde_json::from_str(&forced).unwrap();
        assert_eq!(parsed["statusLine"]["command"], OURS);
        assert_eq!(parsed["x"], 1);
    }

    #[test]
    fn statusline_edits_refuse_malformed_settings_and_duplicate_keys() {
        for bad in ["", "{ truncated", "[1, 2]", "\"text\"", "\u{feff}{}"] {
            assert!(
                set_claude_statusline(Some(bad), OURS, true).is_err(),
                "{bad:?}"
            );
            assert!(
                remove_claude_statusline(Some(bad), true).is_err(),
                "{bad:?}"
            );
        }
        let duplicate = format!(
            r#"{{"statusLine": 1, "statusLine": {{"type": "command", "command": "{}"}}}}"#,
            OURS
        );
        assert!(set_claude_statusline(
            Some(&duplicate),
            "other accounts statusline --emit x",
            false
        )
        .unwrap_err()
        .contains("more than one"));
        assert!(remove_claude_statusline(Some(&duplicate), false)
            .unwrap_err()
            .contains("more than one"));
    }

    #[test]
    fn remove_statusline_takes_out_exactly_its_member() {
        let value = format!(r#"{{"type": "command", "command": {}}}"#, json!(OURS));
        let first = format!("{{\n  \"statusLine\": {value},\n  \"a\": 1,\n  \"b\": 2\n}}\n");
        assert_eq!(
            remove_claude_statusline(Some(&first), false)
                .unwrap()
                .unwrap(),
            "{\n  \"a\": 1,\n  \"b\": 2\n}\n"
        );
        let middle = format!("{{\n  \"a\": 1,\n  \"statusLine\": {value},\n  \"b\": 2\n}}\n");
        assert_eq!(
            remove_claude_statusline(Some(&middle), false)
                .unwrap()
                .unwrap(),
            "{\n  \"a\": 1,\n  \"b\": 2\n}\n"
        );
        let last = format!("{{\n  \"a\": 1,\n  \"statusLine\": {value}\n}}\n");
        assert_eq!(
            remove_claude_statusline(Some(&last), false)
                .unwrap()
                .unwrap(),
            "{\n  \"a\": 1\n}\n"
        );
        let only = format!("{{\"statusLine\": {value}}}\n");
        assert_eq!(
            remove_claude_statusline(Some(&only), false)
                .unwrap()
                .unwrap(),
            "{}\n"
        );
        assert_eq!(
            remove_claude_statusline(Some("{\"a\": 1}"), false).unwrap(),
            None
        );
        assert_eq!(remove_claude_statusline(None, false).unwrap(), None);
    }

    // --- Antigravity seat-usage file (card `20261204-b-3dbed8`) -------

    fn antigravity_payload(models: Value) -> String {
        json!({
            "seat": "antigravity",
            "plan": "Pro",
            "prompt_credits": 500,
            "flow_credits": 100,
            "models": models,
        })
        .to_string()
    }

    #[test]
    fn antigravity_usage_picks_the_lowest_left_pct_and_that_models_reset() {
        let now = time::macros::datetime!(2026-12-04 10:00:00 UTC);
        let observed = time::macros::datetime!(2026-12-04 09:50:00 UTC);
        let json = antigravity_payload(json!([
            {"model": "Gemini 4 Neon (High)", "left_pct": 89, "reset_utc": "2026-12-04T12:37:25Z"},
            {"model": "Gemini 4 Flash", "left_pct": 12.5, "reset_utc": "2026-12-05T01:00:00Z"},
            {"model": "Gemini 4 Pro", "left_pct": 40, "reset_utc": "2026-12-04T18:00:00Z"},
        ]));
        let usage = parse_antigravity_usage(&json, observed, now).unwrap();
        assert_eq!(usage.percent_left, 12.5);
        assert_eq!(usage.resets_at, "2026-12-05T01:00:00+00:00");
        assert_eq!(usage.observed_at, "2026-12-04T09:50:00+00:00");
        let entry = usage.into_gauge_entry();
        assert_eq!(entry.label.as_deref(), Some(ANTIGRAVITY_GAUGE_LABEL));
        assert_eq!(entry.vendor.as_deref(), Some("antigravity"));
        assert_eq!(entry.percent_left, Some(12.5));
    }

    #[test]
    fn antigravity_usage_is_none_when_the_reset_has_passed() {
        let now = time::macros::datetime!(2026-12-04 13:00:00 UTC);
        let observed = time::macros::datetime!(2026-12-04 12:50:00 UTC);
        let json = antigravity_payload(json!([
            {"model": "Gemini 4 Neon (High)", "left_pct": 89, "reset_utc": "2026-12-04T12:37:25Z"},
        ]));
        assert_eq!(parse_antigravity_usage(&json, observed, now), None);
    }

    #[test]
    fn antigravity_usage_is_none_when_the_file_is_older_than_six_hours() {
        let now = time::macros::datetime!(2026-12-04 16:00:00 UTC);
        let observed = time::macros::datetime!(2026-12-04 09:59:00 UTC);
        let json = antigravity_payload(json!([
            {"model": "Gemini 4 Neon (High)", "left_pct": 89, "reset_utc": "2026-12-05T12:00:00Z"},
        ]));
        assert_eq!(parse_antigravity_usage(&json, observed, now), None);
        let fresh = time::macros::datetime!(2026-12-04 10:01:00 UTC);
        assert!(parse_antigravity_usage(&json, fresh, now).is_some());
    }

    #[test]
    fn antigravity_usage_is_none_on_missing_malformed_or_empty_models() {
        let now = time::macros::datetime!(2026-12-04 10:00:00 UTC);
        let observed = time::macros::datetime!(2026-12-04 09:50:00 UTC);
        assert_eq!(parse_antigravity_usage("not json", observed, now), None);
        assert_eq!(parse_antigravity_usage("{}", observed, now), None);
        assert_eq!(
            parse_antigravity_usage(&antigravity_payload(json!([])), observed, now),
            None
        );
        assert_eq!(
            parse_antigravity_usage(
                &antigravity_payload(
                    json!([{"model": "x", "left_pct": 101, "reset_utc": "2026-12-05T00:00:00Z"}])
                ),
                observed,
                now
            ),
            None
        );
        let mixed = parse_antigravity_usage(
            &antigravity_payload(json!([
                {"model": "bad", "left_pct": "n/a"},
                {"model": "ok", "left_pct": 33, "reset_utc": "2026-12-05T00:00:00Z"},
            ])),
            observed,
            now,
        )
        .unwrap();
        assert_eq!(mixed.percent_left, 33.0);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_antigravity_usage(&dir.path().join("missing.json"), now),
            None
        );
        let path = antigravity_usage_path(dir.path());
        assert!(path.ends_with(ANTIGRAVITY_USAGE_RELATIVE));
        assert_eq!(antigravity_gauge(dir.path(), now), None);
    }

    #[test]
    fn antigravity_usage_reads_the_file_mtime_as_observed_at() {
        let now = time::macros::datetime!(2026-12-04 10:00:00 UTC);
        let observed = time::macros::datetime!(2026-12-04 09:30:00 UTC);
        let dir = tempfile::tempdir().unwrap();
        let path = antigravity_usage_path(dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            antigravity_payload(json!([
                {"model": "Gemini 4 Neon (High)", "left_pct": 89, "reset_utc": "2026-12-04T12:37:25Z"},
            ])),
        )
        .unwrap();
        let stamp = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(observed.unix_timestamp() as u64);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        let usage = read_antigravity_usage(&path, now).unwrap();
        assert_eq!(usage.percent_left, 89.0);
        assert_eq!(usage.observed_at, "2026-12-04T09:30:00+00:00");
        assert_eq!(usage.resets_at, "2026-12-04T12:37:25+00:00");
    }

    fn fixed_offset_local(hours: i8) -> impl Fn(OffsetDateTime) -> Option<time::PrimitiveDateTime> {
        let offset = time::UtcOffset::from_hms(hours, 0, 0).unwrap();
        move |utc| {
            let shifted = utc.to_offset(offset);
            Some(time::PrimitiveDateTime::new(shifted.date(), shifted.time()))
        }
    }

    #[test]
    fn grok_usage_parses_home_json_and_converts_local_reset_to_utc() {
        let now = time::macros::datetime!(2026-12-04 09:00:00 UTC);
        let fallback = time::macros::datetime!(2026-12-04 08:00:00 UTC);
        let json = r#"{"seat":"grok","plan":"SuperGrok Plus","used_pct":14,"left_pct":86,"resets_local":"December 6, 15:03","days_to_reset":2.6,"use_it_or_lose_it":true,"checked_utc":"2026-12-04T08:35Z"}"#;
        let usage = parse_grok_usage(json, fallback, now, fixed_offset_local(-7)).unwrap();
        assert_eq!(usage.percent_left, 86.0);
        assert_eq!(usage.label, GROK_GAUGE_LABEL);
        assert_eq!(usage.plan.as_deref(), Some("SuperGrok Plus"));
        assert_eq!(
            usage.resets_at.as_deref(),
            Some("2026-12-06T22:03:00+00:00")
        );
        assert_eq!(usage.observed_at, "2026-12-04T08:35:00+00:00");
        assert!(!usage.is_stale(now));
        let entry = usage.into_gauge_entry();
        assert_eq!(entry.vendor.as_deref(), Some("grok"));
        assert_eq!(entry.label.as_deref(), Some("weekly limit"));
        assert_eq!(entry.percent_left, Some(86.0));
        assert_eq!(
            entry.resets_at.as_deref(),
            Some("2026-12-06T22:03:00+00:00")
        );
    }

    #[test]
    fn grok_local_reset_parses_abbreviated_resets_prefix_and_year_rollover() {
        let obs = time::macros::datetime!(2026-12-04 08:35:00 UTC);
        let reset =
            parse_grok_local_reset("Resets: Dec 6, 15:03", obs, fixed_offset_local(-7)).unwrap();
        assert_eq!(reset, time::macros::datetime!(2026-12-06 22:03:00 UTC));

        // Year boundary: late December observing a reset in early January.
        let dec_obs = time::macros::datetime!(2026-12-30 20:00:00 UTC);
        let jan_reset =
            parse_grok_local_reset("Resets: Jan 2, 15:03", dec_obs, fixed_offset_local(-7))
                .unwrap();
        assert_eq!(jan_reset, time::macros::datetime!(2027-01-02 22:03:00 UTC));
    }

    #[test]
    fn grok_usage_parses_defensively_from_used_percent_and_nested_weekly() {
        let now = time::macros::datetime!(2026-12-04 09:00:00 UTC);
        let fallback = time::macros::datetime!(2026-12-04 08:50:00 UTC);
        let used_only = json!({
            "used_pct": 27.5,
            "label": "Weekly limit (Pro Plan)",
            "resets": "Resets: Dec 6, 15:03"
        })
        .to_string();
        let parsed = parse_grok_usage(&used_only, fallback, now, fixed_offset_local(-5)).unwrap();
        assert_eq!(parsed.percent_left, 72.5);
        assert_eq!(parsed.label, GROK_GAUGE_LABEL);
        assert_eq!(parsed.plan.as_deref(), Some("Pro Plan"));
        assert_eq!(
            parsed.resets_at.as_deref(),
            Some("2026-12-06T20:03:00+00:00")
        );
        assert_eq!(parsed.observed_at, "2026-12-04T08:50:00+00:00");

        let nested = json!({
            "plan": "Team",
            "weekly": {
                "percent_used": 30,
                "resets_at": "2026-12-06T22:03:00Z"
            }
        })
        .to_string();
        let parsed = parse_grok_usage(&nested, fallback, now, fixed_offset_local(0)).unwrap();
        assert_eq!(parsed.percent_left, 70.0);
        assert_eq!(parsed.plan.as_deref(), Some("Team"));
        assert_eq!(
            parsed.resets_at.as_deref(),
            Some("2026-12-06T22:03:00+00:00")
        );

        // Out-of-range, boolean, and malformed inputs return None.
        assert_eq!(
            parse_grok_usage(r#"{"left_pct": 105}"#, fallback, now, fixed_offset_local(0)),
            None
        );
        assert_eq!(
            parse_grok_usage(
                r#"{"left_pct": true}"#,
                fallback,
                now,
                fixed_offset_local(0)
            ),
            None
        );
        assert_eq!(
            parse_grok_usage("not json", fallback, now, fixed_offset_local(0)),
            None
        );
    }

    #[test]
    fn grok_usage_enforces_staleness_on_passed_reset_and_six_hour_age() {
        let payload = r#"{"left_pct": 80, "resets_local": "Dec 6, 15:03", "checked_utc": "2026-12-04T08:00Z"}"#;
        let fallback = time::macros::datetime!(2026-12-04 08:00:00 UTC);

        // Fresh: 5h59m after observed_at, reset in the future.
        let fresh_now = time::macros::datetime!(2026-12-04 13:59:00 UTC);
        let raw = parse_grok_usage_raw(payload, Some(fallback), fixed_offset_local(-7)).unwrap();
        assert!(!raw.is_stale(fresh_now));
        assert!(parse_grok_usage(payload, fallback, fresh_now, fixed_offset_local(-7)).is_some());

        // Stale by 6h age.
        let old_now = time::macros::datetime!(2026-12-04 14:00:00 UTC);
        assert!(raw.is_stale(old_now));
        assert_eq!(
            parse_grok_usage(payload, fallback, old_now, fixed_offset_local(-7)),
            None
        );

        // Stale by passed reset clock, even when observed minutes ago.
        let near_reset = r#"{"left_pct": 80, "resets_at": "2026-12-04T08:10:00Z", "checked_utc": "2026-12-04T08:00Z"}"#;
        let after_reset = time::macros::datetime!(2026-12-04 08:11:00 UTC);
        let raw_reset =
            parse_grok_usage_raw(near_reset, Some(fallback), fixed_offset_local(0)).unwrap();
        assert!(raw_reset.is_stale(after_reset));
        assert_eq!(
            parse_grok_usage(near_reset, fallback, after_reset, fixed_offset_local(0)),
            None
        );
    }

    #[test]
    fn grok_usage_prefers_injected_command_and_falls_back_to_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = grok_usage_path(dir.path(), None);
        assert!(path.ends_with(GROK_USAGE_RELATIVE));
        let custom = dir.path().join("custom-grok.json");
        assert_eq!(grok_usage_path(dir.path(), Some(&custom)), custom);

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"left_pct": 55, "resets_at": "2026-12-06T22:03:00Z", "checked_utc": "2026-12-04T08:30Z"}"#,
        )
        .unwrap();

        let now = time::macros::datetime!(2026-12-04 09:00:00 UTC);
        // Preferred command succeeds -> command wins over file.
        let from_cmd = read_grok_usage_raw_with(
            || Some(r#"{"left_pct": 91, "resets_at": "2026-12-07T00:00:00Z"}"#.to_owned()),
            &path,
            now,
            fixed_offset_local(0),
        )
        .unwrap();
        assert_eq!(from_cmd.percent_left, 91.0);
        assert_eq!(from_cmd.observed_at, "2026-12-04T09:00:00+00:00");

        // Command fails (None) -> falls back to file.
        let from_file =
            read_grok_usage_raw_with(|| None, &path, now, fixed_offset_local(0)).unwrap();
        assert_eq!(from_file.percent_left, 55.0);
        assert_eq!(from_file.observed_at, "2026-12-04T08:30:00+00:00");

        // Command returns non-JSON error -> falls back to file.
        let from_file_after_garbage = read_grok_usage_raw_with(
            || Some("error: grok service not running".to_owned()),
            &path,
            now,
            fixed_offset_local(0),
        )
        .unwrap();
        assert_eq!(from_file_after_garbage.percent_left, 55.0);
    }

    #[cfg(unix)]
    #[test]
    fn run_grok_usage_command_succeeds_and_enforces_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ok_script = dir.path().join("fake-grok-ok");
        write_script(
            &ok_script,
            "#!/bin/sh\nif [ \"$1\" = \"usage\" ] && [ \"$2\" = \"--json\" ]; then echo '{\"left_pct\": 77}'; exit 0; fi\nexit 1\n",
            0o755,
        );

        // Card `20261212-b-dd1ba7`: the success path is not about timing,
        // so give it a timeout no loaded host reaches.
        let out = run_grok_usage_command(&ok_script, None, None, Duration::from_secs(30)).unwrap();
        assert!(out.contains("77"), "{out}");

        let slow_script = dir.path().join("fake-grok-slow");
        write_script(&slow_script, "#!/bin/sh\nsleep 10\n", 0o755);

        let start = Instant::now();
        let timed_out = run_grok_usage_command(&slow_script, None, None, Duration::from_millis(80));
        assert_eq!(timed_out, None);
        // Just under the child's own 10s: only a kill at the 80ms timeout
        // returns this early, however loaded the host.
        assert!(start.elapsed() < Duration::from_secs(9));
    }

    /// Finding B19: output past a pipe buffer used to block the command
    /// until its timeout, which lost the reading.
    // Unix only: the command is a shell script.
    #[cfg(unix)]
    #[test]
    fn run_grok_usage_command_drains_more_than_a_pipe_buffer() {
        let dir = mv_core::test_support::private_tempdir();
        let script = dir.path().join("fake-grok-chatty");
        write_script(
            &script,
            "#!/bin/sh\nprintf '{\"left_pct\": 77}'\n\
             dd if=/dev/zero bs=1024 count=512 2>/dev/null | tr '\\000' ' '\n",
            0o755,
        );
        let out = run_grok_usage_command(&script, None, None, Duration::from_secs(60)).unwrap();
        assert_eq!(out.trim_end(), r#"{"left_pct": 77}"#);
        assert!(out.len() > 512 * 1024, "{} bytes", out.len());
    }

    /// Finding B19: a timeout used to kill only the direct child, leaving
    /// what it had started running.
    // Unix only: the command is a shell script.
    #[cfg(unix)]
    #[test]
    fn usage_probe_timeouts_kill_what_the_child_started() {
        let dir = mv_core::test_support::private_tempdir();
        let script = dir.path().join("fake-provider");
        write_script(
            &script,
            "#!/bin/sh\ncd \"$(dirname \"$0\")\" || exit 1\n\
             (sleep 8; echo leaked > leaked) &\necho started > started\nwait\n",
            0o755,
        );
        let marker = |name: &str| dir.path().join(name);
        let assert_nothing_leaked = |what: &str| {
            assert!(marker("started").exists(), "{what}: fixture never ran");
            std::thread::sleep(Duration::from_secs(6));
            assert!(!marker("leaked").exists(), "{what}: grandchild survived");
            std::fs::remove_file(marker("started")).unwrap();
        };

        let timed_out = run_grok_usage_command(&script, None, None, Duration::from_secs(4));
        assert_eq!(timed_out, None);
        assert_nothing_leaked("grok");

        let result = run_usage_provider_process(Command::new(&script), 4000, &[]);
        assert!(matches!(result, Err(UsageProviderError::Timeout)));
        assert_nothing_leaked("provider");
    }

    #[test]
    fn grok_usage_timeout_override_defaults_to_production_and_accepts_positive_ms() {
        use std::ffi::OsStr;

        assert_eq!(GROK_USAGE_CMD_TIMEOUT, Duration::from_secs(2));
        assert_eq!(grok_usage_timeout_from_env(None), GROK_USAGE_CMD_TIMEOUT);
        for fallback in ["", "   ", "0", "-5", "abc", "2s"] {
            assert_eq!(
                grok_usage_timeout_from_env(Some(OsStr::new(fallback))),
                GROK_USAGE_CMD_TIMEOUT,
                "fallback for {fallback:?}"
            );
        }
        assert_eq!(
            grok_usage_timeout_from_env(Some(OsStr::new("15000"))),
            Duration::from_millis(15_000)
        );
        assert_eq!(
            grok_usage_timeout_from_env(Some(OsStr::new(" 20000 "))),
            Duration::from_millis(20_000)
        );
    }

    #[cfg(unix)]
    #[test]
    fn refresh_configured_usage_providers_dedupes_pools_skips_builtins_and_maps_last_error() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let count_file = dir.path().join("provider-calls");
        let provider_script = dir.path().join("fake-provider");
        write_script(
            &provider_script,
            format!(
                "#!/bin/sh\necho x >> '{}'\nprintf '%s\\n' '{{\"used\":0.38,\"window\":300}}'\n",
                count_file.display()
            ),
            0o700,
        );

        let mut builtin = capacity_account();
        builtin.name = "builtin-seat".into();
        builtin.kind = "codex".into();
        builtin.vendor = "codex".into();
        builtin.pool = "codex:builtin".into();
        builtin.usage = None;
        let now = time::macros::datetime!(2026-12-06 12:00:00 UTC);
        refresh_configured_usage_providers([&builtin], &state, now);
        assert!(
            !state.exists(),
            "builtin-only fleet must not create state dir or gauge-state.json"
        );

        let provider = mv_config::load::UsageProvider {
            kind: mv_config::load::UsageKind::Command,
            path: None,
            argv: vec![provider_script.to_str().unwrap().to_owned()],
            url: None,
            auth_env: None,
            auth_file: None,
            timeout_ms: 2000,
            min_interval_s: 0,
            map: mv_config::load::UsageMap {
                pct_used: Some("/used".into()),
                pct_left: None,
                scale: mv_config::load::UsageScale::Unit,
                resets_at: None,
                window: Some("/window".into()),
                rows: None,
                aggregate: mv_config::load::UsageAggregate::Max,
            },
        };
        let mut seat_a = builtin.clone();
        seat_a.name = "seat-a".into();
        seat_a.pool = "shared:pool".into();
        seat_a.usage = Some(provider.clone());
        let mut seat_b = seat_a.clone();
        seat_b.name = "seat-b".into();
        seat_b.usage = Some(provider);

        refresh_configured_usage_providers([&builtin, &seat_b, &seat_a], &state, now);
        assert_eq!(
            std::fs::read_to_string(&count_file)
                .unwrap()
                .lines()
                .count(),
            1,
            "shared pool must refresh at most once per call even with min_interval_s = 0"
        );
        let gauges = mv_state::gauge::load(&state);
        assert_eq!(gauges["shared:pool"].percent_left, Some(62.0));
        assert!(!gauges.contains_key("codex:builtin"));
        assert_eq!(usage_provider_last_error(&gauges["shared:pool"]), None);

        let mut err_entry = mv_state::gauge::GaugeEntry::default();
        for kind in ["timeout", "http_status", "parse", "auth_missing", "spawn"] {
            err_entry.extra.insert("last_error".into(), kind.into());
            assert_eq!(usage_provider_last_error(&err_entry), Some(kind));
        }
        err_entry
            .extra
            .insert("last_error".into(), "secret bearer leaked".into());
        assert_eq!(usage_provider_last_error(&err_entry), None);
    }

    #[cfg(unix)]
    #[test]
    fn usage_provider_fetch_does_not_block_concurrent_gauge_writer() {
        let dir = tempfile::tempdir().unwrap();
        let started_marker = dir.path().join("provider-started");
        let release_marker = dir.path().join("provider-release");
        let payload_path = dir.path().join("capacity.json");
        std::fs::write(&payload_path, capacity_fixture().to_string()).unwrap();
        let script = capacity_script(
            dir.path(),
            &format!(
                "touch '{}'\nn=0; while [ ! -f '{}' ]; do n=$((n+1)); [ \"$n\" -lt 30000 ] || exit 98; sleep 0.02; done\ncat '{}'",
                started_marker.display(),
                release_marker.display(),
                payload_path.display()
            ),
        );
        let mut provider = capacity_provider(&payload_path);
        provider.kind = mv_config::load::UsageKind::Command;
        provider.path = None;
        provider.argv = vec![script.to_str().unwrap().into()];
        provider.timeout_ms = 600_000;
        let mut account = capacity_account();
        account.usage = Some(provider);
        let now = time::macros::datetime!(2026-12-06 00:00 UTC);

        struct ReleaseFile(PathBuf);
        impl Drop for ReleaseFile {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, "");
            }
        }
        let release = ReleaseFile(release_marker);
        let state_dir = dir.path().to_path_buf();
        let refresh_account = account.clone();
        let handle =
            std::thread::spawn(move || refresh_usage_provider(&refresh_account, &state_dir, now));

        let wait_deadline = Instant::now() + Duration::from_secs(30);
        while !started_marker.exists() {
            assert!(
                Instant::now() < wait_deadline,
                "slow fake provider never started"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let (written_tx, written_rx) = std::sync::mpsc::channel();
        let writer_state = dir.path().to_path_buf();
        let writer = std::thread::spawn(move || {
            let result = mv_state::gauge::with_locked(&writer_state, |gauges| {
                gauges.insert(
                    "other:pool".to_owned(),
                    mv_state::gauge::GaugeEntry {
                        vendor: Some("other".to_owned()),
                        percent_left: Some(88.0),
                        ..Default::default()
                    },
                );
            });
            written_tx.send(result).unwrap();
        });
        let written = written_rx.recv_timeout(Duration::from_secs(30));
        let still_parked = !handle.is_finished();
        drop(release);
        assert!(still_parked, "provider exited before its release");
        written
            .expect("gauge writer blocked while provider was parked")
            .unwrap();
        writer.join().unwrap();

        assert_eq!(handle.join().unwrap().unwrap(), UsageRefresh::Updated);
        let gauges = mv_state::gauge::load(dir.path());
        assert_eq!(gauges[&account.pool].percent_left, Some(25.0));
        assert_eq!(gauges["other:pool"].percent_left, Some(88.0));
    }

    #[test]
    fn usage_provider_rechecks_min_interval_under_lock_after_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let mut account = capacity_account();
        account.usage = Some(capacity_provider(&dir.path().join("unused.json")));
        let now = time::macros::datetime!(2026-12-06 00:00 UTC);

        let outcome = refresh_usage_provider_with(&account, dir.path(), now, |_provider| {
            // Simulate a concurrent refresh completing while our fetch was in flight.
            mv_state::gauge::with_locked(dir.path(), |gauges| {
                let mut entry = mv_state::gauge::GaugeEntry {
                    vendor: Some(account.vendor.clone()),
                    percent_left: Some(77.0),
                    observed_at: Some(mv_core::time::format_seconds_utc(now)),
                    ..Default::default()
                };
                entry.extra.insert(
                    "provider_attempted_at".into(),
                    Value::from(mv_core::time::format_seconds_utc(now)),
                );
                gauges.insert(account.pool.clone(), entry);
            })
            .unwrap();
            Ok(capacity_fixture())
        })
        .unwrap();

        assert_eq!(outcome, UsageRefresh::Throttled);
        let gauges = mv_state::gauge::load(dir.path());
        assert_eq!(
            gauges[&account.pool].percent_left,
            Some(77.0),
            "re-checked throttle under lock must keep the concurrent writer's entry"
        );
    }

    #[test]
    fn usage_provider_refresh_quarantines_corrupt_gauge_store_and_updates() {
        let dir = tempfile::tempdir().unwrap();
        let payload_path = dir.path().join("capacity.json");
        std::fs::write(&payload_path, capacity_fixture().to_string()).unwrap();
        let mut account = capacity_account();
        account.usage = Some(capacity_provider(&payload_path));
        let now = time::macros::datetime!(2026-12-06 00:00 UTC);
        let gauge_path = mv_state::gauge::store_path(dir.path());
        let quarantined = |dir: &Path| -> Vec<Vec<u8>> {
            let mut found: Vec<Vec<u8>> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("gauge-state.json.corrupt-"))
                })
                .map(|path| std::fs::read(path).unwrap())
                .collect();
            found.sort();
            found
        };

        // Already corrupt before refresh: quarantined, and the refresh lands.
        let corrupt = b"{corrupt gauge-state json";
        std::fs::write(&gauge_path, corrupt).unwrap();
        assert_eq!(
            refresh_usage_provider(&account, dir.path(), now).unwrap(),
            UsageRefresh::Updated
        );
        assert_eq!(quarantined(dir.path()), vec![corrupt.to_vec()]);
        assert_eq!(
            mv_state::gauge::load(dir.path())[&account.pool].percent_left,
            Some(25.0)
        );

        // Corrupted mid-fetch (between pre-check and locked store): the locked
        // write quarantines the new bytes too and still applies the reading.
        std::fs::remove_file(&gauge_path).unwrap();
        let mid_fetch_corrupt = b"truncated-mid-fetch{";
        let outcome = refresh_usage_provider_with(&account, dir.path(), now, |_provider| {
            std::fs::write(&gauge_path, mid_fetch_corrupt).unwrap();
            Ok(capacity_fixture())
        })
        .unwrap();
        assert_eq!(outcome, UsageRefresh::Updated);
        let mut expected = vec![corrupt.to_vec(), mid_fetch_corrupt.to_vec()];
        expected.sort();
        assert_eq!(quarantined(dir.path()), expected);
        assert_eq!(
            mv_state::gauge::load(dir.path())[&account.pool].percent_left,
            Some(25.0)
        );
    }
}
