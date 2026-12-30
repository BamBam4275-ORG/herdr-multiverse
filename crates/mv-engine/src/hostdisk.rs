//! Host-wide disk-floor reporting for every `sweep` pass.
//!
//! Probes never reclaim anything. Low-space notices go to the configured
//! `multiverse` hub's project history, not fleet runtime state. The separate
//! notify episode/transport policy remains outside this advisory scan.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use mv_config::load::Config;
use mv_state::worktrees::{shared_build_root, Worktrees};
use serde_json::{json, Map, Value};
use time::OffsetDateTime;

use crate::dockerreport::{self, HostReport};

/// Where one disk reading falls against `host_disk_warn_gb`/`host_disk_critical_gb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// At or above the warn floor — nothing to report.
    Ok,
    /// Below the warn floor but at or above the critical one.
    Warn,
    /// Below the critical floor — triggers the extra cache/cleanup probes
    /// and, with `apply`, a hub notice.
    Critical,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Warn => "LOW",
            Self::Critical => "CRITICAL",
        }
    }
}

/// One reading for a single mount: of `df -Pk`, or on Windows of the system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskUsage {
    /// Empty on Windows.
    pub filesystem: String,
    /// `None` on Windows, which mv-core cannot ask for it yet.
    pub total_bytes: Option<u64>,
    pub available_bytes: u64,
}

impl DiskUsage {
    /// Classifies this reading's free space against the configured warn
    /// and critical floors (in GB).
    pub fn level(&self, warn_gb: u32, critical_gb: u32) -> Level {
        if self.available_bytes < u64::from(critical_gb) * (1 << 30) {
            Level::Critical
        } else if self.available_bytes < u64::from(warn_gb) * (1 << 30) {
            Level::Warn
        } else {
            Level::Ok
        }
    }

    fn line(&self, level: Level) -> String {
        let free_gb = self.available_bytes / (1 << 30);
        let Some(total_bytes) = self.total_bytes else {
            return format!("disk: {free_gb} GB free {}", level.label());
        };
        let free_percent = (u128::from(self.available_bytes) * 100) / u128::from(total_bytes);
        format!(
            "disk: {free_gb} GB free ({free_percent}%) {}",
            level.label()
        )
    }
}

/// Strips C0/C1 control bytes — including ESC, so no CSI or OSC sequence
/// survives intact — from a `df` field before it is ever stored, printed,
/// or handed to `activity::send_message` as a hub notice body
/// (critic-codex-areas.md M2). `df`'s filesystem column names a mount the
/// operator does not control; left unsanitized, it reaches the terminal
/// (and could carry, for instance, an OSC 52 clipboard write) verbatim.
/// Python never prints a filesystem identifier at all (`shutil.disk_usage`
/// reports only numeric capacity), so there is no reference behavior to
/// match beyond "never forward raw control bytes."
fn sanitize_field(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

/// POSIX `df -Pk` uses 1024-byte blocks on both Linux and macOS, regardless
/// of the user's preferred human-readable units. Mount names may contain
/// spaces; only the fixed leading columns matter here.
pub fn parse_df(text: &str) -> Option<DiskUsage> {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    lines.next()?;
    let fields: Vec<&str> = lines.next()?.split_whitespace().collect();
    if fields.len() < 6 || lines.next().is_some() {
        return None;
    }
    let total_bytes = fields[1].parse::<u64>().ok()?.checked_mul(1024)?;
    let used_bytes = fields[2].parse::<u64>().ok()?.checked_mul(1024)?;
    let available_bytes = fields[3].parse::<u64>().ok()?.checked_mul(1024)?;
    fields[4].strip_suffix('%')?.parse::<u32>().ok()?;
    if total_bytes == 0 || used_bytes > total_bytes || available_bytes > total_bytes {
        return None;
    }
    Some(DiskUsage {
        filesystem: sanitize_field(fields[0]),
        total_bytes: Some(total_bytes),
        available_bytes,
    })
}

/// The free space where `root` is.
#[cfg(unix)]
fn disk_usage(
    root: &str,
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> std::io::Result<DiskUsage> {
    probe("df", &["-Pk", root])
        .and_then(|text| parse_df(&text))
        .ok_or_else(|| std::io::Error::other("df gave no usable answer"))
}

/// Windows has no `df`; the system tells the free space of a folder.
#[cfg(windows)]
fn disk_usage(
    root: &str,
    _probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> std::io::Result<DiskUsage> {
    Ok(DiskUsage {
        filesystem: String::new(),
        total_bytes: None,
        available_bytes: mv_core::host::free_space(Path::new(root))?,
    })
}

/// Result of one disk-floor pass: the lines to print, the worst [`Level`]
/// seen (`None` if nothing could be read), and whether a hub notice went
/// out for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiskReport {
    pub lines: Vec<String>,
    pub level: Option<Level>,
    pub notice_sent: bool,
}

#[cfg(target_os = "macos")]
const FIXED_TEMP_ROOT: &str = "/private/tmp";
#[cfg(all(unix, not(target_os = "macos")))]
const FIXED_TEMP_ROOT: &str = "/tmp";

#[cfg(unix)]
fn claude_temp_root(uid: u32) -> PathBuf {
    Path::new(FIXED_TEMP_ROOT).join(format!("claude-{uid}"))
}

/// Claude Code's temporary folder of this user; `None` on Windows, where no
/// user id names it.
fn own_claude_temp_root() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        Some(claude_temp_root(mv_core::proc::current_uid()))
    }
    #[cfg(windows)]
    {
        None
    }
}

/// Once per host pass, including while halted: an exhausted disk is still
/// actionable when dispatch is paused. Dry-run probes but never sends mail.
pub fn sweep_report(config: &Config, apply: bool, now: OffsetDateTime) -> Vec<String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    sweep_report_with(
        config,
        apply,
        now,
        &home,
        &own_claude_temp_root().unwrap_or_default(),
        &mut dockerreport::host_probe,
    )
}

/// Same as [`sweep_report`], with injectable `HOME`, stale-temp root, and
/// host probe, so a test can drive the whole sweep-time disk pass (Docker
/// report plus disk-floor report) without touching the real filesystem or
/// shelling out.
pub fn sweep_report_with(
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    home: &Path,
    temp_root: &Path,
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> Vec<String> {
    let docker = dockerreport::report_for_sweep_with(config, now, probe);
    let disk = report_with(config, apply, now, home, temp_root, &docker, probe);
    docker.lines.into_iter().chain(disk.lines).collect()
}

/// Core disk-floor pass: reads every configured project's mount, picks the
/// single worst reading, and — only once that reading is [`Level::Critical`]
/// — probes Docker build-cache, `go-build` cache, worktree `target/`, and
/// orphaned shared-build-dir sizes so the notice names where the space
/// went. With `apply`, also sends (or dedupes) the hub notice for a
/// non-[`Level::Ok`] result.
#[allow(clippy::too_many_arguments)]
pub fn report_with(
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    home: &Path,
    temp_root: &Path,
    _docker: &HostReport,
    probe: &mut impl FnMut(&str, &[&str]) -> Option<String>,
) -> DiskReport {
    let mut readings = Vec::new();
    let mut report = DiskReport::default();
    let mut projects: Vec<_> = config.projects.values().collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    for project in projects {
        let Some(root) = project.path.value().filter(|root| !root.is_empty()) else {
            continue;
        };
        match disk_usage(root, probe) {
            Ok(usage) => readings.push(usage),
            // Unix prints nothing for a mount that `df` cannot read.
            Err(error) if cfg!(windows) => report.lines.push(format!(
                "disk: free space for {} is unknown: {error}",
                project.name
            )),
            Err(_) => {}
        }
    }
    // Python chooses one reading by free bytes, even across different mounts.
    if let Some(usage) = readings.iter().min_by_key(|usage| usage.available_bytes) {
        let level = usage.level(config.host_disk_warn_gb, config.host_disk_critical_gb);
        report.level = Some(level);
        if level != Level::Ok {
            report.lines.push(usage.line(level));
        }
    }
    if report.level == Some(Level::Critical) {
        if let Some(docker_context) =
            dockerreport::normalized_context(config.docker.context.as_deref())
        {
            if let Some(text) = probe("docker", &["--context", docker_context, "system", "df"]) {
                if let Some(line) = text
                    .lines()
                    .find(|line| line.trim().to_ascii_lowercase().starts_with("build cache"))
                {
                    if let Some(reclaimable) = line.split_whitespace().last() {
                        report.lines.push(format!(
                            "disk: docker Build Cache reclaimable {reclaimable}"
                        ));
                    }
                }
            }
        }
        // Windows has neither `du` nor these folders.
        if cfg!(windows) {
            report.lines.push(
                "disk: sizes of the Go build cache and of temporary folders are not supported on \
                 Windows yet"
                    .into(),
            );
        } else if let Some(text) = probe(
            "du",
            &[
                "-sh",
                &mv_core::path::join(home, "Library/Caches/go-build").to_string_lossy(),
            ],
        ) {
            if let Some(size) = text.split_whitespace().next() {
                report
                    .lines
                    .push(format!("disk: ~/Library/Caches/go-build {size}"));
            }
        }
        // Never on Windows, where `du` is missing and `temp_root` is empty.
        if let Some(entries) = std::fs::read_dir(temp_root).ok().filter(|_| cfg!(unix)) {
            let mut paths: Vec<_> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect();
            paths.sort();
            for path in paths {
                if let Some(text) = probe("du", &["-sh", &path.to_string_lossy()]) {
                    if let Some(size) = text.split_whitespace().next() {
                        report
                            .lines
                            .push(format!("disk: {} {size}", path.display()));
                    }
                }
            }
        }
        let worktree_scan_deadline = Instant::now() + WORKTREE_TARGET_SCAN_BUDGET;
        report
            .lines
            .extend(worktree_target_lines(config, worktree_scan_deadline));
        report.lines.extend(orphaned_build_dir_lines(config));
    }
    if apply && report.level.is_some_and(|level| level != Level::Ok) {
        if let Some(hub) = config
            .projects
            .get("multiverse")
            .and_then(|project| project.path.value())
            .filter(|path| !path.is_empty())
        {
            // Stable hourly identity makes repeated sweeps idempotent under
            // the recipient log's existing atomic append-if-absent lock.
            let level = report.level.unwrap_or(Level::Ok);
            // Keep the existing notice identity while sweep's visible
            // severity follows Python's LOW spelling.
            let notice_level = if level == Level::Warn {
                "WARN"
            } else {
                level.label()
            };
            let id = format!(
                "host-disk-{}-{}",
                notice_level.to_ascii_lowercase(),
                now.unix_timestamp().div_euclid(3600)
            );
            let body = format!("Host disk {notice_level}\n{}", report.lines.join("\n"));
            report.notice_sent = matches!(
                mv_state::activity::send_message(
                    &mv_state::activity::ProjectLog::open("multiverse", Path::new(hub)),
                    &id,
                    "multiverse",
                    "multiverse",
                    &body,
                    false,
                    None,
                    true,
                    &mv_core::redact::redact_text,
                ),
                Ok(mv_state::activity::SendOutcome::Sent { .. })
            );
        }
    }
    report
}

/// Card `20261110-b-2b0ccf`: the Critical branch named Docker and go-build
/// caches but never `.multiverse/worktrees/*/target` — on 2026-11-08 those
/// summed to ~23 GB while the notice stayed silent on them. Sizes come from
/// `std::fs::metadata`, never `du`, so this never shells out and — like
/// every probe in this module — never reclaims anything. A single shared
/// deadline bounds the whole scan instead of a depth cap: `target/` nests
/// deeply (incremental, fingerprint, deps) but a sweep across many lanes is
/// the only case worth truncating early, and a wall-clock budget truncates
/// that case directly without guessing a depth that fits every layout.
const WORKTREE_TARGET_SCAN_BUDGET: Duration = Duration::from_secs(2);

/// One line per project with at least one lane whose `target/` has
/// content, naming the total, the largest lanes first (top 3), and the
/// prune command that frees them. A project with no lanes — or none with
/// a nonempty `target/` — adds no line.
fn worktree_target_lines(config: &Config, deadline: Instant) -> Vec<String> {
    let mut projects: Vec<_> = config.projects.values().collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    let mut lines = Vec::new();
    for project in projects {
        let Some(root) = project.path.value().filter(|root| !root.is_empty()) else {
            continue;
        };
        let worktrees_dir = Path::new(root).join(".multiverse").join("worktrees");
        let Ok(entries) = std::fs::read_dir(&worktrees_dir) else {
            continue;
        };
        let mut lanes: Vec<(String, u64)> = Vec::new();
        for entry in entries.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let size = dir_size(&entry.path().join("target"), deadline);
            if size > 0 {
                lanes.push((entry.file_name().to_string_lossy().into_owned(), size));
            }
        }
        if lanes.is_empty() {
            continue;
        }
        let total: u64 = lanes.iter().map(|(_, size)| *size).sum();
        lanes.sort_by_key(|(_, size)| std::cmp::Reverse(*size));
        let top = lanes
            .iter()
            .take(3)
            .map(|(name, size)| format!("{name} ({})", human_size(*size)))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "disk: {} .multiverse/worktrees target {} — {top} — multiverse worktrees {root} --prune lists what would go; --yes removes it",
            project.name,
            human_size(total),
        ));
    }
    lines
}

