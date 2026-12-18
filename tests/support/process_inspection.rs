//! Shared test probe: can this process run the system `ps` for its own pid?
//!
//! Cached after the first call. Tests inject a result through
//! [`skip_reason`] / [`skip_if_unavailable_into`]; there is no
//! environment-variable override, so production code cannot read one.

use std::io::Write;
use std::process::Command;
use std::sync::OnceLock;

/// Printed when a test that needs `ps` must skip.
pub const SKIP_REASON: &str = "process inspection unavailable";

static AVAILABLE: OnceLock<bool> = OnceLock::new();

/// True when `ps -p <this pid>` succeeds. Cached for the process.
pub fn available() -> bool {
    *AVAILABLE.get_or_init(probe)
}

fn probe() -> bool {
    let pid = std::process::id().to_string();
    match Command::new("ps").args(["-p", &pid]).output() {
        Ok(output) => output.status.success(),
        Err(_) => false,
    }
}

/// Why a caller that needs `ps` should skip, given an already-decided
/// probe result. `None` means the test should run.
pub fn skip_reason(available: bool) -> Option<&'static str> {
    (!available).then_some(SKIP_REASON)
}

/// Skip the calling test when `ps` cannot inspect this pid. Returns true
/// when the caller should return immediately.
pub fn skip_if_unavailable() -> bool {
    skip_if_unavailable_into(available(), std::io::stderr())
}

/// [`skip_if_unavailable`] with an injected probe result and output sink,
/// so a unit test can show the SKIP line without denying host `ps`.
pub fn skip_if_unavailable_into(available: bool, mut out: impl Write) -> bool {
    let Some(reason) = skip_reason(available) else {
        return false;
    };
    let _ = writeln!(out, "skipping: {reason}");
    true
}
