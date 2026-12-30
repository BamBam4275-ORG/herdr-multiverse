//! Subprocess execution against `$HERDR_BIN_PATH`: pane/agent reads
//! tailed at 2 MiB, every other command's stdout and all stderr capped
//! at 8 MiB with a typed error past it, timeouts and a missing binary
//! mapped to typed errors, never `sh -c`.

use std::process::{Command, ExitStatus};
use std::thread;
use std::time::Duration;

use mv_core::proc::{Capture, ChildStream, ChildStreams, GroupChild, Limits};
use serde_json::Value;

use crate::argv::{
    agent_list, HerdrCommand, DEFAULT_TIMEOUT_SECONDS, LISTING_TIMEOUT_SECONDS, MAX_OUTPUT_BYTES,
    MAX_PANE_READ_BYTES,
};
use crate::envelope::{try_json_object, CommandResult, EXIT_OK};
use crate::error::HerdrError;

/// Whether the workspace `.cargo/config.toml` (forced on for every
/// `cargo build`/`test`/`run`, card `20261103-b-1da16f`) forbids falling
/// back to a real `herdr` on PATH. Read fresh on every call, matching
/// `herdr_binary()`'s own "never cached" rule.
fn forbids_real_herdr() -> bool {
    forbids_real_herdr_from(std::env::var("MV_TEST_FORBID_REAL_HERDR").ok().as_deref())
}

fn forbids_real_herdr_from(raw: Option<&str>) -> bool {
    raw.is_some_and(|value| !value.trim().is_empty() && value.trim() != "0")
}

/// Unix keeps the original bare-token guard. Windows also recognizes paths,
/// case variants and the optional executable extension.
fn is_real_herdr_name(binary: &str) -> bool {
    #[cfg(unix)]
    {
        binary == "herdr"
    }
    #[cfg(windows)]
    {
        // Win32 also accepts trailing dots and spaces in ordinary file names.
        let name = binary
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(binary)
            .trim_end_matches(['.', ' ']);
        let name = name.rsplit(':').next().unwrap_or(name);
        name.eq_ignore_ascii_case("herdr") || name.eq_ignore_ascii_case("herdr.exe")
    }
}

/// Whether every call in this module refuses to start `binary`. For a caller
/// that has to refuse before it does anything else.
pub fn refuses_real_herdr(binary: &str) -> bool {
    is_real_herdr_name(binary) && forbids_real_herdr()
}

/// Keep the newest complete UTF-8 text within `max_bytes`.
fn tail_text(text: &str, max_bytes: usize) -> String {
    let bytes = text.as_bytes();
    if bytes.len() <= max_bytes {
        return text.to_string();
    }
    let start = bytes.len() - max_bytes;
    let mut boundary = start;
    while boundary < bytes.len() && !text.is_char_boundary(boundary) {
        boundary += 1;
    }
    text[boundary..].to_string()
}

/// Whether `argv[1..3]` names a tailed read: `agent read` or `pane read`.
/// Checked on the argv shape alone, regardless of which binary sits at
/// `argv[0]` — a diagnostic read must never retain an unbounded buffer,
/// herdr binary or not.
fn is_tailed_read(argv: &[String]) -> bool {
    argv.len() >= 3
        && matches!(
            (argv[1].as_str(), argv[2].as_str()),
            ("agent", "read") | ("pane", "read")
        )
}

fn purpose_or_default(command: &HerdrCommand) -> String {
    if command.purpose.is_empty() {
        "herdr command".to_string()
    } else {
        command.purpose.clone()
    }
}

/// Whether an ambient environment variable should be stripped before
/// spawning a child process.
///
/// Card `20261103-b-1da16f`: never let the child — fake or real — see
/// the pane this process is itself running in (`HERDR_PANE_ID`,
/// `HERDR_TAB_ID`, `HERDR_WORKSPACE_ID`, `HERDR_ENV`), nor plugin/binary
/// overrides (`HERDR_BIN_PATH`, `HERDR_PLUGIN_*`). A wrapper script that
/// needs its own `HERDR_BIN_PATH`/`MV_FAKE_HERDR_STATE` (the fixtures in
/// `council.rs`/`runner.rs`) re-`export`s them before `exec`, which
/// overrides whatever is stripped here, so this costs those fixtures
/// nothing.
///
/// Backlog `20261205-b-ea3454`: keep `HERDR_SOCKET_PATH` on Herdr calls
/// (`is_herdr`) when the caller set a custom socket, so open-agent count
/// readers (`live_seat_open_counts` / `live_open_count`) and other Herdr
/// queries target that socket instead of Herdr's default socket.
fn should_strip_env_var(key: &str, is_herdr: bool) -> bool {
    #[cfg(unix)]
    {
        key.starts_with("HERDR_") && !(is_herdr && key == "HERDR_SOCKET_PATH")
    }
    #[cfg(windows)]
    {
        mv_core::proc::environment_name_has_prefix(key, "HERDR_")
            && !(is_herdr && mv_core::proc::environment_name_eq(key, "HERDR_SOCKET_PATH"))
    }
}