/// One line per project naming the cargo build-dir bytes, under its
/// configured shared-build root, that its own `multiverse worktrees <root>
/// --prune --yes` would free (cards `20261115-b-47f043`,
/// `20261119-b-7c0609`): exactly the hash dirs mv-state's own dry-run
/// sweep ([`Worktrees::prune_orphaned_build_dirs`]) proves orphaned —
/// its vanished-lane and generic judgments, never a separate rule here —
/// sized as that sweep sizes them. The shared root is global
/// (`{cargo-cache-home}/shared-build`), so another configured project's
/// live builds, or any non-Multiverse workspace's, are never "orphaned"
/// merely for not being this project's; and a lane's own build-dir counts
/// as live from its own evidence, never from whether a scan found it
/// before a deadline. A hash dir an earlier project's line already
/// counted is not counted again, so the lines never sum past what the
/// host would actually get back. Read-only, like every probe in this
/// module: dry-run takes no lock and deletes nothing, and the sweep's own
/// scan budget bounds it rather than `worktree_target_lines`' deadline. A
/// project that is not a git root, has no configured per-workspace
/// build-dir namespacing, or has nothing prune would free adds no line.
fn orphaned_build_dir_lines(config: &Config) -> Vec<String> {
    let mut projects: Vec<_> = config.projects.values().collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    let mut counted = BTreeSet::new();
    let mut lines = Vec::new();
    for project in projects {
        let Some(root) = project.path.value().filter(|root| !root.is_empty()) else {
            continue;
        };
        let root = Path::new(root);
        let Some(shared_root) = shared_build_root(root) else {
            continue;
        };
        let orphans = match Worktrees::new(root)
            .and_then(|worktrees| worktrees.prune_orphaned_build_dirs(true))
        {
            Ok(orphans) => orphans,
            Err(error) => {
                // Unix prints nothing here.
                if cfg!(windows) {
                    lines.push(format!(
                        "disk: {} cargo shared-build orphans are unknown: {error}",
                        project.name
                    ));
                }
                continue;
            }
        };
        let total: u64 = orphans
            .into_iter()
            .filter(|orphan| counted.insert(orphan.path.clone()))
            .map(|orphan| orphan.bytes)
            .sum();
        if total > 0 {
            lines.push(format!(
                "disk: {} cargo shared-build orphaned {} under {}",
                project.name,
                human_size(total),
                shared_root.display()
            ));
        }
    }
    lines
}

/// Sums file bytes under `path`, skipping symlinks (both `path` itself and
/// any entry beneath it) so a lane that symlinks `target/` elsewhere is
/// never double-counted or followed outside the lane. Stops descending
/// once `deadline` passes, so a pathologically large `target/` only ever
/// costs this scan its budget, not an unbounded walk.
fn dir_size(path: &Path, deadline: Instant) -> u64 {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        return 0;
    }
    if file_type.is_file() {
        return meta.len();
    }
    if !file_type.is_dir() {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        if Instant::now() >= deadline {
            break;
        }
        total += dir_size(&entry.path(), deadline);
    }
    total
}

/// `du -sh`-style human size: base-1024 units, one decimal place once it
/// rounds up from bytes, matching the `du` output this module already
/// prints verbatim elsewhere in the Critical branch.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes}B")
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

/// Card `20261019-fixer-29a027`: report-only stale system-temp/`$TMPDIR`
/// scratch over 5 GB. Never deletes. Python's `stale_temp_report`
/// (`cli.py:12182-12390`).
const STALE_TEMP_AFTER: Duration = Duration::from_secs(2 * 3600);
const STALE_TEMP_WARN_GB: f64 = 5.0;
const STALE_TEMP_README_DEPTH: usize = 3;
const STALE_TEMP_README_MARKER: &str = "cached build artifacts from the Go build system";
const STALE_TEMP_MAX_ENTRIES: usize = 50_000;
/// A result younger than this is reused instead of rescanned
/// (`cli.py`'s `STALE_TEMP_CACHE_SECONDS`).
const STALE_TEMP_CACHE_SECONDS: i64 = 30 * 60;
/// A partial scan last continued longer ago than this is dropped and
/// started over: its pending verdicts describe a temp directory long gone.
const STALE_TEMP_PARTIAL_SECONDS: i64 = 24 * 3600;
const KB_PER_GB: f64 = 1024.0 * 1024.0;
const STALE_TEMP_CACHE_FILENAME: &str = "stale-temp-cache.json";
/// One cold scan's wall-clock deadline (`cli.py`'s
/// `STALE_TEMP_SCAN_BUDGET_SECONDS`).
#[cfg(any(unix, test))]
const STALE_TEMP_SCAN_BUDGET: Duration = Duration::from_secs(5);
/// Python's `STALE_TEMP_LSOF_TIMEOUT_SECONDS` — also the cap when the
/// remaining scan budget is smaller (`cli.py:11977-11981`).
#[cfg(unix)]
const STALE_TEMP_LSOF_TIMEOUT: Duration = Duration::from_secs(2);

/// Windows has no `lsof`, so whether a program still uses a folder cannot be
/// determined, and a folder in use must not be reported as stale. As on Unix,
/// there is no line without the hub project.
#[cfg(windows)]
pub fn stale_temp_report(
    config: &Config,
    _recorded_tasks: &BTreeMap<String, String>,
    _now: OffsetDateTime,
    _running_worktrees: &[PathBuf],
) -> Vec<String> {
    hub_project_path(config)
        .map(|_| STALE_TEMP_UNSUPPORTED.to_owned())
        .into_iter()
        .collect()
}

#[cfg(windows)]
const STALE_TEMP_UNSUPPORTED: &str = "stale temp: not supported on Windows yet: whether a folder \
                                      is in use cannot be determined";

/// Production wrapper: real `$TMPDIR` and the fixed system temp root,
/// `du -sk` via the host probe, `lsof +D` fail-open as "not open".
#[cfg(unix)]
pub fn stale_temp_report(
    config: &Config,
    recorded_tasks: &BTreeMap<String, String>,
    now: OffsetDateTime,
    running_worktrees: &[PathBuf],
) -> Vec<String> {
    let tmpdir = std::env::var_os("TMPDIR").map(PathBuf::from);
    let started = Instant::now();
    stale_temp_report_with(
        config,
        recorded_tasks,
        now,
        tmpdir.as_deref(),
        Some(Path::new(FIXED_TEMP_ROOT)),
        running_worktrees,
        &mut |path| du_size_kb(path),
        &mut |path| {
            let remaining = STALE_TEMP_SCAN_BUDGET.saturating_sub(started.elapsed());
            let timeout = remaining
                .min(STALE_TEMP_LSOF_TIMEOUT)
                .max(Duration::from_millis(10));
            stale_temp_is_open(path, timeout)
        },
        STALE_TEMP_SCAN_BUDGET,
    )
}

#[cfg(unix)]
fn du_size_kb(path: &Path) -> Option<u64> {
    let text = dockerreport::host_probe("du", &["-sk", &path.to_string_lossy()])?;
    text.split_whitespace().next()?.parse().ok()
}

#[cfg(unix)]
fn stale_temp_is_open(path: &Path, timeout: Duration) -> bool {
    let command = mv_herdr::argv::HerdrCommand {
        argv: vec![
            "lsof".into(),
            "+D".into(),
            path.to_string_lossy().into_owned(),
        ],
        purpose: "read-only stale-temp open-file probe".into(),
        stdin: None,
        expects_json: false,
        is_herdr: false,
    };
    let Ok(result) = mv_herdr::run::run(&command, Some(timeout)) else {
        return false;
    };
    result
        .stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count()
        > 1
}

