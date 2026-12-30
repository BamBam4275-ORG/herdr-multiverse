//! `multiverse config migrate`: the operator-facing surface for
//! `mv-config::migrate`'s one-shot role-key rewrite.
//!
//! Unlike `dispatch`/`council`, this command is not waiting on an engine
//! that does not exist yet — `mv_config::migrate::migrate_role_keys`
//! already does the real rewrite, with comments intact. This module only
//! adds the CLI-level safety shape: a `--dry-run` preview, and a
//! `--backup` flag required to actually write (the operator's
//! confirmation that this is the live config, mirroring `dispatch`'s and
//! `council`'s own "requires an explicit flag to execute" rule). When it
//! does write, it keeps a timestamped copy of the original next to it —
//! deliberately distinct from `mv_config::migrate::migrate_file`'s own
//! fixed `.pre-rename` sibling, since a human re-running this by hand at
//! cutover may want more than one generation of backup — then replaces
//! the file atomically via `mv_core::atomic::write_atomic`.
//!
//! Also migrates every project's `.multiverse/roster.toml`
//! (`mv_config::migrate::discover_project_roster_paths`, task
//! `20261102-fixer-2bc5ba` / critic-config.md finding 7): a fleet config
//! migrated on its own but with an untouched roster left a project
//! unloadable after cutover, since `roster.rs` refuses a retired role
//! key the same way the global config does. Each roster gets its own
//! timestamped backup and its own atomic write. Every file and backup path
//! is checked before the first write; each edited file must parse as TOML and
//! contain no retired role keys. Incomplete settings can still be migrated.
//! Conflicting old/new spellings refuse with exit 1.
//! Reported write errors trigger rollback
//! attempts (`mv_config::migrate::write_rewrites_validated`). Interruption between
//! files can leave a partial run requiring manual recovery from backups.
//! A symlinked config or roster stays a symlink; its target receives the migrated bytes.

use std::io::Write;
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use toml_edit::DocumentMut;

use mv_config::error::ConfigError;
use mv_config::load::{resolve_config_path_from_env, validate_role_key_rewrite};
use mv_config::migrate::{
    discover_project_roster_paths, migrate_role_keys, read_source, render_migrated,
    write_rewrites_validated, MigrationReport, Rewrite, Source,
};
use mv_core::time::now_stamp;

use crate::exit::Failure;

fn to_failure(error: ConfigError) -> Failure {
    Failure::Config(error.to_string())
}

fn resolve_path(args: &ArgMatches) -> Result<PathBuf, Failure> {
    let cli_override = args.get_one::<String>("config").map(PathBuf::from);
    resolve_config_path_from_env(cli_override.as_deref())
        .map_err(|e| Failure::Config(format!("could not resolve the config path: {e}")))
}

/// `now_stamp()`, with the punctuation a filename can't carry removed —
/// `2026-11-02T12:00:00+00:00` becomes `20261102T120000Z` (always UTC,
/// per `mv_core::time`'s own contract, so `Z` loses no information).
fn filename_stamp() -> String {
    now_stamp().replace(['-', ':'], "").replace("+0000", "Z")
}

fn timestamped_backup_path(path: &Path, stamp: &str) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".bak-{stamp}"));
    path.with_file_name(name)
}

