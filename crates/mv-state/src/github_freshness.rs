//! Per-project GitHub freshness cache: read-only git probes, never a push.
//!
//! One JSON file per project under `<state>/github-freshness/<project>.json`,
//! written atomically at mode `0600`. Surfaces read the cache only;
//! [`refresh_if_stale`] is the write-path entry that re-probes entries older
//! than the TTL.

use std::cmp::Ordering;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use mv_config::load::{Config, ProjectGithub};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// Default reuse window for a completed probe.
pub const DEFAULT_TTL: Duration = Duration::from_secs(15 * 60);
/// Hard wall per project for every git subprocess in one probe.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

const CACHE_DIR: &str = "github-freshness";
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const SSH_BATCH: &str = "ssh -o BatchMode=yes -o ConnectTimeout=5";

/// Mirror against a remote branch, export against a source-tag marker, or
/// no GitHub target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GithubKind {
    Mirror,
    Export,
    None,
}

/// Cached freshness for one project. Surfaces copy this object; they never
/// probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GithubFreshness {
    pub kind: GithubKind,
    /// Remote plus branch, with credentials and userinfo stripped from any
    /// URL.
    pub target: String,
    pub local_sha: Option<String>,
    pub remote_sha: Option<String>,
    pub behind: Option<u64>,
    pub ahead: Option<u64>,
    pub last_push_at: Option<String>,
    pub last_export_at: Option<String>,
    pub checked_at: String,
    pub error: Option<String>,
}

struct ProbeSpec<'a> {
    root: &'a Path,
    remote: &'a str,
    branch: &'a str,
    target: String,
    deadline: Instant,
    checked_at: String,
}

struct MirrorCounts {
    behind: Option<u64>,
    ahead: Option<u64>,
    last_push_at: Option<String>,
    error: Option<String>,
}

/// Directory holding per-project freshness JSON files.
pub fn cache_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(CACHE_DIR)
}

/// Path of one project's freshness cache file.
pub fn cache_path(state_dir: &Path, project: &str) -> PathBuf {
    cache_dir(state_dir).join(format!("{project}.json"))
}