/// The default-timeout decision, pulled out as a pure function so it is
/// testable without waiting on the real 30-second default: Herdr calls
/// get a bounded default when the caller passes none; anything else gets
/// no default at all.
fn effective_timeout(is_herdr: bool, requested: Option<Duration>) -> Option<Duration> {
    requested.or_else(|| {
        if is_herdr {
            Some(Duration::from_secs_f64(DEFAULT_TIMEOUT_SECONDS))
        } else {
            None
        }
    })
}

fn classify_envelope(payload: &Option<Value>, command: &HerdrCommand) -> Option<String> {
    let purpose = purpose_or_default(command);
    match payload {
        None => Some(format!("{purpose} returned non-JSON output")),
        Some(value) => match value.get("result") {
            None => Some(format!("{purpose} returned JSON without a 'result' field")),
            Some(Value::Object(_)) => None,
            Some(_) => Some(format!(
                "{purpose} returned JSON with a non-object 'result' field"
            )),
        },
    }
}

/// Attempts (including the first) and the delay between them for the
/// retryable spawn errors below. Linux clears the `ExecutableFileBusy`
/// window as soon as the other thread's `open`-for-write returns, which
/// is microseconds in practice; a handful of short sleeps absorbs that
/// without making a genuinely-busy binary (e.g. mid-upgrade) wait long
/// before surfacing `MissingBinary`. The same bounded retry also covers
/// the transient resource errors below, which clear on the same kind of
/// timescale (another process exiting, a GC freeing memory, a fd closing).
const SPAWN_RETRIES: u32 = 8;
const SPAWN_RETRY_DELAY: Duration = Duration::from_millis(15);

/// EMFILE (process-wide fd limit) and ENFILE (system-wide fd table full):
/// identical on Linux and macOS. Only Unix may compare them: on Windows the
/// same numbers are ERROR_BAD_LENGTH and ERROR_CRC, which no retry clears. `std::io::ErrorKind` has no stable variant
/// for either (nightly-only `io_error_too_many_open_files`), so these are
/// matched by raw OS error instead of pulling in a `libc` dependency for
/// two constants.
const EMFILE: i32 = 24;
const ENFILE: i32 = 23;

/// Whether `error` reports a transient host-resource shortage rather than
/// anything about the binary itself: EAGAIN/EWOULDBLOCK (`fork` out of
/// process slots), ENOMEM (`fork` out of memory), EMFILE/ENFILE (out of
/// file descriptors, process- or system-wide), or EINTR (the `fork`/`exec`
/// syscall itself was interrupted by a signal). Card `20261115-b-5d9b72`:
/// every one of these reaches `Command::spawn()` as a plain `io::Error`
/// indistinguishable in shape from a missing binary, but none of them says
/// anything about whether `binary` exists or is executable.
fn is_transient_spawn_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::OutOfMemory
    ) || (cfg!(unix) && matches!(error.raw_os_error(), Some(EMFILE) | Some(ENFILE)))
        || error.kind() == std::io::ErrorKind::Interrupted
}

/// Files registered by [`hold_open_until_spawn_retry`], keyed by the
/// binary string a spawn reports.
#[cfg(any(test, feature = "test-support"))]
static HELD_UNTIL_SPAWN_RETRY: std::sync::Mutex<Vec<(String, std::fs::File)>> =
    std::sync::Mutex::new(Vec::new());

/// Test-only: keep `file` (normally `binary` itself, opened for writing
/// so Linux `execve` reports `ExecutableFileBusy`) open until a spawn of
/// `binary` first fails with a retryable error, then close it before the
/// retry delay. A timer thread that closes the file instead must run
/// within the retry budget, which a loaded host does not guarantee.
/// Entries are keyed by `binary`, so concurrent tests using distinct
/// paths never release each other's files.
#[cfg(any(test, feature = "test-support"))]
pub fn hold_open_until_spawn_retry(binary: &str, file: std::fs::File) {
    HELD_UNTIL_SPAWN_RETRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((binary.to_string(), file));
}

#[cfg(any(test, feature = "test-support"))]
fn release_held_until_spawn_retry(binary: &str) {
    HELD_UNTIL_SPAWN_RETRY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|(held, _)| held != binary);
}