fn summarize(report: &MigrationReport) -> String {
    report
        .renames
        .iter()
        .map(|r| {
            format!(
                "{}.{} -> {}.{}",
                r.location, r.old_key, r.location, r.new_key
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// ---------------------------------------------------------------------
// A small, dependency-free unified-style diff for `--dry-run`.
// ---------------------------------------------------------------------

enum Line<'a> {
    Context(&'a str),
    Removed(&'a str),
    Added(&'a str),
}

/// Longest-common-subsequence edit script between two line slices.
/// Workspace-size inputs only (an operator's config file, not a corpus) —
/// the backing table is `O(len(a) * len(b))`.
fn diff_lines<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<Line<'a>> {
    let (n, m) = (a.len(), b.len());
    let mut dp = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let (mut i, mut j) = (0usize, 0usize);
    let mut out = Vec::new();
    while i < n && j < m {
        if a[i] == b[j] {
            out.push(Line::Context(a[i]));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            out.push(Line::Removed(a[i]));
            i += 1;
        } else {
            out.push(Line::Added(b[j]));
            j += 1;
        }
    }
    out.extend(a[i..].iter().map(|l| Line::Removed(l)));
    out.extend(b[j..].iter().map(|l| Line::Added(l)));
    out
}

const DIFF_CONTEXT: usize = 3;

/// Render `ops` the way `diff -u` would, collapsing a long run of
/// unchanged lines around the parts that actually changed.
/// `mv_config::migrate` rewrites a renamed key in place — its table
/// position, decor, and every sibling's position are preserved — so an
/// ordinary rename's diff is just that one line, not a reshuffle of
/// everything declared after it.
fn render_diff(path: &Path, ops: &[Line<'_>]) -> String {
    let mut out = format!("--- {0}\n+++ {0} (migrated)\n", path.display());
    let mut i = 0;
    while i < ops.len() {
        if let Line::Context(_) = ops[i] {
            let start = i;
            while i < ops.len() && matches!(ops[i], Line::Context(_)) {
                i += 1;
            }
            let run = &ops[start..i];
            let at_start = start == 0;
            let at_end = i == ops.len();
            let visible = DIFF_CONTEXT * 2 + usize::from(!at_start && !at_end);
            if run.len() <= visible {
                for line in run {
                    push_context(&mut out, line);
                }
            } else {
                let lead = if at_start { 0 } else { DIFF_CONTEXT };
                for line in &run[..lead] {
                    push_context(&mut out, line);
                }
                let trail = if at_end { 0 } else { DIFF_CONTEXT };
                let hidden = run.len() - lead - trail;
                out.push_str(&format!("  ... {hidden} unchanged line(s) ...\n"));
                for line in &run[run.len() - trail..] {
                    push_context(&mut out, line);
                }
            }
        } else {
            match ops[i] {
                Line::Removed(l) => {
                    out.push_str("- ");
                    out.push_str(l);
                    out.push('\n');
                }
                Line::Added(l) => {
                    out.push_str("+ ");
                    out.push_str(l);
                    out.push('\n');
                }
                Line::Context(_) => unreachable!("handled above"),
            }
            i += 1;
        }
    }
    out
}

fn push_context(out: &mut String, line: &Line<'_>) {
    if let Line::Context(l) = line {
        out.push_str("  ");
        out.push_str(l);
        out.push('\n');
    }
}

// ---------------------------------------------------------------------

/// One discovered `.multiverse/roster.toml`, parsed and migrated the
/// same way the global config is, kept alongside its own original text
/// so a dry-run can diff it and a real run can back it up.
struct RosterMigration {
    path: PathBuf,
    original: String,
    source: Source,
    /// The bytes a write would leave, line endings kept; empty when
    /// `report` is, or when confirmation is missing.
    migrated: String,
    report: MigrationReport,
}

fn load_roster_migrations(
    roster_paths: Vec<PathBuf>,
    render: bool,
) -> Result<Vec<RosterMigration>, Failure> {
    let mut out = Vec::with_capacity(roster_paths.len());
    for path in roster_paths {
        let (original, source) = read_source(&path).map_err(to_failure)?;
        let mut doc: DocumentMut = original
            .parse()
            .map_err(|e| to_failure(ConfigError::at(&path, format!("malformed TOML: {e}"))))?;
        let report = migrate_role_keys(&mut doc);
        report
            .ensure_no_conflicts(&path)
            .map_err(|error| Failure::Operation(error.to_string()))?;
        let migrated = if report.is_empty() || !render {
            String::new()
        } else {
            let migrated = render_migrated(&path, &original, &doc).map_err(to_failure)?;
            validate_role_key_rewrite(&migrated, &path).map_err(to_failure)?;
            migrated
        };
        out.push(RosterMigration {
            path,
            source,
            original,
            migrated,
            report,
        });
    }
    Ok(out)
}

/// Take the same `<canonical config path>.lock` sidecar `multiverse add`
/// holds while it appends a project block. `None` when the config cannot
/// be canonicalized (it does not exist): the read that follows reports that
/// as the config error it already is, rather than a lock failure.
fn lock_config(path: &Path) -> Result<Option<mv_core::lock::LockGuard>, Failure> {
    let Ok(canonical) = super::canonical(path) else {
        return Ok(None);
    };
    let mut lock_path = canonical.into_os_string();
    lock_path.push(".lock");
    mv_core::lock::acquire_sidecar_preserving_parent(Path::new(&lock_path), "config migrate")
        .map(Some)
        .map_err(|error| {
            Failure::Operation(format!(
                "{error}; retry when the other config write finishes"
            ))
        })
}

/// `multiverse config migrate`'s handler: load the config (and every
/// project roster it names) and run `mv_config::migrate::migrate_role_keys`
/// over each. `--dry-run` prints a diff and writes nothing; otherwise
/// `--backup` is required, and each changed file gets a timestamped backup
/// before its atomic rewrite. Output goes through `out` (not a bare
/// `println!`) so tests can capture it without touching real stdout.
pub fn run(args: &ArgMatches, out: &mut dyn Write) -> Result<(), Failure> {
    run_at(args, out, &filename_stamp())
}

/// [`run`] with the backup-name stamp fixed by the caller: one stamp per
/// run, so the global config and every roster share one backup generation
/// and a test can predict each backup path exactly.
fn run_at(args: &ArgMatches, out: &mut dyn Write, stamp: &str) -> Result<(), Failure> {
    let dry_run = args.get_flag("dry-run");
    let backup = args.get_flag("backup");
    let path = resolve_path(args)?;
    // A run that may write holds `add`'s own `<config>.lock` sidecar across
    // initial read and plan, so a concurrent `add` can finish before this
    // snapshot. The commit reacquires all file locks in sorted order and
    // refuses a snapshot that became stale between those phases.
    let _lock = if backup && !dry_run {
        lock_config(&path)?
    } else {
        None
    };

    let (original, source) = read_source(&path).map_err(to_failure)?;
    let mut doc = original
        .parse()
        .map_err(|e| to_failure(ConfigError::at(&path, format!("malformed TOML: {e}"))))?;
    let report = migrate_role_keys(&mut doc);
    report
        .ensure_no_conflicts(&path)
        .map_err(|error| Failure::Operation(error.to_string()))?;

    // Every project roster.toml this config names gets migrated
    // alongside it (finding 7) — parsed from the original bytes, which
    // works whether or not the global config itself needed a rewrite,
    // since a `[projects.<name>].path` value never changes shape across
    // the role-key rename.
    let rosters =
        load_roster_migrations(discover_project_roster_paths(&original), dry_run || backup)?;

    if report.is_empty() && rosters.iter().all(|r| r.report.is_empty()) {
        let _ = writeln!(out, "{}: already on current role keys.", path.display());
        return Ok(());
    }

    if !backup && !dry_run {
        return Err(Failure::Operation(
            "config migrate requires --backup to write changes; use --dry-run to preview".into(),
        ));
    }

    let migrated = if report.is_empty() {
        String::new()
    } else {
        render_migrated(&path, &original, &doc).map_err(to_failure)?
    };

    if dry_run {
        if !report.is_empty() {
            let old: Vec<&str> = original.lines().collect();
            let new: Vec<&str> = migrated.lines().collect();
            let ops = diff_lines(&old, &new);
            let _ = write!(out, "{}", render_diff(&path, &ops));
        }
        for roster in &rosters {
            if roster.report.is_empty() {
                continue;
            }
            let old: Vec<&str> = roster.original.lines().collect();
            let new: Vec<&str> = roster.migrated.lines().collect();
            let ops = diff_lines(&old, &new);
            let _ = write!(out, "{}", render_diff(&roster.path, &ops));
        }
        return Ok(());
    }

    // Plan every file before writing any (card `20261221-b-888ed4`):
    // `write_rewrites` checks every backup path and resolves every live
    // path first, then writes, and restores what it already wrote if a
    // later write fails — so a collision on the last roster's backup can
    // no longer leave the global config migrated and the rosters not.
    let mut rewrites = Vec::new();
    let mut summaries = Vec::new();
    let planned = std::iter::once((&path, &source, &original, migrated, &report, "config")).chain(
        rosters.iter().map(|r| {
            (
                &r.path,
                &r.source,
                &r.original,
                r.migrated.clone(),
                &r.report,
                "roster",
            )
        }),
    );
    for (file, file_source, original, migrated, report, noun) in planned {
        if report.is_empty() {
            continue;
        }
        let backup_path = timestamped_backup_path(file, stamp);
        summaries.push(format!(
            "{}: migrated {} key(s) ({}); backup at {}.",
            file.display(),
            report.renames.len(),
            summarize(report),
            backup_path.display()
        ));
        rewrites.push(Rewrite {
            path: file.clone(),
            source: file_source.clone(),
            backup_path,
            original: original.clone(),
            migrated,
            noun,
        });
    }
    // Release the planning lock before acquiring all target locks in sorted
    // order. The transaction verifies the captured identity and bytes again.
    drop(_lock);
    write_migrations(&rewrites)?;

    for summary in summaries {
        let _ = writeln!(out, "{summary}");
    }
    Ok(())
}

fn write_migrations(rewrites: &[Rewrite]) -> Result<(), Failure> {
    write_rewrites_validated(rewrites, |rewrite| {
        validate_role_key_rewrite(&rewrite.migrated, &rewrite.path)
    })
    .map_err(to_failure)
}

/// Entry point registered for the `config` subcommand: dispatches to
/// [`run`] against real stdout. `config` has only the one nested verb
/// today, so the `unreachable!()` below is clap's schema guarantee, not a
/// runtime possibility.
pub fn run_default(args: &ArgMatches) -> Result<(), Failure> {
    match args.subcommand() {
        Some(("migrate", nested)) => run(nested, &mut std::io::stdout()),
        _ => unreachable!("clap requires a subcommand under `config`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_config::roster::load_roster_str;
    use std::fs;

    struct TempDir(tempfile::TempDir);

    impl TempDir {
        fn new(_tag: &str) -> Self {
            Self(mv_core::test_support::private_tempdir())
        }

        fn path(&self) -> &Path {
            self.0.path()
        }
    }

    fn matches(argv: &[&str]) -> clap::ArgMatches {
        let m = crate::args::command()
            .try_get_matches_from(std::iter::once("multiverse").chain(argv.iter().copied()))
            .unwrap();
        m.subcommand_matches("config")
            .unwrap()
            .subcommand_matches("migrate")
            .unwrap()
            .clone()
    }

    fn write_config(dir: &Path, contents: &str) -> PathBuf {
        let path = dir.join("config.toml");
        fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn an_already_current_config_is_a_no_op_under_every_flag_combination() {
        let dir = TempDir::new("noop");
        let path = write_config(dir.path(), "[roles.builder]\nwrite_scope = \"declared\"\n");
        for argv_flags in [vec![], vec!["--dry-run"], vec!["--backup"]] {
            let mut argv = vec!["config", "migrate", "--config", path.to_str().unwrap()];
            argv.extend(argv_flags);
            let args = matches(&argv);
            let mut out = Vec::new();
            run(&args, &mut out).unwrap();
            assert!(String::from_utf8(out)
                .unwrap()
                .contains("already on current role keys"));
        }
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[roles.builder]\nwrite_scope = \"declared\"\n"
        );
    }

    #[test]
    fn dry_run_prints_a_diff_and_writes_nothing() {
        let dir = TempDir::new("dry-run");
        let original = "# fixer tuning\n[roles.fixer]\nwrite_scope = \"declared\"\n";
        let path = write_config(dir.path(), original);

        let args = matches(&[
            "config",
            "migrate",
            "--config",
            path.to_str().unwrap(),
            "--dry-run",
        ]);
        let mut out = Vec::new();
        run(&args, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();

        assert!(printed.contains("- [roles.fixer]"));
        assert!(printed.contains("+ [roles.builder]"));
        assert!(printed.contains("# fixer tuning"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert!(
            fs::read_dir(dir.path()).unwrap().count() == 1,
            "no backup should exist"
        );
    }

    #[test]
    fn writing_without_backup_refuses_and_names_both_flags() {
        let dir = TempDir::new("no-backup");
        let original = "[roles.fixer]\nwrite_scope = \"declared\"\n";
        let path = write_config(dir.path(), original);

        let args = matches(&["config", "migrate", "--config", path.to_str().unwrap()]);
        let mut out = Vec::new();
        let error = run(&args, &mut out).unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(error.to_string().contains("--backup"));
        assert!(error.to_string().contains("--dry-run"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn backup_migrates_atomically_and_keeps_a_timestamped_copy() {
        let dir = TempDir::new("backup");
        let original = "# header comment\n[roles.fixer]\nwrite_scope = \"declared\"\n";
        let path = write_config(dir.path(), original);

        let args = matches(&[
            "config",
            "migrate",
            "--config",
            path.to_str().unwrap(),
            "--backup",
        ]);
        let mut out = Vec::new();
        run(&args, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("migrated 1 key(s)"));
        assert!(printed.contains("roles.fixer -> roles.builder"));

        let migrated = fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("[roles.builder]"));
        assert!(migrated.contains("# header comment"));

        let backups: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "config.toml" && name != "config.toml.lock")
            .collect();
        assert_eq!(backups.len(), 1, "exactly one backup: {backups:?}");
        assert!(backups[0].starts_with("config.toml.bak-"));
        assert_eq!(
            fs::read_to_string(dir.path().join(&backups[0])).unwrap(),
            original
        );
    }

    #[test]
    #[cfg(unix)]
    fn backup_preserves_existing_config_directory_mode() {
        use std::os::unix::fs::PermissionsExt;

        let _herdr = crate::commands::worktrees::herdr_env::HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let parent = dir.path().join("config");
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        let parent = fs::canonicalize(parent).unwrap();
        let original = "# kept\n[roles.fixer]\nwrite_scope = \"declared\"\n";
        let path = fs::canonicalize(write_config(&parent, original)).unwrap();

        run_at(&backup_args(&path), &mut Vec::new(), "20261222T120000Z").unwrap();

        assert_eq!(
            fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(parent.join("config.toml.lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "# kept\n[roles.builder]\nwrite_scope = \"declared\"\n"
        );
        assert_eq!(
            fs::read_to_string(parent.join("config.toml.bak-20261222T120000Z")).unwrap(),
            original
        );
    }

    /// Call the library migrator directly so no CLI-held reentrant lock
    /// can mask the per-target sidecar's directory handling.
    #[test]
    #[cfg(unix)]
    fn migrate_file_preserves_symlink_target_directory_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let _herdr = crate::commands::worktrees::herdr_env::HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let real_dir = dir.path().join("dotfiles");
        let config_dir = dir.path().join("config");
        fs::create_dir(&real_dir).unwrap();
        fs::create_dir(&config_dir).unwrap();
        fs::set_permissions(&real_dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o750)).unwrap();
        let real_dir = fs::canonicalize(real_dir).unwrap();
        let config_dir = fs::canonicalize(config_dir).unwrap();
        let original = "# kept\n[roles.fixer]\nwrite_scope = \"declared\"\n";
        let target = fs::canonicalize(write_config(&real_dir, original)).unwrap();
        let link = config_dir.join("config.toml");
        symlink(&target, &link).unwrap();

        mv_config::migrate::migrate_file(&link).unwrap();

        assert_eq!(
            fs::metadata(&real_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "# kept\n[roles.builder]\nwrite_scope = \"declared\"\n"
        );
        assert_eq!(
            fs::read_to_string(config_dir.join("config.toml.pre-rename")).unwrap(),
            original
        );
        assert_eq!(
            fs::metadata(real_dir.join("config.toml.lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(!config_dir.join("config.toml.lock").exists());
    }

    #[test]
    #[cfg(unix)]
    fn backup_is_written_at_mode_0600_regardless_of_umask() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("backup-mode");
        let original = "[roles.fixer]\nwrite_scope = \"declared\"\n";
        let path = write_config(dir.path(), original);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        let args = matches(&[
            "config",
            "migrate",
            "--config",
            path.to_str().unwrap(),
            "--backup",
        ]);
        let mut out = Vec::new();
        run(&args, &mut out).unwrap();

        let backups: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p != &path && p != &dir.path().join("config.toml.lock"))
            .collect();
        assert_eq!(backups.len(), 1, "exactly one backup: {backups:?}");
        let mode = fs::metadata(&backups[0]).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "backup must not be more permissive than the live file it copies"
        );
    }

    #[test]
    fn running_twice_with_backup_is_idempotent_and_leaves_one_backup() {
        let dir = TempDir::new("idempotent");
        let path = write_config(dir.path(), "[roles.fixer]\nwrite_scope = \"declared\"\n");
        let argv = [
            "config",
            "migrate",
            "--config",
            path.to_str().unwrap(),
            "--backup",
        ];

        let args = matches(&argv);
        run(&args, &mut Vec::new()).unwrap();
        let migrated_once = fs::read_to_string(&path).unwrap();

        let args = matches(&argv);
        let mut out = Vec::new();
        run(&args, &mut out).unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("already on current role keys"));
        assert_eq!(fs::read_to_string(&path).unwrap(), migrated_once);

        let backups = fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                let name = e.as_ref().unwrap().file_name();
                name != "config.toml" && name != "config.toml.lock"
            })
            .count();
        assert_eq!(backups, 1, "second run must not write another backup");
    }

    #[test]
    fn a_missing_config_file_is_a_config_error_not_a_panic() {
        let dir = TempDir::new("missing");
        let args = matches(&[
            "config",
            "migrate",
            "--config",
            dir.path().join("does-not-exist.toml").to_str().unwrap(),
            "--dry-run",
        ]);
        let error = run(&args, &mut Vec::new()).unwrap_err();
        assert_eq!(error.code(), 3);
    }

    /// `config.example.toml`, rewritten to the role keys it would have
    /// used before the rename — the realistic cutover scenario this
    /// command exists for.
    #[test]
    fn migrates_a_config_example_toml_shaped_file_with_old_keys() {
        let example = include_str!("../../../../config.example.toml")
            .replace("[roles.scout]", "[roles.explorer]")
            .replace("[roles.scout.models]", "[roles.explorer.models]")
            .replace(
                "scout = [\"claude-personal\"]",
                "explorer = [\"claude-personal\"]",
            );
        assert!(
            example.contains("[roles.explorer]"),
            "fixture setup sanity check"
        );

        let dir = TempDir::new("example");
        let path = write_config(dir.path(), &example);
        let args = matches(&[
            "config",
            "migrate",
            "--config",
            path.to_str().unwrap(),
            "--backup",
        ]);
        let mut out = Vec::new();
        run(&args, &mut out).unwrap();

        let migrated = fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("[roles.scout]"));
        assert!(!migrated.contains("[roles.explorer]"));
        assert!(migrated.contains("scout = [\"claude-personal\"]"));
        assert!(migrated.contains("# Herdr Multiverse — example configuration"));
        assert!(migrated.contains("Never export ANTHROPIC_API_KEY"));
    }

    /// A synthetic, heavily commented config naming every retired role
    /// key at once, in both a `[roles.*]` table and a chains table —
    /// the "large commented config fixture" this task's brief calls for.
    #[test]
    fn preserves_every_comment_across_a_large_multi_role_fixture() {
        let fixture = r#"# fleet-wide tuning
max_concurrent = 3

# --- roles -----------------------------------------------------------
# orchestrator seeds every project; kept first on purpose
[roles.orchestrator]
write_scope = "none"

# explorer compresses context; cheapest tier
[roles.explorer]
write_scope = "none"
effort = "low"

# fixer is the first writer
[roles.fixer]
models = { claude = "test-model" }
write_scope = "declared"
# nested: codex writers also get build-cache access
effort = "medium"

# reviewer excludes the author's vendor
[roles.reviewer]
models = { codex = "test-model", grok = "test-model" }
write_scope = "none"

# oracle takes the hardest questions
[roles.oracle]
on_exhausted = "queue"

# council is a candidate pool, not a chain
[roles.council]
write_scope = "none"

# librarian archives history
[roles.librarian]
write_scope = "none"

# designer owns prompts/skills/templates
[roles.designer]
write_scope = "declared"

# observer watches screenshots; must be multimodal
[roles.observer]
write_scope = "none"

[accounts.claude-work]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: Claude config>>"

[accounts.codex-work]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "<<PLACEHOLDER: Codex config>>"

[accounts.grok]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "<<PLACEHOLDER: Grok config>>"

# --- chains ------------------------------------------------------------
[projects.example]
path = "<<PLACEHOLDER: project root>>"
[projects.example.chains]
# scout's only seat for now
fixer = ["claude-work"]
# critic's cross-vendor pair
reviewer = ["codex-work", "grok"]
"#;
        let dir = TempDir::new("large");
        let path = write_config(dir.path(), fixture);
        let args = matches(&[
            "config",
            "migrate",
            "--config",
            path.to_str().unwrap(),
            "--backup",
        ]);
        run(&args, &mut Vec::new()).unwrap();

        let migrated = fs::read_to_string(&path).unwrap();
        for comment in [
            "# fleet-wide tuning",
            "# orchestrator seeds every project; kept first on purpose",
            "# explorer compresses context; cheapest tier",
            "# fixer is the first writer",
            "# nested: codex writers also get build-cache access",
            "# reviewer excludes the author's vendor",
            "# oracle takes the hardest questions",
            "# council is a candidate pool, not a chain",
            "# librarian archives history",
            "# designer owns prompts/skills/templates",
            "# observer watches screenshots; must be multimodal",
            "# scout's only seat for now",
            "# critic's cross-vendor pair",
        ] {
            assert!(migrated.contains(comment), "lost comment: {comment:?}");
        }
        for new_key in [
            "[roles.nexus]",
            "[roles.scout]",
            "[roles.builder]",
            "[roles.critic]",
            "[roles.seer]",
            "[roles.council]",
            "[roles.archivist]",
            "[roles.artisan]",
            "[roles.watcher]",
        ] {
            assert!(
                migrated.contains(new_key),
                "missing renamed table: {new_key}"
            );
        }
        assert!(migrated.contains("builder = [\"claude-work\"]"));
        assert!(migrated.contains("critic = [\"codex-work\", \"grok\"]"));

        // A second, already-migrated run is a true no-op.
        let args = matches(&[
            "config",
            "migrate",
            "--config",
            path.to_str().unwrap(),
            "--backup",
        ]);
        let mut out = Vec::new();
        run(&args, &mut out).unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("already on current role keys"));
    }

    const STALE_ROLE_AND_SEAT: &str = "[accounts.claude-work]\n\
kind = \"claude\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
config_dir = \"<<PLACEHOLDER: Claude config>>\"\n\n\
[roles.fixer]\nwrite_scope = \"declared\"\nmodels = { claude = \"test-model\" }\n";

    /// Finding 7: a project's `.multiverse/roster.toml` is migrated
    /// alongside the global config, with its own backup, not left
    /// behind on the retired role keys.
    #[test]
    fn backup_also_migrates_a_projects_roster_toml() {
        let dir = TempDir::new("roster");
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let roster_path = project_root.join(".multiverse").join("roster.toml");
        fs::write(
            &roster_path,
            "# roster\n[chains]\nfixer = [\"claude-work\"]\n",
        )
        .unwrap();

        let config = format!(
            "{STALE_ROLE_AND_SEAT}\n[projects.example]\npath = '{path}'\n",
            path = project_root.display()
        );
        let path = write_config(dir.path(), &config);

        let args = matches(&[
            "config",
            "migrate",
            "--config",
            path.to_str().unwrap(),
            "--backup",
        ]);
        let mut out = Vec::new();
        run(&args, &mut out).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(printed.contains("migrated 1 key(s)"));
        assert!(printed.contains(roster_path.to_str().unwrap()));

        let migrated_config = fs::read_to_string(&path).unwrap();
        assert!(migrated_config.contains("[roles.builder]"));

        let migrated_roster = fs::read_to_string(&roster_path).unwrap();
        assert!(migrated_roster.contains("builder = [\"claude-work\"]"));
        assert!(migrated_roster.contains("# roster"));
        crate::commands::load_config_str(&migrated_config, &path).unwrap();
        load_roster_str(&migrated_roster, &roster_path).unwrap();

        let roster_backups: Vec<_> = fs::read_dir(roster_path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name != "roster.toml" && name != "roster.toml.lock")
            .collect();
        assert_eq!(
            roster_backups.len(),
            1,
            "exactly one roster backup: {roster_backups:?}"
        );
        assert!(roster_backups[0].starts_with("roster.toml.bak-"));
    }

    /// A config whose own role keys are already current still migrates
    /// a roster that is not — the no-op check must not short-circuit
    /// before rosters are even looked at.
    #[test]
    fn a_current_config_with_a_stale_roster_still_migrates_the_roster() {
        let dir = TempDir::new("roster-only");
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        let roster_path = project_root.join(".multiverse").join("roster.toml");
        fs::write(&roster_path, "[chains]\nfixer = [\"claude-work\"]\n").unwrap();

        let config = format!(
            "[roles.builder]\nwrite_scope = \"declared\"\n\n[projects.example]\npath = '{path}'\n",
            path = project_root.display()
        );
        let path = write_config(dir.path(), &config);

        let args = matches(&[
            "config",
            "migrate",
            "--config",
            path.to_str().unwrap(),
            "--backup",
        ]);
        let mut out = Vec::new();
        run(&args, &mut out).unwrap();
        assert!(!String::from_utf8(out)
            .unwrap()
            .contains("already on current role keys"));

        let migrated_roster = fs::read_to_string(&roster_path).unwrap();
        assert!(migrated_roster.contains("builder = [\"claude-work\"]"));
        // The global config had nothing to rename, so it keeps no backup.
        let config_backups = fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                let name = e.as_ref().unwrap().file_name();
                name != "config.toml" && name != "config.toml.lock" && name != "example-project"
            })
            .count();
        assert_eq!(config_backups, 0);
    }

    /// Every entry in `dir`, by file name, for "nothing new appeared"
    /// assertions.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// `path`'s inode on Unix (an atomic replace always changes it), so a
    /// test can tell "never written" from "written, then restored".
    #[cfg(unix)]
    fn inode(path: &Path) -> u64 {
        std::os::unix::fs::MetadataExt::ino(&fs::metadata(path).unwrap())
    }

    #[cfg(not(unix))]
    fn inode(_path: &Path) -> u64 {
        0
    }

    /// A config plus two stale project rosters, in a fixed order.
    struct TwoRosters {
        config: PathBuf,
        config_bytes: String,
        first: PathBuf,
        first_bytes: String,
        second: PathBuf,
        second_bytes: String,
    }

    fn config_with_two_stale_rosters(dir: &Path) -> TwoRosters {
        let mut rosters = Vec::new();
        for name in ["alpha", "beta"] {
            let root = dir.join(name);
            fs::create_dir_all(root.join(".multiverse")).unwrap();
            let roster = root.join(".multiverse").join("roster.toml");
            let bytes = format!("# {name} roster\n[chains]\nfixer = [\"claude-work\"]\n");
            fs::write(&roster, &bytes).unwrap();
            rosters.push((root, roster, bytes));
        }
        let config_bytes = format!(
            "# fleet\n{STALE_ROLE_AND_SEAT}\n\
             [projects.alpha]\npath = '{}'\n\n[projects.beta]\npath = '{}'\n",
            rosters[0].0.display(),
            rosters[1].0.display(),
        );
        let config = write_config(dir, &config_bytes);
        let (_, second, second_bytes) = rosters.pop().unwrap();
        let (_, first, first_bytes) = rosters.pop().unwrap();
        TwoRosters {
            config,
            config_bytes,
            first,
            first_bytes,
            second,
            second_bytes,
        }
    }

    /// Card `20261221-b-888ed4`: a backup collision on the *second* roster
    /// used to surface only after the global config and the first roster
    /// had already been rewritten, leaving a half-migrated fleet. Every
    /// backup path is now checked before the first write, so the refusal
    /// leaves every file byte-identical — never even replaced — and
    /// creates no backup. Revert check: move the collision check back into
    /// the write loop and the config assertion below fails; drop only
    /// `write_rewrites`'s up-front check and the inode assertion fails.
    #[test]
    fn a_later_roster_backup_collision_leaves_every_file_untouched() {
        const STAMP: &str = "20261221T120000Z";
        let dir = TempDir::new("collision");
        let fx = config_with_two_stale_rosters(dir.path());
        let stale_backup = fx.second.with_file_name(format!("roster.toml.bak-{STAMP}"));
        fs::write(&stale_backup, "an earlier generation").unwrap();
        let config_dir_before = names_in(dir.path());
        let first_dir_before = names_in(fx.first.parent().unwrap());
        let inodes_before = [inode(&fx.config), inode(&fx.first)];

        let args = matches(&[
            "config",
            "migrate",
            "--config",
            fx.config.to_str().unwrap(),
            "--backup",
        ]);
        let mut out = Vec::new();
        let error = run_at(&args, &mut out, STAMP).unwrap_err();

        assert_eq!(error.code(), 3, "{error}");
        assert!(error.to_string().contains("already exists"), "{error}");
        assert!(
            error.to_string().contains(stale_backup.to_str().unwrap()),
            "{error}"
        );
        assert!(!error.to_string().contains("restored"), "{error}");
        assert!(out.is_empty(), "no success summary may print");
        assert_eq!(
            [inode(&fx.config), inode(&fx.first)],
            inodes_before,
            "refused before any write, not written and rolled back"
        );
        assert_eq!(fs::read_to_string(&fx.config).unwrap(), fx.config_bytes);
        assert_eq!(fs::read_to_string(&fx.first).unwrap(), fx.first_bytes);
        assert_eq!(fs::read_to_string(&fx.second).unwrap(), fx.second_bytes);
        assert_eq!(
            fs::read_to_string(&stale_backup).unwrap(),
            "an earlier generation"
        );
        let lock = "config.toml.lock".to_string();
        let config_dir_after: Vec<String> = names_in(dir.path())
            .into_iter()
            .filter(|n| *n != lock)
            .collect();
        assert_eq!(config_dir_after, config_dir_before, "no config backup");
        assert_eq!(
            names_in(fx.first.parent().unwrap())
                .into_iter()
                .filter(|n| n != "roster.toml.lock")
                .collect::<Vec<_>>(),
            first_dir_before,
            "no first-roster backup"
        );
    }

    fn backup_args(config: &Path) -> clap::ArgMatches {
        matches(&[
            "config",
            "migrate",
            "--config",
            config.to_str().unwrap(),
            "--backup",
        ])
    }

    /// A malformed later roster refuses before the global config or the
    /// earlier roster is written.
    #[test]
    fn a_later_malformed_roster_leaves_every_file_untouched() {
        let dir = TempDir::new("malformed-roster");
        let fx = config_with_two_stale_rosters(dir.path());
        fs::write(&fx.second, "[chains\nfixer = [\"claude-work\"]\n").unwrap();

        let error = run(&backup_args(&fx.config), &mut Vec::new()).unwrap_err();

        assert_eq!(error.code(), 3, "{error}");
        assert!(error.to_string().contains("malformed TOML"), "{error}");
        assert_eq!(fs::read_to_string(&fx.config).unwrap(), fx.config_bytes);
        assert_eq!(fs::read_to_string(&fx.first).unwrap(), fx.first_bytes);
        assert_eq!(names_in(fx.first.parent().unwrap()), ["roster.toml"]);
    }

    /// The combined fixture every config write surface pins (header,
    /// inline and trailing comments, blank-line runs, quoted keys, inline
    /// tables, an array of tables), in CRLF form, through the real CLI:
    /// the output is the input with exactly the retired role names
    /// changed and every `\r\n` kept.
    #[test]
    fn backup_changes_only_retired_role_bytes_and_keeps_crlf() {
        let fixture = "# Fleet config — hand-kept header\n\n\n\
max_concurrent = 3 # inline comment\n\
\"quoted top\" = { note = \"fixer stays in an inline table\" }\n\n\
[accounts.\"claude work\"] # quoted account key\n\
kind = \"claude\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
config_dir = \"<<PLACEHOLDER: Claude config>>\"\n\
roles_allowed = [ \"librarian\",   \"builder\" ] # odd spacing\n\n\
[[hooks]] # array of tables\nname = \"first\"\n\n[[hooks]]\nname = \"second\"\n\n\
# retired key, quoted\n[roles.\"observer\"] # header comment\nwrite_scope = \"none\"\n\n\
[projects.\"my project\"]\npath = \"<<PLACEHOLDER: project root>>\"\n\
[projects.\"my project\".chains]\ndesigner = [\"claude work\"]   # entry comment\n\
# final trailing comment\n";
        let expected = fixture
            .replace("\"librarian\"", "\"archivist\"")
            .replace("[roles.\"observer\"]", "[roles.watcher]")
            .replace("designer = ", "artisan = ");
        let dir = TempDir::new("crlf");
        let path = write_config(dir.path(), &fixture.replace('\n', "\r\n"));

        let mut out = Vec::new();
        run_at(&backup_args(&path), &mut out, "20261221T120000Z").unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            expected.replace('\n', "\r\n")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("config.toml.bak-20261221T120000Z")).unwrap(),
            fixture.replace('\n', "\r\n")
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("migrated 3 key(s)"));
    }

    /// A roster mixing CRLF and LF is refused explicitly — in a dry run
    /// as well as a writing one — and nothing is written.
    #[test]
    fn a_roster_with_mixed_line_endings_is_refused_before_any_write() {
        let dir = TempDir::new("mixed");
        let fx = config_with_two_stale_rosters(dir.path());
        let mixed = "# roster\r\n[chains]\nfixer = [\"claude-work\"]\r\n";
        fs::write(&fx.second, mixed).unwrap();

        for flag in ["--dry-run", "--backup"] {
            let args = matches(&[
                "config",
                "migrate",
                "--config",
                fx.config.to_str().unwrap(),
                flag,
            ]);
            let error = run(&args, &mut Vec::new()).unwrap_err();
            assert_eq!(error.code(), 3, "{flag}: {error}");
            assert!(error.to_string().contains("mixes CRLF and LF"), "{error}");
        }
        assert_eq!(fs::read_to_string(&fx.config).unwrap(), fx.config_bytes);
        assert_eq!(fs::read_to_string(&fx.first).unwrap(), fx.first_bytes);
        assert_eq!(fs::read_to_string(&fx.second).unwrap(), mixed);
    }

    #[test]
    fn a_non_utf8_config_is_refused_and_left_byte_identical() {
        let dir = TempDir::new("non-utf8");
        let path = dir.path().join("config.toml");
        let mut bytes = b"[roles.fixer]\nwrite_scope = \"declared\"\n# caf".to_vec();
        bytes.extend([0xE9, b'\n']);
        fs::write(&path, &bytes).unwrap();

        let error = run(&backup_args(&path), &mut Vec::new()).unwrap_err();

        assert_eq!(error.code(), 3, "{error}");
        assert!(error.to_string().contains("could not read"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let names: Vec<String> = names_in(dir.path())
            .into_iter()
            .filter(|n| n != "config.toml.lock")
            .collect();
        assert_eq!(names, ["config.toml"]);
    }

    /// A symlinked live config stays a symlink: its target receives the
    /// migrated bytes, and the backup sits next to the link the operator
    /// named. Revert check: hand `write_atomic` the link path rather than
    /// its resolved target and the link becomes a regular file.
    #[test]
    #[cfg(unix)]
    fn backup_keeps_a_symlinked_config_a_symlink() {
        let dir = TempDir::new("symlink");
        let real_dir = dir.path().join("dotfiles");
        fs::create_dir(&real_dir).unwrap();
        let target = real_dir.join("config.toml");
        let original = "# kept\n[roles.fixer]\nwrite_scope = \"declared\"\n";
        fs::write(&target, original).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        run_at(&backup_args(&link), &mut Vec::new(), "20261221T120000Z").unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "# kept\n[roles.builder]\nwrite_scope = \"declared\"\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("config.toml.bak-20261221T120000Z")).unwrap(),
            original
        );
        assert_eq!(names_in(&real_dir), ["config.toml", "config.toml.lock"]);
    }

    /// Card `20261206-b-c52281` (a): a writing `migrate` takes `add`'s own
    /// `config.toml.lock` sidecar for its whole read-modify-write. With the
    /// lock held by a stand-in `add` that appends a project block, migrate
    /// must not run until it is released, and then must rewrite the file
    /// *with* the appended block rather than over it. Revert check: drop
    /// the `lock_config` call and migrate returns while the lock is held.
    // Unix only: the wait counts open descriptors.
    #[cfg(unix)]
    #[test]
    fn a_writing_migrate_waits_for_the_config_lock_and_keeps_a_concurrent_add() {
        use std::sync::mpsc;

        let dir = TempDir::new("lock");
        let path = write_config(dir.path(), "[roles.fixer]\nwrite_scope = \"declared\"\n");
        let lock =
            mv_core::lock::acquire_default(&dir.path().join("config.toml.lock"), "test").unwrap();

        let config = path.to_str().unwrap().to_owned();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let args = matches(&["config", "migrate", "--config", &config, "--backup"]);
            tx.send(run(&args, &mut Vec::new()).map_err(|e| e.code()))
                .unwrap();
        });
        // Card `20261212-b-dd1ba7`: a positive signal that migrate opened
        // the sidecar inside `acquire` (a migrate that skipped the lock
        // never does, and this wait fails), then a short window for it to
        // poll the flock.
        mv_state::worktrees::test_support::wait_for_open_descriptors(
            &dir.path().join("config.toml.lock"),
            2,
        );
        let premature = rx.recv_timeout(std::time::Duration::from_millis(150));

        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(
            &mut file,
            format!(
                "\n[projects.added]\npath = {:?}\n",
                dir.path().join("added").to_str().unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
        drop(file);
        drop(lock);

        let result = premature.as_ref().ok().cloned().unwrap_or_else(|| {
            rx.recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
                .unwrap()
        });
        worker.join().unwrap();
        assert!(premature.is_err(), "migrate must wait for the config lock");
        assert_eq!(result, Ok(()));
        let migrated = fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("[roles.builder]"), "{migrated}");
        assert!(
            migrated.contains("[projects.added]"),
            "the concurrent add was lost: {migrated}"
        );
    }
    #[test]
    fn missing_backup_precedes_mixed_endings_in_config_and_roster() {
        for roster_mixed in [false, true] {
            let dir = TempDir::new("mixed-confirmation");
            let project = dir.path().join("project/.multiverse");
            fs::create_dir_all(&project).unwrap();
            let path = dir.path().join("config.toml");
            let content = format!(
                "[roles.fixer]\n[projects.example]\npath = {:?}\n",
                project.parent().unwrap().to_str().unwrap()
            );
            let content = if roster_mixed {
                content
            } else {
                content.replacen('\n', "\r\n", 1)
            };
            fs::write(&path, &content).unwrap();
            let roster = project.join("roster.toml");
            let roster_content = if roster_mixed {
                "[chains]\r\nfixer = []\n"
            } else {
                "[chains]\nfixer = [\"claude-work\"]\n"
            };
            fs::write(&roster, roster_content).unwrap();
            let args = matches(&["config", "migrate", "--config", path.to_str().unwrap()]);
            let error = run(&args, &mut Vec::new()).unwrap_err();
            assert_eq!(error.code(), 1);
            assert!(error.to_string().contains("requires --backup"), "{error}");
            let args = matches(&[
                "config",
                "migrate",
                "--config",
                path.to_str().unwrap(),
                "--backup",
            ]);
            let error = run(&args, &mut Vec::new()).unwrap_err();
            assert_eq!(error.code(), 3);
            assert!(error.to_string().contains("mixes CRLF and LF"), "{error}");
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
            assert_eq!(fs::read_to_string(&roster).unwrap(), roster_content);
        }
    }

    #[test]
    fn conflicting_global_keys_refuse_with_exact_message_and_unchanged_files() {
        for (conflict, message) in [
            (
                "[roles.fixer]\n[roles.builder]\n",
                "both roles.fixer and roles.builder are set; remove roles.fixer and rerun (keep the value you want under roles.builder)",
            ),
            (
                "roles = { fixer = {}, builder = {} }\n",
                "both roles.fixer and roles.builder are set; remove roles.fixer and rerun (keep the value you want under roles.builder)",
            ),
            (
                "roles.fixer.write_scope = 'declared'\nroles.builder.write_scope = 'declared'\n",
                "both roles.fixer and roles.builder are set; remove roles.fixer and rerun (keep the value you want under roles.builder)",
            ),
            (
                "[projects.alpha.chains]\nfixer = ['a']\nbuilder = ['b']\n",
                "both projects.alpha.chains.fixer and projects.alpha.chains.builder are set; remove projects.alpha.chains.fixer and rerun (keep the value you want under projects.alpha.chains.builder)",
            ),
            (
                "[accounts.local]\nroles_allowed = ['fixer', 'builder']\n",
                "accounts.local.roles_allowed lists both \"fixer\" and \"builder\"; remove \"fixer\" and rerun",
            ),
            (
                "accounts.local.roles_allowed = ['fixer', 'builder']\n",
                "accounts.local.roles_allowed lists both \"fixer\" and \"builder\"; remove \"fixer\" and rerun",
            ),
            (
                "accounts = { local = { roles_allowed = ['fixer', 'builder'] } }\n",
                "accounts.local.roles_allowed lists both \"fixer\" and \"builder\"; remove \"fixer\" and rerun",
            ),
        ] {
            for flag in [None, Some("--dry-run"), Some("--backup")] {
                let dir = mv_core::test_support::private_tempdir();
                let path = write_config(dir.path(), conflict);
                let mut argv = vec!["config", "migrate", "--config", path.to_str().unwrap()];
                argv.extend(flag);
                let mut out = Vec::new();
                let before = inode(&path);

                let error = run(&matches(&argv), &mut out).unwrap_err();

                assert_eq!(error.code(), 1, "{error}");
                assert_eq!(error.to_string(), format!("{}: {message}", path.display()));
                assert!(out.is_empty());
                assert_eq!(fs::read_to_string(&path).unwrap(), conflict);
                assert_eq!(inode(&path), before);
                assert_eq!(
                    names_in(dir.path())
                        .into_iter()
                        .filter(|n| n != "config.toml.lock")
                        .collect::<Vec<_>>(),
                    ["config.toml"]
                );
            }
        }
    }

    #[test]
    fn a_later_roster_conflict_refuses_before_any_file_is_rewritten() {
        for flag in [None, Some("--dry-run"), Some("--backup")] {
            let dir = mv_core::test_support::private_tempdir();
            let fx = config_with_two_stale_rosters(dir.path());
            let conflict = "# kept\n[chains]\nfixer = ['a']\nbuilder = ['b']\n";
            fs::write(&fx.second, conflict).unwrap();
            let before = [inode(&fx.config), inode(&fx.first), inode(&fx.second)];
            let mut argv = vec!["config", "migrate", "--config", fx.config.to_str().unwrap()];
            argv.extend(flag);
            let mut out = Vec::new();

            let error = run(&matches(&argv), &mut out).unwrap_err();

            assert_eq!(error.code(), 1);
            assert_eq!(error.to_string(), format!(
                "{}: both chains.fixer and chains.builder are set; remove chains.fixer and rerun (keep the value you want under chains.builder)",
                fx.second.display()
            ));
            assert!(out.is_empty());
            assert_eq!(
                [inode(&fx.config), inode(&fx.first), inode(&fx.second)],
                before
            );
            assert_eq!(fs::read_to_string(&fx.config).unwrap(), fx.config_bytes);
            assert_eq!(fs::read_to_string(&fx.first).unwrap(), fx.first_bytes);
            assert_eq!(fs::read_to_string(&fx.second).unwrap(), conflict);
            assert_eq!(names_in(fx.first.parent().unwrap()), ["roster.toml"]);
            assert_eq!(names_in(fx.second.parent().unwrap()), ["roster.toml"]);
        }
    }

    fn rewrite_with_text(path: &Path, migrated: &str, noun: &'static str) -> Rewrite {
        let (original, source) = read_source(path).unwrap();
        Rewrite {
            path: path.to_path_buf(),
            source,
            backup_path: timestamped_backup_path(path, "20261222T120000Z"),
            original,
            migrated: migrated.to_string(),
            noun,
        }
    }

    #[test]
    fn an_invalid_config_rewrite_is_refused_before_publication() {
        let dir = mv_core::test_support::private_tempdir();
        let original = "[roles.fixer]\n";
        let path = write_config(dir.path(), original);
        let before = inode(&path);
        // Inject a faulty renderer's output at the transaction seam: it left
        // a retired key behind. Required settings are deliberately absent.
        let rewrite = rewrite_with_text(&path, "[roles.builder]\n[roles.explorer]\n", "config");
        let expected = validate_role_key_rewrite(&rewrite.migrated, &path).unwrap_err();

        let error = write_migrations(std::slice::from_ref(&rewrite)).unwrap_err();

        assert_eq!(error.code(), 3);
        assert_eq!(error.to_string(), format!("config error: {expected}"));
        assert_eq!(inode(&path), before);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(names_in(dir.path()), ["config.toml", "config.toml.lock"]);
    }

    #[test]
    fn an_invalid_later_roster_rewrite_restores_every_file() {
        let dir = mv_core::test_support::private_tempdir();
        let fx = config_with_two_stale_rosters(dir.path());
        let invalid = "[chains]\nbuilder = [\n";
        let rewrites = [
            rewrite_with_text(
                &fx.config,
                &fx.config_bytes.replace("fixer", "builder"),
                "config",
            ),
            rewrite_with_text(
                &fx.first,
                &fx.first_bytes.replace("fixer", "builder"),
                "roster",
            ),
            rewrite_with_text(&fx.second, invalid, "roster"),
        ];
        let before = inode(&fx.second);

        let error = write_migrations(&rewrites).unwrap_err();

        assert_eq!(error.code(), 3);
        assert!(error.to_string().contains("malformed TOML"), "{error}");
        assert!(
            error.to_string().contains(fx.second.to_str().unwrap()),
            "{error}"
        );
        assert_eq!(inode(&fx.second), before);
        assert_eq!(fs::read_to_string(&fx.config).unwrap(), fx.config_bytes);
        assert_eq!(fs::read_to_string(&fx.first).unwrap(), fx.first_bytes);
        assert_eq!(fs::read_to_string(&fx.second).unwrap(), fx.second_bytes);
        assert_eq!(
            names_in(fx.first.parent().unwrap()),
            ["roster.toml", "roster.toml.lock"]
        );
        assert_eq!(
            names_in(fx.second.parent().unwrap()),
            ["roster.toml", "roster.toml.lock"]
        );
        assert!(!timestamped_backup_path(&fx.config, "20261222T120000Z").exists());
    }

    #[test]
    fn global_pure_validation_failure_restores_rosters_migrated_before_validation() {
        let dir = mv_core::test_support::private_tempdir();
        let fx = config_with_two_stale_rosters(dir.path());
        let invalid = "[roles.fixer]\n";
        let rewrites = [
            rewrite_with_text(
                &fx.first,
                &fx.first_bytes.replace("fixer", "builder"),
                "roster",
            ),
            rewrite_with_text(
                &fx.second,
                &fx.second_bytes.replace("fixer", "builder"),
                "roster",
            ),
            rewrite_with_text(&fx.config, invalid, "config"),
        ];
        let before = inode(&fx.config);

        let error = write_migrations(&rewrites).unwrap_err();

        assert_eq!(error.code(), 3);
        assert!(error.to_string().contains("retired role key"), "{error}");
        assert!(
            error.to_string().contains(fx.config.to_str().unwrap()),
            "{error}"
        );
        assert_eq!(inode(&fx.config), before);
        assert_eq!(fs::read_to_string(&fx.config).unwrap(), fx.config_bytes);
        assert_eq!(fs::read_to_string(&fx.first).unwrap(), fx.first_bytes);
        assert_eq!(fs::read_to_string(&fx.second).unwrap(), fx.second_bytes);
        assert_eq!(
            names_in(fx.first.parent().unwrap()),
            ["roster.toml", "roster.toml.lock"]
        );
        assert_eq!(
            names_in(fx.second.parent().unwrap()),
            ["roster.toml", "roster.toml.lock"]
        );
        assert!(!timestamped_backup_path(&fx.config, "20261222T120000Z").exists());
    }
    #[test]
    fn migrate_file_refuses_conflicting_keys_without_a_backup_or_write() {
        let dir = mv_core::test_support::private_tempdir();
        let path = dir.path().join("config.toml");
        let original = "# kept\n[roles.fixer]\n[roles.builder]\n[roles.explorer]\n";
        fs::write(&path, original).unwrap();

        let error = mv_config::migrate::migrate_file(&path).unwrap_err();

        assert_eq!(error.to_string(), format!(
            "{}: both roles.fixer and roles.builder are set; remove roles.fixer and rerun (keep the value you want under roles.builder)",
            path.display()
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
