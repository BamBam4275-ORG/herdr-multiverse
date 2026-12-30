//! `local_datetime` on Windows. `TZ` is read once per process, so every case
//! runs in a new process of this test binary. The conversion itself is tested
//! with fixed zones in mv-win, because CI machines run in UTC.
#![cfg(windows)]

use mv_core::time::local_datetime;
use std::path::Path;
use std::process::Command;
use time::macros::datetime;
use time::OffsetDateTime;

const CHILD: &str = "MV_WINDOWS_TIME_TEST_CHILD";
const ANSWER: &str = "answer=";
const WINTER: OffsetDateTime = datetime!(2026-01-15 12:00:07 UTC);
const SUMMER: OffsetDateTime = datetime!(2026-07-15 12:00:07 UTC);

/// Not a test of its own: prints what this process answers.
#[test]
fn time_process_helper() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    for instant in [WINTER, SUMMER] {
        let answer = local_datetime(instant).map_or_else(
            || "none".to_owned(),
            |local| {
                format!(
                    "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                    local.year(),
                    u8::from(local.month()),
                    local.day(),
                    local.hour(),
                    local.minute(),
                    local.second()
                )
            },
        );
        // The test harness may have begun a line of its own.
        println!("\n{ANSWER}{answer}");
    }
}

/// The answers for winter and summer of a process with this `TZ`.
fn answers(tz: Option<&str>, folder: &Path) -> Vec<String> {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "time_process_helper", "--nocapture"])
        .env(CHILD, "1")
        .env_remove("TZ")
        .current_dir(folder);
    if let Some(tz) = tz {
        command.env("TZ", tz);
    }
    let output = command.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| line.strip_prefix(ANSWER))
        .map(str::to_owned)
        .collect()
}

/// Fails if a usable `TZ` is ignored, or if a file in the current folder with
/// the name of the rule is read in its place.
#[test]
fn a_rule_in_tz_decides_and_no_file_is_read_for_it() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("EST5"), "not a zone file").unwrap();
    for (tz, winter, summer) in [
        ("EST5", "2026-01-15 07:00:07", "2026-07-15 07:00:07"),
        (
            "EST5EDT,M3.2.0,M11.1.0",
            "2026-01-15 07:00:07",
            "2026-07-15 08:00:07",
        ),
        ("", "2026-01-15 12:00:07", "2026-07-15 12:00:07"),
    ] {
        assert_eq!(answers(Some(tz), dir.path()), [winter, summer], "{tz:?}");
    }
}

/// Fails if an unusable `TZ` becomes UTC, or the system's zone, in silence.
#[test]
fn an_unusable_tz_gives_no_time() {
    let dir = tempfile::tempdir().unwrap();
    for tz in ["Europe/Berlin", "UTC", "EST5EDT", "nonsense"] {
        assert_eq!(answers(Some(tz), dir.path()), ["none", "none"], "{tz:?}");
    }
}

/// Fails if the system's zone gives an error, or another time than .NET gives
/// for the same two instants. On a machine in UTC, as in CI, it also passes if
/// the zone is ignored; it proves the zone only on a machine in another one,
/// best one with summer time.
#[test]
fn without_tz_the_answer_is_the_one_dotnet_gives() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!(
        "foreach ($s in {}, {}) {{ [DateTimeOffset]::FromUnixTimeSeconds($s).LocalDateTime\
         .ToString('yyyy-MM-dd HH:mm:ss', [Globalization.CultureInfo]::InvariantCulture) }}",
        WINTER.unix_timestamp(),
        SUMMER.unix_timestamp()
    );
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .env_remove("TZ")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let expected = String::from_utf8(output.stdout).unwrap();
    let expected: Vec<_> = expected.lines().map(str::trim).collect();
    assert_eq!(expected.len(), 2, "{expected:?}");
    assert_eq!(answers(None, dir.path()), expected);
}
