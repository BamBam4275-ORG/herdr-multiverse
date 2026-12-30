//! Standing directives layered onto the Nexus seed.
//!
//! The caller supplies the fleet state directory resolved for its selected
//! config. Project history never lives here. Writes replace the directive
//! atomically (same-directory temp file, fsync, 0600, rename, parent-dir
//! fsync) under a per-file advisory lock so concurrent readers never observe
//! an empty or partial directive.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// `digest`'s return value for a project with no directives file.
pub const NO_DIRECTIVE_DIGEST: &str = "none";

/// Everything that can go wrong reading or writing a project's standing
/// directives file.
#[derive(Debug, thiserror::Error)]
pub enum DirectivesError {
    /// A write was attempted from inside a Herdr pane; directives may only
    /// be changed from outside one.
    #[error("standing directives may only be written from outside a Herdr pane")]
    InsidePane,
    /// `project` failed `valid_project_name`.
    #[error("invalid project name {0:?}")]
    InvalidProject(String),
    /// The resolved path is a symlink, or resolves outside `root`.
    #[error("refusing symlinked or escaping directives path: {0}")]
    SymlinkRefusal(PathBuf),
    /// The file's leading `until:` header did not parse.
    #[error("{path}: malformed until header {value:?}")]
    MalformedDirective { path: PathBuf, value: String },
    /// An underlying filesystem error, with the path it happened on.
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

fn io_error(path: &Path, source: io::Error) -> DirectivesError {
    DirectivesError::Io {
        path: path.into(),
        source,
    }
}

/// A project's standing directive, as read from its on-disk file.
#[derive(Debug, Clone)]
pub struct Directive {
    pub project: String,
    pub body: String,
    pub until: Option<SystemTime>,
    pub path: PathBuf,
    pub written_at: SystemTime,
}

impl Directive {
    /// Whether `until` has passed as of `now`. A directive with no `until`
    /// never expires.
    pub fn is_expired(&self, now: SystemTime) -> bool {
        self.until.is_some_and(|until| until <= now)
    }
}

/// Resolve from an already selected fleet state directory, never a project root.
pub fn directives_root(state_dir: &Path) -> PathBuf {
    std::env::var_os("MULTIVERSE_DIRECTIVES")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state_dir.join("directives"))
}

/// The on-disk path for `project`'s directive under `root`, after
/// validating the project name.
pub fn directives_path(root: &Path, project: &str) -> Result<PathBuf, DirectivesError> {
    // Config owns cross-project case/Unicode collision checks.
    if !valid_project_name(project) {
        return Err(DirectivesError::InvalidProject(project.into()));
    }
    Ok(root.join(format!("{project}.md")))
}

pub(crate) fn valid_project_name(project: &str) -> bool {
    !project.is_empty()
        && !matches!(project, "." | "..")
        && !project
            .chars()
            .any(|c| matches!(c, '/' | '\\') || c.is_control())
        // On Windows `a:b.md` is a hidden stream of the file `a`.
        && !(cfg!(windows) && project.contains(':'))
}

fn verify_path(root: &Path, path: &Path) -> Result<(), DirectivesError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(DirectivesError::SymlinkRefusal(path.into()));
        }
        // On Windows a file that is replaced between these two steps resolves to
        // no path in `root`. No link is missed without them: `path` is always
        // one name in `root`, and a junction counts as a link above.
        Ok(_) if cfg!(windows) => {}
        Ok(_) => {
            let resolved = fs::canonicalize(path).map_err(|e| io_error(path, e))?;
            let root = fs::canonicalize(root).map_err(|e| io_error(root, e))?;
            if resolved.parent() != Some(root.as_path()) {
                return Err(DirectivesError::SymlinkRefusal(path.into()));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_error(path, e)),
    }
    Ok(())
}

