//! Shared test probe: can this process run the system `ps` for its own pid?
//!
//! Cached after the first call. Tests inject a result through
//! [`skip_reason`] / [`skip_if_unavailable_into`]; there is no
//! environment-variable override, so production code cannot read one.
//!
//! [`REQUIRE_ENV`] can only make a missing capability stricter, never
//! available: when it names [`CAPABILITY`] (or `all`), a caller that would
//! skip panics instead. Authority runs (CI, the Nexus verify run) set it so
//! a host that lost `ps` fails rather than passing silently. See
//! `docs/configuration.md`, "Requiring test capabilities".

use std::io::Write;
use std::process::Command;
use std::sync::OnceLock;

/// Printed when a test that needs `ps` must skip.
pub const SKIP_REASON: &str = "process inspection unavailable";

/// This probe's name in [`REQUIRE_ENV`].
pub const CAPABILITY: &str = "process-inspection";

/// Comma list of capability names, or `all`, that must not skip.
pub const REQUIRE_ENV: &str = "MV_REQUIRE_CAPABILITIES";

/// Every name [`REQUIRE_ENV`] accepts besides `all`; kept in step with
/// `non_utf8_names.rs` and `conformance/process_inspection.py`.
const KNOWN_CAPABILITIES: [&str; 2] = ["process-inspection", "non-utf8-names"];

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

/// Whether a [`REQUIRE_ENV`] value requires [`CAPABILITY`]. Panics on an
/// unknown name, so a typo cannot quietly turn the requirement off.
pub fn requires(value: Option<&str>) -> bool {
    let mut required = false;
    for name in value.unwrap_or("").split(',').map(str::trim) {
        match name {
            "" => {}
            "all" | CAPABILITY => required = true,
            name if KNOWN_CAPABILITIES.contains(&name) => {}
            name => panic!(
                "{REQUIRE_ENV}: unknown capability `{name}` (expected `all` or a \
                 comma list of {KNOWN_CAPABILITIES:?})"
            ),
        }
    }
    required
}

fn require_env() -> Option<String> {
    std::env::var_os(REQUIRE_ENV).map(|value| {
        value
            .into_string()
            .unwrap_or_else(|value| panic!("{REQUIRE_ENV}={value:?} is not UTF-8"))
    })
}

/// Skip the calling test when `ps` cannot inspect this pid. Returns true
/// when the caller should return immediately. Panics instead when
/// [`REQUIRE_ENV`] requires this capability.
pub fn skip_if_unavailable() -> bool {
    skip_or_require_into(available(), require_env().as_deref(), std::io::stderr())
}

/// [`skip_if_unavailable`] with an injected probe result and output sink,
/// so a unit test can show the SKIP line without denying host `ps`. Never
/// reads [`REQUIRE_ENV`].
pub fn skip_if_unavailable_into(available: bool, out: impl Write) -> bool {
    skip_or_require_into(available, None, out)
}

/// [`skip_if_unavailable_into`] with an injected [`REQUIRE_ENV`] value:
/// unavailable and required panics, naming the capability and variable.
pub fn skip_or_require_into(available: bool, require: Option<&str>, mut out: impl Write) -> bool {
    let Some(reason) = skip_reason(available) else {
        return false;
    };
    assert!(
        !requires(require),
        "{reason}: {REQUIRE_ENV} requires `{CAPABILITY}` on this host"
    );
    let _ = writeln!(out, "skipping: {reason}");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_requirement_skips_an_unavailable_capability() {
        for unset in [None, Some(""), Some("non-utf8-names")] {
            let mut output = Vec::new();
            assert!(skip_or_require_into(false, unset, &mut output), "{unset:?}");
            assert_eq!(output, b"skipping: process inspection unavailable\n");
        }
    }

    #[test]
    #[should_panic(
        expected = "process inspection unavailable: MV_REQUIRE_CAPABILITIES requires \
                    `process-inspection` on this host"
    )]
    fn required_and_unavailable_panics_naming_capability_and_variable() {
        skip_or_require_into(false, Some("process-inspection"), Vec::new());
    }

    #[test]
    #[should_panic(expected = "MV_REQUIRE_CAPABILITIES requires `process-inspection`")]
    fn all_requires_process_inspection() {
        skip_or_require_into(false, Some("all"), Vec::new());
    }

    #[test]
    fn required_and_available_runs_normally() {
        for require in [None, Some("process-inspection"), Some("all")] {
            let mut output = Vec::new();
            assert!(!skip_or_require_into(true, require, &mut output));
            assert!(output.is_empty());
        }
    }

    #[test]
    fn requirement_list_parses_names_and_spacing() {
        assert!(!requires(None));
        assert!(!requires(Some("")));
        assert!(!requires(Some("non-utf8-names")));
        assert!(requires(Some("all")));
        assert!(requires(Some("process-inspection")));
        assert!(requires(Some(" non-utf8-names , process-inspection ")));
    }

    #[test]
    #[should_panic(expected = "MV_REQUIRE_CAPABILITIES: unknown capability `process-inspecton`")]
    fn unknown_capability_name_panics() {
        requires(Some("process-inspecton"));
    }
}