/// Injectable stale-temp scan. `size_kb` is KiB (`du -sk`); `is_open` is
/// Python's `_stale_temp_is_open` (fail-open: true means skip the dir).
/// `scan_budget` is Python's `STALE_TEMP_SCAN_BUDGET_SECONDS` (5 s in
/// production).
#[allow(clippy::too_many_arguments)]
pub fn stale_temp_report_with(
    config: &Config,
    recorded_tasks: &BTreeMap<String, String>,
    now: OffsetDateTime,
    tmpdir: Option<&Path>,
    private_tmp: Option<&Path>,
    running_worktrees: &[PathBuf],
    size_kb: &mut impl FnMut(&Path) -> Option<u64>,
    is_open: &mut impl FnMut(&Path) -> bool,
    scan_budget: Duration,
) -> Vec<String> {
    stale_temp_report_except_with(
        own_claude_temp_root().as_deref(),
        config,
        recorded_tasks,
        now,
        tmpdir,
        private_tmp,
        running_worktrees,
        size_kb,
        is_open,
        scan_budget,
    )
}

/// [`stale_temp_report_with`], leaving out folders named as `claude_root`.
#[allow(clippy::too_many_arguments)]
fn stale_temp_report_except_with(
    claude_root: Option<&Path>,
    config: &Config,
    recorded_tasks: &BTreeMap<String, String>,
    now: OffsetDateTime,
    tmpdir: Option<&Path>,
    private_tmp: Option<&Path>,
    running_worktrees: &[PathBuf],
    size_kb: &mut impl FnMut(&Path) -> Option<u64>,
    is_open: &mut impl FnMut(&Path) -> bool,
    scan_budget: Duration,
) -> Vec<String> {
    let Some(hub_path) = hub_project_path(config) else {
        return Vec::new();
    };
    let mut cached = load_stale_temp_cache(hub_path, now);
    if cached
        .as_ref()
        .is_some_and(|cache| stale_temp_cache_overlaps_running(cache, running_worktrees))
    {
        cached = None;
    }
    if let Some(cache) = cached.as_ref() {
        if !cache.partial {
            let age = (now - cache.scanned_at).whole_seconds();
            if age <= STALE_TEMP_CACHE_SECONDS {
                return lines_from_totals(&cache.totals, false);
            }
        }
    }

    let cursor = cached
        .as_ref()
        .filter(|cache| cache.partial)
        .and_then(|cache| cache.cursor.clone());
    let mut stale_by_path: BTreeMap<PathBuf, String> = cached
        .as_ref()
        .filter(|cache| cache.partial)
        .map(|cache| cache.pending.iter().cloned().collect())
        .unwrap_or_default();
    // Deleted since the last sweep: nothing left to size or report.
    stale_by_path.retain(|path, _| path.symlink_metadata().is_ok());
    // A partial cache's `totals` holds one entry per directory already
    // sized, keyed by its path, so a continued scan never sizes it again.
    let mut sizes: BTreeMap<PathBuf, u64> = cached
        .as_ref()
        .filter(|cache| cache.partial)
        .map(|cache| {
            cache
                .totals
                .iter()
                .map(|(path, total)| (PathBuf::from(path), (total.gb * KB_PER_GB).round() as u64))
                .filter(|(path, _)| stale_by_path.contains_key(path))
                .collect()
        })
        .unwrap_or_default();

    let deadline = Instant::now() + scan_budget;
    let mut partial = false;
    let mut candidates = Vec::new();
    let mut locations = Vec::new();
    for location in [tmpdir, private_tmp].into_iter().flatten() {
        if !locations.contains(&location) {
            locations.push(location);
        }
    }
    for location in locations {
        match stale_temp_top_dirs(location, deadline) {
            Ok(found) => candidates.extend(found),
            Err(BudgetTimeout) => {
                partial = true;
                break;
            }
        }
    }
    candidates.sort();
    candidates.dedup();
    if let Some(cursor_path) = cursor.as_ref().map(PathBuf::from) {
        if let Some(index) = candidates.iter().position(|path| path == &cursor_path) {
            candidates = candidates.split_off(index + 1);
        }
    }

    let mut last_finished = cursor;
    if !partial {
        for candidate in candidates {
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            if claude_root.is_some_and(|root| candidate.file_name() == root.file_name()) {
                last_finished = Some(candidate.to_string_lossy().into_owned());
                continue;
            }
            if stale_temp_is_under(&candidate, running_worktrees) {
                last_finished = Some(candidate.to_string_lossy().into_owned());
                continue;
            }
            let name = candidate
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string();
            let lane_project = stale_temp_lane_project(&name, recorded_tasks);
            if !stale_temp_name_matches(&name, lane_project.as_deref(), config) {
                last_finished = Some(candidate.to_string_lossy().into_owned());
                continue;
            }
            let newest = match stale_temp_newest_mtime(&candidate, deadline) {
                Ok(Some(newest)) => newest,
                Ok(None) => {
                    last_finished = Some(candidate.to_string_lossy().into_owned());
                    continue;
                }
                Err(BudgetTimeout) => {
                    partial = Instant::now() >= deadline;
                    if partial {
                        break;
                    }
                    last_finished = Some(candidate.to_string_lossy().into_owned());
                    continue;
                }
            };
            if age_secs(now, newest) < STALE_TEMP_AFTER.as_secs() as i64 {
                last_finished = Some(candidate.to_string_lossy().into_owned());
                continue;
            }
            if lane_project.is_none() {
                match stale_temp_readme_scan(&candidate, deadline) {
                    ReadmeScan::GoCache => {}
                    ReadmeScan::Partial => {
                        partial = true;
                        break;
                    }
                    ReadmeScan::Skip => {
                        last_finished = Some(candidate.to_string_lossy().into_owned());
                        continue;
                    }
                }
            }
            if is_open(&candidate) {
                last_finished = Some(candidate.to_string_lossy().into_owned());
                continue;
            }
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            let project = stale_temp_project_for(&name, lane_project.as_deref(), config);
            stale_by_path.insert(candidate.clone(), project);
            last_finished = Some(candidate.to_string_lossy().into_owned());
        }
    }

    if !partial {
        let unsized_paths: Vec<PathBuf> = stale_by_path
            .keys()
            .filter(|path| !sizes.contains_key(*path))
            .cloned()
            .collect();
        for path in unsized_paths {
            if Instant::now() >= deadline {
                partial = true;
                break;
            }
            match size_kb(&path) {
                Some(kb) => {
                    sizes.insert(path, kb);
                }
                // Unreadable, or deleted while we looked: skip this one
                // rather than hold up every other directory's total.
                None => {
                    stale_by_path.remove(&path);
                }
            }
        }
    }

    let mut by_project: BTreeMap<String, Vec<(u64, PathBuf)>> = BTreeMap::new();
    for (path, project) in &stale_by_path {
        let kb = sizes.get(path).copied().unwrap_or(0);
        by_project
            .entry(project.clone())
            .or_default()
            .push((kb, path.clone()));
    }
    let mut totals: BTreeMap<String, StaleTempTotal> = BTreeMap::new();
    for (name, mut entries) in by_project {
        let gb: f64 = entries.iter().map(|(kb, _)| *kb as f64).sum::<f64>() / KB_PER_GB;
        if gb < STALE_TEMP_WARN_GB {
            continue;
        }
        entries.sort_by_key(|a| std::cmp::Reverse(a.0));
        let top_dirs: Vec<String> = entries
            .iter()
            .take(3)
            .filter_map(|(_, path)| path.file_name()?.to_str().map(str::to_string))
            .collect();
        let paths: Vec<PathBuf> = entries.into_iter().map(|(_, path)| path).collect();
        totals.insert(
            name,
            StaleTempTotal {
                gb,
                top_dirs,
                paths,
            },
        );
    }

    if partial {
        let sized: BTreeMap<String, StaleTempTotal> = sizes
            .iter()
            .map(|(path, kb)| {
                let name = path.file_name().unwrap_or_default();
                (
                    path.to_string_lossy().into_owned(),
                    StaleTempTotal {
                        gb: *kb as f64 / KB_PER_GB,
                        top_dirs: vec![name.to_string_lossy().into_owned()],
                        paths: vec![path.clone()],
                    },
                )
            })
            .collect();
        save_stale_temp_cache(
            hub_path,
            now,
            &sized,
            last_finished.as_deref(),
            true,
            &stale_by_path.into_iter().collect::<Vec<_>>(),
        );
    } else {
        save_stale_temp_cache(hub_path, now, &totals, None, false, &[]);
    }
    lines_from_totals(&totals, partial)
}

struct BudgetTimeout;

struct StaleTempTotal {
    gb: f64,
    top_dirs: Vec<String>,
    paths: Vec<PathBuf>,
}

struct StaleTempCache {
    scanned_at: OffsetDateTime,
    /// Keyed by project, or by directory path while `partial`.
    totals: BTreeMap<String, StaleTempTotal>,
    cursor: Option<String>,
    partial: bool,
    pending: Vec<(PathBuf, String)>,
}

enum ReadmeScan {
    GoCache,
    Skip,
    Partial,
}

fn hub_project_path(config: &Config) -> Option<&Path> {
    config
        .projects
        .get(mv_state::activity::HUB_PROJECT_NAME)
        .and_then(|project| project.path.value())
        .filter(|path| !path.is_empty())
        .map(Path::new)
}

fn stale_temp_cache_path(hub_path: &Path) -> PathBuf {
    hub_path.join(".multiverse").join(STALE_TEMP_CACHE_FILENAME)
}

fn lines_from_totals(totals: &BTreeMap<String, StaleTempTotal>, partial: bool) -> Vec<String> {
    let mut lines: Vec<String> = totals
        .iter()
        .map(|(name, total)| {
            format!(
                "{name}: stale temp {:.1} GB — {}",
                total.gb,
                total.top_dirs.join(", ")
            )
        })
        .collect();
    if partial {
        lines.push("stale temp scan partial — next sweep will continue".into());
    }
    lines
}

fn stale_temp_cache_overlaps_running(cache: &StaleTempCache, running: &[PathBuf]) -> bool {
    cache
        .totals
        .values()
        .flat_map(|total| total.paths.iter())
        .chain(cache.pending.iter().map(|(path, _)| path))
        .any(|path| stale_temp_is_under(path, running))
}