/// Read `project`'s directive file, if any, parsing its optional leading
/// `until:` header. `Ok(None)` means the file does not exist; any other
/// failure (malformed header, symlink, I/O) is an error.
pub fn read(root: &Path, project: &str) -> Result<Option<Directive>, DirectivesError> {
    let path = directives_path(root, project)?;
    verify_path(root, &path)?;
    let mut file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(&path, e)),
    };
    let written_at = file
        .metadata()
        .and_then(|m| m.modified())
        .map_err(|e| io_error(&path, e))?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text).map_err(|e| io_error(&path, e))?;
    // Only the first line can carry an `until:` header (mirrors `write_checked`'s
    // own format); any other line starting with it is just body text.
    let (until, body) = match text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("until:"))
    {
        Some(value) => {
            let until =
                parse_until(value.trim()).ok_or_else(|| DirectivesError::MalformedDirective {
                    path: path.clone(),
                    value: value.trim().into(),
                })?;
            (
                Some(until),
                text.split_once('\n').map_or("", |(_, rest)| rest),
            )
        }
        None => (None, text.as_str()),
    };
    Ok(Some(Directive {
        project: project.into(),
        body: body.trim().into(),
        until,
        path,
        written_at,
    }))
}

/// [`read`], filtered to `None` if the directive has already expired as of `now`.
pub fn active(
    root: &Path,
    project: &str,
    now: SystemTime,
) -> Result<Option<Directive>, DirectivesError> {
    Ok(read(root, project)?.filter(|directive| !directive.is_expired(now)))
}

fn directive_lock_path(path: &Path) -> PathBuf {
    let mut lock = path.as_os_str().to_os_string();
    lock.push(".lock");
    PathBuf::from(lock)
}

/// Atomically replace `project`'s standing directive file under its advisory
/// lock, refusing symlinks and preserving `0700`/`0600` permissions.
pub fn write(
    root: &Path,
    project: &str,
    body: &str,
    until: Option<&str>,
) -> Result<PathBuf, DirectivesError> {
    write_checked(
        root,
        project,
        body,
        until,
        std::env::var_os("HERDR_PANE_ID").is_some(),
    )
}

fn write_checked(
    root: &Path,
    project: &str,
    body: &str,
    until: Option<&str>,
    in_pane: bool,
) -> Result<PathBuf, DirectivesError> {
    if in_pane {
        return Err(DirectivesError::InsidePane);
    }
    let path = directives_path(root, project)?;
    if let Some(value) = until {
        parse_until(value.trim()).ok_or_else(|| DirectivesError::MalformedDirective {
            path: path.clone(),
            value: value.into(),
        })?;
    }
    verify_path(root, &path)?;
    let lock_path = directive_lock_path(&path);
    verify_path(root, &lock_path)?;
    fs::create_dir_all(root).map_err(|e| io_error(root, e))?;
    mv_core::private::restrict_dir(root).map_err(|e| io_error(root, e))?;
    let _lock = mv_core::lock::acquire_default(&lock_path, "directives").map_err(|error| {
        let source = match error {
            mv_core::lock::LockError::Timeout(timeout) => {
                io::Error::new(io::ErrorKind::TimedOut, timeout.to_string())
            }
            mv_core::lock::LockError::Io(io_err) => io_err,
        };
        io_error(&lock_path, source)
    })?;
    verify_path(root, &path)?;
    let header = until.map_or(String::new(), |value| {
        format!("until: {}\n\n", value.trim())
    });
    let rendered = format!("{header}{}\n", body.trim());
    mv_core::atomic::write_atomic(&path, rendered.as_bytes()).map_err(|e| io_error(&path, e))?;
    Ok(path)
}