/// Start a child, of whatever type, via `spawn`, retrying a bounded number of times on
/// `ExecutableFileBusy` (Linux ETXTBSY, see below) or a transient
/// resource shortage (`is_transient_spawn_error`), and classifying
/// whatever error survives the retry budget. `binary` is still open for
/// writing in another process at the instant of `exec` in the
/// `ExecutableFileBusy` case: in this workspace that other process is
/// almost always a concurrent test thread's own fake-binary helper — it
/// `fs::write`s a `#!/bin/sh` script and `fork()`s to exec it, and any
/// *other* thread's `fork()` in that same window inherits the first
/// thread's still-open write fd, which keeps the file busy until that
/// child execs or exits, regardless of which binary the child itself is
/// about to run. Renaming the script into place after closing it would
/// not help: the race is on the inherited fd, not on the path, so a
/// second `open` under the final name can still land inside someone
/// else's write window. A real Herdr install mid-upgrade hits the
/// identical error for the identical reason, so retrying here protects
/// both.
///
/// A busy binary that is still busy once the retries are spent becomes
/// [`HerdrError::MissingBinary`], same as before this retried transient
/// errors too: the busy case has always surfaced that way, and nothing
/// here changes what a genuinely-stuck install reports. A transient
/// resource error that is still failing once the retries are spent
/// becomes [`HerdrError::SpawnFailed`] instead — not `MissingBinary`,
/// because the binary was never the problem. Any other spawn error
/// (`NotFound`, `PermissionDenied`, ...) returns `MissingBinary`
/// immediately, with no retry: those are real install/PATH problems, not
/// ones that clear on their own.
pub fn spawn_with_retry<T>(
    mut spawn: impl FnMut() -> std::io::Result<T>,
    binary: &str,
) -> Result<T, HerdrError> {
    for attempt in 1..=SPAWN_RETRIES {
        let source = match spawn() {
            Ok(child) => return Ok(child),
            Err(source) => source,
        };
        let retryable = source.kind() == std::io::ErrorKind::ExecutableFileBusy
            || is_transient_spawn_error(&source);
        if retryable && attempt < SPAWN_RETRIES {
            #[cfg(any(test, feature = "test-support"))]
            release_held_until_spawn_retry(binary);
            thread::sleep(SPAWN_RETRY_DELAY);
            continue;
        }
        return Err(if is_transient_spawn_error(&source) {
            HerdrError::SpawnFailed {
                binary: binary.to_string(),
                source,
            }
        } else {
            HerdrError::MissingBinary {
                binary: binary.to_string(),
                source,
            }
        });
    }
    unreachable!("loop always returns on its last iteration")
}

/// `command`'s argv as a process to start, with the name of its binary.
fn child_command(command: &HerdrCommand) -> Result<(String, Command), HerdrError> {
    let binary = command.argv.first().cloned().unwrap_or_default();
    if refuses_real_herdr(&binary) {
        return Err(HerdrError::RealHerdrForbidden {
            purpose: purpose_or_default(command),
        });
    }
    let mut child_command = Command::new(&binary);
    child_command.args(command.argv.iter().skip(1));
    Ok((binary, child_command))
}

/// Run one Herdr command and capture its result.
///
/// No shell, ever: the argv vector goes straight to `exec`, so nothing
/// can be word-split or glob-expanded into a different command than the
/// one built, and there is no pipeline whose exit status could mask the
/// binary's own.
///
/// `command.stdin`, when set, is fed to the child exactly as given;
/// `None` behaves as if no stdin were piped at all, rather than
/// inheriting this process's stdin.
///
/// Herdr calls get a bounded default subprocess timeout
/// ([`DEFAULT_TIMEOUT_SECONDS`]) unless `timeout` is given; callers may
/// pass a longer timeout only for a documented slower operation. A
/// missing or non-executable binary becomes [`HerdrError::MissingBinary`]
/// rather than a raw OS error; a transient host-resource shortage that
/// outlasts the bounded spawn retry becomes [`HerdrError::SpawnFailed`]
/// instead, since the binary was never the problem. An elapsed timeout
/// becomes
/// [`HerdrError::Timeout`]: a hung `herdr agent prompt` must leave a
/// typed trace of its own failure, not a silent hang indistinguishable
/// from a dispatch still in progress. A zero-exit reply that is
/// non-JSON or lacks `result` is *not* raised — it comes back as a
/// `CommandResult` with `protocol_error` set, so a fleet reader cannot
/// mistake it for an empty listing but a caller can still inspect it.
pub fn run(command: &HerdrCommand, timeout: Option<Duration>) -> Result<CommandResult, HerdrError> {
    let (binary, mut child_command) = child_command(command)?;
    // `vars_os`, not `vars`: the latter panics on any variable that is not
    // valid Unicode, however unrelated to Herdr. A lossy name still has its
    // `HERDR_` prefix, and never equals an exact name it did not have.
    for (key, _) in std::env::vars_os() {
        if should_strip_env_var(&key.to_string_lossy(), command.is_herdr) {
            child_command.env_remove(key);
        }
    }
    capture(command, timeout, &binary, child_command)
}

/// [`run`], but Herdr sees every `HERDR_*` variable of this process. Only for
/// a command Herdr itself started for a plugin: there they name the session
/// and the workspace the user is in, and Herdr acts on them.
pub fn run_with_caller_environment(
    command: &HerdrCommand,
    timeout: Option<Duration>,
) -> Result<CommandResult, HerdrError> {
    let (binary, child_command) = child_command(command)?;
    capture(command, timeout, &binary, child_command)
}

/// Give this process's environment, terminal and output to one Herdr command
/// and wait for it, without a time limit. `command.stdin` is not used. For the
/// last step of a plugin command, whose answer is Herdr's own.
pub fn hand_over(command: &HerdrCommand) -> Result<ExitStatus, HerdrError> {
    let (binary, mut child_command) = child_command(command)?;
    spawn_with_retry(|| child_command.spawn(), &binary)?
        .wait()
        .map_err(|source| HerdrError::SpawnFailed { binary, source })
}