/// Load the cached record for `project`, or `None` when missing or
/// unreadable. A damaged file never becomes a probe.
pub fn load(state_dir: &Path, project: &str) -> Option<GithubFreshness> {
    let bytes = std::fs::read(cache_path(state_dir, project)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Re-probe every configured project whose cache is missing or older than
/// `ttl` at `now`. Probe failures keep previous counts, set `error`, and
/// update `checked_at`. Surfaces must not call this.
pub fn refresh_if_stale(config: &Config, state_dir: &Path, now: OffsetDateTime, ttl: Duration) {
    let _ = std::fs::create_dir_all(cache_dir(state_dir));
    for project in config.projects.values() {
        if cache_is_fresh(state_dir, &project.name, now, ttl) {
            continue;
        }
        let record = probe_and_store(config, &project.name, project.path.value(), state_dir, now);
        let _ = write_cache(state_dir, &project.name, &record);
    }
}

fn cache_is_fresh(state_dir: &Path, project: &str, now: OffsetDateTime, ttl: Duration) -> bool {
    let Some(existing) = load(state_dir, project) else {
        return false;
    };
    let Ok(checked) = mv_core::time::parse_flexible(&existing.checked_at) else {
        return false;
    };
    let delta = now - checked;
    if delta.is_negative() {
        return false;
    }
    Duration::from_secs(delta.whole_seconds() as u64) < ttl
}

fn write_cache(state_dir: &Path, project: &str, record: &GithubFreshness) -> io::Result<()> {
    let dir = cache_dir(state_dir);
    std::fs::create_dir_all(&dir)?;
    let mut bytes = serde_json::to_vec_pretty(record)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    bytes.push(b'\n');
    mv_core::atomic::write_atomic(&cache_path(state_dir, project), &bytes)
}

fn probe_and_store(
    config: &Config,
    name: &str,
    path: Option<&str>,
    state_dir: &Path,
    now: OffsetDateTime,
) -> GithubFreshness {
    #[cfg(any(test, feature = "test-support"))]
    PROBE_COUNT.with(|count| count.set(count.get() + 1));

    let checked_at = mv_core::time::format_seconds_utc(now);
    let previous = load(state_dir, name);
    let github = config.github(name);
    if github.is_some_and(|entry| !entry.enabled) {
        return none_record(checked_at);
    }
    let Some(root) = path.map(Path::new) else {
        return none_record(checked_at);
    };
    let deadline = Instant::now() + PROBE_TIMEOUT;
    match probe_repo(root, github, deadline, checked_at.clone()) {
        Ok(record) => record,
        Err(error) => merge_failure(previous, error, checked_at, github),
    }
}

fn none_record(checked_at: String) -> GithubFreshness {
    GithubFreshness {
        kind: GithubKind::None,
        target: String::new(),
        local_sha: None,
        remote_sha: None,
        behind: None,
        ahead: None,
        last_push_at: None,
        last_export_at: None,
        checked_at,
        error: None,
    }
}

fn merge_failure(
    previous: Option<GithubFreshness>,
    error: String,
    checked_at: String,
    github: Option<&ProjectGithub>,
) -> GithubFreshness {
    let error = strip_userinfo(&error);
    if let Some(mut previous) = previous {
        previous.error = Some(error);
        previous.checked_at = checked_at;
        return previous;
    }
    let mut record = none_record(checked_at);
    if let Some(github) = github {
        record.target = format!("{}/{}", strip_userinfo(&github.remote), github.branch);
        record.kind = if github.source_tag.is_some() {
            GithubKind::Export
        } else {
            GithubKind::Mirror
        };
    }
    record.error = Some(error);
    record
}

fn probe_repo(
    root: &Path,
    github: Option<&ProjectGithub>,
    deadline: Instant,
    checked_at: String,
) -> Result<GithubFreshness, String> {
    if remaining(deadline).is_zero() {
        return Err("timed out".into());
    }

    if github.is_none() {
        let inside_work_tree = match git(
            root,
            &["rev-parse", "--is-inside-work-tree"],
            remaining(deadline),
        ) {
            Ok(output) => output.trim() == "true",
            Err(error) if error.contains("not a git repository") => false,
            Err(error) => return Err(error),
        };
        if !inside_work_tree || !has_remote(root, "origin", remaining(deadline))? {
            return Ok(none_record(checked_at));
        }
    }

    let remote = github
        .map(|entry| entry.remote.as_str())
        .unwrap_or("origin");
    let branch = github.map(|entry| entry.branch.as_str()).unwrap_or("main");
    let spec = ProbeSpec {
        root,
        remote,
        branch,
        target: format!("{}/{}", strip_userinfo(remote), branch),
        deadline,
        checked_at,
    };
    match github.and_then(|entry| entry.source_tag.as_deref()) {
        Some(glob) => probe_export(spec, glob),
        None => probe_mirror(spec),
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn probe_mirror(spec: ProbeSpec<'_>) -> Result<GithubFreshness, String> {
    let remote_sha = ls_remote_sha(
        spec.root,
        spec.remote,
        spec.branch,
        remaining(spec.deadline),
    )?;
    let local_sha = rev_parse(
        spec.root,
        &format!("refs/heads/{}", spec.branch),
        remaining(spec.deadline),
    )
    .ok();
    let local = sha_is_local(spec.root, &remote_sha, remaining(spec.deadline))?;
    let MirrorCounts {
        behind,
        ahead,
        last_push_at,
        error,
    } = if local {
        mirror_counts(&spec, &remote_sha)?
    } else {
        fetch_objects(
            spec.root,
            spec.remote,
            spec.branch,
            remaining(spec.deadline),
        )?;
        if sha_is_local(spec.root, &remote_sha, remaining(spec.deadline))? {
            mirror_counts(&spec, &remote_sha)?
        } else {
            MirrorCounts {
                behind: None,
                ahead: None,
                last_push_at: None,
                error: Some("remote sha is not local after fetch".into()),
            }
        }
    };
    Ok(GithubFreshness {
        kind: GithubKind::Mirror,
        target: spec.target,
        local_sha,
        remote_sha: Some(remote_sha),
        behind,
        ahead,
        last_push_at,
        last_export_at: None,
        checked_at: spec.checked_at,
        error,
    })
}

fn mirror_counts(spec: &ProbeSpec<'_>, remote_sha: &str) -> Result<MirrorCounts, String> {
    let behind = rev_list_count(
        spec.root,
        &format!("{remote_sha}..{}", spec.branch),
        remaining(spec.deadline),
    )?;
    let ahead = rev_list_count(
        spec.root,
        &format!("{}..{remote_sha}", spec.branch),
        remaining(spec.deadline),
    )?;
    let last_push_at = committer_time(spec.root, remote_sha, remaining(spec.deadline)).ok();
    Ok(MirrorCounts {
        behind: Some(behind),
        ahead: Some(ahead),
        last_push_at,
        error: None,
    })
}

fn probe_export(spec: ProbeSpec<'_>, glob: &str) -> Result<GithubFreshness, String> {
    let remote_sha = ls_remote_sha(
        spec.root,
        spec.remote,
        spec.branch,
        remaining(spec.deadline),
    )
    .ok();
    let local_sha = rev_parse(
        spec.root,
        &format!("refs/heads/{}", spec.branch),
        remaining(spec.deadline),
    )
    .ok();
    let marker = highest_source_tag(spec.root, glob, remaining(spec.deadline))?
        .ok_or_else(|| format!("no local tag matching {glob}"))?;
    let behind = rev_list_count(
        spec.root,
        &format!("{marker}..{}", spec.branch),
        remaining(spec.deadline),
    )?;
    let last_export_at = committer_time(spec.root, &marker, remaining(spec.deadline)).ok();
    Ok(GithubFreshness {
        kind: GithubKind::Export,
        target: spec.target,
        local_sha,
        remote_sha,
        behind: Some(behind),
        ahead: None,
        last_push_at: None,
        last_export_at,
        checked_at: spec.checked_at,
        error: None,
    })
}

/// Status/workers text after the `github: ` prefix.
pub fn status_label(entry: &GithubFreshness, now: OffsetDateTime) -> String {
    if let Some(error) = entry.error.as_deref().filter(|text| !text.is_empty()) {
        return format!("unknown ({error})");
    }
    match entry.kind {
        GithubKind::None => "no GitHub target".into(),
        GithubKind::Mirror => mirror_label(entry, now),
        GithubKind::Export => export_label(entry, now),
    }
}

/// Compact board header label: `gh 3↓`, `gh ok`, `gh –`, `gh ?`.
pub fn board_label(entry: &GithubFreshness) -> String {
    if entry.error.as_deref().is_some_and(|text| !text.is_empty()) {
        return "gh ?".into();
    }
    match entry.kind {
        GithubKind::None => "gh \u{2013}".into(),
        GithubKind::Mirror | GithubKind::Export => match entry.behind {
            Some(0) => "gh ok".into(),
            Some(n) => format!("gh {n}\u{2193}"),
            None => "gh ?".into(),
        },
    }
}

fn mirror_label(entry: &GithubFreshness, now: OffsetDateTime) -> String {
    match entry.behind {
        Some(0) => "up to date".into(),
        Some(n) => {
            let mut detail = format!("unpushed; {}", entry.target);
            if let Some(pushed) = entry
                .last_push_at
                .as_deref()
                .and_then(|stamp| age_ago(stamp, now))
            {
                detail.push_str(&format!(", pushed {pushed} ago"));
            }
            format!("GitHub {n} {} behind local ({detail})", commits(n))
        }
        None => "unknown".into(),
    }
}

fn export_label(entry: &GithubFreshness, now: OffsetDateTime) -> String {
    match entry.behind {
        Some(0) => "up to date".into(),
        Some(n) => {
            let mut line = format!("GitHub export {n} source {} behind local", commits(n));
            if let Some(exported) = entry
                .last_export_at
                .as_deref()
                .and_then(|stamp| age_ago(stamp, now))
            {
                line.push_str(&format!(" (exported {exported} ago)"));
            }
            line
        }
        None => "unknown".into(),
    }
}

fn commits(n: u64) -> &'static str {
    if n == 1 {
        "commit"
    } else {
        "commits"
    }
}

fn age_ago(stamp: &str, now: OffsetDateTime) -> Option<String> {
    let at = mv_core::time::parse_flexible(stamp).ok()?;
    if at > now {
        return None;
    }
    Some(compact_age((now - at).whole_seconds().max(0) as u64))
}

fn compact_age(seconds: u64) -> String {
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3_600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3_600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

/// Strip `userinfo@` from every `scheme://` URL in `value`. Non-URL remotes
/// (including `git@host:path`) are unchanged.
pub fn strip_userinfo(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(scheme_at) = rest.find("://") {
        out.push_str(&rest[..=scheme_at + 2]);
        rest = &rest[scheme_at + 3..];
        let host_end = rest
            .find(|ch: char| ch == '/' || ch.is_whitespace())
            .unwrap_or(rest.len());
        if let Some(at) = rest[..host_end].find('@') {
            rest = &rest[at + 1..];
        }
    }
    out.push_str(rest);
    out
}

fn has_remote(root: &Path, name: &str, timeout: Duration) -> Result<bool, String> {
    let output = git(root, &["remote"], timeout)?;
    Ok(output.lines().any(|line| line.trim() == name))
}

fn ls_remote_sha(
    root: &Path,
    remote: &str,
    branch: &str,
    timeout: Duration,
) -> Result<String, String> {
    let spec = format!("refs/heads/{branch}");
    let output = git(root, &["ls-remote", remote, &spec], timeout)?;
    let sha = output
        .split_whitespace()
        .next()
        .filter(|sha| !sha.is_empty())
        .ok_or_else(|| format!("no remote sha for {spec}"))?;
    Ok(sha.to_string())
}

fn rev_parse(root: &Path, rev: &str, timeout: Duration) -> Result<String, String> {
    let output = git(root, &["rev-parse", "--verify", rev], timeout)?;
    let sha = output.trim();
    if sha.is_empty() {
        return Err(format!("empty rev-parse for {rev}"));
    }
    Ok(sha.to_string())
}

fn sha_is_local(root: &Path, sha: &str, timeout: Duration) -> Result<bool, String> {
    let spec = format!("{sha}^{{commit}}");
    match git(root, &["cat-file", "-e", &spec], timeout) {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

fn fetch_objects(root: &Path, remote: &str, branch: &str, timeout: Duration) -> Result<(), String> {
    git(
        root,
        &["fetch", "--no-write-fetch-head", remote, branch],
        timeout,
    )
    .map(|_| ())
}

fn rev_list_count(root: &Path, range: &str, timeout: Duration) -> Result<u64, String> {
    let output = git(root, &["rev-list", "--count", range], timeout)?;
    output
        .trim()
        .parse()
        .map_err(|_| format!("invalid rev-list count for {range}"))
}

fn committer_time(root: &Path, rev: &str, timeout: Duration) -> Result<String, String> {
    let output = git(root, &["log", "-1", "--format=%cI", rev], timeout)?;
    let stamp = output.trim();
    if stamp.is_empty() {
        return Err(format!("no committer time for {rev}"));
    }
    let parsed = mv_core::time::parse_flexible(stamp)
        .map_err(|_| format!("unreadable committer time for {rev}"))?;
    Ok(mv_core::time::format_seconds_utc(parsed))
}

fn highest_source_tag(
    root: &Path,
    glob: &str,
    timeout: Duration,
) -> Result<Option<String>, String> {
    let output = git(root, &["tag", "-l", glob], timeout)?;
    let mut best: Option<(Vec<u64>, String)> = None;
    for tag in output.lines().map(str::trim).filter(|tag| !tag.is_empty()) {
        let Some(version) = parse_tag_version(tag) else {
            continue;
        };
        match &best {
            Some((current, _)) if cmp_version(&version, current) != Ordering::Greater => {}
            _ => best = Some((version, tag.to_string())),
        }
    }
    Ok(best.map(|(_, tag)| tag))
}

fn parse_tag_version(tag: &str) -> Option<Vec<u64>> {
    let rest = tag.strip_prefix('v').or_else(|| tag.strip_prefix('V'))?;
    let numeric: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    if numeric.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for part in numeric.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(part.parse().ok()?);
    }
    (!parts.is_empty()).then_some(parts)
}

fn cmp_version(left: &[u64], right: &[u64]) -> Ordering {
    let n = left.len().max(right.len());
    let left = left.iter().copied().chain(std::iter::repeat(0)).take(n);
    let right = right.iter().copied().chain(std::iter::repeat(0)).take(n);
    left.zip(right)
        .map(|(lv, rv)| lv.cmp(&rv))
        .find(|order| *order != Ordering::Equal)
        .unwrap_or(Ordering::Equal)
}

fn git(root: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    if timeout.is_zero() {
        return Err("timed out".into());
    }
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args(args)
        // Keep diagnostic matching for non-repositories independent of locale.
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", SSH_BATCH)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let _ = command.process_group(0);
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not run git: {error}"))?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "piped stdout".to_string())?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "piped stderr".to_string())?;
    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        buf
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) | Err(_) => {
                if start.elapsed() >= timeout {
                    if mv_core::proc::kill_own_group(&mut child).is_err() {
                        let _ = child.kill();
                        let _ = child.wait();
                    }
                    break None;
                }
                thread::sleep(POLL_INTERVAL);
            }
        }
    };
    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    let Some(status) = status else {
        return Err("timed out".into());
    };
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let msg = stderr.trim();
        if msg.is_empty() {
            return Err("git failed".into());
        }
        return Err(strip_userinfo(msg));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static PROBE_COUNT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Reset the test-only probe counter. Each OS thread has its own count.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_probe_count() {
    PROBE_COUNT.with(|count| count.set(0));
}

/// How many [`refresh_if_stale`] probes this thread has run since the last
/// reset.
#[cfg(any(test, feature = "test-support"))]
pub fn probe_count() -> u32 {
    PROBE_COUNT.with(std::cell::Cell::get)
}

#[cfg(any(test, feature = "test-support"))]
pub fn write_cache_for_test(
    state_dir: &Path,
    project: &str,
    record: &GithubFreshness,
) -> io::Result<()> {
    write_cache(state_dir, project, record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_config::load::load_config_str;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Output;
    use tempfile::TempDir;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-01-02 00:00:00 UTC);
    const STAMP: &str = "2026-01-01T00:00:00+00:00";

    fn git_ok(dir: &Path, args: &[&str], date: Option<&str>) -> Output {
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=multiverse",
                "-c",
                "user.email=multiverse@localhost",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "multiverse")
            .env("GIT_AUTHOR_EMAIL", "multiverse@localhost")
            .env("GIT_COMMITTER_NAME", "multiverse")
            .env("GIT_COMMITTER_EMAIL", "multiverse@localhost");
        if let Some(date) = date {
            command
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date);
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn init_repo(dir: &Path) {
        git_ok(dir, &["init", "-q", "-b", "main"], None);
    }

    fn empty_commit(dir: &Path, message: &str, date: &str) {
        git_ok(
            dir,
            &["commit", "--allow-empty", "-q", "-m", message],
            Some(date),
        );
    }

    fn project_config(project: &Path, extra: &str) -> Config {
        let toml = format!(
            r#"
[accounts.seat-one]
kind = "codex"
short = "s1"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: x>>"

[projects.alpha]
path = "{project}"
{extra}
"#,
            project = project.display(),
        );
        load_config_str(&toml, Path::new("config.toml")).unwrap()
    }

    fn mirror_fixture() -> (TempDir, PathBuf, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let bare = root.path().join("github.git");
        let state = root.path().join("state");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        git_ok(&bare, &["init", "-q", "--bare", "-b", "main"], None);
        init_repo(&project);
        empty_commit(&project, "base", STAMP);
        git_ok(
            &project,
            &["remote", "add", "origin", &bare.display().to_string()],
            None,
        );
        git_ok(&project, &["push", "-q", "-u", "origin", "main"], None);
        (root, project, bare, state)
    }

    fn sample(
        kind: GithubKind,
        target: &str,
        behind: Option<u64>,
        error: Option<&str>,
    ) -> GithubFreshness {
        GithubFreshness {
            kind,
            target: target.into(),
            local_sha: None,
            remote_sha: None,
            behind,
            ahead: None,
            last_push_at: Some(STAMP.into()),
            last_export_at: Some(STAMP.into()),
            checked_at: STAMP.into(),
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn strip_userinfo_drops_scheme_credentials_and_leaves_scp_form() {
        assert_eq!(
            strip_userinfo("https://user:token@example.invalid/repo.git"),
            "https://example.invalid/repo.git"
        );
        assert_eq!(
            strip_userinfo("https://user@example.invalid/repo.git"),
            "https://example.invalid/repo.git"
        );
        assert_eq!(
            strip_userinfo("ssh://git@example.invalid/repo.git"),
            "ssh://example.invalid/repo.git"
        );
        assert_eq!(
            strip_userinfo("git@example.invalid:org/repo.git"),
            "git@example.invalid:org/repo.git"
        );
        assert_eq!(
            strip_userinfo("fatal: could not read from https://user:pw@example.invalid/repo.git"),
            "fatal: could not read from https://example.invalid/repo.git"
        );
        assert_eq!(strip_userinfo("origin"), "origin");
    }

    #[test]
    fn status_and_board_labels_cover_each_kind() {
        let now = NOW;
        assert_eq!(
            status_label(
                &sample(GithubKind::Mirror, "origin/main", Some(0), None),
                now
            ),
            "up to date"
        );
        assert_eq!(
            status_label(
                &sample(GithubKind::Mirror, "origin/main", Some(3), None),
                now
            ),
            "GitHub 3 commits behind local (unpushed; origin/main, pushed 1d ago)"
        );
        assert_eq!(
            status_label(
                &sample(GithubKind::Export, "origin/main", Some(5), None),
                now
            ),
            "GitHub export 5 source commits behind local (exported 1d ago)"
        );
        assert_eq!(
            status_label(
                &sample(GithubKind::Mirror, "origin/main", Some(1), None),
                now
            ),
            "GitHub 1 commit behind local (unpushed; origin/main, pushed 1d ago)"
        );
        assert_eq!(
            status_label(
                &sample(GithubKind::Export, "origin/main", Some(1), None),
                now
            ),
            "GitHub export 1 source commit behind local (exported 1d ago)"
        );
        let mut unstamped = sample(GithubKind::Mirror, "origin/main", Some(2), None);
        unstamped.last_push_at = None;
        unstamped.last_export_at = None;
        assert_eq!(
            status_label(&unstamped, now),
            "GitHub 2 commits behind local (unpushed; origin/main)"
        );
        unstamped.kind = GithubKind::Export;
        assert_eq!(
            status_label(&unstamped, now),
            "GitHub export 2 source commits behind local"
        );
        assert_eq!(
            status_label(&sample(GithubKind::None, "", None, None), now),
            "no GitHub target"
        );
        assert_eq!(
            status_label(
                &sample(
                    GithubKind::Mirror,
                    "origin/main",
                    Some(3),
                    Some("timed out")
                ),
                now
            ),
            "unknown (timed out)"
        );
        assert_eq!(
            board_label(&sample(GithubKind::Mirror, "origin/main", Some(3), None)),
            "gh 3\u{2193}"
        );
        assert_eq!(
            board_label(&sample(GithubKind::Mirror, "origin/main", Some(0), None)),
            "gh ok"
        );
        assert_eq!(
            board_label(&sample(GithubKind::None, "", None, None)),
            "gh \u{2013}"
        );
        assert_eq!(
            board_label(&sample(
                GithubKind::Mirror,
                "origin/main",
                Some(3),
                Some("boom")
            )),
            "gh ?"
        );
    }

    #[test]
    fn mirror_up_to_date() {
        let (_root, project, _bare, state) = mirror_fixture();
        let config = project_config(&project, "");
        reset_probe_count();
        refresh_if_stale(&config, &state, NOW, Duration::ZERO);
        let record = load(&state, "alpha").expect("cache");
        assert_eq!(record.kind, GithubKind::Mirror);
        assert_eq!(record.target, "origin/main");
        assert_eq!(record.behind, Some(0));
        assert_eq!(record.ahead, Some(0));
        assert!(record.error.is_none());
        assert_eq!(probe_count(), 1);
        let mode = std::fs::metadata(cache_path(&state, "alpha"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn mirror_three_behind() {
        let (_root, project, _bare, state) = mirror_fixture();
        empty_commit(&project, "one", STAMP);
        empty_commit(&project, "two", STAMP);
        empty_commit(&project, "three", STAMP);
        let config = project_config(&project, "");
        refresh_if_stale(&config, &state, NOW, Duration::ZERO);
        let record = load(&state, "alpha").expect("cache");
        assert_eq!(record.kind, GithubKind::Mirror);
        assert_eq!(record.behind, Some(3));
        assert_eq!(record.ahead, Some(0));
    }

    #[test]
    fn mirror_fetches_a_remote_sha_that_is_not_local() {
        let (_root, project, bare, state) = mirror_fixture();
        let other = _root.path().join("other");
        git_ok(
            _root.path(),
            &["clone", "-q", &bare.display().to_string(), "other"],
            None,
        );
        empty_commit(&other, "remote-one", STAMP);
        empty_commit(&other, "remote-two", STAMP);
        git_ok(&other, &["push", "-q", "origin", "main"], None);
        let config = project_config(&project, "");
        refresh_if_stale(&config, &state, NOW, Duration::ZERO);
        let record = load(&state, "alpha").expect("cache");
        assert_eq!(record.kind, GithubKind::Mirror);
        assert_eq!(record.behind, Some(0));
        assert_eq!(record.ahead, Some(2));
        assert!(record.error.is_none());
        assert!(record.remote_sha.is_some());
    }

    #[test]
    fn export_picks_the_highest_version_tag() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let bare = root.path().join("github.git");
        let state = root.path().join("state");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        git_ok(&bare, &["init", "-q", "--bare", "-b", "main"], None);
        init_repo(&project);
        empty_commit(&project, "v011", STAMP);
        git_ok(&project, &["tag", "v0.1.1-source"], None);
        empty_commit(&project, "v0110", STAMP);
        git_ok(&project, &["tag", "v0.1.10-source"], None);
        empty_commit(&project, "after-a", STAMP);
        empty_commit(&project, "after-b", STAMP);
        git_ok(
            &project,
            &["remote", "add", "origin", &bare.display().to_string()],
            None,
        );
        git_ok(&project, &["push", "-q", "-u", "origin", "main"], None);
        let config = project_config(
            &project,
            "[projects.alpha.github]\nsource_tag = \"v*-source\"\n",
        );
        refresh_if_stale(&config, &state, NOW, Duration::ZERO);
        let record = load(&state, "alpha").expect("cache");
        assert_eq!(record.kind, GithubKind::Export);
        assert_eq!(record.behind, Some(2));
        assert!(record.last_export_at.is_some());
        assert!(record.remote_sha.is_some());
    }

    #[test]
    fn no_origin_is_none() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let state = root.path().join("state");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        init_repo(&project);
        empty_commit(&project, "solo", STAMP);
        let config = project_config(&project, "");
        refresh_if_stale(&config, &state, NOW, Duration::ZERO);
        let record = load(&state, "alpha").expect("cache");
        assert_eq!(record.kind, GithubKind::None);
        assert!(record.error.is_none());
    }

    #[test]
    fn non_repo_without_github_is_none_and_clears_old_error() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let state = root.path().join("state");
        std::fs::create_dir(&project).unwrap();
        let config = project_config(&project, "");
        write_cache(
            &state,
            "alpha",
            &sample(GithubKind::None, "", None, Some("old probe error")),
        )
        .unwrap();

        refresh_if_stale(&config, &state, NOW, Duration::ZERO);

        let record = load(&state, "alpha").expect("cache");
        assert_eq!(record, none_record(mv_core::time::format_seconds_utc(NOW)));
        assert_eq!(status_label(&record, NOW), "no GitHub target");
    }

    #[test]
    fn non_repo_with_github_still_reports_error() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        let state = root.path().join("state");
        std::fs::create_dir(&project).unwrap();
        let config = project_config(&project, "[projects.alpha.github]\n");

        refresh_if_stale(&config, &state, NOW, Duration::ZERO);

        let record = load(&state, "alpha").expect("cache");
        assert_eq!(record.kind, GithubKind::Mirror);
        assert_eq!(record.target, "origin/main");
        assert!(record.error.is_some(), "{record:?}");
        assert!(status_label(&record, NOW).starts_with("unknown ("));
    }

    #[test]
    fn bare_repo_with_origin_without_github_is_none() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project.git");
        let state = root.path().join("state");
        std::fs::create_dir(&project).unwrap();
        git_ok(&project, &["init", "-q", "--bare"], None);
        git_ok(&project, &["remote", "add", "origin", "."], None);
        let config = project_config(&project, "");

        refresh_if_stale(&config, &state, NOW, Duration::ZERO);

        let record = load(&state, "alpha").expect("cache");
        assert_eq!(record, none_record(mv_core::time::format_seconds_utc(NOW)));
    }

    #[test]
    fn missing_directory_without_github_still_reports_error() {
        let root = tempfile::tempdir().unwrap();
        let result = probe_repo(
            &root.path().join("missing"),
            None,
            Instant::now() + PROBE_TIMEOUT,
            mv_core::time::format_seconds_utc(NOW),
        );
        assert!(result.is_err(), "{result:?}");
    }

    #[test]
    fn enabled_false_is_none_without_git() {
        let (_root, project, _bare, state) = mirror_fixture();
        let config = project_config(&project, "[projects.alpha.github]\nenabled = false\n");
        refresh_if_stale(&config, &state, NOW, Duration::ZERO);
        let record = load(&state, "alpha").expect("cache");
        assert_eq!(record.kind, GithubKind::None);
        assert!(record.error.is_none());
        assert!(record.target.is_empty());
    }

    #[test]
    fn unreachable_remote_keeps_old_counts_and_sets_error() {
        let (_root, project, _bare, state) = mirror_fixture();
        let config = project_config(&project, "");
        refresh_if_stale(&config, &state, NOW, Duration::ZERO);
        let first = load(&state, "alpha").expect("cache");
        assert_eq!(first.behind, Some(0));
        let missing = _root.path().join("missing.git");
        let extra = format!(
            "[projects.alpha.github]\nremote = \"{}\"\n",
            missing.display()
        );
        let config = project_config(&project, &extra);
        let later = NOW + time::Duration::seconds(2);
        refresh_if_stale(&config, &state, later, Duration::ZERO);
        let second = load(&state, "alpha").expect("cache");
        assert_eq!(second.behind, first.behind);
        assert_eq!(second.ahead, first.ahead);
        assert!(second.error.is_some(), "{second:?}");
        assert_ne!(second.checked_at, first.checked_at);
    }

    #[test]
    fn ttl_skips_a_fresh_entry() {
        let (_root, project, _bare, state) = mirror_fixture();
        let config = project_config(&project, "");
        reset_probe_count();
        refresh_if_stale(&config, &state, NOW, DEFAULT_TTL);
        assert_eq!(probe_count(), 1);
        refresh_if_stale(&config, &state, NOW, DEFAULT_TTL);
        assert_eq!(probe_count(), 1);
        let later = NOW + time::Duration::minutes(16);
        refresh_if_stale(&config, &state, later, DEFAULT_TTL);
        assert_eq!(probe_count(), 2);
    }

    #[test]
    fn parse_tag_version_orders_dotted_prefixes() {
        assert_eq!(parse_tag_version("v0.1.1-source"), Some(vec![0, 1, 1]));
        assert_eq!(parse_tag_version("v0.1.10-source"), Some(vec![0, 1, 10]));
        assert_eq!(cmp_version(&[0, 1, 10], &[0, 1, 1]), Ordering::Greater);
    }
}