fn json_number_as_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_i64().map(|n| n as f64))
        .or_else(|| value.as_u64().map(|n| n as f64))
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn load_stale_temp_cache(hub_path: &Path, now: OffsetDateTime) -> Option<StaleTempCache> {
    let path = stale_temp_cache_path(hub_path);
    let raw = std::fs::read_to_string(&path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let object = parsed.as_object()?;
    let scanned_at = object.get("scanned_at")?.as_str()?;
    let scanned_at = mv_core::time::parse_flexible(scanned_at).ok()?;
    let partial = match object.get("partial") {
        Some(value) => value.as_bool()?,
        None => false,
    };
    let cursor = match object.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.is_empty() => Some(value.clone()),
        Some(_) => return None,
    };
    let max_age = if partial {
        STALE_TEMP_PARTIAL_SECONDS
    } else {
        STALE_TEMP_CACHE_SECONDS
    };
    if (now - scanned_at).whole_seconds() > max_age {
        return None;
    }
    let totals_raw = object.get("totals")?.as_object()?;
    let mut totals = BTreeMap::new();
    for (name, entry) in totals_raw {
        let entry = entry.as_object()?;
        let gb = json_number_as_f64(entry.get("gb")?)?;
        let top_dirs = entry
            .get("top_dirs")?
            .as_array()?
            .iter()
            .map(|value| value.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()?;
        let paths = match entry.get("paths") {
            Some(value) => value
                .as_array()?
                .iter()
                .map(|value| value.as_str().map(PathBuf::from))
                .collect::<Option<Vec<_>>>()?,
            None => Vec::new(),
        };
        totals.insert(
            name.clone(),
            StaleTempTotal {
                gb,
                top_dirs,
                paths,
            },
        );
    }
    let mut pending = Vec::new();
    if let Some(pending_raw) = object.get("pending") {
        for entry in pending_raw.as_array()? {
            let entry = entry.as_object()?;
            let raw_path = entry.get("path")?.as_str()?;
            if raw_path.is_empty() {
                return None;
            }
            let project = entry.get("project")?.as_str()?;
            pending.push((PathBuf::from(raw_path), project.to_string()));
        }
    }
    Some(StaleTempCache {
        scanned_at,
        totals,
        cursor,
        partial,
        pending,
    })
}

fn save_stale_temp_cache(
    hub_path: &Path,
    now: OffsetDateTime,
    totals: &BTreeMap<String, StaleTempTotal>,
    cursor: Option<&str>,
    partial: bool,
    pending: &[(PathBuf, String)],
) {
    let dir = hub_path.join(".multiverse");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let mut totals_json = Map::new();
    for (name, total) in totals {
        totals_json.insert(
            name.clone(),
            json!({
                "gb": total.gb,
                "paths": total.paths.iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>(),
                "top_dirs": total.top_dirs,
            }),
        );
    }
    let pending_json: Vec<Value> = pending
        .iter()
        .map(|(path, project)| {
            json!({
                "path": path.to_string_lossy(),
                "project": project,
            })
        })
        .collect();
    let payload = json!({
        "cursor": cursor,
        "partial": partial,
        "pending": pending_json,
        "scanned_at": mv_core::time::format_seconds_utc(now),
        "totals": Value::Object(totals_json),
    });
    let Ok(body) = serde_json::to_string_pretty(&payload) else {
        return;
    };
    let _ = mv_core::atomic::write_atomic(
        &stale_temp_cache_path(hub_path),
        format!("{body}\n").as_bytes(),
    );
}

fn stale_temp_top_dirs(location: &Path, deadline: Instant) -> Result<Vec<PathBuf>, BudgetTimeout> {
    if Instant::now() >= deadline {
        return Err(BudgetTimeout);
    }
    let Ok(entries) = std::fs::read_dir(location) else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        if Instant::now() >= deadline {
            return Err(BudgetTimeout);
        }
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

fn stale_temp_is_under(path: &Path, roots: &[PathBuf]) -> bool {
    if roots.is_empty() {
        return false;
    }
    let Ok(candidate) = path.canonicalize() else {
        return false;
    };
    roots.iter().any(|root| {
        root.canonicalize()
            .map(|root| candidate == root || candidate.starts_with(&root))
            .unwrap_or(false)
    })
}

fn stale_temp_lane_project(
    name: &str,
    recorded_tasks: &BTreeMap<String, String>,
) -> Option<String> {
    recorded_tasks.iter().find_map(|(task_id, project)| {
        if name == task_id || name_contains_task_id(name, task_id) {
            Some(project.clone())
        } else {
            None
        }
    })
}

fn name_contains_task_id(name: &str, task_id: &str) -> bool {
    let Some(idx) = name.find(task_id) else {
        return false;
    };
    let before_ok = idx == 0 || matches!(name.as_bytes()[idx - 1], b'.' | b'-' | b'_');
    let after = idx + task_id.len();
    let after_ok =
        after == name.len() || matches!(name.as_bytes().get(after), Some(b'.' | b'-' | b'_'));
    before_ok && after_ok
}

fn stale_temp_name_matches(name: &str, lane_project: Option<&str>, config: &Config) -> bool {
    if lane_project.is_some() || name.starts_with("go-build") {
        return true;
    }
    let lowered = name.to_ascii_lowercase();
    config.projects.values().any(|project| {
        let mut candidates = vec![project.name.to_ascii_lowercase()];
        if let Some(short) = &project.short {
            candidates.push(short.to_ascii_lowercase());
        }
        candidates
            .iter()
            .any(|candidate| lowered.starts_with(&format!("{candidate}-")))
    })
}

fn stale_temp_project_for(name: &str, lane_project: Option<&str>, config: &Config) -> String {
    if let Some(project) = lane_project {
        return project.to_string();
    }
    let lowered = name.to_ascii_lowercase();
    let mut projects: Vec<_> = config.projects.values().collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    for project in projects {
        let mut candidates = vec![project.name.to_ascii_lowercase()];
        if let Some(short) = &project.short {
            candidates.push(short.to_ascii_lowercase());
        }
        if candidates
            .iter()
            .any(|candidate| lowered.starts_with(&format!("{candidate}-")))
        {
            return project.name.clone();
        }
    }
    "unknown".into()
}

fn stale_temp_newest_mtime(
    path: &Path,
    deadline: Instant,
) -> Result<Option<SystemTime>, BudgetTimeout> {
    if Instant::now() >= deadline {
        return Err(BudgetTimeout);
    }
    let Some(meta) = std::fs::metadata(path).ok() else {
        return Ok(None);
    };
    let Some(mut newest) = meta.modified().ok() else {
        return Ok(None);
    };
    let Ok(entries) = std::fs::read_dir(path) else {
        return Ok(Some(newest));
    };
    for entry in entries.flatten() {
        if Instant::now() >= deadline {
            return Err(BudgetTimeout);
        }
        if let Ok(stat) = entry.metadata() {
            if stat.is_dir() {
                if let Ok(mtime) = stat.modified() {
                    newest = newest.max(mtime);
                }
            }
        }
    }
    Ok(Some(newest))
}

fn age_secs(now: OffsetDateTime, mtime: SystemTime) -> i64 {
    let mtime_secs = mtime
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    now.unix_timestamp() - mtime_secs
}

fn stale_temp_readme_scan(path: &Path, deadline: Instant) -> ReadmeScan {
    stale_temp_readme(path, 0, &mut 0, deadline)
}

fn stale_temp_readme(
    path: &Path,
    depth: usize,
    count: &mut usize,
    deadline: Instant,
) -> ReadmeScan {
    if Instant::now() >= deadline {
        return ReadmeScan::Partial;
    }
    let Ok(entries) = std::fs::read_dir(path) else {
        return ReadmeScan::Skip;
    };
    let mut subdirs = Vec::new();
    let mut found = false;
    for entry in entries.flatten() {
        if Instant::now() >= deadline {
            return ReadmeScan::Partial;
        }
        *count += 1;
        if *count > STALE_TEMP_MAX_ENTRIES {
            return ReadmeScan::Skip;
        }
        let name = entry.file_name();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if name == "README" && !is_dir {
            if let Ok(text) = std::fs::read_to_string(entry.path()) {
                if text.contains(STALE_TEMP_README_MARKER) {
                    found = true;
                }
            }
        }
        if depth < STALE_TEMP_README_DEPTH && is_dir {
            subdirs.push(entry.path());
        }
    }
    for dir in subdirs {
        match stale_temp_readme(&dir, depth + 1, count, deadline) {
            ReadmeScan::GoCache => found = true,
            ReadmeScan::Partial => return ReadmeScan::Partial,
            ReadmeScan::Skip => {}
        }
    }
    if found {
        ReadmeScan::GoCache
    } else {
        ReadmeScan::Skip
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn config(root: &Path) -> Config {
        mv_config::load::load_config_str(&format!(
            "[projects.multiverse]\npath = {:?}\n[projects.demo]\npath = {:?}\n[projects.placeholder]\npath = \"<<PLACEHOLDER: project>>\"\n",
            root.join("hub").to_string_lossy(), root.join("demo").to_string_lossy(),
        ), &root.join("config.toml")).unwrap()
    }

    pub(super) fn df(available_gb: u32) -> String {
        format!("Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/fake 104857600 1048576 {} 1% /test mount\n", u64::from(available_gb) * (1 << 20))
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn linux_fixed_temp_root_is_tmp() {
        assert_eq!(FIXED_TEMP_ROOT, "/tmp");
    }

    // Unix only: no user id names the folder on Windows.
    #[cfg(unix)]
    #[test]
    fn claude_temp_root_uses_the_uid_and_platform_temp_directory() {
        let expected = if cfg!(target_os = "macos") {
            "/private/tmp/claude-4242"
        } else {
            "/tmp/claude-4242"
        };
        assert_eq!(claude_temp_root(4242), PathBuf::from(expected));
    }

    // Unix only: `du` reads the folder.
    #[cfg(unix)]
    #[test]
    fn sweep_report_uses_the_injected_claude_temp_root() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let root = claude_temp_root(4242);
        let tmp = dir.path().join(root.file_name().unwrap());
        let own_cache = tmp.join("cache");
        let other_cache = dir.path().join("claude-4343/cache");
        std::fs::create_dir_all(&own_cache).unwrap();
        std::fs::create_dir_all(&other_cache).unwrap();
        let mut sized = Vec::new();
        let lines = sweep_report_with(
            &config,
            false,
            OffsetDateTime::UNIX_EPOCH,
            dir.path(),
            &tmp,
            &mut |program, args| match (program, args) {
                ("df", _) => Some(df(10)),
                ("du", ["-sh", path]) => {
                    sized.push(PathBuf::from(path));
                    Some("1.5G cache\n".into())
                }
                _ => panic!("unexpected probe {program} {args:?}"),
            },
        );
        assert!(sized.contains(&own_cache));
        assert!(!sized.contains(&other_cache));
        assert!(lines.contains(&format!("disk: {} 1.5G", own_cache.display())));
    }

    #[test]
    fn posix_df_handles_mac_and_linux_columns_and_rejects_bad_readings() {
        let usage = parse_df(&df(15)).unwrap();
        assert_eq!(usage.available_bytes, 15 << 30);
        assert_eq!(usage.total_bytes, Some(100 << 30));
        assert_eq!(usage.level(30, 15), Level::Warn);
        assert_eq!(parse_df(&df(30)).unwrap().level(30, 15), Level::Ok);
        assert_eq!(parse_df(&df(14)).unwrap().level(30, 15), Level::Critical);
        assert_eq!(parse_df(&df(0)).unwrap().level(30, 15), Level::Critical);
        assert!(parse_df(
            "Filesystem 1K-blocks Used Available Use% Mounted on\n/dev/fake 10 4 5 40% /\n"
        )
        .is_some());
        for bad in [
            "",
            "not a df report",
            "header\n/dev/fake bad 1 1 1% /",
            "header\n/dev/fake 0 0 0 0% /",
            "header\n/dev/fake 10 1 11 1% /",
            "header\n/dev/fake 10 11 1 1% /",
            "header\n/dev/fake 10 1 -1 1% /",
            "header\n/dev/fake 18446744073709551615 1 1 1% /",
        ] {
            assert!(parse_df(bad).is_none(), "accepted {bad:?}");
        }
    }

    #[test]
    fn parse_df_strips_control_bytes_from_the_filesystem_field_critic_m2() {
        // critic-codex-areas.md M2's own repro: a mount source carrying an
        // OSC 52 clipboard-write sequence must never survive into a field
        // this crate later prints or mails verbatim.
        let malicious = "\u{1b}]52;c;SGk=\u{07}";
        let text = format!(
            "Filesystem 1024-blocks Used Available Capacity Mounted on\n{malicious} 104857600 1048576 1048576 1% /mnt\n"
        );
        let usage = parse_df(&text).unwrap();
        assert!(
            !usage.filesystem.chars().any(|c| c.is_control()),
            "got {:?}",
            usage.filesystem
        );
        assert!(!usage.line(Level::Warn).chars().any(|c| c.is_control()));
    }

    #[test]
    fn a_reading_without_a_total_has_no_percentage() {
        let usage = DiskUsage {
            filesystem: String::new(),
            total_bytes: None,
            available_bytes: 19 << 30,
        };
        assert_eq!(usage.line(Level::Warn), "disk: 19 GB free LOW");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::tests::config;
    use super::*;

    fn disk_report(config: &Config, dir: &Path) -> DiskReport {
        report_with(
            config,
            false,
            OffsetDateTime::UNIX_EPOCH,
            dir,
            dir,
            &HostReport::default(),
            &mut |program, args| panic!("unexpected probe {program} {args:?}"),
        )
    }

    /// Fails if a path that cannot be read counts as full, as empty, or as
    /// nothing at all.
    #[test]
    fn free_space_that_cannot_be_read_is_said_to_be_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let report = disk_report(&config(dir.path()), dir.path());
        assert_eq!(report.level, None);
        assert_eq!(report.lines.len(), 2, "{:?}", report.lines);
        for (line, project) in report.lines.iter().zip(["demo", "multiverse"]) {
            let start = format!("disk: free space for {project} is unknown: ");
            assert!(line.starts_with(&start), "{line}");
        }
    }

    #[test]
    fn a_low_disk_is_reported_without_a_percentage_or_du() {
        let dir = tempfile::tempdir().unwrap();
        for project in ["hub", "demo"] {
            std::fs::create_dir(dir.path().join(project)).unwrap();
        }
        let mut config = config(dir.path());
        config.host_disk_critical_gb = u32::MAX;
        let report = disk_report(&config, dir.path());
        assert_eq!(report.level, Some(Level::Critical));
        assert!(
            report.lines[0].ends_with(" GB free CRITICAL"),
            "{:?}",
            report.lines
        );
        assert!(report.lines[1].contains("not supported on Windows yet"));
    }

    #[test]
    fn stale_temp_says_that_it_is_not_supported() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path());
        let report = |config: &Config| {
            stale_temp_report(config, &BTreeMap::new(), OffsetDateTime::UNIX_EPOCH, &[])
        };
        assert_eq!(report(&config), [STALE_TEMP_UNSUPPORTED]);
        config.projects.remove("multiverse");
        assert!(report(&config).is_empty());
    }
}

// Unix only: the readings come from `df` and `du`, and the worktree fixtures
// of mv-state run there only. `windows_tests` has what the report does there.
#[cfg(all(test, unix))]
mod df_tests {
    use super::tests::{config, df};
    use super::*;

    #[test]
    fn critical_scan_uses_one_minimum_reading_and_python_reclaim_wording() {
        // Revert-mutation: drop --context <name> from hostdisk's critical docker system df probe or any dockerreport probe -> prefix assertion fails.
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path());
        config.docker.context = Some("build-host".into());
        let tmp = dir.path().join("tmp");
        std::fs::create_dir_all(tmp.join("b")).unwrap();
        std::fs::create_dir_all(tmp.join("a")).unwrap();
        std::fs::write(tmp.join("not-a-directory"), "ignored").unwrap();
        let mut calls = Vec::new();
        let report = sweep_report_with(
            &config,
            false,
            OffsetDateTime::UNIX_EPOCH,
            dir.path(),
            &tmp,
            &mut |program, args| {
                calls.push((
                    program.to_owned(),
                    args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
                ));
                Some(match (program, args) {
                    ("docker", ["--context", "build-host", "system", "df"]) => {
                        "Build Cache 10 0 4GB 3GB (75%)\n".into()
                    }
                    ("docker", ["--context", "build-host", "system", "df", ..]) => {
                        "{\"Type\":\"Images\",\"Reclaimable\":\"4GB (50%)\"}".into()
                    }
                    ("docker", ["--context", "build-host", ..]) => String::new(),
                    ("df", _) if args[1].ends_with("demo") => {
                        df(12).replace("/dev/fake", "/dev/other")
                    }
                    ("df", _) => df(10),
                    ("du", ["-sh", _]) => "1.5G cache\n".into(),
                    _ => panic!("unexpected probe {program} {args:?}"),
                })
            },
        );
        let docker_calls: Vec<_> = calls.iter().filter(|(p, _)| p == "docker").collect();
        assert_eq!(docker_calls.len(), 5);
        assert!(
            docker_calls.iter().all(|(_, args)| {
                args.len() >= 2 && args[0] == "--context" && args[1] == "build-host"
            }),
            "every docker probe must begin with --context build-host: {docker_calls:?}"
        );
        assert_eq!(calls.iter().filter(|(p, _)| p == "df").count(), 2);
        assert_eq!(calls.iter().filter(|(p, _)| p == "du").count(), 3);
        assert_eq!(
            report,
            vec![
                "docker: images 4GB (50%) reclaimable, build cache unknown reclaimable".to_owned(),
                "disk: 10 GB free (10%) CRITICAL".into(),
                "disk: docker Build Cache reclaimable (75%)".into(),
                "disk: ~/Library/Caches/go-build 1.5G".into(),
                format!("disk: {} 1.5G", tmp.join("a").display()),
                format!("disk: {} 1.5G", tmp.join("b").display()),
            ]
        );
        assert!(!dir.path().join("hub/.multiverse").exists());
    }

    #[test]
    fn critical_scan_with_unset_docker_context_spawns_no_docker_and_reports_not_configured() {
        // Revert-mutation: move the unset-context guard after the docker probe in report_with or report_for_sweep_with -> probe panics and test fails.
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        assert_eq!(config.docker.context, None);
        let tmp = dir.path().join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        let mut calls = Vec::new();
        let report = sweep_report_with(
            &config,
            false,
            OffsetDateTime::UNIX_EPOCH,
            dir.path(),
            &tmp,
            &mut |program, args| {
                if program == "docker" {
                    panic!("unset [docker] context must never invoke docker: {args:?}");
                }
                calls.push(program.to_owned());
                Some(match (program, args) {
                    ("df", _) => df(10),
                    ("du", ["-sh", _]) => "1.5G cache\n".into(),
                    _ => panic!("unexpected probe {program} {args:?}"),
                })
            },
        );
        assert!(calls.iter().all(|program| program != "docker"));
        assert_eq!(
            report,
            vec![
                dockerreport::NOT_CONFIGURED_LINE.to_owned(),
                "disk: 10 GB free (10%) CRITICAL".into(),
                "disk: ~/Library/Caches/go-build 1.5G".into(),
            ]
        );
    }

    #[test]
    fn critical_report_names_per_project_worktree_target_piles_largest_lane_first() {
        // Card `20261110-b-2b0ccf`: the real cost on 2026-11-08 was
        // `.multiverse/worktrees/*/target`, ~23 GB, named nowhere in the
        // notice. `demo` gets two lanes of known size; `hub` gets none and
        // must add no line.
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let worktrees = dir.path().join("demo/.multiverse/worktrees");
        let lane_a_target = worktrees.join("lane-a/target");
        let lane_b_target = worktrees.join("lane-b/target");
        std::fs::create_dir_all(&lane_a_target).unwrap();
        std::fs::create_dir_all(&lane_b_target).unwrap();
        std::fs::write(lane_a_target.join("big.bin"), vec![0u8; 300 * 1024]).unwrap();
        std::fs::write(lane_b_target.join("small.bin"), vec![0u8; 100 * 1024]).unwrap();
        // A symlinked "lane" must never be walked into.
        std::os::unix::fs::symlink(&lane_a_target, worktrees.join("lane-c")).unwrap();

        let report = report_with(
            &config,
            false,
            OffsetDateTime::UNIX_EPOCH,
            dir.path(),
            dir.path(),
            &HostReport::default(),
            &mut |program, _| (program == "df").then(|| df(5)),
        );
        assert_eq!(report.level, Some(Level::Critical));
        let line = report
            .lines
            .iter()
            .find(|line| line.contains(".multiverse/worktrees target"))
            .unwrap_or_else(|| panic!("missing worktree target line in {:?}", report.lines));
        assert_eq!(
            line,
            &format!(
                "disk: demo .multiverse/worktrees target 400.0K — lane-a (300.0K), lane-b (100.0K) — multiverse worktrees {} --prune lists what would go; --yes removes it",
                dir.path().join("demo").display()
            )
        );
        assert!(
            !report
                .lines
                .iter()
                .any(|line| line.starts_with("disk: multiverse .multiverse/worktrees")),
            "a project with no lanes must add no line: {:?}",
            report.lines
        );
    }

    /// Scopes `CARGO_HOME` to a throwaway directory for a
    /// `shared_build_root`/`find_build_dir` call this test makes, so
    /// `{cargo-cache-home}` never resolves into the real, shared
    /// `~/.cargo`. `std::env::set_var` is process-wide, so concurrent
    /// tests touching this still need the lock — same shape as
    /// `mv_state::worktrees`'s own test-only twin.
    struct CargoHomeEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl CargoHomeEnvGuard {
        fn set(value: &Path) -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::var_os("CARGO_HOME");
            std::env::set_var("CARGO_HOME", value);
            Self {
                previous,
                _lock: held,
            }
        }
    }
    impl Drop for CargoHomeEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("CARGO_HOME", value),
                None => std::env::remove_var("CARGO_HOME"),
            }
        }
    }

    /// Clears any inherited `CARGO_BUILD_BUILD_DIR` for the duration of a
    /// `shared_build_root` call this test makes, restoring it on drop — the
    /// Nexus and every lane export this variable to their own `$TMPDIR` path
    /// (with no `{workspace-path-hash}` placeholder), which would otherwise
    /// shadow `shared_build_root`'s own `.cargo/config.toml` fallback and
    /// resolve to `None` instead of this test's fixture template (card
    /// `20261115-b-98b977`, fix round). `LOCK` is this test binary's own
    /// shared lock for the variable — a lock local to just one caller would
    /// not serialize against another's, so every caller here must go
    /// through this same guard.
    struct BuildDirEnvGuard {
        previous: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }
    impl BuildDirEnvGuard {
        fn cleared() -> Self {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let previous = std::env::var_os("CARGO_BUILD_BUILD_DIR");
            std::env::remove_var("CARGO_BUILD_BUILD_DIR");
            Self {
                previous,
                _lock: held,
            }
        }
    }
    impl Drop for BuildDirEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("CARGO_BUILD_BUILD_DIR", value),
                None => std::env::remove_var("CARGO_BUILD_BUILD_DIR"),
            }
        }
    }

    fn write_build_dir_template(dir: &Path, template: &str) {
        std::fs::create_dir_all(dir.join(".cargo")).unwrap();
        std::fs::write(
            dir.join(".cargo/config.toml"),
            format!("[build]\nbuild-dir = \"{template}\"\n"),
        )
        .unwrap();
    }

    /// A fake cargo dep-info (`.d`) file under `hash_dir`, naming each of
    /// `workspace_paths` on its own line — the same shape `find_build_dir`'s
    /// own scan looks for, standing in for a real `cargo build` here since
    /// this feature never runs cargo at all (card `20261115-b-47f043`,
    /// second attempt).
    fn write_build_evidence(hash_dir: &Path, workspace_paths: &[&Path]) {
        let deps = hash_dir.join("debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        let content: String = workspace_paths
            .iter()
            .map(|path| format!("{}/src/lib.rs\n", path.display()))
            .collect();
        std::fs::write(deps.join("fixture.d"), content).unwrap();
    }

    /// `shared_root`'s own real two-level hash-dir shape — a 2-hex-digit
    /// bucket, then a 14-hex-digit leaf — the same fixture shape
    /// `mv_state::worktrees`'s own tests use; `find_build_dir` never
    /// resolves anything shallower (card `20261115-b-47f043`, fix round).
    fn hash_dir(shared_root: &Path, bucket: &str, leaf: &str) -> PathBuf {
        shared_root.join(bucket).join(format!("{leaf:0>14}"))
    }

    /// `git init`s `dir`: `orphaned_build_dir_lines` sizes each project
    /// through `Worktrees::new`, which refuses anything not a git root —
    /// the same refusal `multiverse worktrees <root> --prune` itself hits.
    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let output = mv_state::worktrees::test_support::git()
            .current_dir(dir)
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// A workspace root whose `src/lib.rs` exists on disk, so build
    /// evidence naming it reads as live to prune's own orphan judgment.
    fn live_workspace(root: &Path) {
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), b"").unwrap();
    }

    /// A hash dir holding `filler` bytes of build output besides its
    /// evidence, so a line that wrongly counts it shows in the size.
    fn fill(hash_dir: &Path, filler: usize) {
        std::fs::write(hash_dir.join("filler.bin"), vec![0u8; filler]).unwrap();
    }

    /// Every entry's own length under `path`, directories included — how
    /// prune itself measures the bytes it reports freeing.
    fn apparent_size(path: &Path) -> u64 {
        let info = std::fs::symlink_metadata(path).unwrap();
        let mut size = info.len();
        if info.is_dir() {
            for entry in std::fs::read_dir(path).unwrap() {
                size += apparent_size(&entry.unwrap().path());
            }
        }
        size
    }

    /// The orphaned line `orphaned_build_dir_lines` should print for
    /// `project` when prune would free exactly `orphans`, sized off the
    /// fixture's own bytes on disk the way prune sizes them.
    fn expected_orphan_line(project: &str, shared_root: &Path, orphans: &[&Path]) -> String {
        let bytes = orphans.iter().map(|dir| apparent_size(dir)).sum();
        format!(
            "disk: {project} cargo shared-build orphaned {} under {}",
            human_size(bytes),
            shared_root.display()
        )
    }

    /// Card `20261115-b-47f043`: a build-dir hash dir whose evidence names
    /// only a vanished workspace must be named and sized in the Critical
    /// notice — found read-only, with no `cargo`/`rustup` subprocess —
    /// while the main checkout's and a current lane's own dirs are not
    /// counted and stay on disk.
    #[test]
    fn critical_report_names_orphaned_cargo_build_dir_bytes_under_the_shared_root() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let demo = dir.path().join("demo");
        init_repo(&demo);
        live_workspace(&demo);
        let template = "{cargo-cache-home}/shared-build/{workspace-path-hash}";
        write_build_dir_template(&demo, template);
        let lane_a = demo.join(".multiverse/worktrees/lane-a");
        live_workspace(&lane_a);

        let cargo_home = tempfile::tempdir().unwrap();
        let _cargo_home = CargoHomeEnvGuard::set(cargo_home.path());
        let _build_dir = BuildDirEnvGuard::cleared();

        let shared_root = shared_build_root(&demo).expect("shared root resolves");
        let project_hash_dir = hash_dir(&shared_root, "5a", "1");
        write_build_evidence(&project_hash_dir, &[&demo]);
        let lane_hash_dir = hash_dir(&shared_root, "8b", "2");
        write_build_evidence(&lane_hash_dir, &[&lane_a]);
        std::fs::write(project_hash_dir.join("marker"), b"keep me").unwrap();
        std::fs::write(lane_hash_dir.join("marker"), b"keep me").unwrap();

        let orphan = hash_dir(&shared_root, "c3", "3");
        write_build_evidence(&orphan, &[&dir.path().join("gone")]);
        fill(&orphan, 4096);

        let lines = orphaned_build_dir_lines(&config);
        assert_eq!(
            lines,
            vec![expected_orphan_line("demo", &shared_root, &[&orphan])]
        );
        assert!(
            project_hash_dir.join("marker").exists(),
            "the main checkout's own build-dir must still exist on disk"
        );
        assert!(
            lane_hash_dir.join("marker").exists(),
            "a still-existing lane's build-dir must still exist on disk"
        );
        assert!(orphan.exists(), "a read-only probe must never reclaim");
    }

    /// Card `20261119-b-7c0609` (Scout 3a23e5 item 3): the shared root is
    /// global, so two configured projects build into the same one. Neither
    /// project's line may count the other's live build-dir as orphaned,
    /// and a dir both would free is counted on one line only.
    #[test]
    fn orphaned_build_dir_lines_never_count_another_projects_live_build_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let hub = dir.path().join("hub");
        let demo = dir.path().join("demo");
        let template = "{cargo-cache-home}/shared-build/{workspace-path-hash}";
        for project in [&hub, &demo] {
            init_repo(project);
            live_workspace(project);
            write_build_dir_template(project, template);
        }

        let cargo_home = tempfile::tempdir().unwrap();
        let _cargo_home = CargoHomeEnvGuard::set(cargo_home.path());
        let _build_dir = BuildDirEnvGuard::cleared();

        let shared_root = shared_build_root(&demo).expect("shared root resolves");
        assert_eq!(shared_build_root(&hub).as_ref(), Some(&shared_root));
        let hub_hash_dir = hash_dir(&shared_root, "5a", "1");
        write_build_evidence(&hub_hash_dir, &[&hub]);
        fill(&hub_hash_dir, 8192);
        let demo_hash_dir = hash_dir(&shared_root, "8b", "2");
        write_build_evidence(&demo_hash_dir, &[&demo]);
        fill(&demo_hash_dir, 16384);
        let orphan = hash_dir(&shared_root, "c3", "3");
        write_build_evidence(&orphan, &[&dir.path().join("gone")]);
        fill(&orphan, 4096);

        let lines = orphaned_build_dir_lines(&config);
        assert_eq!(
            lines,
            vec![expected_orphan_line("demo", &shared_root, &[&orphan])],
            "neither project may count the other's live build-dir"
        );
    }

    /// Card `20261119-b-7c0609` (Scout 3a23e5 item 3): a current lane's
    /// build-dir counts as live even when a bounded scan runs out before
    /// reaching the evidence that names it — here `find_build_dir`'s own
    /// per-dir file cap, which once left the lane unresolved and so
    /// counted as orphaned. Prune never frees a dir its scan was cut short
    /// on, so this notice must not count it either.
    #[test]
    fn orphaned_build_dir_lines_count_a_lane_live_when_its_scan_runs_out() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let demo = dir.path().join("demo");
        init_repo(&demo);
        live_workspace(&demo);
        let template = "{cargo-cache-home}/shared-build/{workspace-path-hash}";
        write_build_dir_template(&demo, template);
        let lane_a = demo.join(".multiverse/worktrees/lane-a");
        live_workspace(&lane_a);

        let cargo_home = tempfile::tempdir().unwrap();
        let _cargo_home = CargoHomeEnvGuard::set(cargo_home.path());
        let _build_dir = BuildDirEnvGuard::cleared();

        let shared_root = shared_build_root(&demo).expect("shared root resolves");
        let project_hash_dir = hash_dir(&shared_root, "5a", "1");
        write_build_evidence(&project_hash_dir, &[&demo]);
        let lane_hash_dir = hash_dir(&shared_root, "8b", "2");
        let deps = lane_hash_dir.join("debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        // More relative-only dep-info than any one dir's file cap (500),
        // sorted ahead of the one file that names the lane absolutely.
        for index in 0..600 {
            std::fs::write(deps.join(format!("a{index:03}.d")), "src/lib.rs\n").unwrap();
        }
        std::fs::write(
            deps.join("zz.d"),
            format!("{}/src/lib.rs\n", lane_a.display()),
        )
        .unwrap();
        fill(&lane_hash_dir, 16384);
        let orphan = hash_dir(&shared_root, "c3", "3");
        write_build_evidence(&orphan, &[&dir.path().join("gone")]);
        fill(&orphan, 4096);

        let lines = orphaned_build_dir_lines(&config);
        assert_eq!(
            lines,
            vec![expected_orphan_line("demo", &shared_root, &[&orphan])],
            "a lane's build-dir must count live even when its scan runs out"
        );
    }

    #[test]
    fn hub_notice_is_apply_only_idempotent_and_can_escalate() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let now = mv_core::time::now_utc();
        let scan = |available, apply, when| {
            report_with(
                &config,
                apply,
                when,
                dir.path(),
                dir.path(),
                &HostReport::default(),
                &mut |program, _| (program == "df").then(|| df(available)),
            )
        };
        let preview = scan(20, false, now);
        assert_eq!(preview.level, Some(Level::Warn));
        assert!(!preview.notice_sent);
        assert!(!dir.path().join("hub/.multiverse").exists());
        assert!(scan(20, true, now).notice_sent);
        assert!(!scan(20, true, now).notice_sent);
        assert!(scan(10, true, now).notice_sent);
        assert!(scan(10, true, now + time::Duration::hours(1)).notice_sent);
        assert!(!scan(50, true, now).notice_sent);
        let log = mv_state::activity::ProjectLog::open("multiverse", &dir.path().join("hub"));
        let messages = log.inbox_messages().unwrap();
        assert_eq!(messages.len(), 3);
        assert!(messages[0].body.contains("Host disk WARN"));
        assert!(messages[1].body.contains("Host disk CRITICAL"));
        assert!(!dir.path().join("demo/.multiverse").exists());
    }

    #[test]
    fn a_healthy_filesystem_produces_no_line_on_an_unattended_sweep_critic_l() {
        // Python's `_host_disk_report` returns no lines at all for a
        // healthy reading (`cli.py:11702-11709`): an unattended sweep warns,
        // it never narrates a filesystem needing no action.
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let now = mv_core::time::now_utc();
        let healthy = report_with(
            &config,
            false,
            now,
            dir.path(),
            dir.path(),
            &HostReport::default(),
            &mut |program, _| (program == "df").then(|| df(50)),
        );
        assert_eq!(healthy.level, Some(Level::Ok));
        assert!(
            healthy.lines.is_empty(),
            "a healthy filesystem must print nothing on sweep, got {:?}",
            healthy.lines
        );
    }

    #[test]
    fn unknown_disk_is_not_healthy_and_warn_skips_expensive_probes() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let now = mv_core::time::now_utc();
        let failed = report_with(
            &config,
            true,
            now,
            dir.path(),
            dir.path(),
            &HostReport::default(),
            &mut |program, _| {
                assert_eq!(program, "df");
                None
            },
        );
        assert_eq!(failed, DiskReport::default());
        let warn = report_with(
            &config,
            false,
            now,
            dir.path(),
            dir.path(),
            &HostReport::default(),
            &mut |program, _| {
                assert_eq!(program, "df", "noncritical disks must not scan cache sizes");
                Some(df(20))
            },
        );
        assert_eq!(warn.level, Some(Level::Warn));
        assert_eq!(warn.lines, ["disk: 20 GB free (20%) LOW"]);
        assert!(!dir.path().join("hub/.multiverse").exists());
    }

    #[test]
    fn disk_line_floors_units_and_uses_the_first_minimum_reading() {
        let usage = DiskUsage {
            filesystem: "ignored".into(),
            total_bytes: Some(101 << 30),
            available_bytes: (19 << 30) + (1 << 29),
        };
        assert_eq!(usage.line(Level::Warn), "disk: 19 GB free (19%) LOW");
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let report = report_with(
            &config,
            false,
            OffsetDateTime::UNIX_EPOCH,
            dir.path(),
            dir.path(),
            &HostReport::default(),
            &mut |program, args| {
                assert_eq!(program, "df");
                Some(if args[1].ends_with("demo") {
                    df(20)
                } else {
                    df(20).replace("104857600", "209715200")
                })
            },
        );
        assert_eq!(report.lines, ["disk: 20 GB free (20%) LOW"]);
    }

    #[test]
    fn a_missing_hub_and_a_failed_root_do_not_suppress_other_disk_readings() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config(dir.path());
        let mut hub = config.projects.remove("multiverse").unwrap();
        hub.name = "unavailable".into();
        config.projects.insert("unavailable".into(), hub);
        let report = report_with(
            &config,
            true,
            mv_core::time::now_utc(),
            dir.path(),
            dir.path(),
            &HostReport::default(),
            &mut |program, args| {
                if program == "df" && args[1].ends_with("demo") {
                    Some(df(10))
                } else {
                    None
                }
            },
        );
        assert_eq!(report.level, Some(Level::Critical));
        assert_eq!(report.lines.len(), 1);
        assert!(!report.notice_sent);
        assert!(!dir.path().join("hub/.multiverse").exists());
    }

    #[test]
    fn df_subprocess_is_always_an_explicit_fake() {
        use crate::usage::test_scripts::write_script;
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("fake-df");
        write_script(
            &binary,
            format!(
                "#!/bin/sh\n[ \"$1\" = -Pk ] || exit 9\nprintf '%s' '{}'\n",
                df(5)
            ),
            0o700,
        );
        let text = dockerreport::host_probe(binary.to_str().unwrap(), &["-Pk", "isolated"]);
        assert_eq!(parse_df(&text.unwrap()).unwrap().available_bytes, 5 << 30);
    }
}