/// The part of [`run`] behind the choice of environment.
fn capture(
    command: &HerdrCommand,
    timeout: Option<Duration>,
    binary: &str,
    mut child_command: Command,
) -> Result<CommandResult, HerdrError> {
    let is_herdr = command.is_herdr;
    let timeout_budget = effective_timeout(is_herdr, timeout);
    let streams = ChildStreams::capture(if command.stdin.is_some() {
        ChildStream::Piped
    } else {
        ChildStream::Null
    });
    // Its own process group, so a timeout can kill grandchildren (a hung
    // `herdr` that exec'd a pager, or a test stub that `sleep`s) without
    // signalling this process's group.
    let child = spawn_with_retry(|| GroupChild::spawn(&mut child_command, streams), binary)?;
    // Pane/agent reads only ever want the latest state, so dropping their
    // oldest bytes is fine. A JSON listing cut at an arbitrary byte is
    // invalid JSON, not a smaller valid one, so everything else reports an
    // overrun instead (card `20261103-b-57c876`).
    let output = child
        .finish(
            command.stdin.clone().map(String::into_bytes),
            Limits {
                timeout: timeout_budget,
                term_grace: Duration::ZERO,
                stdout: if is_tailed_read(&command.argv) {
                    Capture::Last(MAX_PANE_READ_BYTES)
                } else {
                    Capture::First(MAX_OUTPUT_BYTES)
                },
                stderr: Capture::First(MAX_OUTPUT_BYTES),
            },
        )
        .map_err(|source| HerdrError::SpawnFailed {
            binary: binary.to_owned(),
            source,
        })?;

    // A size overrun must win over a timeout: a slow-to-drain pipe under
    // load can let the timeout fire after the cap was already exceeded
    // (the kill only stops the child, it doesn't undo the cap
    // having been hit), and that must still report `OutputTooLarge`, not
    // a `Timeout` that hides the real reason the child never finished.
    if output.truncated {
        return Err(HerdrError::OutputTooLarge {
            purpose: purpose_or_default(command),
            limit_bytes: MAX_OUTPUT_BYTES,
        });
    }

    let Some(status) = output.status else {
        return Err(HerdrError::Timeout {
            purpose: purpose_or_default(command),
            timeout_secs: timeout_budget.unwrap_or_default().as_secs_f64(),
        });
    };

    let mut stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    if is_tailed_read(&command.argv) {
        // Normalize once at the screen-read boundary, before exact comparisons
        // in callers. Keep standalone CR (terminal cursor movement) intact.
        #[cfg(windows)]
        {
            stdout = stdout.replace("\r\n", "\n");
        }
        stdout = tail_text(&stdout, MAX_PANE_READ_BYTES);
    }

    let returncode = status.code().unwrap_or(-1);
    let payload = try_json_object(&stdout);

    let protocol_error = if is_herdr && command.expects_json && returncode == EXIT_OK {
        classify_envelope(&payload, command)
    } else {
        None
    };

    Ok(CommandResult {
        argv: command.argv.clone(),
        returncode,
        stdout,
        stderr,
        payload,
        protocol_error,
    })
}

/// Why a live `herdr agent list` could not be used, after at most one retry.
///
/// `Display` is the `<kind>` inserted after `Herdr unreachable` on accounts
/// and dispatch. Card `20261209-b-648fa2`: the caller sees the kind of the
/// last attempt, never the first.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AgentListError {
    /// The subprocess did not return within [`LISTING_TIMEOUT_SECONDS`]
    /// (or the override passed to [`list_agents_with`]).
    Timeout { timeout_secs: f64 },
    /// Herdr ran and exited non-zero (socket down, CLI error, …).
    NonZeroExit,
    /// Zero-exit reply that was not a JSON object with a `result` object,
    /// or a typed envelope/output error from [`run`].
    Protocol,
    /// The binary could not be spawned: missing, not executable, a
    /// transient host-resource shortage, or the real-herdr fallback
    /// forbidden in tests.
    Spawn,
    /// A valid envelope whose `result.agents` was missing or not an array.
    /// An empty array is a real roster, not this error.
    MissingAgents,
}

impl std::fmt::Display for AgentListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout { timeout_secs } => {
                write!(f, "timeout after {timeout_secs}s")
            }
            Self::NonZeroExit => f.write_str("non-zero exit"),
            Self::Protocol => f.write_str("protocol error"),
            Self::Spawn => f.write_str("spawn error"),
            Self::MissingAgents => f.write_str("missing agents array"),
        }
    }
}

/// A listing failure with the last attempt's diagnostic, for user-facing
/// surfaces that need more than the copyable [`AgentListError`] kind.
#[derive(Debug, Clone, PartialEq)]
pub struct AgentListFailure {
    /// Stable classification shared with admission and count callers.
    pub kind: AgentListError,
    /// Herdr's message when it completed non-zero with diagnostic output.
    pub detail: Option<String>,
}

impl From<AgentListError> for AgentListFailure {
    fn from(kind: AgentListError) -> Self {
        Self { kind, detail: None }
    }
}

