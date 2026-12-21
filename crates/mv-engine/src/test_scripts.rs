//! Test-only shell fixtures that are ready for direct execution before use.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const PROBE_ENV: &str = "MV_ENGINE_TEST_SCRIPT_PROBE";
const SPAWN_ATTEMPTS: usize = 100;

/// Retry only failed execs, never a child that ran and returned a failure.
pub(crate) fn retry_etxtbsy<T>(spawn: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_spawn(spawn, SPAWN_ATTEMPTS, Duration::from_millis(20))
}

fn retry_spawn<T>(
    mut spawn: impl FnMut() -> io::Result<T>,
    attempts: usize,
    delay: Duration,
) -> io::Result<T> {
    for attempt in 1..=attempts {
        match spawn() {
            // ETXTBSY is errno 26 on the supported Linux/macOS hosts.
            Err(error) if error.raw_os_error() == Some(26) && attempt < attempts => {
                std::thread::sleep(delay);
            }
            result => return result,
        }
    }
    unreachable!("at least one spawn attempt is required")
}

/// Close the writer, chmod, then probe exec with bounded ETXTBSY retries.
/// Another test's fork can inherit the writer until that child's exec,
/// even after `fs::write` has closed our copy. Once an exec succeeds, no
/// writer remains. The probe exits before the body, so counters, deliberate
/// failures, and sleeps only run when the test invokes the fixture itself.
pub(crate) fn write_script(path: &Path, script: impl AsRef<str>, mode: u32) {
    let body = script
        .as_ref()
        .strip_prefix("#!/bin/sh\n")
        .expect("test fixture must use a POSIX sh shebang");
    fs::write(
        path,
        format!("#!/bin/sh\nif [ \"${{{PROBE_ENV}:-}}\" = 1 ]; then exit 0; fi\n{body}"),
    )
    .unwrap_or_else(|error| panic!("write test script {}: {error}", path.display()));
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let output = retry_etxtbsy(|| {
        Command::new(path)
            .env_clear()
            .env(PROBE_ENV, "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
    })
    .unwrap_or_else(|error| panic!("probe test script {}: {error}", path.display()));
    assert!(
        output.status.success(),
        "probe test script {}: {output:?}",
        path.display()
    );
}

#[test]
fn probe_skips_the_body_and_preserves_mode_argv_and_exit_status() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fixture");
    let marker = dir.path().join("calls");
    write_script(
        &script,
        "#!/bin/sh\nprintf '%s' \"$2\" >> \"$1\"\nexit 7\n",
        0o700,
    );
    assert!(!marker.exists(), "readiness must not run the fixture body");
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let output = Command::new(&script)
        .env_remove(PROBE_ENV)
        .arg(&marker)
        .arg("literal ' argument")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(fs::read_to_string(&marker).unwrap(), "literal ' argument");

    // Rewriting an existing executable needs the same readiness check.
    write_script(&script, "#!/bin/sh\nexit 0\n", 0o755);
    assert!(Command::new(&script)
        .env_remove(PROBE_ENV)
        .status()
        .unwrap()
        .success());
    assert_eq!(
        fs::metadata(&script).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[test]
fn transient_text_busy_recovers_and_persistent_text_busy_is_bounded() {
    let mut calls = 0;
    let result = retry_spawn(
        || {
            calls += 1;
            if calls < 3 {
                Err(io::Error::from_raw_os_error(26))
            } else {
                Ok("spawned")
            }
        },
        3,
        Duration::ZERO,
    );
    assert_eq!(result.unwrap(), "spawned");
    assert_eq!(calls, 3);

    calls = 0;
    let error = retry_spawn(
        || {
            calls += 1;
            Err::<(), _>(io::Error::from_raw_os_error(26))
        },
        3,
        Duration::ZERO,
    )
    .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(26));
    assert_eq!(calls, 3);
}

#[test]
fn other_spawn_errors_are_returned_without_retry() {
    for errno in [2, 13] {
        let mut calls = 0;
        let error = retry_spawn(
            || {
                calls += 1;
                Err::<(), _>(io::Error::from_raw_os_error(errno))
            },
            3,
            Duration::ZERO,
        )
        .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(errno));
        assert_eq!(calls, 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_exec_retries_after_the_last_writer_closes() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fixture");
    write_script(&script, "#!/bin/sh\nexit 0\n", 0o700);
    let mut writer = Some(fs::OpenOptions::new().write(true).open(&script).unwrap());
    let mut calls = 0;
    let output = retry_etxtbsy(|| {
        calls += 1;
        let result = Command::new(&script).output();
        if let Some(writer) = writer.take() {
            assert_eq!(result.as_ref().unwrap_err().raw_os_error(), Some(26));
            drop(writer);
        }
        result
    })
    .unwrap();
    assert!(calls >= 2);
    assert!(output.status.success());
}
