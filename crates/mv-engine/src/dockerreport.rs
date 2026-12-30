//! Read-only Docker reporting: labelled Multiverse workloads for `workers`
//! and `stop`, plus a separate host-wide advisory report for every `sweep` pass.
//!
//! This module never starts, stops, removes, or prunes containers. Ownership is
//! read from labels, never inferred from an image or a matching name prefix.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use mv_herdr::argv::HerdrCommand;
use mv_herdr::error::HerdrError;
use serde_json::Value;

/// Docker label holding a workload's project owner. Legacy `project/task`
/// values remain accepted for history and existing containers.
pub const OWNER_LABEL: &str = "multiverse.owner";
/// Docker label holding the optional full task id.
pub const TASK_LABEL: &str = "multiverse.task";
/// Docker label marking a temporary workload. Legacy `mvt-*` names also
/// count as temporary, but never establish ownership.
pub const TEMP_LABEL: &str = "multiverse.temp";
/// Reason emitted when `[docker] context` is unset and no `docker` probe is run.
pub const NOT_CONFIGURED_REASON: &str = "not configured ([docker] context unset)";
/// Host-report line emitted in place of `"docker: unavailable"` when
/// `[docker] context` is unset.
pub const NOT_CONFIGURED_LINE: &str = "docker: not configured ([docker] context unset)";

/// Normalizes an optional Docker context name: `None`, empty, and
/// whitespace-only values all mean "unset".
pub(crate) fn normalized_context(context: Option<&str>) -> Option<&str> {
    context.map(str::trim).filter(|ctx| !ctx.is_empty())
}

fn not_configured_host_report() -> HostReport {
    HostReport {
        lines: vec![NOT_CONFIGURED_LINE.into()],
        ..HostReport::default()
    }
}

fn probe_docker<'a>(
    docker_context: &'a str,
    args: &[&'a str],
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> Option<String> {
    let mut full_args: Vec<&'a str> = Vec::with_capacity(args.len() + 2);
    full_args.push("--context");
    full_args.push(docker_context);
    full_args.extend_from_slice(args);
    probe("docker", &full_args)
}

/// Why a labelled-workload probe or parse failed.
#[derive(Debug, thiserror::Error)]
pub enum DockerReportError {
    /// `[docker] context` is unset, so no `docker` subprocess was spawned.
    #[error("docker: not configured ([docker] context unset)")]
    NotConfigured,
    /// The `docker ps` subprocess itself could not be run.
    #[error("Docker report probe failed: {0}")]
    Probe(#[from] HerdrError),
    /// `docker ps` ran but returned a non-zero exit status.
    #[error("Docker report probe exited with status {0}")]
    Exit(i32),
    /// A line of `docker ps` output was not the JSON object this module
    /// expects.
    #[error("Docker report line {line}: {message}")]
    Malformed { line: usize, message: String },
}

/// One row from `docker ps`, kept only when it carries [`OWNER_LABEL`] or
/// [`TEMP_LABEL`], or has a legacy `mvt-*` name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub status: String,
    pub owner: Option<String>,
    pub task: Option<String>,
    pub temporary: bool,
}

impl Container {
    /// Valid project ownership with an optional task, accepting both current
    /// labels and legacy `project/task` owners. Attribution never proves that
    /// cleanup is safe. A taskless owner is a project-level Nexus one-off.
    pub fn owner_parts(&self) -> Option<(&str, Option<&str>)> {
        owner_parts(self.owner.as_deref()?, self.task.as_deref())
    }
}

fn owner_parts<'a>(owner: &'a str, task: Option<&'a str>) -> Option<(&'a str, Option<&'a str>)> {
    let (project, legacy_task) = match owner.split_once('/') {
        Some((project, task)) if mv_core::id::is_valid_identifier(task) => (project, Some(task)),
        Some(_) => return None,
        None => (owner, None),
    };
    if !crate::directives::valid_project_name(project) {
        return None;
    }
    let task = task.or(legacy_task);
    if task.is_some_and(|task| !mv_core::id::is_valid_identifier(task)) {
        return None;
    }
    Some((project, task))
}

fn temporary(name: &str, labels: &BTreeMap<String, String>) -> bool {
    labels.get(TEMP_LABEL).is_some_and(|value| value == "1") || name.starts_with("mvt-")
}

fn lifetime_seconds(value: &str) -> Option<i64> {
    let unit = *value.as_bytes().last()?;
    let multiplier = match unit {
        b'm' => 60,
        b'h' => 3600,
        b'd' => 86400,
        _ => return None,
    };
    let digits = &value[..value.len() - 1];
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds = digits.parse::<i64>().ok()?.checked_mul(multiplier)?;
    (seconds > 0).then_some(seconds)
}

/// Docker ps provides creation time, not the last start time. Use it as the
/// conservative age for lifetime advice; stopped containers cannot be overrun.
fn standard_advisories(
    name: &str,
    labels: &BTreeMap<String, String>,
    running: bool,
    created: Option<time::OffsetDateTime>,
    now: time::OffsetDateTime,
) -> Vec<String> {
    let mut lines = Vec::new();
    if temporary(name, labels) {
        match labels.get("multiverse.lifetime") {
            None => lines.push(format!("{name}: temporary workload missing multiverse.lifetime")),
            Some(value) => match lifetime_seconds(value) {
                None => lines.push(format!(
                    "{name}: malformed multiverse.lifetime={value} (expected positive integer and m, h or d)"
                )),
                Some(seconds) if running && created.is_some_and(|created| (now - created).whole_seconds() > seconds) => {
                    lines.push(format!("{name}: over lifetime ({value})"));
                }
                Some(_) => {}
            },
        }
    }
    if (labels.contains_key(OWNER_LABEL) || temporary(name, labels))
        && labels
            .get("multiverse.purpose")
            .is_none_or(|purpose| purpose.trim().is_empty())
    {
        lines.push(format!("{name}: workload missing multiverse.purpose"));
    }
    lines
}

/// Labelled Multiverse workloads found by one `docker ps` probe, for
/// `workers` and `stop`. Not the host-wide advisory scan — see
/// [`HostReport`] for that.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DockerReport {
    pub containers: Vec<Container>,
    pub warnings: Vec<String>,
}

/// Default bound for the synchronous probe subprocess. Kept short because the
/// production call site runs it on every report request.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Explicit executable seam for isolated probes and tests. The runner supplies
/// capture, no-shell argv execution, and a bounded synchronous timeout.
/// When `docker_context` is unset or empty, returns
/// [`DockerReportError::NotConfigured`] without spawning `binary`.
pub fn collect_with(
    binary: &Path,
    docker_context: Option<&str>,
) -> Result<DockerReport, DockerReportError> {
    collect_with_timeout(binary, docker_context, DEFAULT_TIMEOUT)
}

/// Same as [`collect_with`], but with an explicit timeout bound. Lets a test
/// that only exercises a trivial fake binary use a longer bound than
/// production, so host contention doesn't turn the fake's own scheduling
/// delay into a probe timeout, without loosening the real default.
pub fn collect_with_timeout(
    binary: &Path,
    docker_context: Option<&str>,
    timeout: Duration,
) -> Result<DockerReport, DockerReportError> {
    let Some(docker_context) = normalized_context(docker_context) else {
        return Err(DockerReportError::NotConfigured);
    };
    let command = HerdrCommand {
        argv: vec![
            binary.to_string_lossy().into_owned(),
            "--context".into(),
            docker_context.into(),
            "ps".into(),
            "--all".into(),
            "--no-trunc".into(),
            "--format".into(),
            "{{json .}}".into(),
        ],
        purpose: "report Multiverse Docker workloads".into(),
        stdin: None,
        expects_json: false, // Docker emits JSON lines, not a Herdr envelope.
        is_herdr: false,
    };
    let output = mv_herdr::run::run(&command, Some(timeout))?;
    if output.returncode != 0 {
        return Err(DockerReportError::Exit(output.returncode));
    }
    parse_ps(&output.stdout)
}

/// Production entry point: probes the real `docker` binary on `PATH` using
/// `docker_context` (`--context <name>`). When `docker_context` is unset or
/// empty, returns [`DockerReportError::NotConfigured`] without spawning
/// `docker`.
pub fn collect(docker_context: Option<&str>) -> Result<DockerReport, DockerReportError> {
    collect_with(Path::new("docker"), docker_context)
}

/// Parse `docker ps --all --no-trunc --format '{{json .}}'`. Unknown Docker
/// fields are ignored. A failed/malformed probe never becomes an empty report.
pub fn parse_ps(text: &str) -> Result<DockerReport, DockerReportError> {
    parse_ps_at(text, mv_core::time::now_utc())
}

fn parse_ps_at(text: &str, now: time::OffsetDateTime) -> Result<DockerReport, DockerReportError> {
    let mut report = DockerReport::default();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let malformed = |message| DockerReportError::Malformed {
            line: index + 1,
            message,
        };
        let row: Value =
            serde_json::from_str(line).map_err(|_| malformed("invalid JSON object".into()))?;
        let row = row
            .as_object()
            .ok_or_else(|| malformed("expected an object".into()))?;
        let labels = match row.get("Labels") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(Value::String(labels)) => {
                let mut result = BTreeMap::new();
                for label in labels.split(',').filter(|s| !s.is_empty()) {
                    let (key, value) = label.split_once('=').unwrap_or((label, ""));
                    result.insert(key.to_string(), value.to_string());
                }
                result
            }
            Some(Value::Object(labels)) => labels
                .iter()
                .map(|(key, value)| {
                    value
                        .as_str()
                        .map(|value| (key.clone(), value.into()))
                        .ok_or_else(|| malformed("label values must be strings".into()))
                })
                .collect::<Result<BTreeMap<_, String>, _>>()?,
            Some(_) => return Err(malformed("Labels must be a string or object".into())),
        };
        let owner = labels.get(OWNER_LABEL).cloned();
        let name = row.get("Names").and_then(Value::as_str).unwrap_or("");
        let temporary = temporary(name, &labels);
        if owner.is_none() && !temporary {
            continue;
        }
        let field = |name: &str| -> Result<String, DockerReportError> {
            row.get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| malformed(format!("missing or invalid {name}")))
        };
        let container = Container {
            id: field("ID")?,
            name: field("Names")?,
            image: field("Image")?,
            status: field("Status")?,
            owner,
            task: labels.get(TASK_LABEL).cloned(),
            temporary,
        };
        if container.owner_parts().is_none() {
            report.warnings.push(format!(
                "{}: temporary workload has no valid project/task owner label",
                clean(&container.name)
            ));
        }
        if !temporary && labels.get(TEMP_LABEL).is_none_or(|value| value != "0") {
            report.warnings.push(format!(
                "{}: owned workload has no multiverse.temp=1 label",
                clean(&container.name)
            ));
        }
        report.warnings.extend(standard_advisories(
            &clean(&container.name),
            &labels,
            row.get("State").and_then(Value::as_str) == Some("running")
                || container.status.starts_with("Up"),
            row.get("CreatedAt")
                .and_then(Value::as_str)
                .and_then(docker_timestamp),
            now,
        ));
        report.containers.push(container);
    }
    report
        .containers
        .sort_by(|a, b| (&a.owner, &a.name, &a.id).cmp(&(&b.owner, &b.name, &b.id)));
    report.warnings.sort();
    Ok(report)
}