impl std::fmt::Display for AgentListFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.kind)?;
        if let Some(detail) = &self.detail {
            write!(f, ": {detail}")?;
        }
        Ok(())
    }
}

/// [`list_agents`] with the last non-zero attempt's diagnostic retained.
/// Retry timing and roster validation are identical to [`list_agents`].
pub fn list_agents_detailed() -> Result<CommandResult, AgentListFailure> {
    list_agents_detailed_with(
        Duration::from_secs_f64(LISTING_TIMEOUT_SECONDS),
        LISTING_RETRY_BACKOFF,
    )
}

/// Backoff between the first failed `agent list` and the single retry.
const LISTING_RETRY_BACKOFF: Duration = Duration::from_millis(250);

/// One `herdr agent list` with [`LISTING_TIMEOUT_SECONDS`], retried once
/// after `LISTING_RETRY_BACKOFF` (250 ms) if the first attempt is unusable.
///
/// `accounts` and per-seat open counts use this so a single transient
/// failure does not paint every seat unreachable. Admission under the
/// fleet lock must not: use [`list_agents_fresh`].
pub fn list_agents() -> Result<CommandResult, AgentListError> {
    list_agents_with(
        Duration::from_secs_f64(LISTING_TIMEOUT_SECONDS),
        LISTING_RETRY_BACKOFF,
    )
}

/// One `herdr agent list` with [`LISTING_TIMEOUT_SECONDS`] and no retry.
///
/// [`list_agents`] retries a transient failure after a short backoff so
/// `accounts` and per-seat counts can recover. Admission under the fleet
/// lock must not: a failed first attempt fails closed (every recorded
/// task stays occupied), and a retry that then succeeds can return a
/// roster that omits a pane another drain just created.
pub fn list_agents_fresh() -> Result<CommandResult, AgentListError> {
    list_agents_once(Duration::from_secs_f64(LISTING_TIMEOUT_SECONDS))
        .map_err(|failure| failure.kind)
}

/// [`list_agents`] with an explicit timeout and retry backoff so tests can
/// cover a timeout without waiting out the production 10s bound.
pub fn list_agents_with(
    timeout: Duration,
    backoff: Duration,
) -> Result<CommandResult, AgentListError> {
    list_agents_detailed_with(timeout, backoff).map_err(|failure| failure.kind)
}

fn list_agents_detailed_with(
    timeout: Duration,
    backoff: Duration,
) -> Result<CommandResult, AgentListFailure> {
    match list_agents_once(timeout) {
        Ok(result) => Ok(result),
        Err(_) => {
            thread::sleep(backoff);
            list_agents_once(timeout)
        }
    }
}

fn list_agents_once(timeout: Duration) -> Result<CommandResult, AgentListFailure> {
    match run(&agent_list(), Some(timeout)) {
        Err(HerdrError::Timeout { timeout_secs, .. }) => {
            Err(AgentListError::Timeout { timeout_secs }.into())
        }
        Err(
            HerdrError::MissingBinary { .. }
            | HerdrError::SpawnFailed { .. }
            | HerdrError::RealHerdrForbidden { .. },
        ) => Err(AgentListError::Spawn.into()),
        Err(HerdrError::MalformedEnvelope { .. } | HerdrError::OutputTooLarge { .. }) => {
            Err(AgentListError::Protocol.into())
        }
        Ok(result) => {
            let detail = (result.returncode != EXIT_OK
                && (!result.stderr.trim().is_empty() || !result.stdout.trim().is_empty()))
            .then(|| result.message());
            classify_agent_list_result(result).map_err(|kind| AgentListFailure { kind, detail })
        }
    }
}