/// Content digest of `project`'s raw directive file, or [`NO_DIRECTIVE_DIGEST`]
/// if it doesn't exist — used to detect whether a seed's embedded digest is stale.
pub fn digest(root: &Path, project: &str) -> Result<String, DirectivesError> {
    let path = directives_path(root, project)?;
    verify_path(root, &path)?;
    match fs::read(&path) {
        Ok(bytes) => Ok(content_digest(&bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(NO_DIRECTIVE_DIGEST.into()),
        Err(e) => Err(io_error(&path, e)),
    }
}

// Adapt the directive format's date-only, naive, and reduced-precision inputs
// to the shared timestamp parser. Naive timestamps continue to mean UTC.
fn parse_until(value: &str) -> Option<SystemTime> {
    let (date, rest) = value.split_once(['T', ' ']).unwrap_or((value, "00:00:00"));
    let mut parts = date.split('-');
    let year: u32 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=9999).contains(&year) {
        return None;
    }
    let offset_start = rest.find(['+', '-', 'Z']);
    let (clock, zone) = offset_start.map_or((rest, ""), |i| rest.split_at(i));
    let zone = if zone.is_empty() || zone == "Z" {
        "+00:00".to_owned()
    } else {
        let mut fields = zone[1..].split(':');
        let hour: u32 = fields.next()?.parse().ok()?;
        let minute: u32 = fields.next()?.parse().ok()?;
        if fields.next().is_some() {
            return None;
        }
        format!("{}{:02}:{:02}", &zone[..1], hour, minute)
    };
    let mut fields = clock.split(':');
    let hour: u32 = fields.next()?.parse().ok()?;
    let minute: u32 = fields.next().unwrap_or("0").parse().ok()?;
    let seconds = fields.next().unwrap_or("0");
    if fields.next().is_some() {
        return None;
    }
    let (second, fraction) = seconds.split_once(['.', ',']).unwrap_or((seconds, "0"));
    let second: u32 = second.parse().ok()?;
    if second > 59 || fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let normalized =
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{fraction}{zone}");
    mv_core::time::parse_flexible(&normalized)
        .ok()
        .map(Into::into)
}

/// SHA-256's first eight bytes, matching Python's hexdigest()[:16]. Kept
/// private to these renderers so no manifest/lockfile changes escape this lane.
pub(crate) fn content_digest(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut data = bytes.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&(bytes.len() as u64 * 8).to_be_bytes());
    let mut hash: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    for block in data.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = hash;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (word, value) in hash.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *word = word.wrapping_add(value);
        }
    }
    format!("{:08x}{:08x}", hash[0], hash[1])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    pub(crate) struct TempDir(pub PathBuf);
    impl TempDir {
        pub(crate) fn new() -> Self {
            Self(mv_core::test_support::private_tempdir().keep())
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_existing_directives_and_expiration() {
        let dir = TempDir::new();
        let before = SystemTime::now();
        let path = write_checked(
            &dir.0,
            "demo",
            "  Continue history.  ",
            Some("2026-11-02T01:00:00+01:00"),
            false,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "until: 2026-11-02T01:00:00+01:00\n\nContinue history.\n"
        );
        let directive = read(&dir.0, "demo").unwrap().unwrap();
        assert_eq!(directive.body, "Continue history.");
        // Card `20261123-b-c2b3f1`: bracketed by the write itself rather
        // than "within 5s of now", which a loaded host can stretch. The
        // 2s slack is mtime granularity on coarse filesystems, not time.
        assert!(directive.written_at + Duration::from_secs(2) >= before);
        assert!(directive.written_at <= SystemTime::now());
        let boundary = parse_until("2026-11-02T00:00:00Z").unwrap();
        assert_eq!(directive.until, Some(boundary));
        assert!(active(&dir.0, "demo", boundary).unwrap().is_none());
        assert!(active(&dir.0, "demo", boundary - Duration::from_secs(1))
            .unwrap()
            .is_some());
    }

    #[test]
    fn missing_errors_and_empty_headers_are_distinct() {
        let dir = TempDir::new();
        assert!(read(&dir.0, "demo").unwrap().is_none());
        assert_eq!(digest(&dir.0, "demo").unwrap(), "none");
        for header in [
            "until:",
            "until:   ",
            "until: nonsense",
            "until: 2026-02-30",
        ] {
            fs::write(dir.0.join("demo.md"), format!("{header}\n\nbody")).unwrap();
            assert!(matches!(
                read(&dir.0, "demo"),
                Err(DirectivesError::MalformedDirective { .. })
            ));
        }
        fs::remove_file(dir.0.join("demo.md")).unwrap();
        fs::create_dir(dir.0.join("demo.md")).unwrap();
        assert!(matches!(
            read(&dir.0, "demo"),
            Err(DirectivesError::Io { .. })
        ));
    }

    #[test]
    fn validates_writes_and_naive_dates() {
        let dir = TempDir::new();
        assert!(matches!(
            write_checked(&dir.0, "demo", "body", None, true),
            Err(DirectivesError::InsidePane)
        ));
        assert!(!dir.0.join("demo.md").exists());
        for project in ["../escape", "", ".", "..", "a/b", "a\\b", "a\nb"] {
            assert!(read(&dir.0, project).is_err());
        }
        assert!(directives_path(&dir.0, "Project café").is_ok());
        for invalid in [
            "",
            "2026-01-01T-1:00",
            "2026-01-01T24:00",
            "2026-01-01T00:00:00+99:00",
        ] {
            assert!(parse_until(invalid).is_none());
        }
        assert_eq!(
            parse_until("2026-11-02T01:02:03.123"),
            parse_until("2026-11-02T01:02:03.123+00:00")
        );
        write_checked(&dir.0, "demo", "never expires", None, false).unwrap();
        assert!(read(&dir.0, "demo").unwrap().unwrap().until.is_none());
    }

    #[test]
    fn shared_parser_preserves_directive_timestamp_forms() {
        let midnight = parse_until("2026-11-02T00:00:00+00:00").unwrap();
        for value in [
            "2026-11-02",
            "2026-11-02T00",
            "2026-11-02 00:00",
            "2026-11-02T01:00:00+01:00",
            "2026-11-02T00:00:00Z",
        ] {
            assert_eq!(parse_until(value), Some(midnight), "{value}");
        }
        assert_eq!(
            parse_until("1969-12-31T23:59:59,123456789123"),
            Some(UNIX_EPOCH - Duration::from_nanos(876_543_211))
        );
        for value in ["0000-01-01", "2026-11-02T00:00:60", "2026-02-29"] {
            assert!(parse_until(value).is_none(), "{value}");
        }
    }

    /// Fails if a write leaves the folder or the file readable for others.
    #[test]
    fn a_write_makes_the_folder_and_the_file_private() {
        let dir = TempDir::new();
        let root = dir.0.join("directives");
        fs::create_dir(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = write_checked(&root, "demo", "text", None, false).unwrap();
        assert!(mv_core::test_support::is_private(&root));
        assert!(mv_core::test_support::is_private(&path));
    }

    /// Fails if a directive is read or written through a link. A folder link
    /// needs no extra right on Windows, so this form runs on every system.
    #[test]
    fn refuses_a_folder_link_in_place_of_a_directive() {
        let dir = TempDir::new();
        let outside = dir.0.join("outside");
        let root = dir.0.join("directives");
        fs::create_dir(&outside).unwrap();
        fs::create_dir(&root).unwrap();
        mv_core::test_support::link_dir(&outside, &root.join("alias.md"));
        assert!(matches!(
            read(&root, "alias"),
            Err(DirectivesError::SymlinkRefusal(_))
        ));
        assert!(write_checked(&root, "alias", "changed", None, false).is_err());
        assert!(digest(&root, "alias").is_err());
    }

    /// Fails if Windows takes a name for a hidden stream of another file, or if
    /// Unix loses a name it has always kept.
    #[test]
    fn a_colon_in_a_project_name_is_refused_on_windows_only() {
        assert_eq!(valid_project_name("a:b"), !cfg!(windows));
        assert!(valid_project_name("a.b-c"));
    }

    // Unix only: modes and plain links; the two tests above cover Windows.
    #[cfg(unix)]
    #[test]
    fn refuses_even_dangling_or_inside_root_symlinks_and_sets_modes() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = TempDir::new();
        let path = write_checked(&dir.0, "demo", "original", None, false).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&dir.0).unwrap().permissions().mode() & 0o777,
            0o700
        );
        symlink(&path, dir.0.join("alias.md")).unwrap();
        symlink(dir.0.join("missing"), dir.0.join("dangling.md")).unwrap();
        for project in ["alias", "dangling"] {
            assert!(matches!(
                read(&dir.0, project),
                Err(DirectivesError::SymlinkRefusal(_))
            ));
            assert!(write_checked(&dir.0, project, "changed", None, false).is_err());
            assert!(digest(&dir.0, project).is_err());
        }
        assert_eq!(fs::read_to_string(path).unwrap(), "original\n");
    }

    #[test]
    fn sha256_matches_published_vectors_including_multiple_blocks() {
        assert_eq!(content_digest(b""), "e3b0c44298fc1c14");
        assert_eq!(content_digest(b"abc"), "ba7816bf8f01cfea");
        assert_eq!(
            content_digest(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8"
        );
    }

    #[test]
    fn write_rewrite_is_never_observed_empty_or_partial_by_concurrent_reader() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier};
        use std::thread;

        let dir = TempDir::new();
        let body_a = "First directive authority line.\nSecond line A.";
        let body_b = "Second directive authority line.\nSecond line B.";
        let until_a = "2027-01-01T00:00:00Z";
        let until_b = "2027-02-01T00:00:00Z";

        write_checked(&dir.0, "demo", body_a, Some(until_a), false).unwrap();
        let digest_a = digest(&dir.0, "demo").unwrap();
        write_checked(&dir.0, "demo", body_b, Some(until_b), false).unwrap();
        let digest_b = digest(&dir.0, "demo").unwrap();
        assert_ne!(digest_a, digest_b);

        let root = dir.0.clone();
        let done = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(2));

        let reader_root = root.clone();
        let reader_done = Arc::clone(&done);
        let reader_barrier = Arc::clone(&barrier);
        let exp_digest_a = digest_a.clone();
        let exp_digest_b = digest_b.clone();
        let reader = thread::spawn(move || {
            let mut reads = 0usize;
            reader_barrier.wait();
            while !reader_done.load(Ordering::Acquire) {
                let d = read(&reader_root, "demo")
                    .expect("directive read must not fail during atomic rewrite")
                    .expect("directive file must not vanish during atomic rewrite");
                assert!(
                    d.body == body_a || d.body == body_b,
                    "observed empty or partial directive body: {:?}",
                    d.body
                );
                let got_digest = digest(&reader_root, "demo").unwrap();
                assert!(
                    got_digest == exp_digest_a || got_digest == exp_digest_b,
                    "observed bogus directive digest during rewrite: {got_digest}"
                );
                reads += 1;
            }
            reads
        });

        barrier.wait();
        for i in 0..120 {
            if i % 2 == 0 {
                write_checked(&root, "demo", body_a, Some(until_a), false).unwrap();
            } else {
                write_checked(&root, "demo", body_b, Some(until_b), false).unwrap();
            }
        }
        done.store(true, Ordering::Release);
        let reads = reader.join().unwrap();
        assert!(reads > 0, "reader thread must observe concurrent rewrites");

        // Gate check sees the final written directive and modes stay 0700/0600.
        write_checked(&root, "demo", body_a, Some(until_a), false).unwrap();
        let check_now = parse_until("2026-12-06T00:00:00Z").unwrap();
        let active_dir = active(&root, "demo", check_now).unwrap().unwrap();
        assert_eq!(active_dir.body, body_a);
        assert_eq!(digest(&root, "demo").unwrap(), digest_a);

        let file_path = directives_path(&root, "demo").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&file_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        assert!(mv_core::test_support::is_private(&file_path));
        assert!(mv_core::test_support::is_private(&root));
    }

    #[test]
    fn write_serializes_behind_directive_lock() {
        use std::sync::mpsc;
        use std::thread;

        let dir = TempDir::new();
        let path = directives_path(&dir.0, "demo").unwrap();
        let lock_path = directive_lock_path(&path);
        let held = mv_core::lock::acquire_default(&lock_path, "test").unwrap();

        let (tx, rx) = mpsc::channel();
        let root = dir.0.clone();
        let writer = thread::spawn(move || {
            tx.send(()).unwrap();
            write_checked(&root, "demo", "serialized body", None, false).unwrap();
        });

        rx.recv().unwrap();
        // Card `20261212-b-dd1ba7`: a positive signal that the writer opened
        // the lock file inside `acquire` (one that skipped the lock never
        // does, and this wait fails), then a short window for it to poll.
        // Windows has no such count; there only the window is left.
        #[cfg(unix)]
        mv_state::worktrees::test_support::wait_for_open_descriptors(&lock_path, 2);
        thread::sleep(Duration::from_millis(100));
        assert!(
            !writer.is_finished(),
            "directives::write must block while directive lock is held"
        );

        drop(held);
        writer.join().unwrap();
        assert_eq!(
            read(&dir.0, "demo").unwrap().unwrap().body,
            "serialized body"
        );
    }
}