#[cfg(test)]
mod stale_temp_tests {
    use super::*;

    const GO_CACHE_README: &str =
        "This directory holds cached build artifacts from the Go build system.\n";

    fn stale_config(root: &Path) -> Config {
        mv_config::load::load_config_str(
            &format!(
                "[projects.multiverse]\npath = {:?}\n[projects.sandbox]\npath = {:?}\nshort = \"sbx\"\n",
                root.join("hub").to_string_lossy(),
                root.join("sandbox").to_string_lossy(),
            ),
            &root.join("config.toml"),
        )
        .unwrap()
    }

    fn backdate(path: &Path, hours: u64) {
        let ts = SystemTime::now() - Duration::from_secs(hours * 3600);
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
            // Without it no folder can be opened.
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            options
                .access_mode(FILE_WRITE_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        }
        options.open(path).unwrap().set_modified(ts).unwrap();
    }

    #[test]
    fn stale_temp_report_flags_an_untouched_go_cache_over_threshold_and_never_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let config = stale_config(dir.path());
        let private_tmp = dir.path().join("private_tmp");
        let cache_dir = private_tmp.join("sandbox-gocache");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(cache_dir.join("README"), GO_CACHE_README).unwrap();
        backdate(&cache_dir, 3);
        let now = mv_core::time::now_utc();
        let lines = stale_temp_report_with(
            &config,
            &BTreeMap::new(),
            now,
            None,
            Some(&private_tmp),
            &[],
            &mut |path| (path == cache_dir).then_some(6_000_000),
            &mut |_| false,
            STALE_TEMP_SCAN_BUDGET,
        );
        assert_eq!(
            lines,
            [format!(
                "sandbox: stale temp {:.1} GB — sandbox-gocache",
                6_000_000.0 / (1024.0 * 1024.0)
            )]
        );
        assert!(cache_dir.is_dir());
        assert!(cache_dir.join("README").exists());
    }

    #[test]
    fn stale_temp_report_skips_a_fresh_or_undersize_go_cache() {
        let dir = tempfile::tempdir().unwrap();
        let config = stale_config(dir.path());
        let private_tmp = dir.path().join("private_tmp");
        let fresh = private_tmp.join("sandbox-fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        std::fs::write(fresh.join("README"), GO_CACHE_README).unwrap();
        let small = private_tmp.join("sandbox-small");
        std::fs::create_dir_all(&small).unwrap();
        std::fs::write(small.join("README"), GO_CACHE_README).unwrap();
        backdate(&small, 3);
        let now = mv_core::time::now_utc();
        let lines = stale_temp_report_with(
            &config,
            &BTreeMap::new(),
            now,
            None,
            Some(&private_tmp),
            &[],
            &mut |path| {
                if path == fresh {
                    Some(6_000_000)
                } else if path == small {
                    Some(1_000_000)
                } else {
                    None
                }
            },
            &mut |_| false,
            STALE_TEMP_SCAN_BUDGET,
        );
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn stale_temp_report_without_a_hub_project_is_unscanned() {
        let dir = tempfile::tempdir().unwrap();
        let config = mv_config::load::load_config_str(
            &format!(
                "[projects.sandbox]\npath = {:?}\n",
                dir.path().join("sandbox").to_string_lossy()
            ),
            &dir.path().join("config.toml"),
        )
        .unwrap();
        let lines = stale_temp_report_with(
            &config,
            &BTreeMap::new(),
            mv_core::time::now_utc(),
            None,
            Some(dir.path()),
            &[],
            &mut |_| Some(9_000_000),
            &mut |_| false,
            STALE_TEMP_SCAN_BUDGET,
        );
        assert!(lines.is_empty());
    }

    fn plant_stale_go_cache(private_tmp: &Path, name: &str) -> PathBuf {
        let cache_dir = private_tmp.join(name);
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(cache_dir.join("README"), GO_CACHE_README).unwrap();
        backdate(&cache_dir, 3);
        cache_dir
    }

    #[test]
    fn stale_temp_report_skips_only_the_injected_users_claude_directory() {
        let dir = tempfile::tempdir().unwrap();
        let config = stale_config(dir.path());
        let private_tmp = dir.path().join("private_tmp");
        let own_cache = plant_stale_go_cache(&private_tmp, "claude-4242");
        let other_cache = plant_stale_go_cache(&private_tmp, "claude-4343");
        let recorded = BTreeMap::from([
            ("claude-4242".into(), "sandbox".into()),
            ("claude-4343".into(), "sandbox".into()),
        ]);
        let mut sized = Vec::new();
        let mut opened = Vec::new();
        let lines = stale_temp_report_except_with(
            Some(Path::new("claude-4242")),
            &config,
            &recorded,
            mv_core::time::now_utc(),
            None,
            Some(&private_tmp),
            &[],
            &mut |path| {
                sized.push(path.to_path_buf());
                Some(6_000_000)
            },
            &mut |path| {
                opened.push(path.to_path_buf());
                false
            },
            STALE_TEMP_SCAN_BUDGET,
        );
        assert_eq!(sized, std::slice::from_ref(&other_cache));
        assert_eq!(opened, std::slice::from_ref(&other_cache));
        assert_eq!(
            lines,
            [format!(
                "sandbox: stale temp {:.1} GB — claude-4343",
                6_000_000.0 / (1024.0 * 1024.0)
            )]
        );
        assert!(own_cache.is_dir());
        assert!(other_cache.is_dir());
    }

    #[test]
    fn stale_temp_report_stops_a_slow_tree_at_the_scan_budget() {
        let dir = tempfile::tempdir().unwrap();
        let config = stale_config(dir.path());
        std::fs::create_dir_all(dir.path().join("hub")).unwrap();
        let private_tmp = dir.path().join("private_tmp");
        for name in ["go-build-a", "go-build-b", "go-build-c", "go-build-d"] {
            plant_stale_go_cache(&private_tmp, name);
        }
        let now = mv_core::time::now_utc();
        let mut open_calls = 0usize;
        let lines = stale_temp_report_with(
            &config,
            &BTreeMap::new(),
            now,
            None,
            Some(&private_tmp),
            &[],
            &mut |_| Some(6_000_000),
            &mut |_| {
                open_calls += 1;
                std::thread::sleep(Duration::from_millis(80));
                false
            },
            Duration::from_millis(100),
        );
        // Card `20261123-b-c2b3f1`: the budget is proved by how many slow
        // probes ran, not by an elapsed-time bound a loaded host stretches.
        assert!(
            open_calls < 4,
            "budget must stop before every candidate is probed: open_calls={open_calls}"
        );
        assert!(
            lines.iter().any(|line| line.contains("partial")),
            "incomplete scan must say so: {lines:?}"
        );
        let cached: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join("hub/.multiverse/stale-temp-cache.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(cached["partial"], true);
    }

    #[test]
    fn stale_temp_report_reuses_a_fresh_cache_and_does_not_rescan() {
        let dir = tempfile::tempdir().unwrap();
        let config = stale_config(dir.path());
        std::fs::create_dir_all(dir.path().join("hub")).unwrap();
        let private_tmp = dir.path().join("private_tmp");
        let cache_dir = plant_stale_go_cache(&private_tmp, "sandbox-gocache");
        let now = mv_core::time::now_utc();
        let size_calls = std::cell::Cell::new(0usize);
        let mut size = |path: &Path| {
            if path == cache_dir {
                size_calls.set(size_calls.get() + 1);
                Some(6_000_000)
            } else {
                None
            }
        };
        let first = stale_temp_report_with(
            &config,
            &BTreeMap::new(),
            now,
            None,
            Some(&private_tmp),
            &[],
            &mut size,
            &mut |_| false,
            STALE_TEMP_SCAN_BUDGET,
        );
        assert_eq!(size_calls.get(), 1, "cold scan sizes the matching dir once");
        assert_eq!(
            first,
            [format!(
                "sandbox: stale temp {:.1} GB — sandbox-gocache",
                6_000_000.0 / (1024.0 * 1024.0)
            )]
        );
        let cache_path = dir.path().join("hub/.multiverse/stale-temp-cache.json");
        let cached: Value =
            serde_json::from_str(&std::fs::read_to_string(&cache_path).unwrap()).unwrap();
        assert_eq!(cached["partial"], false);
        assert!(cached.get("scanned_at").and_then(Value::as_str).is_some());
        assert!(cached.get("totals").and_then(Value::as_object).is_some());
        assert!(cached.get("pending").and_then(Value::as_array).is_some());
        assert!(cached.get("cursor").is_some());

        let second = stale_temp_report_with(
            &config,
            &BTreeMap::new(),
            now,
            None,
            Some(&private_tmp),
            &[],
            &mut size,
            &mut |_| false,
            STALE_TEMP_SCAN_BUDGET,
        );
        assert_eq!(
            size_calls.get(),
            1,
            "a second pass within 30 min must not rescan"
        );
        assert_eq!(second, first);

        let expired = now + time::Duration::seconds(STALE_TEMP_CACHE_SECONDS + 1);
        let third = stale_temp_report_with(
            &config,
            &BTreeMap::new(),
            expired,
            None,
            Some(&private_tmp),
            &[],
            &mut size,
            &mut |_| false,
            STALE_TEMP_SCAN_BUDGET,
        );
        assert_eq!(size_calls.get(), 2, "a cache older than 30 min is rebuilt");
        assert_eq!(third, first);
    }

    fn stale_scan(
        config: &Config,
        now: OffsetDateTime,
        private_tmp: &Path,
        size_kb: &mut impl FnMut(&Path) -> Option<u64>,
        scan_budget: Duration,
    ) -> Vec<String> {
        stale_temp_report_with(
            config,
            &BTreeMap::new(),
            now,
            None,
            Some(private_tmp),
            &[],
            size_kb,
            &mut |_| false,
            scan_budget,
        )
    }

    fn seed_partial_cache(
        root: &Path,
        scanned_at: OffsetDateTime,
        cursor: &Path,
        pending: &[&Path],
    ) {
        let pending: Vec<(PathBuf, String)> = pending
            .iter()
            .map(|path| (path.to_path_buf(), "sandbox".to_string()))
            .collect();
        save_stale_temp_cache(
            &root.join("hub"),
            scanned_at,
            &BTreeMap::new(),
            Some(&cursor.to_string_lossy()),
            true,
            &pending,
        );
    }

    /// Finding B8. Revert: treat a failed `du` as a partial scan and the
    /// readable directory's total never prints.
    #[test]
    fn a_directory_du_cannot_size_is_skipped_and_the_scan_completes() {
        let dir = mv_core::test_support::private_tempdir();
        let config = stale_config(dir.path());
        std::fs::create_dir_all(dir.path().join("hub")).unwrap();
        let private_tmp = dir.path().join("private_tmp");
        let unreadable = plant_stale_go_cache(&private_tmp, "sandbox-a");
        plant_stale_go_cache(&private_tmp, "sandbox-b");
        let lines = stale_scan(
            &config,
            mv_core::time::now_utc(),
            &private_tmp,
            &mut |path| (path != unreadable).then_some(6_000_000),
            STALE_TEMP_SCAN_BUDGET,
        );
        assert_eq!(
            lines,
            [format!(
                "sandbox: stale temp {:.1} GB — sandbox-b",
                6_000_000.0 / KB_PER_GB
            )]
        );
    }

    /// Finding B8. Revert: keep pending paths without checking them and the
    /// deleted one is sized again on every sweep.
    #[test]
    fn a_pending_directory_deleted_between_sweeps_is_dropped() {
        let dir = mv_core::test_support::private_tempdir();
        let config = stale_config(dir.path());
        let private_tmp = dir.path().join("private_tmp");
        let kept = plant_stale_go_cache(&private_tmp, "sandbox-kept");
        let deleted = private_tmp.join("sandbox-deleted");
        let now = mv_core::time::now_utc();
        seed_partial_cache(dir.path(), now, &kept, &[&deleted, &kept]);
        let mut sized = Vec::new();
        let lines = stale_scan(
            &config,
            now,
            &private_tmp,
            &mut |path| {
                sized.push(path.to_path_buf());
                Some(6_000_000)
            },
            STALE_TEMP_SCAN_BUDGET,
        );
        assert_eq!(sized, std::slice::from_ref(&kept));
        assert_eq!(
            lines,
            [format!(
                "sandbox: stale temp {:.1} GB — sandbox-kept",
                6_000_000.0 / KB_PER_GB
            )]
        );
    }

    /// Finding B8. Revert: save a partial scan without its sizes and every
    /// sweep sizes the same first directory, so the total never appears.
    #[test]
    fn sizes_measured_before_the_budget_ran_out_survive_to_the_next_sweep() {
        let dir = mv_core::test_support::private_tempdir();
        let config = stale_config(dir.path());
        let private_tmp = dir.path().join("private_tmp");
        let first = plant_stale_go_cache(&private_tmp, "sandbox-a");
        let second = plant_stale_go_cache(&private_tmp, "sandbox-b");
        let now = mv_core::time::now_utc();
        // The scan itself is finished: only the sizing is left.
        seed_partial_cache(dir.path(), now, &second, &[&first, &second]);
        let budget = Duration::from_secs(2);
        let mut sized = Vec::new();
        let lines = stale_scan(
            &config,
            now,
            &private_tmp,
            &mut |path| {
                sized.push(path.to_path_buf());
                std::thread::sleep(budget);
                Some(3_000_000)
            },
            budget,
        );
        assert_eq!(sized, std::slice::from_ref(&first));
        assert!(
            lines.iter().any(|line| line.contains("partial")),
            "{lines:?}"
        );

        // One slow directory is left. Sizing it spends the whole budget
        // too, but nothing remains after it, so the scan is complete.
        sized.clear();
        let lines = stale_scan(
            &config,
            now,
            &private_tmp,
            &mut |path| {
                sized.push(path.to_path_buf());
                std::thread::sleep(budget);
                Some(4_000_000)
            },
            budget,
        );
        assert_eq!(sized, std::slice::from_ref(&second));
        assert_eq!(
            lines,
            [format!(
                "sandbox: stale temp {:.1} GB — sandbox-b, sandbox-a",
                7_000_000.0 / KB_PER_GB
            )]
        );
    }

    /// Finding B8. Revert: exempt partial caches from expiry and the old
    /// cursor hides the directory from this scan.
    #[test]
    fn a_partial_cache_nobody_continued_for_a_day_is_started_over() {
        let dir = mv_core::test_support::private_tempdir();
        let config = stale_config(dir.path());
        let private_tmp = dir.path().join("private_tmp");
        let cache_dir = plant_stale_go_cache(&private_tmp, "sandbox-gocache");
        let now = mv_core::time::now_utc();
        let mut size = |_: &Path| Some(6_000_000);
        let old = now - time::Duration::seconds(STALE_TEMP_PARTIAL_SECONDS + 1);
        seed_partial_cache(dir.path(), old, &cache_dir, &[]);
        let lines = stale_scan(
            &config,
            now,
            &private_tmp,
            &mut size,
            STALE_TEMP_SCAN_BUDGET,
        );
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("sandbox-gocache"), "{lines:?}");

        // A recent one still resumes after its cursor.
        seed_partial_cache(dir.path(), now, &cache_dir, &[]);
        let lines = stale_scan(
            &config,
            now,
            &private_tmp,
            &mut size,
            STALE_TEMP_SCAN_BUDGET,
        );
        assert!(lines.is_empty(), "{lines:?}");
    }
}