fn classify_agent_list_result(result: CommandResult) -> Result<CommandResult, AgentListError> {
    if result.protocol_error.is_some() {
        return Err(AgentListError::Protocol);
    }
    if result.returncode != EXIT_OK {
        return Err(AgentListError::NonZeroExit);
    }
    let has_agents = result
        .payload
        .as_ref()
        .and_then(|payload| payload.get("result"))
        .and_then(|value| value.get("agents"))
        .and_then(Value::as_array)
        .is_some();
    if !has_agents {
        return Err(AgentListError::MissingAgents);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::argv::test_support::HerdrBinPathGuard;
    #[cfg(unix)]
    use std::time::Instant;

    #[cfg(unix)]
    fn echo(text: &str) -> HerdrCommand {
        HerdrCommand::new(vec!["/bin/echo".to_string(), text.to_string()])
    }

    /// A timestamp alone collides when two tests race this call within the
    /// same clock tick (observed: concurrent `fake_herdr_printing` callers
    /// landing on the same path, one test's cleanup deleting the script out
    /// from under the other's spawn, surfacing as `MissingBinary` rather
    /// than the error either test was asserting on). The counter guarantees
    /// every call in this process gets a distinct suffix regardless of
    /// clock resolution.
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

    #[cfg(unix)]
    fn fake_herdr_dir() -> std::path::PathBuf {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join("target/fake-herdr/mv-herdr");
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    #[cfg(unix)]
    fn make_executable(path: &std::path::Path) {
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    /// Write a throwaway `#!/bin/sh` script with a literal, trusted body
    /// and return its path inside this worktree's ignored target directory.
    /// `write` closes the writable descriptor before a test can spawn it.
    #[cfg(unix)]
    fn fake_herdr_script(body: &str) -> std::path::PathBuf {
        let mut path = fake_herdr_dir();
        path.push(format!(
            "mv-herdr-test-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        make_executable(&path);
        path
    }

    // --- effective_timeout (pure) --------------------------------------

    #[test]
    fn herdr_calls_get_the_bounded_default_timeout() {
        assert_eq!(
            effective_timeout(true, None),
            Some(Duration::from_secs_f64(DEFAULT_TIMEOUT_SECONDS))
        );
    }

    #[test]
    fn non_herdr_calls_get_no_default_timeout() {
        assert_eq!(effective_timeout(false, None), None);
    }

    #[test]
    fn an_explicit_timeout_always_wins() {
        let requested = Some(Duration::from_secs(5));
        assert_eq!(effective_timeout(true, requested), requested);
        assert_eq!(effective_timeout(false, requested), requested);
    }

    // --- run(), against a real subprocess -------------------------------

    // --- spawn_with_retry, against an injected seam (no real fork
    // exhaustion: these drive the classification directly, never by
    // actually starving the OS of process slots, memory, or fds) --------

    /// EAGAIN on every attempt must exhaust the retry budget and surface
    /// as the new transient error, never as `MissingBinary` — the bug
    /// this card fixes was every non-busy spawn error collapsing into
    /// "missing binary", which sent an operator chasing an install/PATH
    /// problem that was never there.
    #[test]
    fn spawn_with_retry_surfaces_spawn_failed_when_eagain_never_clears() {
        let mut calls = 0u32;
        let error = spawn_with_retry::<GroupChild>(
            || {
                calls += 1;
                Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            },
            "/bin/herdr",
        )
        .unwrap_err();
        assert_eq!(calls, SPAWN_RETRIES);
        match error {
            HerdrError::SpawnFailed { binary, .. } => assert_eq!(binary, "/bin/herdr"),
            other => panic!("expected SpawnFailed, got {other:?}"),
        }
    }

    /// Every other transient error this card names classifies the same
    /// way: retried, then `SpawnFailed` once the budget is spent. EMFILE
    /// and ENFILE are raw OS errors, not an `ErrorKind` variant (see
    /// `is_transient_spawn_error`'s doc comment), so these are built with
    /// `from_raw_os_error` rather than `ErrorKind::from`.
    #[test]
    fn spawn_with_retry_classifies_every_named_transient_kind_as_spawn_failed() {
        let make_errors: &[fn() -> std::io::Error] = &[
            || std::io::Error::from(std::io::ErrorKind::WouldBlock),
            || std::io::Error::from(std::io::ErrorKind::OutOfMemory),
            || std::io::Error::from(std::io::ErrorKind::Interrupted),
            #[cfg(unix)]
            || std::io::Error::from_raw_os_error(EMFILE),
            #[cfg(unix)]
            || std::io::Error::from_raw_os_error(ENFILE),
        ];
        for make_error in make_errors {
            let error =
                spawn_with_retry::<GroupChild>(|| Err(make_error()), "/bin/herdr").unwrap_err();
            assert!(
                matches!(error, HerdrError::SpawnFailed { .. }),
                "{:?} should classify as SpawnFailed, got {error:?}",
                make_error()
            );
        }
    }

    /// `NotFound` is a real missing binary and must stay `MissingBinary`,
    /// unchanged, with no retry at all — and the same for
    /// `PermissionDenied`, which this codebase already treats as "missing"
    /// (see `run_errors_when_the_binary_is_not_executable` below).
    #[test]
    fn spawn_with_retry_keeps_not_found_and_permission_denied_as_missing_binary() {
        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::PermissionDenied,
        ] {
            let mut calls = 0u32;
            let error = spawn_with_retry::<GroupChild>(
                || {
                    calls += 1;
                    Err(std::io::Error::from(kind))
                },
                "/no/such/binary-xyz",
            )
            .unwrap_err();
            assert_eq!(calls, 1, "{kind:?} must not be retried");
            assert!(
                matches!(error, HerdrError::MissingBinary { .. }),
                "{kind:?} should classify as MissingBinary, got {error:?}"
            );
        }
    }

    /// Reproduces the ETXTBSY window directly — holding the script open
    /// for writing is exactly what makes Linux's `execve` return
    /// `ExecutableFileBusy`, the same condition a racing `fork()` leaves
    /// behind by inheriting another thread's write fd. Linux-only: unlike
    /// Linux, opening a file for writing does not make `exec` of it fail
    /// on macOS, so this would pass vacuously (never observe the busy
    /// error at all) on the non-Linux hosts this workspace develops on,
    /// which is why CI's `rust:*` Linux container is what actually
    /// exercises `spawn_with_retry`'s retry arm.
    ///
    /// The write fd closes on the first retryable spawn error
    /// ([`hold_open_until_spawn_retry`]), not after a timer: the first
    /// attempt always sees the busy binary, and only a retry can succeed.
    #[test]
    #[cfg(target_os = "linux")]
    fn run_retries_past_a_transient_executable_file_busy_and_still_succeeds() {
        let script = fake_herdr_script("printf 'ok\\n'");
        let binary = script.to_string_lossy().into_owned();
        let held_open = std::fs::OpenOptions::new()
            .write(true)
            .open(&script)
            .unwrap();
        hold_open_until_spawn_retry(&binary, held_open);

        let command = HerdrCommand::new(vec![binary]);
        let result = run(&command, None);
        std::fs::remove_file(&script).ok();

        let result = result.unwrap();
        assert!(result.ok(), "{result:?}");
        assert_eq!(result.stdout, "ok\n");
    }

    /// Flag parsing is pure; integration tests put a trace-writing executable
    /// behind every guarded name before testing run() itself.
    #[test]
    fn forbidden_setting_and_bare_name_are_recognized() {
        assert!(forbids_real_herdr_from(Some("1")));
        assert!(!forbids_real_herdr_from(Some("0")));
        assert!(!forbids_real_herdr_from(Some("")));
        assert!(!forbids_real_herdr_from(Some("  ")));
        assert!(!forbids_real_herdr_from(None));
        assert!(is_real_herdr_name("herdr"));
    }

    #[test]
    // Unix executable mode bits have no Windows counterpart; Windows checks
    // .cmd/.bat refusal and invalid images in the integration suite.
    #[cfg(unix)]
    fn run_errors_when_the_binary_is_not_executable() {
        let mut path = fake_herdr_dir();
        path.push(format!(
            "mv-herdr-test-not-executable-{}",
            std::process::id()
        ));
        std::fs::write(&path, "#!/bin/sh\necho hi\n").unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o644);
        std::fs::set_permissions(&path, perms).unwrap();

        let expected = path.to_string_lossy().into_owned();
        let command = HerdrCommand::new(vec![expected.clone()]);
        let error = run(&command, None).unwrap_err();
        std::fs::remove_file(&path).ok();

        assert!(matches!(error, HerdrError::MissingBinary { .. }));
        assert!(error.to_string().contains(expected.as_str()));
    }

    #[cfg(unix)]
    fn process_state(pid: u32) -> Option<String> {
        let output = Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "state="])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if state.is_empty() {
            None
        } else {
            Some(state)
        }
    }

    /// Timed attempts `a_timeout_kills_grandchild_processes_and_leaves_no_zombie`
    /// makes before concluding the host is too loaded to schedule its
    /// script at all. The budget doubles each time from 2s, so the last
    /// attempt allows 32s and the whole test is bounded at about a minute.
    #[cfg(unix)]
    const TIMEOUT_KILL_ATTEMPTS: u32 = 5;

    /// Both pids the script recorded, or `None` if it was killed before
    /// completing the write. Only a fully written file (two lines, each
    /// newline-terminated) counts: a pid cut short mid-write would parse
    /// as some unrelated, much smaller pid.
    #[cfg(unix)]
    fn recorded_pids(pidfile: &std::path::Path) -> Option<(u32, u32)> {
        let recorded = std::fs::read_to_string(pidfile).ok()?;
        if !recorded.ends_with('\n') {
            return None;
        }
        let mut pids = recorded.lines().map(|line| line.parse::<u32>().ok());
        match (pids.next(), pids.next(), pids.next()) {
            (Some(Some(parent)), Some(Some(grandchild)), None) => Some((parent, grandchild)),
            _ => None,
        }
    }

    #[test]
    // ps states, Unix process groups and zombies are Unix-only. The Windows
    // integration test observes a running grandchild through its socket.
    #[cfg(unix)]
    fn a_timeout_kills_grandchild_processes_and_leaves_no_zombie() {
        // Cards `20261116-b-20fd84` and `20261119-b-c51fd8`: `run` starts
        // its timeout clock the instant `spawn()` returns, before the OS
        // has necessarily given the new process a single timeslice, so no
        // fixed or measured budget can guarantee the script forks `sleep`
        // and writes the pidfile before the timeout fires — a fixed 2s and
        // then 4x a measured fork-and-write latency both still lost that
        // race at load 25+. An attempt where the pidfile is incomplete is
        // therefore not a failure of the kill path (it still ran; there
        // was just no grandchild yet to prove anything about), only an
        // unmet precondition: discard it and retry with double the budget.
        // The kill/no-zombie assertions below only ever run on an attempt
        // whose grandchild provably existed before the timeout, so load
        // can cost this test retries but can never make it assert on a
        // run that didn't exercise the grandchild kill.
        let mut budget = Duration::from_secs(2);
        let mut pids = None;
        for _ in 0..TIMEOUT_KILL_ATTEMPTS {
            let suffix = unique_suffix();
            let mut pidfile = fake_herdr_dir();
            pidfile.push(format!("mv-herdr-pgid-{}-{suffix}", std::process::id()));
            let script = fake_herdr_script(&format!(
                "sleep 60 &\nprintf '%s\\n%s\\n' \"$$\" \"$!\" > '{}'\nwait\n",
                pidfile.display()
            ));
            let command = HerdrCommand::new(vec![script.to_string_lossy().into_owned()]);
            let error = run(&command, Some(budget)).unwrap_err();
            let recorded = recorded_pids(&pidfile);
            std::fs::remove_file(&script).ok();
            std::fs::remove_file(&pidfile).ok();
            assert!(matches!(error, HerdrError::Timeout { .. }));
            if recorded.is_some() {
                pids = recorded;
                break;
            }
            budget *= 2;
        }
        let (parent, grandchild) = pids.unwrap_or_else(|| {
            panic!(
                "host never scheduled the script far enough to fork `sleep` and record its \
                 pids in {TIMEOUT_KILL_ATTEMPTS} attempts (last budget {:?}) — too loaded to \
                 exercise the timeout-kill path at all right now",
                budget / 2
            )
        });

        // Card `20261212-b-dd1ba7`: up to 30s for a loaded host to finish
        // the kill (the grandchild's own `sleep 60` still outlasts it, so a
        // missed kill fails), checking for a zombie on every poll.
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
            let parent_state = process_state(parent);
            let child_state = process_state(grandchild);
            for (pid, state) in [(parent, &parent_state), (grandchild, &child_state)] {
                if state.as_deref().is_some_and(|s| s.starts_with('Z')) {
                    panic!("pid {pid} is a zombie ({state:?})");
                }
            }
            if parent_state.is_none() && child_state.is_none() {
                return;
            }
        }
        panic!(
            "timeout left processes running: parent={parent} ({:?}) grandchild={grandchild} ({:?})",
            process_state(parent),
            process_state(grandchild)
        );
    }

    /// Finding A11: `std::env::vars()` panics on the first variable whose
    /// value is not valid Unicode, which took every Herdr call down with it.
    #[test]
    // Unix non-Unicode bytes; Windows tests an unpaired UTF-16 surrogate.
    #[cfg(unix)]
    fn run_survives_a_non_unicode_environment_variable() {
        use std::os::unix::ffi::OsStrExt;
        const NAME: &str = "MV_TEST_NON_UNICODE_VALUE";
        let _guard = HerdrBinPathGuard::unset();
        std::env::set_var(NAME, std::ffi::OsStr::from_bytes(b"caf\xe9"));
        let result = std::panic::catch_unwind(|| run(&echo("still runs"), None));
        std::env::remove_var(NAME);
        let result = result.expect("run must not panic").unwrap();
        assert_eq!(result.stdout, "still runs\n");
    }

    #[test]
    fn should_strip_env_var_keeps_socket_path_only_for_herdr_calls() {
        assert!(!should_strip_env_var("HERDR_SOCKET_PATH", true));
        assert!(should_strip_env_var("HERDR_SOCKET_PATH", false));

        for key in [
            "HERDR_PANE_ID",
            "HERDR_TAB_ID",
            "HERDR_WORKSPACE_ID",
            "HERDR_ENV",
            "HERDR_BIN_PATH",
            "HERDR_PLUGIN_STATE_DIR",
        ] {
            assert!(should_strip_env_var(key, true), "{key} must be stripped");
            assert!(should_strip_env_var(key, false), "{key} must be stripped");
        }

        assert!(!should_strip_env_var("PATH", true));
        assert!(!should_strip_env_var("HOME", false));
    }

    /// Fails if Unix loses case sensitivity or Windows lets mixed-case Herdr
    /// overrides through. Values, command names and JSON keys stay sensitive.
    #[test]
    fn environment_comparisons_follow_the_host_rules() {
        assert_eq!(should_strip_env_var("herdr_pane_id", true), cfg!(windows));
        assert!(!should_strip_env_var("Herdr_Socket_Path", true));
        assert_eq!(
            should_strip_env_var("Herdr_Socket_Path", false),
            cfg!(windows)
        );
        assert!(!should_strip_env_var("HERDRISH_PATH", true));
    }

    /// Windows' numeric 23/24 errors are not Unix fd exhaustion.
    #[test]
    #[cfg(windows)]
    fn windows_error_numbers_do_not_trigger_unix_resource_retries() {
        for number in [EMFILE, ENFILE] {
            let mut calls = 0;
            let result = spawn_with_retry::<()>(
                || {
                    calls += 1;
                    Err(std::io::Error::from_raw_os_error(number))
                },
                "fake",
            );
            assert!(matches!(result, Err(HerdrError::MissingBinary { .. })));
            assert_eq!(calls, 1);
        }
    }

    #[test]
    fn real_binary_name_matching_keeps_the_unix_bare_token_contract() {
        assert!(is_real_herdr_name("herdr"));
        for name in [
            "herdr.exe",
            "Herdr",
            "HERDR.EXE",
            "/fake/herdr",
            "C:\\fake\\HERDR.EXE",
        ] {
            assert_eq!(is_real_herdr_name(name), cfg!(windows), "{name}");
        }
        assert!(!is_real_herdr_name("fake-herdr.exe"));
    }
}