fn clean(value: &str) -> String {
    value.replace(['\r', '\n', '\t'], " ")
}

/// Tab-separated listing of `report`'s containers and warnings, for direct
/// display by `workers`/`stop`.
pub fn render(report: &DockerReport) -> String {
    if report.containers.is_empty() {
        return "No Multiverse Docker workloads.\n".into();
    }
    let mut text = String::from("OWNER\tNAME\tIMAGE\tSTATUS\tTEMP\n");
    for container in &report.containers {
        text.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\n",
            clean(&match container.owner_parts() {
                Some((project, Some(task))) => format!("{project}/{task}"),
                _ => container
                    .owner
                    .clone()
                    .unwrap_or_else(|| "(unowned)".into()),
            }),
            clean(&container.name),
            clean(&container.image),
            clean(&container.status),
            if container.temporary { "yes" } else { "no" }
        ));
    }
    for warning in &report.warnings {
        text.push_str(&format!("Warning: {}\n", clean(warning)));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_not_names_determine_attribution_and_order() {
        let data = concat!(
            "{\"ID\":\"production\",\"Names\":\"mvt-demo-abcdef-test\",\"Image\":\"test:1\",\"Status\":\"Up\",\"Labels\":\"\"}\n",
            "{\"ID\":\"b\",\"Names\":\"mvt-demo-abcdef-test\",\"Image\":\"test:1\",\"Status\":\"Exited (0)\",\"Labels\":\"multiverse.owner=demo/20261102-builder-abcdef,multiverse.temp=1,extra=a=b\"}\n",
            "{\"ID\":\"a\",\"Names\":\"one-off\",\"Image\":\"test:2\",\"Status\":\"Up 2 minutes\",\"Labels\":{\"multiverse.owner\":\"demo/orch\",\"multiverse.temp\":\"1\"}}\n",
        );
        let report = parse_ps(data).unwrap();
        assert_eq!(report.containers.len(), 3);
        assert_eq!(report.warnings.len(), 7);
        assert_eq!(
            report.containers[1].owner_parts(),
            Some(("demo", Some("20261102-builder-abcdef")))
        );
        assert!(report.containers[0].temporary);
        assert!(report.containers[0].owner_parts().is_none());
        assert!(render(&report).contains("Exited (0)"));
    }

    #[test]
    fn malformed_probe_is_not_no_workloads_and_unsafe_ownership_warns() {
        assert_eq!(
            render(&parse_ps("").unwrap()),
            "No Multiverse Docker workloads.\n"
        );
        for text in [
            "not JSON",
            "[]",
            "{\"Labels\":42}",
            "{\"Labels\":\"multiverse.temp=1\"}",
        ] {
            assert!(parse_ps(text).is_err());
        }
        let report = parse_ps("{\"ID\":\"x\",\"Names\":\"unowned\",\"Image\":\"test:1\",\"Status\":\"Up\",\"Labels\":\"multiverse.temp=1,multiverse.owner=demo/../escape\"}").unwrap();
        assert!(report.containers[0].owner_parts().is_none());
        assert_eq!(report.warnings.len(), 3);
    }

    fn fixed_now() -> time::OffsetDateTime {
        mv_core::time::parse_flexible("2026-11-06T12:00:00Z").unwrap()
    }

    fn labelled_row(labels: Value) -> Value {
        serde_json::json!({
            "ID": "test", "Names": "demo-test-temp-abcdef", "Image": "test:1",
            "Status": "Up 2 hours", "State": "running",
            "CreatedAt": "2026-11-06 10:00:00 +0000 UTC", "Labels": labels,
        })
    }

    #[test]
    fn current_and_legacy_task_owners_render_identically() {
        let current = labelled_row(serde_json::json!({
            OWNER_LABEL: "demo", TASK_LABEL: "20261102-builder-abcdef",
            TEMP_LABEL: "1", "multiverse.purpose": "test", "multiverse.lifetime": "1d",
        }));
        let legacy = labelled_row(serde_json::json!({
            OWNER_LABEL: "demo/20261102-builder-abcdef",
            TEMP_LABEL: "1", "multiverse.purpose": "test", "multiverse.lifetime": "1d",
        }));
        let current = parse_ps_at(&current.to_string(), fixed_now()).unwrap();
        let legacy = parse_ps_at(&legacy.to_string(), fixed_now()).unwrap();
        assert_eq!(
            current.containers[0].owner_parts(),
            Some(("demo", Some("20261102-builder-abcdef")))
        );
        assert!(current.warnings.is_empty());
        assert_eq!(render(&current), render(&legacy));
    }

    #[test]
    fn project_only_temp_is_owned_and_valid_production_needs_no_lifetime() {
        for temp in ["0", "1"] {
            let mut labels = serde_json::json!({OWNER_LABEL: "demo", TEMP_LABEL: temp, "multiverse.purpose": "test"});
            if temp == "1" {
                labels["multiverse.lifetime"] = "1d".into();
            }
            let report = parse_ps_at(&labelled_row(labels).to_string(), fixed_now()).unwrap();
            assert_eq!(report.containers[0].owner_parts(), Some(("demo", None)));
            assert_eq!(report.containers[0].temporary, temp == "1");
            assert!(report.warnings.is_empty(), "{report:?}");
            assert!(render(&report).contains("demo\tdemo-test-temp-abcdef"));
            assert!(!render(&report).contains("unowned"));
        }
    }

    #[test]
    fn traversal_owners_and_task_labels_are_rejected() {
        for owner in ["demo/../x", "../x"] {
            for task in [None, Some("20261102-builder-abcdef")] {
                let mut labels = serde_json::json!({OWNER_LABEL: owner, TEMP_LABEL: "1"});
                if let Some(task) = task {
                    labels[TASK_LABEL] = task.into();
                }
                let report = parse_ps_at(&labelled_row(labels).to_string(), fixed_now()).unwrap();
                assert!(report.containers[0].owner_parts().is_none());
                assert!(report
                    .warnings
                    .iter()
                    .any(|line| line.contains("no valid project/task owner")));
            }
        }
        for task in ["../x", "demo/../x", ""] {
            assert!(owner_parts("demo", Some(task)).is_none());
        }
    }

    #[test]
    fn temporary_lifetime_and_purpose_advisories_are_specific() {
        for lifetime in [
            None,
            Some("90"),
            Some("1w"),
            Some("h1"),
            Some(""),
            Some("0h"),
            Some("999999999999999999999d"),
        ] {
            let mut labels = serde_json::json!({OWNER_LABEL: "demo", TEMP_LABEL: "1", "multiverse.purpose": "test"});
            if let Some(lifetime) = lifetime {
                labels["multiverse.lifetime"] = lifetime.into();
            }
            let report = parse_ps_at(&labelled_row(labels).to_string(), fixed_now()).unwrap();
            assert_eq!(report.warnings.len(), 1);
            let expected = if lifetime.is_none() {
                "missing multiverse.lifetime"
            } else {
                "malformed multiverse.lifetime"
            };
            assert!(report.warnings[0].contains(expected), "{report:?}");
        }
        for purpose in [None, Some(""), Some("  ")] {
            let mut labels = serde_json::json!({OWNER_LABEL: "demo", TEMP_LABEL: "1", "multiverse.lifetime": "1d"});
            if let Some(purpose) = purpose {
                labels["multiverse.purpose"] = purpose.into();
            }
            let report = parse_ps_at(&labelled_row(labels).to_string(), fixed_now()).unwrap();
            assert_eq!(
                report.warnings,
                ["demo-test-temp-abcdef: workload missing multiverse.purpose"]
            );
        }
        for (text, seconds) in [("30m", 1800), ("2h", 7200), ("1d", 86400)] {
            assert_eq!(lifetime_seconds(text), Some(seconds));
        }
    }

    #[test]
    fn lifetime_advice_uses_fixed_clock_and_only_running_containers() {
        for (lifetime, over) in [("1h", true), ("2h", false), ("1d", false)] {
            let mut row = labelled_row(
                serde_json::json!({OWNER_LABEL: "demo", TEMP_LABEL: "1", "multiverse.purpose": "test", "multiverse.lifetime": lifetime}),
            );
            let report = parse_ps_at(&row.to_string(), fixed_now()).unwrap();
            assert_eq!(
                report
                    .warnings
                    .iter()
                    .any(|line| line.contains("over lifetime")),
                over
            );
            row["State"] = "exited".into();
            row["Status"] = "Exited (0)".into();
            assert!(parse_ps_at(&row.to_string(), fixed_now())
                .unwrap()
                .warnings
                .is_empty());
            row["State"] = "running".into();
            row["CreatedAt"] = "2026-11-06 13:00:00 +0000 UTC".into();
            assert!(parse_ps_at(&row.to_string(), fixed_now())
                .unwrap()
                .warnings
                .is_empty());
            row["CreatedAt"] = "unknown".into();
            assert!(parse_ps_at(&row.to_string(), fixed_now())
                .unwrap()
                .warnings
                .is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn isolated_probe_uses_only_read_argv_and_propagates_failure() {
        // Revert-mutation: drop --context <name> from collect_with_timeout -> fake-docker exits 9 and test fails.
        use crate::directives::tests::TempDir;
        let dir = TempDir::new();
        let binary = dir.0.join("fake-docker");
        crate::usage::test_scripts::write_script(&binary, "#!/bin/sh\n[ \"$#\" -eq 7 ] || exit 9\n[ \"$1\" = --context ] || exit 9\n[ \"$2\" = build-host ] || exit 9\n[ \"$3\" = ps ] || exit 9\n[ \"$4\" = --all ] || exit 9\n[ \"$5\" = --no-trunc ] || exit 9\n[ \"$6\" = --format ] || exit 9\n[ \"$7\" = '{{json .}}' ] || exit 9\nprintf '%s\\n' '{\"ID\":\"fake\",\"Names\":\"test\",\"Image\":\"test:1\",\"Status\":\"Up\",\"Labels\":\"multiverse.owner=demo/orch,multiverse.temp=1\"}'\n", 0o700);
        // A generous bound: this only runs a trivial echo-only fake binary, so
        // the real 10s production default stays tight while this test tolerates
        // scheduling delay under host contention instead of flaking on it.
        let timeout = Duration::from_secs(60);
        assert_eq!(
            collect_with_timeout(&binary, Some("build-host"), timeout)
                .unwrap()
                .containers
                .len(),
            1
        );
        crate::usage::test_scripts::write_script(&binary, "#!/bin/sh\nexit 7\n", 0o700);
        assert!(matches!(
            collect_with_timeout(&binary, Some("build-host"), timeout),
            Err(DockerReportError::Exit(7))
        ));
        assert!(collect_with_timeout(&dir.0.join("missing"), Some("build-host"), timeout).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn collect_with_unset_context_spawns_no_docker_and_reports_not_configured() {
        // Revert-mutation: move the unset-context guard after mv_herdr::run::run in collect_with_timeout -> marker file is created and test fails.
        use crate::directives::tests::TempDir;
        let dir = TempDir::new();
        let binary = dir.0.join("fake-docker");
        let marker = dir.0.join("spawned");
        crate::usage::test_scripts::write_script(
            &binary,
            format!("#!/bin/sh\ntouch '{}'\nexit 0\n", marker.display()),
            0o700,
        );
        let timeout = Duration::from_secs(60);
        for context in [None, Some(""), Some("   ")] {
            let err = collect_with_timeout(&binary, context, timeout)
                .expect_err("unset context must not run docker");
            assert!(
                matches!(err, DockerReportError::NotConfigured),
                "for {context:?}: {err:?}"
            );
            assert!(
                err.to_string().contains(NOT_CONFIGURED_REASON),
                "for {context:?}: {err}"
            );
        }
        assert!(
            !marker.exists(),
            "docker binary must never be spawned when context is unset"
        );
    }
}

/// Host-wide advisory scan, independent of the labelled workload inventory
/// used by `workers` and `stop`. No cleanup operation is ever issued here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostReport {
    pub lines: Vec<String>,
    pub reclaimable: Vec<String>,
}

/// A bounded, read-only subprocess seam shared by the host disk report.
/// Overrides allow isolated CLI rehearsals without changing PATH.
pub fn host_probe(program: &str, args: &[&str]) -> Option<String> {
    let key = format!("MULTIVERSE_{}_BIN", program.to_ascii_uppercase());
    let binary = std::env::var(&key)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| program.to_owned());
    let command = HerdrCommand {
        argv: std::iter::once(binary)
            .chain(args.iter().map(|arg| (*arg).to_owned()))
            .collect(),
        purpose: format!("read host {program} report"),
        stdin: None,
        expects_json: false,
        is_herdr: false,
    };
    let result = mv_herdr::run::run(&command, Some(DEFAULT_TIMEOUT)).ok()?;
    (result.returncode == 0).then_some(result.stdout)
}

/// Production entry point for the host-wide advisory scan: probes the real
/// `docker` binary on `PATH` via [`host_probe`] with `--context <name>`, or
/// reports Docker unconfigured without spawning `docker` when `docker_context`
/// is unset.
pub fn report(docker_context: Option<&str>) -> HostReport {
    report_with(docker_context, &mut host_probe)
}

/// Sweep also accepts Python's existing hub cache. Reading it stays
/// advisory: expired, future, incomplete, and missing- or mismatched-context
/// records fall back to a probe. Rendering uses this pass's clock and task
/// owners, even on a cache hit. When `[docker] context` is unset, returns
/// the unconfigured report without spawning `docker`.
pub fn report_for_sweep_with(
    config: &mv_config::load::Config,
    now: time::OffsetDateTime,
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> HostReport {
    let Some(docker_context) = normalized_context(config.docker.context.as_deref()) else {
        return not_configured_host_report();
    };
    let mut history_notes = Vec::new();
    let owners = config
        .projects
        .values()
        .filter_map(|project| {
            project
                .path
                .value()
                .filter(|root| !root.is_empty())
                .map(|root| (project.name.as_str(), Path::new(root)))
        })
        .flat_map(|(name, root)| {
            let tasks = match mv_state::tasks::sweep_tasks_checked(root) {
                Ok(tasks) => tasks,
                Err(error) => {
                    history_notes.push(format!("warning: project {name:?}: {error}"));
                    Vec::new()
                }
            };
            tasks
                .into_iter()
                .filter(|task| !task.recorded)
                .map(move |task| format!("{name}/{}", task.task_id))
        })
        .collect();
    if let Some(root) = config
        .projects
        .get("multiverse")
        .and_then(|project| project.path.value())
        .filter(|root| !root.is_empty())
    {
        if let Some(mut report) = cached_report(Path::new(root), now, &owners, docker_context) {
            report.lines.extend(history_notes);
            return report;
        }
    }
    let mut report = report_with_context(now, Some(&owners), Some(docker_context), probe);
    report.lines.extend(history_notes);
    report
}

/// Reads the hub project's `.multiverse/dockerreport-cache.json`, which is
/// produced by hub tooling outside this repository (no code here writes it).
///
/// Cache contract: the JSON record must carry a non-empty `"context"` string
/// equal (after trimming) to the configured `[docker] context`. Otherwise the
/// lookup is a miss and `sweep` re-probes with `--context <name>`.
fn cached_report(
    root: &Path,
    now: time::OffsetDateTime,
    owners: &std::collections::BTreeSet<String>,
    docker_context: &str,
) -> Option<HostReport> {
    let docker_context = normalized_context(Some(docker_context))?;
    let text = std::fs::read_to_string(mv_core::path::join(
        root,
        ".multiverse/dockerreport-cache.json",
    ))
    .ok()?;
    let facts: Value = serde_json::from_str(&text).ok()?;
    let cached_context = normalized_context(facts.get("context").and_then(Value::as_str))?;
    if cached_context != docker_context {
        return None;
    }
    let when = mv_core::time::parse_flexible(facts.get("when")?.as_str()?).ok()?;
    if now < when || now >= when + time::Duration::minutes(30) {
        return None;
    }
    if !facts.get("available")?.as_bool()? {
        return Some(HostReport {
            lines: vec!["docker: unavailable".into()],
            ..HostReport::default()
        });
    }
    let containers = facts.get("containers")?.as_array()?;
    if !containers.iter().all(|row| {
        row.is_object()
            && ["Names", "State", "CreatedAt", "Labels", "Mounts"]
                .iter()
                .all(|field| row.get(*field).is_none_or(Value::is_string))
    }) {
        return None;
    }
    let mut lines = container_lines(containers, now, Some(owners));
    for key in ["images", "volumes"] {
        for line in facts.get(key)?.as_array()? {
            lines.push(line.as_str()?.to_owned());
        }
    }
    if let Some(summary) = facts.get("summary").filter(|value| !value.is_null()) {
        lines.push(summary.as_str()?.to_owned());
    }
    let age = mv_state::tasks::format_elapsed(now - when);
    Some(HostReport {
        lines: lines
            .into_iter()
            .map(|line| format!("{line} (as of {age} ago)"))
            .collect(),
        ..HostReport::default()
    })
}

/// Fresh host facts rendered with Python's sweep wording and silence rules.
/// A failed core probe collapses the whole report; volume failures preserve
/// the core facts and name only that unavailable section. When
/// `docker_context` is unset or empty, no `docker` probe is invoked.
pub fn report_with(
    docker_context: Option<&str>,
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> HostReport {
    report_with_context(mv_core::time::now_utc(), None, docker_context, probe)
}

/// Same as [`report_with`], but with an explicit clock and the set of
/// task owners whose temp containers are still in progress (so
/// `container_lines` doesn't flag them as stale leftovers). `None` means
/// "no in-progress context"; no stale-task inference is then made. Project-only
/// temp owners never imply a finished task.
pub fn report_with_context(
    now: time::OffsetDateTime,
    in_progress_owners: Option<&std::collections::BTreeSet<String>>,
    docker_context: Option<&str>,
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> HostReport {
    let Some(docker_context) = normalized_context(docker_context) else {
        return not_configured_host_report();
    };
    let unavailable = || HostReport {
        lines: vec!["docker: unavailable".into()],
        ..HostReport::default()
    };
    let Some(containers) = probe_docker(
        docker_context,
        &["ps", "-a", "--no-trunc", "--format", "{{json .}}"],
        probe,
    )
    .map(|text| host_rows(&text)) else {
        return unavailable();
    };
    let Some(images) = probe_docker(docker_context, &["images", "--format", "{{json .}}"], probe)
        .map(|text| host_rows(&text))
    else {
        return unavailable();
    };
    let mut lines = container_lines(&containers, now, in_progress_owners);
    let mut ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in images {
        let repo = host_field(&row, "Repository");
        let id = host_field(&row, "ID");
        if repo != "<none>" && !id.is_empty() {
            let kept = ids.entry(repo).or_default();
            if !kept.contains(&id) {
                kept.push(id);
            }
        }
    }
    for (repo, ids) in ids.into_iter().filter(|(_, ids)| ids.len() > 2) {
        let mut args = vec!["image", "inspect", "--format", "{{json .RepoDigests}}"];
        args.extend(ids.iter().map(String::as_str));
        let Some(text) = probe_docker(docker_context, &args, probe) else {
            return unavailable();
        };
        let digests: Vec<Value> = text
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        if !digests.is_empty()
            && !digests
                .iter()
                .any(|value| value.as_array().is_some_and(|values| !values.is_empty()))
        {
            lines.push(format!(
                "docker: {repo} keeps {} images (deployed + previous is the rule)",
                ids.len()
            ));
        }
    }
    let Some(usage) = probe_docker(
        docker_context,
        &["system", "df", "--format", "{{json .}}"],
        probe,
    )
    .map(|text| host_rows(&text)) else {
        return unavailable();
    };
    let find = |kind: &str| {
        usage
            .iter()
            .rev()
            .find(|row| host_field(row, "Type") == kind)
    };
    let images = find("Images");
    let cache = find("Build Cache");
    let volumes = usage.iter().rev().find(|row| {
        matches!(
            host_field(row, "Type").as_str(),
            "Volumes" | "Local Volumes"
        )
    });
    let field = |row: Option<&Value>, key| {
        row.map(|row| host_field(row, key))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "unknown".into())
    };
    let mut summary = Vec::new();
    if images
        .and_then(|row| row.get("Reclaimable"))
        .is_some_and(|v| !v.is_null())
        || cache
            .and_then(|row| row.get("Reclaimable"))
            .is_some_and(|v| !v.is_null())
    {
        summary.push(format!(
            "images {} reclaimable",
            field(images, "Reclaimable")
        ));
        summary.push(format!(
            "build cache {} reclaimable",
            field(cache, "Reclaimable")
        ));
    }
    if volumes.is_some() {
        summary.push(format!(
            "volumes {} total, {} reclaimable",
            field(volumes, "Size"),
            field(volumes, "Reclaimable")
        ));
    }
    if let Some(text) = probe_docker(
        docker_context,
        &["volume", "ls", "--format", "{{json .}}"],
        probe,
    ) {
        let mut mounts: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
        for row in &containers {
            let labels = host_labels(row);
            let project = labels
                .get("com.docker.compose.project")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| {
                    labels
                        .get(OWNER_LABEL)
                        .and_then(|owner| {
                            owner_parts(owner, labels.get(TASK_LABEL).map(String::as_str))
                        })
                        .map(|(project, _)| project.to_owned())
                        .unwrap_or_default()
                });
            if !project.is_empty() {
                for mount in host_field(row, "Mounts")
                    .split(',')
                    .filter(|mount| !mount.is_empty())
                {
                    mounts
                        .entry(mount.into())
                        .or_default()
                        .insert(project.clone());
                }
            }
        }
        let mut volume_lines = Vec::new();
        for row in host_rows(&text) {
            let name = host_field(&row, "Name");
            let labels = host_labels(&row);
            let attribution = if let Some(project) = labels
                .get("com.docker.compose.project")
                .filter(|s| !s.is_empty())
            {
                format!("project={project} (compose label)")
            } else if let Some(projects) = mounts.get(&name) {
                format!(
                    "project={} (via mount)",
                    projects.iter().cloned().collect::<Vec<_>>().join(",")
                )
            } else {
                "unattributed".into()
            };
            volume_lines.push(format!("docker: volume {name} {attribution}"));
        }
        volume_lines.sort();
        lines.extend(volume_lines);
    } else {
        lines.push("docker: volumes unavailable".into());
    }
    if !summary.is_empty() {
        lines.push(format!("docker: {}", summary.join(", ")));
    }
    HostReport {
        lines,
        ..HostReport::default()
    }
}

fn host_rows(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(Value::is_object)
        .collect()
}

fn host_field(row: &Value, key: &str) -> String {
    clean(row.get(key).and_then(Value::as_str).unwrap_or(""))
}

fn host_labels(row: &Value) -> BTreeMap<String, String> {
    if let Some(labels) = row.get("Labels").and_then(Value::as_object) {
        return labels
            .iter()
            .filter_map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
            .collect();
    }
    host_field(row, "Labels")
        .split(',')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            (key.to_owned(), value.to_owned())
        })
        .collect()
}

fn docker_timestamp(value: &str) -> Option<time::OffsetDateTime> {
    let (base, _) = value.rsplit_once(' ')?;
    let (date, offset) = base.rsplit_once(' ')?;
    if offset.len() != 5 || !offset.is_ascii() {
        return None;
    }
    mv_core::time::parse_flexible(&format!(
        "{}{}:{}",
        date.replacen(' ', "T", 1),
        &offset[..3],
        &offset[3..]
    ))
    .ok()
}

fn container_lines(
    rows: &[Value],
    now: time::OffsetDateTime,
    in_progress_owners: Option<&std::collections::BTreeSet<String>>,
) -> Vec<String> {
    // Fixed render order, not discovery order: 0=stopped, 1=loose running,
    // 2=random-named unlabeled, 3=stale temp. Each row lands in at most one
    // group; within a group, rows are sorted by name below.
    let mut groups: [Vec<(String, String)>; 4] = std::array::from_fn(|_| Vec::new());
    let mut advisories = Vec::new();
    for row in rows {
        let name = host_field(row, "Names");
        let labels = host_labels(row);
        let created = docker_timestamp(&host_field(row, "CreatedAt"));
        advisories.extend(standard_advisories(
            &name,
            &labels,
            host_field(row, "State").eq_ignore_ascii_case("running"),
            created,
            now,
        ));
        if labels.contains_key("com.docker.compose.project") {
            continue;
        }
        let owner = labels.get(OWNER_LABEL);
        let task_owner = owner
            .and_then(|owner| owner_parts(owner, labels.get(TASK_LABEL).map(String::as_str)))
            .and_then(|(project, task)| task.map(|task| format!("{project}/{task}")));
        let suffix = task_owner
            .as_deref()
            .or(owner.map(String::as_str))
            .map(|owner| format!(" owner={owner}"))
            .unwrap_or_else(|| " unlabeled".into());
        let age = created
            .map(|created| mv_state::tasks::format_elapsed(now - created))
            .unwrap_or_else(|| "unknown age".into());
        let (group, line) =
            if temporary(&name, &labels) && task_owner.is_some() && in_progress_owners.is_some() {
                if in_progress_owners
                    .is_some_and(|owners| owners.contains(task_owner.as_ref().unwrap()))
                {
                    continue;
                }
                (
                    3,
                    format!("docker: stale temp container {name} ({age}){suffix}"),
                )
            } else {
                match host_field(row, "State").to_ascii_lowercase().as_str() {
                    "exited" | "created" => (
                        0,
                        format!("docker: stopped container {name} ({age}){suffix}"),
                    ),
                    "running" => {
                        let Some(created) = created else { continue };
                        let elapsed = now - created;
                        let random = name.split_once('_').is_some_and(|(a, b)| {
                            !a.is_empty()
                                && !b.is_empty()
                                && a.bytes().chain(b.bytes()).all(|c| c.is_ascii_lowercase())
                        });
                        if owner.is_none() && random {
                            (
                                2,
                                format!("docker: random-named container {name} up {age} unlabeled"),
                            )
                        } else if elapsed >= time::Duration::hours(1) {
                            (
                                1,
                                format!("docker: loose container {name} up {age}{suffix}"),
                            )
                        } else {
                            continue;
                        }
                    }
                    _ => continue,
                }
            };
        groups[group].push((name, line));
    }
    advisories.sort();
    groups
        .into_iter()
        .flat_map(|mut group| {
            group.sort_by(|a, b| a.0.cmp(&b.0));
            group.into_iter().map(|(_, line)| line)
        })
        .chain(advisories.into_iter().map(|line| format!("docker: {line}")))
        .collect()
}

#[cfg(test)]
mod host_tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn now() -> time::OffsetDateTime {
        mv_core::time::parse_flexible("2026-11-06T12:00:00Z").unwrap()
    }

    fn container(name: &str, state: &str, labels: &str, created: &str) -> Value {
        json!({"Names": name, "State": state, "Labels": labels, "CreatedAt": created})
    }

    #[test]
    fn containers_match_python_order_wording_and_silence_rules() {
        let old = "2026-11-06 10:00:00 +0000 UTC";
        let recent = "2026-11-06 11:59:30 +0000 UTC";
        let owners = BTreeSet::from(["demo/live".to_owned()]);
        let rows = vec![
            container("z-stop", "exited", "", old),
            container(
                "a-stop",
                "created",
                "multiverse.owner=demo/task",
                "bad date",
            ),
            container("loose", "running", "multiverse.owner=demo/orch", old),
            container("happy_otter", "running", "", recent),
            container(
                "temp",
                "running",
                "multiverse.owner=demo/finished,multiverse.temp=1",
                recent,
            ),
            container(
                "live",
                "exited",
                "multiverse.owner=demo/live,multiverse.temp=1",
                old,
            ),
            container("compose", "exited", "com.docker.compose.project=demo", old),
            container("young", "running", "", recent),
            container("unknown", "running", "", "bad date"),
            container("dead", "dead", "", old),
        ];
        assert_eq!(
            container_lines(&rows, now(), Some(&owners)),
            [
                "docker: stopped container a-stop (unknown age) owner=demo/task",
                "docker: stopped container z-stop (2 hr) unlabeled",
                "docker: loose container loose up 2 hr owner=demo/orch",
                "docker: random-named container happy_otter up 30 sec unlabeled",
                "docker: stale temp container temp (30 sec) owner=demo/finished",
                "docker: a-stop: workload missing multiverse.purpose",
                "docker: live: temporary workload missing multiverse.lifetime",
                "docker: live: workload missing multiverse.purpose",
                "docker: loose: workload missing multiverse.purpose",
                "docker: temp: temporary workload missing multiverse.lifetime",
                "docker: temp: workload missing multiverse.purpose",
            ]
        );
        assert!(docker_timestamp("bad").is_none());
        assert_eq!(
            docker_timestamp("2026-11-06 04:00:00 -0800 PST"),
            Some(now())
        );
        assert_eq!(
            container_lines(
                &[container(
                    "future",
                    "exited",
                    "",
                    "2026-11-06 13:00:00 +0000 UTC"
                )],
                now(),
                None
            ),
            ["docker: stopped container future (0 sec) unlabeled"]
        );
        assert_eq!(
            container_lines(
                &[container(
                    "temp",
                    "exited",
                    "multiverse.owner=demo/live,multiverse.temp=1",
                    old
                )],
                now(),
                None
            ),
            [
                "docker: stopped container temp (2 hr) owner=demo/live",
                "docker: temp: temporary workload missing multiverse.lifetime",
                "docker: temp: workload missing multiverse.purpose",
            ]
        );
    }

    #[test]
    fn current_task_labels_and_project_one_offs_keep_host_attribution() {
        let owners = BTreeSet::from(["demo/live".to_owned()]);
        let base = "multiverse.owner=demo,multiverse.temp=1,multiverse.purpose=test,multiverse.lifetime=1d";
        let old = "2026-11-06 10:00:00 +0000 UTC";
        let rows = [
            container(
                "live",
                "running",
                &format!("{base},multiverse.task=live"),
                old,
            ),
            container(
                "finished",
                "running",
                &format!("{base},multiverse.task=finished"),
                old,
            ),
            container("one-off", "running", base, old),
        ];
        assert_eq!(
            container_lines(&rows, now(), Some(&owners)),
            [
                "docker: loose container one-off up 2 hr owner=demo",
                "docker: stale temp container finished (2 hr) owner=demo/finished",
            ]
        );
    }

    #[test]
    fn host_advisories_include_live_tasks_compose_and_legacy_temp_names() {
        let owners = BTreeSet::from(["demo/live".to_owned()]);
        let old = "2026-11-06 10:00:00 +0000 UTC";
        let rows = [
            container("live", "running", "multiverse.owner=demo,multiverse.task=live,multiverse.temp=1,multiverse.lifetime=1h", old),
            container("compose", "running", "com.docker.compose.project=demo,multiverse.owner=demo,multiverse.temp=1,multiverse.lifetime=90", old),
            container("mvt-demo-abcdef-test", "running", "", old),
        ];
        assert_eq!(container_lines(&rows, now(), Some(&owners)), [
            "docker: loose container mvt-demo-abcdef-test up 2 hr unlabeled",
            "docker: compose: malformed multiverse.lifetime=90 (expected positive integer and m, h or d)",
            "docker: compose: workload missing multiverse.purpose",
            "docker: live: over lifetime (1h)",
            "docker: live: workload missing multiverse.purpose",
            "docker: mvt-demo-abcdef-test: temporary workload missing multiverse.lifetime",
            "docker: mvt-demo-abcdef-test: workload missing multiverse.purpose",
        ]);
    }

    #[test]
    fn host_scan_reports_only_excess_local_images_attributed_volumes_and_one_summary() {
        // Revert-mutation: drop --context from any host probe (ps, images, image inspect, system df, or volume ls) -> prefix assertion fails.
        let mut calls = Vec::new();
        let report = report_with_context(now(), None, Some("build-host"), &mut |program, args| {
            assert_eq!(program, "docker");
            calls.push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
            assert_eq!(&args[..2], ["--context", "build-host"]);
            Some(match &args[2..] {
                ["ps", "-a", "--no-trunc", "--format", "{{json .}}"] => concat!(
                    "{\"Names\":\"compose\",\"State\":\"running\",\"Labels\":\"com.docker.compose.project=demo\",\"Mounts\":\"shared\"}\n",
                    "{\"Names\":\"owned\",\"Labels\":\"multiverse.owner=other/orch\",\"Mounts\":\"shared\"}\n",
                ).into(),
                ["images", "--format", "{{json .}}"] => {
                    let mut rows = Vec::new();
                    for (repo, ids) in [("local", vec!["a", "b", "c", "c"]), ("pulled", vec!["d", "e", "f"]), ("normal", vec!["x", "y"]), ("<none>", vec!["g", "h", "i"])] {
                        for id in ids { rows.push(json!({"Repository": repo, "ID": id}).to_string()); }
                    }
                    rows.join("\n")
                }
                ["image", "inspect", "--format", "{{json .RepoDigests}}", "a", "b", "c"] => "[]\n[]\n[]\n".into(),
                ["image", "inspect", "--format", "{{json .RepoDigests}}", "d", "e", "f"] => "[\"repo@sha256:d\"]\n".into(),
                ["system", "df", "--format", "{{json .}}"] => concat!(
                    "{\"Type\":\"Images\",\"Reclaimable\":\"2GB (66%)\"}\n",
                    "{\"Type\":\"Build Cache\",\"Reclaimable\":\"4GB (100%)\"}\n",
                    "{\"Type\":\"Local Volumes\",\"Size\":\"3GB\",\"Reclaimable\":\"1GB\"}\n",
                    "{\"Type\":\"Containers\",\"Size\":\"8GB\",\"Reclaimable\":\"7GB\"}\n",
                ).into(),
                ["volume", "ls", "--format", "{{json .}}"] => concat!(
                    "{\"Name\":\"shared\"}\n",
                    "{\"Name\":\"orphan\"}\n",
                    "{\"Name\":\"labeled\",\"Labels\":\"com.docker.compose.project=label\"}\n",
                ).into(),
                _ => panic!("unexpected or mutating Docker probe: {args:?}"),
            })
        });
        assert_eq!(calls.len(), 6);
        assert!(
            calls
                .iter()
                .all(|argv| argv.len() >= 2 && argv[0] == "--context" && argv[1] == "build-host"),
            "every docker probe must begin with --context build-host: {calls:?}"
        );
        assert_eq!(report.lines, [
            "docker: owned: workload missing multiverse.purpose",
            "docker: local keeps 3 images (deployed + previous is the rule)",
            "docker: volume labeled project=label (compose label)",
            "docker: volume orphan unattributed",
            "docker: volume shared project=demo,other (via mount)",
            "docker: images 2GB (66%) reclaimable, build cache 4GB (100%) reclaimable, volumes 3GB total, 1GB reclaimable",
        ]);
        assert!(report.reclaimable.is_empty());
    }

    #[test]
    fn core_failures_collapse_but_volume_failure_preserves_core_facts() {
        // Revert-mutation: drop --context from any core or volume probe in report_with_context -> prefix assertion fails.
        for failing in ["ps", "images", "system"] {
            let report = report_with(Some("build-host"), &mut |_, args| {
                assert_eq!(&args[..2], ["--context", "build-host"]);
                (args[2] != failing).then(String::new)
            });
            assert_eq!(report.lines, ["docker: unavailable"]);
        }
        let report = report_with(Some("build-host"), &mut |_, args| {
            assert_eq!(&args[..2], ["--context", "build-host"]);
            match args[2] {
                "volume" => None,
                "system" => Some("{\"Type\":\"Build Cache\",\"Reclaimable\":\"1GB\"}".into()),
                _ => Some(String::new()),
            }
        });
        assert_eq!(
            report.lines,
            [
                "docker: volumes unavailable",
                "docker: images unknown reclaimable, build cache 1GB reclaimable"
            ]
        );
        assert_eq!(
            report_with(Some("build-host"), &mut |_, _| Some(
                "not JSON\n[]\n{}\n".into()
            ))
            .lines,
            ["docker: volume  unattributed"]
        );
        assert!(report_with(Some("build-host"), &mut |_, _| Some(
            "not JSON\n[]\n".into()
        ))
        .lines
        .is_empty());
    }

    #[test]
    fn cached_facts_render_fresh_ages_and_expire_at_the_python_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".multiverse/dockerreport-cache.json");
        std::fs::create_dir(path.parent().unwrap()).unwrap();
        let facts = json!({
            "context": "build-host",
            "when": "2026-11-06T11:50:00+00:00", "available": true,
            "containers": [container("old", "exited", "", "2026-11-06 10:00:00 +0000 UTC")],
            "images": [], "volumes": [], "summary": "docker: images 1GB reclaimable, build cache unknown reclaimable",
        });
        std::fs::write(&path, facts.to_string()).unwrap();
        assert_eq!(
            cached_report(dir.path(), now(), &BTreeSet::new(), "build-host")
                .unwrap()
                .lines,
            [
                "docker: stopped container old (2 hr) unlabeled (as of 10 min ago)",
                "docker: images 1GB reclaimable, build cache unknown reclaimable (as of 10 min ago)",
            ]
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), facts.to_string());
        assert!(cached_report(
            dir.path(),
            now() + time::Duration::minutes(20),
            &BTreeSet::new(),
            "build-host",
        )
        .is_none());
        assert!(cached_report(
            dir.path(),
            now() - time::Duration::minutes(11),
            &BTreeSet::new(),
            "build-host",
        )
        .is_none());
        let mut partial = facts.clone();
        partial.as_object_mut().unwrap().remove("volumes");
        std::fs::write(&path, partial.to_string()).unwrap();
        assert!(cached_report(dir.path(), now(), &BTreeSet::new(), "build-host").is_none());
        partial["volumes"] = json!([]);
        partial["containers"][0]["Names"] = json!(42);
        std::fs::write(&path, partial.to_string()).unwrap();
        assert!(cached_report(dir.path(), now(), &BTreeSet::new(), "build-host").is_none());
        std::fs::write(
            &path,
            json!({"context": "build-host", "when":"2026-11-06T11:50:00Z", "available":false})
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            cached_report(dir.path(), now(), &BTreeSet::new(), "build-host")
                .unwrap()
                .lines,
            ["docker: unavailable"]
        );
    }

    #[test]
    fn cached_report_misses_without_context_or_on_context_mismatch_and_hits_same_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".multiverse/dockerreport-cache.json");
        std::fs::create_dir(path.parent().unwrap()).unwrap();

        // Old-format cache with no "context" field must be a miss, not an error.
        let old_format = json!({
            "when": "2026-11-06T11:50:00+00:00",
            "available": true,
            "containers": [container("old", "exited", "", "2026-11-06 10:00:00 +0000 UTC")],
            "images": [],
            "volumes": [],
            "summary": "docker: images 1GB reclaimable, build cache unknown reclaimable",
        });
        std::fs::write(&path, old_format.to_string()).unwrap();
        assert!(cached_report(dir.path(), now(), &BTreeSet::new(), "ctx-b").is_none());

        // Null, non-string, empty, and whitespace-only context values are also misses.
        for bad_context in [json!(null), json!(42), json!(""), json!("   ")] {
            let mut record = old_format.clone();
            record["context"] = bad_context;
            std::fs::write(&path, record.to_string()).unwrap();
            assert!(cached_report(dir.path(), now(), &BTreeSet::new(), "ctx-b").is_none());
        }

        // Unavailable cache from old format or another context must also miss.
        for unavailable in [
            json!({"when": "2026-11-06T11:50:00Z", "available": false}),
            json!({"context": "ctx-a", "when": "2026-11-06T11:50:00Z", "available": false}),
        ] {
            std::fs::write(&path, unavailable.to_string()).unwrap();
            assert!(cached_report(dir.path(), now(), &BTreeSet::new(), "ctx-b").is_none());
        }

        // Cache for context A misses when asking for context B, and hits for context A.
        let mut ctx_a = old_format;
        ctx_a["context"] = json!("ctx-a");
        std::fs::write(&path, ctx_a.to_string()).unwrap();
        assert!(cached_report(dir.path(), now(), &BTreeSet::new(), "ctx-b").is_none());
        assert_eq!(
            cached_report(dir.path(), now(), &BTreeSet::new(), "ctx-a")
                .unwrap()
                .lines,
            [
                "docker: stopped container old (2 hr) unlabeled (as of 10 min ago)",
                "docker: images 1GB reclaimable, build cache unknown reclaimable (as of 10 min ago)",
            ]
        );
    }

    #[test]
    fn sweep_report_names_unreadable_history() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join(".multiverse").join("routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let config = mv_config::load::load_config_str(
            &format!(
                "[projects.demo]\npath = {:?}\n[docker]\ncontext = 'test'\n",
                dir.path().to_string_lossy()
            ),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let report = report_for_sweep_with(&config, now(), &mut |_, _| None);
        assert!(
            report
                .lines
                .iter()
                .any(|line| line.contains("routing history unreadable")
                    && line.contains(log.to_str().unwrap())
                    && line.contains("demo")),
            "{report:?}"
        );
    }

    #[test]
    fn report_for_sweep_with_cache_misses_old_or_other_context_and_hits_same_context() {
        // Revert-mutation: skip the context check in cached_report or omit --context on re-probe -> stale cache is served or prefix check fails.
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("hub");
        let cache_path = hub.join(".multiverse/dockerreport-cache.json");
        std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();

        let config_for = |context: Option<&str>| {
            let toml_text = match context {
                Some(ctx) => format!(
                    "[projects.multiverse]\npath = {:?}\n[docker]\ncontext = {ctx:?}\n",
                    hub.to_string_lossy()
                ),
                None => format!(
                    "[projects.multiverse]\npath = {:?}\n",
                    hub.to_string_lossy()
                ),
            };
            mv_config::load::load_config_str(&toml_text, &dir.path().join("config.toml")).unwrap()
        };
        let config_b = config_for(Some("ctx-b"));

        let live_probe =
            |calls: &mut Vec<Vec<String>>, program: &str, args: &[&str]| -> Option<String> {
                assert_eq!(program, "docker");
                calls.push(args.iter().map(|arg| (*arg).to_owned()).collect());
                Some(match args {
                    ["--context", "ctx-b", "system", "df", "--format", "{{json .}}"] => {
                        "{\"Type\":\"Images\",\"Reclaimable\":\"1GB (50%)\"}\n".into()
                    }
                    ["--context", "ctx-b", ..] => String::new(),
                    _ => panic!("expected --context ctx-b re-probe, got {args:?}"),
                })
            };

        // 1. Old-format cache with no context -> miss and re-probe with --context ctx-b.
        let old_format = json!({
            "when": "2026-11-06T11:50:00+00:00",
            "available": true,
            "containers": [container("stale-old", "exited", "", "2026-11-06 10:00:00 +0000 UTC")],
            "images": [],
            "volumes": [],
            "summary": "docker: images 9GB reclaimable, build cache unknown reclaimable",
        });
        std::fs::write(&cache_path, old_format.to_string()).unwrap();
        let mut calls = Vec::new();
        let report = report_for_sweep_with(&config_b, now(), &mut |program, args| {
            live_probe(&mut calls, program, args)
        });
        assert_eq!(calls.len(), 4);
        assert!(calls
            .iter()
            .all(|argv| argv.len() >= 2 && argv[0] == "--context" && argv[1] == "ctx-b"));
        assert_eq!(
            report.lines,
            ["docker: images 1GB (50%) reclaimable, build cache unknown reclaimable"]
        );

        // 2. Cache for context A while config says B -> miss and re-probe with --context ctx-b.
        let mut ctx_a_cache = old_format.clone();
        ctx_a_cache["context"] = json!("ctx-a");
        ctx_a_cache["containers"] = json!([container(
            "from-ctx-a",
            "exited",
            "",
            "2026-11-06 10:00:00 +0000 UTC"
        )]);
        std::fs::write(&cache_path, ctx_a_cache.to_string()).unwrap();
        let mut calls = Vec::new();
        let report = report_for_sweep_with(&config_b, now(), &mut |program, args| {
            live_probe(&mut calls, program, args)
        });
        assert_eq!(calls.len(), 4);
        assert!(calls
            .iter()
            .all(|argv| argv.len() >= 2 && argv[0] == "--context" && argv[1] == "ctx-b"));
        assert_eq!(
            report.lines,
            ["docker: images 1GB (50%) reclaimable, build cache unknown reclaimable"]
        );

        // 3. Cache for context B while config says B -> hit with zero probes spawned.
        let mut ctx_b_cache = old_format;
        ctx_b_cache["context"] = json!("ctx-b");
        ctx_b_cache["containers"] = json!([container(
            "from-ctx-b",
            "exited",
            "",
            "2026-11-06 10:00:00 +0000 UTC"
        )]);
        std::fs::write(&cache_path, ctx_b_cache.to_string()).unwrap();
        let mut hit_calls = 0usize;
        let report = report_for_sweep_with(&config_b, now(), &mut |program, args| {
            hit_calls += 1;
            panic!("matching cache hit must not probe {program} {args:?}");
        });
        assert_eq!(hit_calls, 0);
        assert_eq!(
            report.lines,
            [
                "docker: stopped container from-ctx-b (2 hr) unlabeled (as of 10 min ago)",
                "docker: images 9GB reclaimable, build cache unknown reclaimable (as of 10 min ago)",
            ]
        );

        // 4. Unset config context with fresh cache still on disk -> not configured, zero probes.
        let config_unset = config_for(None);
        let mut unset_calls = 0usize;
        let report = report_for_sweep_with(&config_unset, now(), &mut |program, args| {
            unset_calls += 1;
            panic!("unset [docker] context must never probe {program} {args:?}");
        });
        assert_eq!(unset_calls, 0);
        assert_eq!(report.lines, [NOT_CONFIGURED_LINE]);
    }

    #[test]
    fn failed_image_inspect_does_not_publish_a_partial_report() {
        // Revert-mutation: drop --context from the image-inspect call -> prefix assertion fails.
        assert_eq!(
            report_with(Some("build-host"), &mut |_, args| {
                assert_eq!(&args[..2], ["--context", "build-host"]);
                match args[2] {
                    "images" => Some(
                        ["a", "b", "c"]
                            .map(|id| json!({"Repository":"local", "ID":id}).to_string())
                            .join("\n"),
                    ),
                    "image" => None,
                    _ => Some(String::new()),
                }
            })
            .lines,
            ["docker: unavailable"]
        );
    }

    #[test]
    fn unset_docker_context_spawns_no_probe_and_reports_not_configured() {
        // Revert-mutation: move the unset-context guard after the probe in report_with_context or report_for_sweep_with -> probe panics and test fails.
        for context in [None, Some(""), Some("   ")] {
            let mut calls = 0usize;
            let report = report_with(context, &mut |program, args| {
                calls += 1;
                panic!("unset context must never probe {program} {args:?}");
            });
            assert_eq!(calls, 0);
            assert_eq!(report.lines, [NOT_CONFIGURED_LINE]);
        }

        let dir = tempfile::tempdir().unwrap();
        for toml_text in ["", "[docker]\ncontext = \"\"\n"] {
            let config =
                mv_config::load::load_config_str(toml_text, &dir.path().join("config.toml"))
                    .unwrap();
            let mut calls = 0usize;
            let report = report_for_sweep_with(&config, now(), &mut |program, args| {
                calls += 1;
                panic!("unset [docker] context must never probe {program} {args:?}");
            });
            assert_eq!(calls, 0);
            assert_eq!(report.lines, [NOT_CONFIGURED_LINE]);
        }
    }

    #[test]
    fn report_for_sweep_with_configured_context_prefixes_every_docker_call() {
        // Revert-mutation: drop --context from report_for_sweep_with or any probe it invokes -> prefix assertion fails.
        let dir = tempfile::tempdir().unwrap();
        let config = mv_config::load::load_config_str(
            "[docker]\ncontext = \"build-host\"\n",
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let mut calls = Vec::new();
        let report = report_for_sweep_with(&config, now(), &mut |program, args| {
            assert_eq!(program, "docker");
            calls.push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
            Some(match args {
                ["--context", "build-host", "images", ..] => ["a", "b", "c"]
                    .map(|id| json!({"Repository":"local", "ID":id}).to_string())
                    .join("\n"),
                ["--context", "build-host", "image", "inspect", ..] => "[]\n[]\n[]\n".into(),
                ["--context", "build-host", ..] => String::new(),
                _ => panic!("expected --context build-host prefix, got {args:?}"),
            })
        });
        assert_eq!(calls.len(), 5);
        assert!(
            calls
                .iter()
                .all(|argv| argv.len() >= 2 && argv[0] == "--context" && argv[1] == "build-host"),
            "every docker call must begin with --context build-host: {calls:?}"
        );
        assert_eq!(
            report.lines,
            ["docker: local keeps 3 images (deployed + previous is the rule)"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_probe_captures_only_fake_docker_output() {
        // Revert-mutation: drop or alter forwarded argv in host_probe -> fake-docker exits 9 and test fails.
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("fake-docker");
        crate::usage::test_scripts::write_script(&binary, "#!/bin/sh\n[ \"$1\" = ps ] || exit 9\nprintf '%s\\n' '{\"Names\":\"fake\",\"State\":\"exited\"}'\n", 0o700);
        let text = host_probe(binary.to_str().unwrap(), &["ps"]).unwrap();
        assert_eq!(
            container_lines(&host_rows(&text), now(), None),
            ["docker: stopped container fake (unknown age) unlabeled"]
        );
        crate::usage::test_scripts::write_script(&binary, "#!/bin/sh\nexit 7\n", 0o700);
        assert!(host_probe(binary.to_str().unwrap(), &["ps"]).is_none());
    }
}

/// Card `20261115-b-9815fe`: one host process observed by the shared,
/// bounded cwd probe below — used by `sweep`'s own closed-lane report
/// and the leftover listing on `worktrees --prune` / `tasks --reclaimable`.
/// Finding a process here is read-only evidence; this module never signals it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessCwd {
    pub pid: u32,
    pub cwd: PathBuf,
    pub command: String,
    pub cpu_percent: String,
}

/// Which host-cwd lookup a snapshot should use. Decided once, from `cfg!`,
/// at the real entry point ([`process_cwds`]) — but carried as an
/// explicit parameter through the `_with` functions below so
/// `leftover_report_tests` can select [`HostOs::Linux`] on any host,
/// driving that branch's fakes (`linux_cwd`) without ever needing a real
/// `/proc` entry or a Linux box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    Macos,
    Linux,
    Other,
}

impl HostOs {
    fn current() -> Self {
        if cfg!(target_os = "macos") {
            HostOs::Macos
        } else if cfg!(target_os = "linux") {
            HostOs::Linux
        } else {
            HostOs::Other
        }
    }
}

/// Production Linux cwd lookup: the real `/proc/<pid>/cwd` symlink target.
/// Injectable via [`process_cwds_with`]'s `linux_cwd` seam, the same way
/// [`host_probe`] is injectable for `ps`/`lsof`, so a test can drive the
/// Linux branch with a fake instead of a real `/proc` entry.
fn proc_cwd_link(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// `ps`+`lsof` (macOS) / `/proc/<pid>/cwd` (Linux) snapshot of every host
/// process and its working directory, through the shared [`host_probe`]
/// subprocess seam already used for `sweep`'s own closed-lane report.
/// `None` means the probe itself failed (unsupported OS, subprocess
/// failure) — never read as "no processes". This process's own pid is
/// always excluded: leftover listing invoked with its cwd inside the very
/// lane it is pruning must never find itself among the candidates.
pub fn process_cwds() -> Option<Vec<ProcessCwd>> {
    process_cwds_with(&mut host_probe, &mut proc_cwd_link, HostOs::current())
}

/// Same as [`process_cwds`], with injectable `ps`/`lsof` and `/proc/<pid>/cwd`
/// seams — the latter via `linux_cwd` — so leftover listing can share this
/// one implementation instead of duplicating the parsing, and so a test
/// can pick `os` independently of the host it runs on. `None` on any probe
/// failure or an unsupported OS — the probe gives no further detail worth
/// a dedicated error type here, and every caller already treats this the
/// same way [`process_cwds`] does: unknown, never "no processes".
pub fn process_cwds_with(
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
    linux_cwd: &mut impl FnMut(u32) -> Option<PathBuf>,
    os: HostOs,
) -> Option<Vec<ProcessCwd>> {
    // Such a system need not have `ps` either; Windows has not.
    if os == HostOs::Other {
        return None;
    }
    let stdout = probe("ps", &["-axo", "pid=,pcpu=,comm="])?;
    let mut metadata = HashMap::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(cpu) = parts.next() else {
            continue;
        };
        let command = parts.collect::<Vec<_>>().join(" ");
        if command.is_empty() {
            continue;
        }
        metadata.insert(pid, (command, cpu.to_string()));
    }
    let mut cwds: HashMap<u32, PathBuf> = HashMap::new();
    match os {
        HostOs::Macos => {
            let stdout = probe("lsof", &["-a", "-d", "cwd", "-Fpcn"])?;
            let mut pid = None;
            for line in stdout.lines() {
                if let Some(rest) = line.strip_prefix('p') {
                    pid = rest.parse().ok();
                } else if let Some(rest) = line.strip_prefix("n/") {
                    if let Some(pid) = pid {
                        cwds.insert(pid, PathBuf::from(format!("/{rest}")));
                    }
                }
            }
        }
        HostOs::Linux => {
            for pid in metadata.keys().copied() {
                if let Some(cwd) = linux_cwd(pid) {
                    cwds.insert(pid, cwd);
                }
            }
        }
        HostOs::Other => return None,
    }
    let own_pid = std::process::id();
    let mut rows: Vec<ProcessCwd> = cwds
        .into_iter()
        .filter(|(pid, _)| *pid != own_pid)
        .filter_map(|(pid, cwd)| {
            let (command, cpu_percent) = metadata.get(&pid)?.clone();
            Some(ProcessCwd {
                pid,
                cwd,
                command,
                cpu_percent,
            })
        })
        .collect();
    rows.sort_by_key(|p| p.pid);
    Some(rows)
}

/// Processes from one [`process_cwds`] snapshot whose canonical cwd is at
/// or under `lane_root`'s own canonical path. Shared by `sweep`'s own
/// closed-lane matching (many lane roots, one snapshot) and the reaper
/// (one root): both ask exactly this question, and `Path::starts_with`
/// compares path components, not raw strings, so a sibling directory like
/// `<lane>-other` is never mistaken for a child of `<lane>`. Neither a
/// `lane_root` nor a process `cwd` that fails to canonicalize (already
/// removed, or a dead process whose `/proc` entry raced away) matches
/// anything.
pub fn processes_under(lane_root: &Path, processes: &[ProcessCwd]) -> Vec<ProcessCwd> {
    let Ok(root) = lane_root.canonicalize() else {
        return Vec::new();
    };
    processes
        .iter()
        .filter(|process| {
            process
                .cwd
                .canonicalize()
                .map(|cwd| cwd == root || cwd.starts_with(&root))
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

/// A pid-and-command label for one process, shared by every caller that
/// prints a leftover: `sweep`'s own closed-lane report, and the report-only
/// leftover lines on `worktrees --prune` and `tasks --reclaimable`. Matches
/// `sweep.rs`'s own pre-port formatting (command trimmed to 160 chars,
/// whitespace collapsed) so none of those call sites changes its printed
/// shape by switching to this one.
pub fn process_label(process: &ProcessCwd) -> String {
    let command: String = process
        .command
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let command: String = command.chars().take(160).collect();
    format!("pid {} {command}", process.pid)
}

/// Decision 6 (card `20261115-b-9815fe`): never presented as a leftover
/// the operator is asked to end, even when its cwd matches a lane under
/// prune/reclaim — a shell or Herdr itself by name, pid 1, or any ancestor
/// of this very process. A leaked `cargo test` may share a shell's pgid
/// with that shell; this process's own ancestor chain is never a lane
/// leftover no matter whose cwd it reports.
const PROTECTED_COMMANDS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "csh",
    "tcsh",
    "nu",
    "herdr",
    "herdr-server",
];

/// The shells and terminals of Windows, protected there like
/// [`PROTECTED_COMMANDS`]. In lower case and without `.exe`.
#[cfg(windows)]
const PROTECTED_WINDOWS_COMMANDS: &[&str] = &[
    "powershell",
    "pwsh",
    "cmd",
    "conhost",
    "openconsole",
    "windowsterminal",
];

/// Whether `command` names a protected program by a Windows executable name:
/// in any case, with or without `.exe`, and with or without its folder.
#[cfg(windows)]
fn protected_windows_command(command: &str) -> bool {
    let file = command.rsplit(['/', '\\']).next().unwrap_or(command);
    // A folder may have a space in its name, and arguments may follow the name.
    [file, command_name(command)].into_iter().any(|name| {
        let name = name.trim().to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        PROTECTED_COMMANDS.contains(&name) || PROTECTED_WINDOWS_COMMANDS.contains(&name)
    })
}

fn command_name(command: &str) -> &str {
    let first = command.split_whitespace().next().unwrap_or("");
    first.rsplit('/').next().unwrap_or(first)
}

/// This process's own ancestor pids, immediate parent first, walked via
/// `ps -o ppid=` one hop at a time — the same subprocess seam [`host_probe`]
/// already uses, bounded to 64 hops so a cycle a stub test probe returns
/// (never a cycle a real `ps` would) cannot loop forever. Stops at the
/// first hop the probe cannot answer, or at pid 1.
#[cfg(unix)]
pub fn own_ancestor_pids() -> Vec<u32> {
    own_ancestor_pids_with(std::process::id(), &mut host_probe)
}

/// This process's own ancestors, immediate parent first, from the process table
/// of Windows. The walk ends where a parent is gone, since nobody takes over its
/// children there. It also ends at a process that this user may not ask about,
/// and then the answer says that it is not complete.
#[cfg(windows)]
pub fn own_ancestor_pids() -> std::io::Result<mv_core::proc::table::Ancestors> {
    mv_core::proc::table::own_ancestors()
}

/// Same as [`own_ancestor_pids`], with an injectable `ps` probe and a
/// starting pid, so a test can walk a fabricated process tree instead of
/// this process's real one.
pub fn own_ancestor_pids_with(
    mut pid: u32,
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> Vec<u32> {
    let mut ancestors = Vec::new();
    for _ in 0..64 {
        let Some(out) = probe("ps", &["-o", "ppid=", "-p", &pid.to_string()]) else {
            break;
        };
        let Some(ppid) = out.trim().parse::<u32>().ok() else {
            break;
        };
        if ancestors.contains(&ppid) {
            break;
        }
        ancestors.push(ppid);
        if ppid <= 1 {
            break;
        }
        pid = ppid;
    }
    ancestors
}

/// Card `20261123-b-ccc2cc`: one process's parent pid and full argument
/// list (`ps -o ppid=,command=`), which a [`process_cwds`] snapshot does
/// not carry — its `comm=` column names only the executable, so neither an
/// orphaned leftover (parent pid 1) nor an ssh ControlMaster's own `[mux]`
/// title is visible there. `None` when the pid is gone or `ps` fails.
///
/// On Windows `args` is only the name of the executable file, because the
/// documented process table has no arguments. `ppid` is 0 there when the parent
/// is gone: no process has that number, and nobody takes over an orphan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessParent {
    pub ppid: u32,
    pub args: String,
}

/// [`ProcessParent`] for `pid` via the real `ps`.
#[cfg(unix)]
pub fn process_parent(pid: u32) -> Option<ProcessParent> {
    process_parent_with(pid, &mut host_probe)
}

/// [`ProcessParent`] for `pid` from the process table of Windows. `None` when
/// the pid is gone. An error when who started it cannot be told, for example
/// because this user may not ask about one of the two.
#[cfg(windows)]
pub fn process_parent(pid: u32) -> std::io::Result<Option<ProcessParent>> {
    use mv_core::proc::table::{Parent, ProcessTable};

    let table = ProcessTable::read()?;
    let Some(process) = table.get(pid) else {
        return Ok(None);
    };
    let ppid = match table.parent(process) {
        Parent::Running(parent) => parent.id(),
        Parent::Gone => 0,
        Parent::Unknown(id) => {
            return Err(std::io::Error::other(format!(
                "whether process {id} is the parent of process {pid} cannot be determined"
            )))
        }
    };
    Ok(Some(ProcessParent {
        ppid,
        args: process.name().to_string_lossy().into_owned(),
    }))
}

/// Same as [`process_parent`], with the same injectable `ps` probe
/// [`own_ancestor_pids_with`] takes.
pub fn process_parent_with(
    pid: u32,
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> Option<ProcessParent> {
    let out = probe("ps", &["-o", "ppid=,command=", "-p", &pid.to_string()])?;
    let line = out.lines().map(str::trim).find(|line| !line.is_empty())?;
    let (ppid, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    Some(ProcessParent {
        ppid: ppid.parse().ok()?,
        args: args.trim().to_string(),
    })
}

/// Whether `process` must never be presented as a leftover the operator
/// is asked to end. `own_ancestor_pids` is one `ps` walk a caller makes
/// once per pass, not once per candidate.
pub fn protected(process: &ProcessCwd, ancestors: &[u32]) -> bool {
    #[cfg(windows)]
    if protected_windows_command(&process.command) {
        return true;
    }
    process.pid == 1
        || PROTECTED_COMMANDS.contains(&command_name(&process.command))
        || ancestors.contains(&process.pid)
}

#[cfg(test)]
mod leftover_report_tests {
    use super::*;

    fn process(pid: u32) -> ProcessCwd {
        ProcessCwd {
            pid,
            cwd: PathBuf::from("/lane"),
            command: "sleep 300".into(),
            cpu_percent: "0.0".into(),
        }
    }

    #[test]
    fn processes_under_matches_only_real_descendants_never_a_sibling_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let lane = dir.path().join("lane");
        let sibling = dir.path().join("lane-other");
        std::fs::create_dir_all(lane.join("nested")).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let processes = vec![
            ProcessCwd {
                pid: 1,
                cwd: lane.clone(),
                command: "a".into(),
                cpu_percent: "0".into(),
            },
            ProcessCwd {
                pid: 2,
                cwd: lane.join("nested"),
                command: "b".into(),
                cpu_percent: "0".into(),
            },
            ProcessCwd {
                pid: 3,
                cwd: sibling,
                command: "c".into(),
                cpu_percent: "0".into(),
            },
        ];
        let matched = processes_under(&lane, &processes);
        assert_eq!(
            matched.iter().map(|p| p.pid).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn process_cwds_never_includes_this_process_own_pid() {
        // Card `20261116-b-acc032`: exercised with `os` forced to both
        // values so this test proves the Linux seam (`linux_cwd`) on any
        // host, not just whichever platform happens to run it.
        let own = std::process::id();
        for os in [HostOs::Macos, HostOs::Linux] {
            let mut probe = |program: &str, _args: &[&str]| -> Option<String> {
                match program {
                    "ps" => Some(format!("{own} 0.0 sleep\n4242 0.0 sleep\n")),
                    "lsof" => Some(format!("p{own}\nn/lane\np4242\nn/lane\n")),
                    _ => None,
                }
            };
            let mut linux_cwd = |pid: u32| -> Option<PathBuf> {
                (pid == own || pid == 4242).then(|| PathBuf::from("/lane"))
            };
            let rows = process_cwds_with(&mut probe, &mut linux_cwd, os).unwrap();
            assert_eq!(
                rows.iter().map(|p| p.pid).collect::<Vec<_>>(),
                vec![4242],
                "{os:?}"
            );
        }
    }

    /// Fails if a system whose processes cannot be listed looks like one
    /// without processes, or runs a program to find out.
    #[test]
    fn an_unsupported_system_has_no_process_list_rather_than_an_empty_one() {
        let rows = process_cwds_with(
            &mut |program, _| panic!("unexpected probe {program}"),
            &mut |pid| panic!("unexpected lookup of {pid}"),
            HostOs::Other,
        );
        assert_eq!(rows, None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_working_folders_are_unknown_and_not_empty() {
        assert_eq!(process_cwds(), None);
    }

    #[cfg(windows)]
    const CHILD: &str = "MV_ENGINE_ANCESTORS_TEST_CHILD";

    #[cfg(windows)]
    #[test]
    #[ignore = "child fixture, started only by the ancestor test"]
    fn windows_ancestors_child() {
        use std::io::Read;

        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let ancestors = own_ancestor_pids().unwrap();
        println!("\n@{}", ancestors.ids[0]);
        // Until the test closes this input, or is gone.
        std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
    }

    /// Fails if a child does not find this process as its nearest ancestor, if
    /// its parent or its name is another one, or if it still has a parent record
    /// once it has ended. The handle of `child` keeps its number taken until
    /// then.
    #[cfg(windows)]
    #[test]
    fn windows_finds_the_parent_of_a_child_until_it_ends() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        // Longer than the coarsest step of the system's clock, so that this
        // process and the child are not created at the same time.
        std::thread::sleep(Duration::from_millis(50));
        let program = std::env::current_exe().unwrap();
        let mut child = Command::new(&program)
            .args([
                "--exact",
                "dockerreport::leftover_report_tests::windows_ancestors_child",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let nearest = BufReader::new(child.stdout.take().unwrap())
            .lines()
            .find_map(|line| line.unwrap().strip_prefix('@').map(str::to_owned))
            .expect("the child ended without a word");
        assert_eq!(nearest, std::process::id().to_string());
        let parent = process_parent(child.id()).unwrap().unwrap();
        assert_eq!(parent.ppid, std::process::id());
        assert_eq!(Some(parent.args.as_ref()), program.file_name());

        drop(child.stdin.take());
        child.wait().unwrap();
        assert_eq!(process_parent(child.id()).unwrap(), None);
    }

    /// Fails if a shell, a terminal or Herdr is not known by the name that
    /// Windows gives, or if a name that only contains one is.
    #[cfg(windows)]
    #[test]
    fn windows_protects_its_shells_and_terminals_by_name() {
        let candidate = |command: &str| ProcessCwd {
            command: command.into(),
            ..process(55)
        };
        for name in [
            "powershell",
            "pwsh",
            "cmd",
            "conhost",
            "OpenConsole",
            "WindowsTerminal",
            "herdr",
            "bash",
        ] {
            for command in [
                name.to_owned(),
                format!("{name}.exe"),
                format!("{name}.EXE").to_uppercase(),
                format!(r"C:\Program Files\some folder\{name}.exe"),
            ] {
                assert!(protected(&candidate(&command), &[]), "{command}");
            }
        }
        for command in ["cmdkey.exe", "node.exe", "my-pwsh.exe", "cmd.exe.bak"] {
            assert!(!protected(&candidate(command), &[]), "{command}");
        }
    }

    #[test]
    fn protected_refuses_a_shell_or_herdr_by_name_even_with_a_matching_cwd() {
        let ancestors = Vec::new();
        for command in ["zsh", "/bin/bash", "herdr", "herdr-server -daemon"] {
            let candidate = ProcessCwd {
                pid: 55,
                cwd: PathBuf::from("/lane"),
                command: command.into(),
                cpu_percent: "0".into(),
            };
            assert!(protected(&candidate, &ancestors), "{command}");
        }
        assert!(!protected(&process(55), &ancestors));
    }

    #[test]
    fn protected_refuses_pid_1_and_this_process_own_ancestors() {
        assert!(protected(&process(1), &[]));
        assert!(protected(&process(42), &[42, 7]));
        assert!(!protected(&process(42), &[7]));
    }

    #[test]
    fn own_ancestor_pids_with_walks_ppid_to_pid_1_and_stops() {
        let ancestors = own_ancestor_pids_with(500, &mut |program, args| match (program, args) {
            ("ps", ["-o", "ppid=", "-p", "500"]) => Some("200\n".into()),
            ("ps", ["-o", "ppid=", "-p", "200"]) => Some("1\n".into()),
            _ => panic!("must stop walking past pid 1: {args:?}"),
        });
        assert_eq!(ancestors, vec![200, 1]);
    }

    #[test]
    fn process_parent_with_reads_the_parent_pid_and_full_argument_list() {
        let parent = process_parent_with(77, &mut |program, args| match (program, args) {
            ("ps", ["-o", "ppid=,command=", "-p", "77"]) => {
                Some("    1 ssh: /tmp/cm.sock [mux]\n".into())
            }
            _ => None,
        });
        assert_eq!(
            parent,
            Some(ProcessParent {
                ppid: 1,
                args: "ssh: /tmp/cm.sock [mux]".into(),
            })
        );
        assert_eq!(process_parent_with(77, &mut |_, _| None), None);
        assert_eq!(
            process_parent_with(77, &mut |_, _| Some("\n".into())),
            None,
            "a gone pid prints nothing"
        );
    }

    #[test]
    fn own_ancestor_pids_with_stops_on_an_unreadable_hop() {
        let ancestors = own_ancestor_pids_with(500, &mut |_, _| None);
        assert!(ancestors.is_empty());
    }

    #[test]
    fn process_label_trims_and_collapses_whitespace() {
        let candidate = ProcessCwd {
            pid: 4200,
            cwd: PathBuf::from("/lane"),
            command: "  cargo   test  --locked  ".into(),
            cpu_percent: "1.0".into(),
        };
        assert_eq!(process_label(&candidate), "pid 4200 cargo test --locked");
    }
}
