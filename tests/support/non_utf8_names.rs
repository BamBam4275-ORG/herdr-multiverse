//! Cached test probe for filesystems that accept non-UTF-8 filenames.
//!
//! [`REQUIRE_ENV`] can only make a missing capability stricter, never
//! available: when it names [`CAPABILITY`] (or `all`), a caller that would
//! skip panics instead. macOS filesystems reject these names, so a darwin
//! authority run lists `process-inspection` only. See
//! `docs/configuration.md`, "Requiring test capabilities".

use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::OnceLock;

pub const SKIP_REASON: &str = "non-UTF-8 filenames unavailable";

/// This probe's name in [`REQUIRE_ENV`].
pub const CAPABILITY: &str = "non-utf8-names";

/// Comma list of capability names, or `all`, that must not skip.
pub const REQUIRE_ENV: &str = "MV_REQUIRE_CAPABILITIES";

/// Every name [`REQUIRE_ENV`] accepts besides `all`; kept in step with
/// `process_inspection.rs` and `conformance/process_inspection.py`.
const KNOWN_CAPABILITIES: [&str; 2] = ["process-inspection", "non-utf8-names"];

static AVAILABLE: OnceLock<io::Result<bool>> = OnceLock::new();

/// Probe once; unexpected filesystem errors must fail the calling test.
pub fn available() -> bool {
    *AVAILABLE
        .get_or_init(|| probe_with(|path| std::fs::write(path, b"probe")))
        .as_ref()
        .expect("could not probe non-UTF-8 filenames")
}

fn probe_with(create: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<bool> {
    let temp = tempfile::Builder::new()
        .prefix("mv-non-utf8-names-")
        .tempdir()?;
    let name = temp.path().join(std::ffi::OsStr::from_bytes(b"bad-\xff"));
    let result = match create(&name) {
        Ok(()) => Ok(true),
        Err(error)
            if [
                rustix::io::Errno::PERM.raw_os_error(),
                rustix::io::Errno::ACCESS.raw_os_error(),
                rustix::io::Errno::ILSEQ.raw_os_error(),
            ]
            .contains(&error.raw_os_error().unwrap_or(0)) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    };
    // Check cleanup even after an unavailable capability or another error.
    temp.close()?;
    result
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

/// Skip when the filesystem rejects non-UTF-8 names; panics instead when
/// [`REQUIRE_ENV`] requires this capability.
pub fn skip_if_unavailable() -> bool {
    skip_or_require_into(available(), require_env().as_deref(), std::io::stderr())
}

/// Inject a probe result and output sink without changing the host filesystem.
/// Never reads [`REQUIRE_ENV`].
pub fn skip_if_unavailable_into(available: bool, out: impl Write) -> bool {
    skip_or_require_into(available, None, out)
}

/// [`skip_if_unavailable_into`] with an injected [`REQUIRE_ENV`] value:
/// unavailable and required panics, naming the capability and variable.
pub fn skip_or_require_into(available: bool, require: Option<&str>, mut out: impl Write) -> bool {
    if available {
        return false;
    }
    assert!(
        !requires(require),
        "{SKIP_REASON}: {REQUIRE_ENV} requires `{CAPABILITY}` on this host"
    );
    let _ = writeln!(out, "skipping: {SKIP_REASON}");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_probe_cleans_up_its_temp_dir() {
        let mut root = None;
        let available = probe_with(|path| {
            assert!(path.file_name().unwrap().to_str().is_none());
            root = Some(path.parent().unwrap().to_path_buf());
            // Simulate support even on a filesystem that rejects the name.
            std::fs::write(path.with_file_name("entry"), b"probe")
        })
        .unwrap();
        assert!(available);
        assert!(!root.unwrap().exists());
        let mut output = Vec::new();
        assert!(!skip_if_unavailable_into(available, &mut output));
        assert!(output.is_empty());
    }

    #[test]
    fn capability_errors_skip_and_clean_up_the_temp_dir() {
        for errno in [
            rustix::io::Errno::PERM,
            rustix::io::Errno::ACCESS,
            rustix::io::Errno::ILSEQ,
        ] {
            let mut root = None;
            let available = probe_with(|path| {
                root = Some(path.parent().unwrap().to_path_buf());
                Err(io::Error::from_raw_os_error(errno.raw_os_error()))
            })
            .unwrap();
            assert!(!available, "{errno}");
            assert!(!root.unwrap().exists());
            let mut output = Vec::new();
            assert!(skip_if_unavailable_into(available, &mut output));
            assert_eq!(output, b"skipping: non-UTF-8 filenames unavailable\n");
        }
    }

    #[test]
    fn unexpected_errors_propagate_and_clean_up_the_temp_dir() {
        for error in [
            io::Error::from_raw_os_error(rustix::io::Errno::IO.raw_os_error()),
            io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error()),
            io::Error::other("injected probe failure"),
        ] {
            let expected_kind = error.kind();
            let mut root = None;
            let error = probe_with(|path| {
                root = Some(path.parent().unwrap().to_path_buf());
                Err(error)
            })
            .unwrap_err();
            assert_eq!(error.kind(), expected_kind);
            assert!(!root.unwrap().exists());
        }
    }

    #[test]
    fn unset_requirement_skips_an_unavailable_capability() {
        for unset in [None, Some(""), Some("process-inspection")] {
            let mut output = Vec::new();
            assert!(skip_or_require_into(false, unset, &mut output), "{unset:?}");
            assert_eq!(output, b"skipping: non-UTF-8 filenames unavailable\n");
        }
    }

    #[test]
    #[should_panic(
        expected = "non-UTF-8 filenames unavailable: MV_REQUIRE_CAPABILITIES requires \
                    `non-utf8-names` on this host"
    )]
    fn required_and_unavailable_panics_naming_capability_and_variable() {
        skip_or_require_into(false, Some("process-inspection,non-utf8-names"), Vec::new());
    }

    #[test]
    #[should_panic(expected = "MV_REQUIRE_CAPABILITIES requires `non-utf8-names`")]
    fn all_requires_non_utf8_names() {
        skip_or_require_into(false, Some("all"), Vec::new());
    }

    #[test]
    fn required_and_available_runs_normally() {
        for require in [None, Some("non-utf8-names"), Some("all")] {
            let mut output = Vec::new();
            assert!(!skip_or_require_into(true, require, &mut output));
            assert!(output.is_empty());
        }
    }

    #[test]
    #[should_panic(expected = "MV_REQUIRE_CAPABILITIES: unknown capability `non-utf8`")]
    fn unknown_capability_name_panics() {
        requires(Some("all,non-utf8"));
    }
}
