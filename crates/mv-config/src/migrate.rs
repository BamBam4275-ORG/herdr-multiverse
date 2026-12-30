//! One-shot migrator: rewrites retired role keys — and retired role
//! *names* that appear as values rather than keys, e.g. an account's
//! `roles_allowed` entry — to the current spelling in place via
//! `toml_edit`, keeping comments, and writes a `config.toml.pre-rename`
//! sibling before it does.
//!
//! Nothing invokes this automatically: `load::load_config` refuses an
//! old key outright (exit code 3), pointing the operator at
//! `multiverse config migrate --dry-run` and `--backup`
//! (`crates/mv-cli/src/commands/migrate.rs`) rather than migrating in
//! place on the caller's behalf. Run manually, `migrate_file` rewrites
//! an old key (`[roles.fixer]`, a chain's `fixer = […]`) to the
//! current spelling, keeps every comment, and leaves a `.pre-rename`
//! backup next to the original. After migration, [`crate::load::load_config`] enforces
//! "new input accepts only new keys" on its own — see
//! [`crate::roles`]'s `from_config_key` — so there is nothing left for
//! a loader to special-case once this has run once. That includes
//! `load::parse_account`'s own refusal of a retired name inside
//! `roles_allowed`, which is why this module also rewrites that array
//! rather than only table keys and chain entries.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Key, TableLike, Value};

use crate::error::ConfigError;
use crate::roles::Role;

/// One retired/current name pair and its location in the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleKeyRename {
    /// The table that held the key, e.g. `"roles"` or
    /// `"projects.example.chains"`.
    pub location: String,
    /// The retired key or role name, exactly as it was on disk.
    pub old_key: String,
    /// The current spelling corresponding to the retired key or name.
    pub new_key: String,
}

/// What [`migrate_role_keys`] did and any conflicts it found. Empty means
/// the document already used only current role keys. A no-op migration is
/// not an error, since re-running the migrator against an already-migrated file (or
/// one that never had the old keys) must be safe (`architecture.md`
/// calls this "one-shot", not "run exactly once ever").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Every rewrite this run made, in the order they were found.
    pub renames: Vec<RoleKeyRename>,
    /// Retired/current pairs both present, left untouched for the operator.
    pub conflicts: Vec<RoleKeyRename>,
}

impl MigrationReport {
    /// True when nothing needs rewriting or conflict resolution.
    pub fn is_empty(&self) -> bool {
        self.renames.is_empty() && self.conflicts.is_empty()
    }

    /// Refuse publication when both spellings are present, naming the
    /// file and the keys or array elements the operator must resolve.
    pub fn ensure_no_conflicts(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(conflict) = self.conflicts.first() {
            let message = if conflict.location.starts_with("accounts.")
                && conflict.location.ends_with(".roles_allowed")
            {
                format!(
                    "{} lists both {:?} and {:?}; remove {:?} and rerun",
                    conflict.location, conflict.old_key, conflict.new_key, conflict.old_key
                )
            } else {
                let old = format!("{}.{}", conflict.location, conflict.old_key);
                let new = format!("{}.{}", conflict.location, conflict.new_key);
                format!(
                    "both {old} and {new} are set; remove {old} and rerun (keep the value you want under {new})"
                )
            };
            return Err(ConfigError::at(path, message));
        }
        Ok(())
    }
}

/// Rewrites every retired role key this document contains — `[roles.
/// <old>]` table headers, and `<old> = […]` chain entries under either
/// a global `[projects.<name>.chains]` table or a project-local
/// `roster.toml`'s `[chains]` table — to the current key, in place.
/// Also rewrites every retired role *name* that appears as a plain
/// string value rather than a key: today that is only
/// `[accounts.<name>]`'s `roles_allowed` array (`load::ACCOUNT_KEYS`;
/// `review_policy` and `[projects.<name>]`'s other keys never take a
/// role name as a value, and a project's `roster.toml` only ever
/// carries `[chains]`, already covered above).
///
/// Preserves the key's own leading comment/whitespace (its
/// [`toml_edit::Key`] decor), its own position among its siblings, and
/// the table's own header-adjacent comment block — none of them move
/// just because one key in the table got renamed (finding 5: the
/// previous version appended every rename to the end of its table,
/// which silently reordered every sibling declared after it on every
/// run). Regular tables, inline tables and dotted keys are supported at
/// every schema level above. A key already spelled the current way is left alone, so
/// running this twice is a no-op the second time. Both spellings present
/// are reported as conflicts; callers must refuse publication until resolved.
pub fn migrate_role_keys(doc: &mut DocumentMut) -> MigrationReport {
    let mut report = MigrationReport::default();

    if let Some(roles) = doc.get_mut("roles") {
        rename_role_keys_in(roles, "roles", &mut report);
    }

    // `roster.toml`'s shape: `[chains]` at the document root.
    if let Some(chains) = doc.get_mut("chains") {
        rename_role_keys_in(chains, "chains", &mut report);
    }

    // The global config's shape: `[projects.<name>.chains]`.
    if let Some(projects) = doc.get_mut("projects").and_then(Item::as_table_like_mut) {
        let project_names: Vec<String> = projects.iter().map(|(k, _)| k.to_string()).collect();
        for name in project_names {
            let chains = projects
                .get_mut(&name)
                .and_then(Item::as_table_like_mut)
                .and_then(|project| project.get_mut("chains"));
            if let Some(chains) = chains {
                rename_role_keys_in(chains, &format!("projects.{name}.chains"), &mut report);
            }
        }
    }

    // `[accounts.<name>].roles_allowed` names roles as array VALUES,
    // not keys — the one place in the schema that does.
    if let Some(accounts) = doc.get_mut("accounts").and_then(Item::as_table_like_mut) {
        let account_names: Vec<String> = accounts.iter().map(|(k, _)| k.to_string()).collect();
        for name in account_names {
            if let Some(account) = accounts.get_mut(&name).and_then(Item::as_table_like_mut) {
                rename_roles_allowed_values_in(account, &name, &mut report);
            }
        }
    }

    report
}

fn rename_role_keys_in(item: &mut Item, location: &str, report: &mut MigrationReport) {
    let Some(table) = item.as_table_like_mut() else {
        return;
    };
    // A half-migrated pair is a conflict, never an implicit choice of
    // which value wins. Leave that pair untouched for the operator.
    let mut rename_for: BTreeMap<String, &'static str> = BTreeMap::new();
    for role in Role::ALL {
        let old = role.legacy_config_key();
        let new = role.config_key();
        if old == new || !table.contains_key(old) {
            continue;
        }
        if table.contains_key(new) {
            report.conflicts.push(RoleKeyRename {
                location: location.to_string(),
                old_key: old.to_string(),
                new_key: new.to_string(),
            });
            continue;
        }
        rename_for.insert(old.to_string(), new);
    }
    if rename_for.is_empty() {
        return;
    }

    // Snapshot every entry in its current order, then rebuild the table
    // from scratch in that same order, substituting the renamed key
    // (with the old key's own decor) where one applies. `Table::clear`
    // only empties the key-value map — the table's own header decor,
    // position, and implicit/dotted flags are separate fields and
    // survive untouched, as do an inline table's decor and dotted flag.
    let order: Vec<String> = table.iter().map(|(k, _)| k.to_string()).collect();
    let entries: Vec<(Key, Item)> = order
        .iter()
        .map(|k| {
            let (key, item) = table
                .get_key_value(k)
                .expect("key was just listed by this table's own iter()");
            (key.clone(), item.clone())
        })
        .collect();

    table.clear();
    for (old_key, value) in entries {
        let key = match rename_for.get(old_key.get()) {
            Some(&new) => {
                let new_key = Key::new(new)
                    .with_leaf_decor(old_key.leaf_decor().clone())
                    .with_dotted_decor(old_key.dotted_decor().clone());
                report.renames.push(RoleKeyRename {
                    location: location.to_string(),
                    old_key: old_key.get().to_string(),
                    new_key: new.to_string(),
                });
                new_key
            }
            None => old_key,
        };
        // Use each table type's formatted insertion: TableLike's entry
        // insertion does not keep all inline-key whitespace.
        match item {
            Item::Table(table) => {
                table.insert_formatted(&key, value);
            }
            Item::Value(Value::InlineTable(table)) => {
                table.insert_formatted(
                    &key,
                    value.into_value().expect("inline table entry is a value"),
                );
            }
            _ => unreachable!("as_table_like_mut accepted this item"),
        }
    }
}

/// Rewrites every retired role name inside one account's
/// `roles_allowed` array (if it has one) to the current spelling,
/// entry by entry, preserving that entry's own decor (its surrounding
/// whitespace/comment) via [`toml_edit::Array::replace`].
///
/// Mirrors [`rename_role_keys_in`]'s two guards: a role whose name did
/// not change (`council`) is skipped, and an array already carrying
/// both spellings is reported as a conflict and left alone for the
/// operator, the same as a half-renamed table.
fn rename_roles_allowed_values_in(
    account: &mut dyn TableLike,
    account_name: &str,
    report: &mut MigrationReport,
) {
    let Some(array) = account
        .get_mut("roles_allowed")
        .and_then(Item::as_array_mut)
    else {
        return;
    };

    let location = format!("accounts.{account_name}.roles_allowed");
    for role in Role::ALL {
        let old = role.legacy_config_key();
        let new = role.config_key();
        if old == new {
            continue;
        }
        let has_new_already =
            (0..array.len()).any(|i| array.get(i).and_then(Value::as_str) == Some(new));
        if has_new_already {
            if array.iter().any(|value| value.as_str() == Some(old)) {
                report.conflicts.push(RoleKeyRename {
                    location: location.clone(),
                    old_key: old.to_string(),
                    new_key: new.to_string(),
                });
            }
            continue;
        }
        for i in 0..array.len() {
            if array.get(i).and_then(Value::as_str) == Some(old) {
                array.replace(i, new);
                report.renames.push(RoleKeyRename {
                    location: location.clone(),
                    old_key: old.to_string(),
                    new_key: new.to_string(),
                });
            }
        }
    }
}

/// Migrates the config file at `path` in place: reads it, runs
/// [`migrate_role_keys`], and — only if it actually changed anything —
/// writes a `<path>.pre-rename` sibling holding the original bytes
/// before replacing `path` with the migrated text.
///
/// The write itself is [`write_rewrites`]: the backup goes through
/// [`mv_core::atomic::create_owner_read_write_only`] (mode `0600` set at
/// creation, refusing anything already at that path) and the live-file
/// replacement through [`mv_core::atomic::write_atomic_with_mode`]
/// (same-directory temp file, fsync, rename). A reported error can occur
/// after publication; rollback is attempted and uncertain backups retained. A symlinked `path`
/// stays a symlink: the migrated bytes replace its resolved target.
///
/// If anything already exists at the `.pre-rename` path — file, symlink,
/// or broken symlink, checked with [`Path::symlink_metadata`] so a
/// dangling link still counts — this refuses rather than overwriting it
/// (finding 8): a second `migrate` run after a legacy key crept back in
/// would otherwise silently clobber the one copy of the true pre-cutover
/// original with a since-remigrated one, and writing through a symlink
/// at that path would land wherever the link pointed instead.
pub fn migrate_file(path: &Path) -> Result<MigrationReport, ConfigError> {
    let (report, rewrite) = plan_pre_rename(path)?;
    if let Some(rewrite) = rewrite {
        write_rewrites(&[rewrite])?;
    }
    Ok(report)
}

/// Reads, parses and migrates `path`, returning its report and — when
/// the report is non-empty — the [`Rewrite`] that would apply it with a
/// `.pre-rename` backup. Writes nothing.
fn plan_pre_rename(path: &Path) -> Result<(MigrationReport, Option<Rewrite>), ConfigError> {
    let (original, source) = read_source(path)?;
    plan_pre_rename_source(path, original, source)
}

fn plan_pre_rename_source(
    path: &Path,
    original: String,
    source: Source,
) -> Result<(MigrationReport, Option<Rewrite>), ConfigError> {
    let mut doc: DocumentMut = original
        .parse()
        .map_err(|e| ConfigError::at(path, format!("malformed TOML: {e}")))?;

    let report = migrate_role_keys(&mut doc);
    report.ensure_no_conflicts(path)?;
    if report.is_empty() {
        return Ok((report, None));
    }
    let rewrite = Rewrite {
        path: path.to_path_buf(),
        source,
        backup_path: backup_path_for(path),
        migrated: render_migrated(path, &original, &doc)?,
        original,
        noun: "config",
    };
    Ok((report, Some(rewrite)))
}

/// `doc` rendered for writing back over `original`, read from `path`,
/// with `original`'s line endings kept ([`restore_line_endings`]). A file
/// that mixes `\r\n` and bare `\n` is refused, since no single ending
/// reproduces it.
pub fn render_migrated(
    path: &Path,
    original: &str,
    doc: &DocumentMut,
) -> Result<String, ConfigError> {
    restore_line_endings(original, doc.to_string()).ok_or_else(|| {
        ConfigError::at(
            path,
            "mixes CRLF and LF line endings — migrate refuses to rewrite every line ending; convert the file to one style and re-run",
        )
    })
}

// Keep the existing entry point for onboard and project rename.
pub use crate::edit::restore_line_endings;

/// The resolved target, file identity, and Unix permissions captured with the
/// bytes at planning time. A replacement inode is refused even if its bytes
/// match. Advisory sidecar locks only coordinate cooperating writers.
#[derive(Debug, Clone)]
#[cfg_attr(unix, derive(PartialEq, Eq))]
pub struct Source {
    target: PathBuf,
    identity: mv_core::secure_open::FileIdentity,
    #[cfg(unix)]
    mode: u32,
    // Keep the id reserved until the plan and all of its clones are dropped.
    #[cfg(windows)]
    _file: std::sync::Arc<fs::File>,
}

#[cfg(windows)]
impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target && self.identity == other.identity
    }
}
#[cfg(windows)]
impl Eq for Source {}

impl Source {
    fn write_mode(&self) -> u32 {
        #[cfg(unix)]
        {
            self.mode
        }
        // This is the writer's private-file request, not a mode read from NTFS.
        #[cfg(windows)]
        {
            0o600
        }
    }
}

/// Read an operator-selected config or roster and capture its identity.
/// Symlinks may resolve outside the named directory; targets must be regular
/// files owned by the current user. No writes or locks are performed here.
pub fn read_source(path: &Path) -> Result<(String, Source), ConfigError> {
    use std::io::Read;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let read = || -> std::io::Result<_> {
        let target = fs::canonicalize(path)?;
        let mut file = mv_core::atomic::open_owned_regular(&target)?;
        #[cfg(windows)]
        mv_core::secure_open::require_current_user(&file)?;
        #[cfg(unix)]
        let metadata = file.metadata()?;
        let mut bytes = String::new();
        file.read_to_string(&mut bytes)?;
        Ok((
            bytes,
            Source {
                target,
                identity: mv_core::secure_open::file_identity(&file)?,
                #[cfg(unix)]
                mode: metadata.permissions().mode() & 0o7777,
                #[cfg(windows)]
                _file: std::sync::Arc::new(file),
            },
        ))
    };
    read().map_err(|e| ConfigError::at(path, format!("could not read migration target: {e}")))
}

/// One file a migration run will replace, decided in full — migrated
/// bytes and backup path — before any file is written. See
/// [`write_rewrites`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    /// The file as the operator named it. Messages print this path; a
    /// symlink here is kept, and its resolved target is what gets
    /// replaced.
    pub path: PathBuf,
    /// Identity and mode captured by [`read_source`] with `original`.
    pub source: Source,
    /// Where the original bytes are copied before the live write. Must
    /// not exist yet.
    pub backup_path: PathBuf,
    /// The bytes read from `path`, kept for the backup and for rollback.
    pub original: String,
    /// The migrated bytes that replace `path`'s target.
    pub migrated: String,
    /// What `path` is, for the write-failure message: `"config"` or
    /// `"roster"`.
    pub noun: &'static str,
}

const BACKUP_EXISTS: &str =
    "already exists — migrate refuses to overwrite an existing backup; move it aside and re-run";

/// Preflight every file and backup before publishing any rewrite. Each
/// resolved target's `<target>.lock` sidecar is held through validation,
/// publication and rollback. Live identity, mode and bytes must still match
/// the plan immediately before each write.
///
/// Reported write errors trigger an attempt to restore every published file,
/// including the current one after a post-rename directory-fsync error.
/// Uncertain states or failed restores retain their backups and are reported.
/// Interruption between files can leave a partial migration: there is no
/// transaction journal. Recover using the per-file backups. Advisory locks
/// do not exclude arbitrary external writers or close every filesystem race.
pub fn write_rewrites(rewrites: &[Rewrite]) -> Result<(), ConfigError> {
    write_rewrites_validated(rewrites, |_| Ok(()))
}

/// [`write_rewrites`] with caller validation immediately before each backup
/// and publication, under the target locks. A validation failure rolls back
/// earlier writes. Migration callers can use
/// [`crate::load::validate_role_key_rewrite`] without loading settings or rosters.
pub fn write_rewrites_validated(
    rewrites: &[Rewrite],
    validate: impl FnMut(&Rewrite) -> Result<(), ConfigError>,
) -> Result<(), ConfigError> {
    write_rewrites_validated_with(
        rewrites,
        |_| {},
        mv_core::atomic::write_atomic_with_mode,
        validate,
    )
}

#[cfg(test)]
fn write_rewrites_with(
    rewrites: &[Rewrite],
    before_commit: impl FnMut(usize),
    write: impl FnMut(&Path, &[u8], u32) -> std::io::Result<()>,
) -> Result<(), ConfigError> {
    write_rewrites_validated_with(rewrites, before_commit, write, |_| Ok(()))
}

fn write_rewrites_validated_with(
    rewrites: &[Rewrite],
    mut before_commit: impl FnMut(usize),
    mut write: impl FnMut(&Path, &[u8], u32) -> std::io::Result<()>,
    mut validate: impl FnMut(&Rewrite) -> Result<(), ConfigError>,
) -> Result<(), ConfigError> {
    // Deterministic ordering prevents two overlapping transactions from
    // waiting on one another's locks. Reentrant locks also support callers
    // that already hold a target's sidecar.
    let mut targets: Vec<_> = rewrites.iter().map(|r| r.source.target.clone()).collect();
    targets.sort();
    #[cfg(windows)]
    for (index, rewrite) in rewrites.iter().enumerate() {
        if rewrites[..index]
            .iter()
            .any(|prior| prior.source.identity == rewrite.source.identity)
        {
            return Err(ConfigError::new("duplicate canonical migration target"));
        }
    }
    if targets.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(ConfigError::new("duplicate canonical migration target"));
    }
    let mut locks = Vec::new();
    for target in targets {
        let mut sidecar = target.into_os_string();
        sidecar.push(".lock");
        locks.push(
            mv_core::lock::acquire_sidecar_preserving_parent(Path::new(&sidecar), "config migrate")
                .map_err(|e| ConfigError::new(e.to_string()))?,
        );
    }
    for (i, rewrite) in rewrites.iter().enumerate() {
        verify_original(rewrite)?;
        let backup = &rewrite.backup_path;
        match backup.symlink_metadata() {
            Ok(_) => return Err(ConfigError::at(backup, BACKUP_EXISTS)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(ConfigError::at(
                    backup,
                    format!("could not inspect backup: {e}"),
                ))
            }
        }
        if rewrites[..i].iter().any(|r| r.backup_path == *backup) {
            return Err(ConfigError::at(backup, BACKUP_EXISTS));
        }
    }

    for (i, rewrite) in rewrites.iter().enumerate() {
        before_commit(i);
        let result = verify_original(rewrite)
            .and_then(|()| validate(rewrite))
            .and_then(|()| create_backup(rewrite));
        if let Err(error) = result {
            let failures = roll_back(&rewrites[..i], &mut write);
            return Err(with_rollback_note(error, i, &failures));
        }
        if let Err(e) = write(
            &rewrite.source.target,
            rewrite.migrated.as_bytes(),
            rewrite.source.write_mode(),
        ) {
            let mut applied = i;
            let mut uncertainty = Vec::new();
            // Err does not say whether rename happened. Inspect before
            // deciding to restore or remove the current file's backup.
            match read_source(&rewrite.path) {
                Ok((bytes, source))
                    if source.target == rewrite.source.target && bytes == rewrite.migrated =>
                {
                    applied += 1;
                }
                Ok((bytes, source)) if source == rewrite.source && bytes == rewrite.original => {
                    let _ = fs::remove_file(&rewrite.backup_path);
                }
                _ => uncertainty.push(format!(
                    "{} has uncertain publication state; original retained in {}",
                    rewrite.path.display(),
                    rewrite.backup_path.display()
                )),
            }
            let error = ConfigError::at(
                &rewrite.path,
                format!("could not write migrated {}: {e}", rewrite.noun),
            );
            let mut failures = roll_back(&rewrites[..applied], &mut write);
            failures.extend(uncertainty);
            return Err(with_rollback_note(error, applied, &failures));
        }
    }
    Ok(())
}

fn verify_original(rewrite: &Rewrite) -> Result<(), ConfigError> {
    let (bytes, source) = read_source(&rewrite.path)?;
    if source != rewrite.source || bytes != rewrite.original {
        return Err(ConfigError::at(
            &rewrite.path,
            "changed since migration planning; refusing to overwrite the live file",
        ));
    }
    Ok(())
}

fn create_backup(rewrite: &Rewrite) -> Result<(), ConfigError> {
    let backup = &rewrite.backup_path;
    if let Err(e) =
        mv_core::atomic::create_owner_read_write_only(backup, rewrite.original.as_bytes())
    {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(ConfigError::at(backup, BACKUP_EXISTS));
        }
        return Err(ConfigError::at(
            backup,
            format!("could not write backup: {e}; any partial backup was retained"),
        ));
    }
    Ok(())
}

/// Restore newest first, preserving modes and keeping originals whenever
/// restoration fails or an external writer has changed the live bytes.
fn roll_back(
    applied: &[Rewrite],
    write: &mut impl FnMut(&Path, &[u8], u32) -> std::io::Result<()>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for rewrite in applied.iter().rev() {
        let restore = || -> std::io::Result<()> {
            let (bytes, source) =
                read_source(&rewrite.path).map_err(|e| std::io::Error::other(e.to_string()))?;
            if source.target != rewrite.source.target || bytes != rewrite.migrated {
                return Err(std::io::Error::other("live file changed after publication"));
            }
            Ok(())
        };
        match restore().and_then(|()| {
            write(
                &rewrite.source.target,
                rewrite.original.as_bytes(),
                rewrite.source.write_mode(),
            )
        }) {
            Ok(()) => {
                let _ = fs::remove_file(&rewrite.backup_path);
            }
            Err(e) => failures.push(format!(
                "{} could not be restored ({e}); its original is in {}",
                rewrite.path.display(),
                rewrite.backup_path.display()
            )),
        }
    }
    failures
}

fn with_rollback_note(error: ConfigError, applied: usize, failures: &[String]) -> ConfigError {
    if applied == 0 && failures.is_empty() {
        return error;
    }
    if failures.is_empty() {
        return ConfigError::new(format!(
            "{}; restored the {applied} file(s) this run had already migrated",
            error.message()
        ));
    }
    ConfigError::new(format!(
        "{}; rollback incomplete: {}",
        error.message(),
        failures.join("; ")
    ))
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".pre-rename");
    path.with_file_name(name)
}

/// Every `<project>/.multiverse/roster.toml` that `config_content`
/// (a `config.toml`'s raw bytes, migrated or not) names and that
/// exists on disk — finding 7: a global `migrate_file` run never
/// touched these, so a project stayed unloadable after cutover even
/// though the fleet config itself was fixed.
///
/// Parsed loosely, independent of [`crate::load::load_config`]'s full
/// validation, on purpose: a `[projects.<name>]` table's `path` key
/// does not change shape across the role-key rename, so this can run
/// against the original, not-yet-migrated bytes, and a config with an
/// unrelated validation problem in some *other* project should not
/// block migrating every project whose own `path` is fine. A
/// placeholder or non-absolute `path` is skipped, the same way
/// `load_config` would never resolve one into a real directory. Two
/// projects naming the same roster path yield it once, under
/// the first spelling. Distinct paths resolving to one target are refused
/// by the write transaction.
pub fn discover_project_roster_paths(config_content: &str) -> Vec<PathBuf> {
    let Ok(root) = config_content.parse::<toml::value::Table>() else {
        return Vec::new();
    };
    let Some(projects) = root.get("projects").and_then(toml::Value::as_table) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen = Vec::new();
    for project in projects.values() {
        let Some(table) = project.as_table() else {
            continue;
        };
        let Some(path) = table.get("path").and_then(toml::Value::as_str) else {
            continue;
        };
        if crate::placeholder::is_placeholder(path) || !Path::new(path).is_absolute() {
            continue;
        }
        let roster_path = Path::new(path).join(".multiverse").join("roster.toml");
        if roster_path.symlink_metadata().is_err() {
            continue;
        }
        if !seen.contains(&roster_path) {
            seen.push(roster_path.clone());
            out.push(roster_path);
        }
    }
    out
}

/// [`migrate_file`] on `path` itself, then on every project roster
/// [`discover_project_roster_paths`] finds for it — the one call an
/// operator-facing `config migrate` command needs to cover finding 7
/// in full, rather than only the global file.
pub fn migrate_file_and_project_rosters(
    path: &Path,
) -> Result<(MigrationReport, Vec<(PathBuf, MigrationReport)>), ConfigError> {
    let (content, source) = read_source(path)?;
    let roster_paths = discover_project_roster_paths(&content);

    // Plan every file before writing any (card `20261221-b-888ed4`): an
    // unreadable or malformed roster, or one whose backup path is taken,
    // must refuse before the global config changes.
    let mut rewrites = Vec::new();
    let (config_report, config_rewrite) = plan_pre_rename_source(path, content, source)?;
    rewrites.extend(config_rewrite);
    let mut roster_reports = Vec::with_capacity(roster_paths.len());
    for roster_path in roster_paths {
        let (report, rewrite) = plan_pre_rename(&roster_path)?;
        rewrites.extend(rewrite.map(|r| Rewrite {
            noun: "roster",
            ..r
        }));
        roster_reports.push((roster_path, report));
    }
    write_rewrites(&rewrites)?;

    Ok((config_report, roster_reports))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn fixture_write(path: impl AsRef<Path>, contents: impl AsRef<[u8]>) -> std::io::Result<()> {
        let path = path.as_ref();
        #[cfg(windows)]
        if !path.try_exists()? {
            return mv_core::atomic::create_owner_read_write_only(path, contents.as_ref());
        }
        fs::write(path, contents)
    }

    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as symlink;

    #[test]
    fn inline_tables_and_dotted_keys_change_only_retired_role_bytes() {
        let fixtures = [
            (
                "# roles\nroles = { council = {}, 'fixer'   = { models = { default = 'fixer-model' } }, watcher = {} } # tail\n",
                "# roles\nroles = { council = {}, builder   = { models = { default = 'fixer-model' } }, watcher = {} } # tail\n",
                "roles",
            ),
            (
                "roles = {  fixer . models = { default = 'fixer-model' }, council = {}  }\n",
                "roles = {  builder . models = { default = 'fixer-model' }, council = {}  }\n",
                "roles",
            ),
            (
                "# dotted role\nroles .  fixer  . models = { default = 'fixer-model' } # tail\n",
                "# dotted role\nroles .  builder  . models = { default = 'fixer-model' } # tail\n",
                "roles",
            ),
            (
                "# roster\nchains = { council = ['a'], fixer  = [ 'a',  'b' ], watcher = ['b'] } # tail\n",
                "# roster\nchains = { council = ['a'], builder  = [ 'a',  'b' ], watcher = ['b'] } # tail\n",
                "chains",
            ),
            (
                "chains . fixer = [ 'a' ] # dotted roster\n",
                "chains . builder = [ 'a' ] # dotted roster\n",
                "chains",
            ),
            (
                "[projects.x]\npath = '/home/op/code/x'\nchains = { fixer  = [ 'a' ], council = ['b'] } # tail\n",
                "[projects.x]\npath = '/home/op/code/x'\nchains = { builder  = [ 'a' ], council = ['b'] } # tail\n",
                "projects.x.chains",
            ),
            (
                "[projects]\nx = { path = '/home/op/code/x', chains = { fixer = ['a'] } } # tail\n",
                "[projects]\nx = { path = '/home/op/code/x', chains = { builder = ['a'] } } # tail\n",
                "projects.x.chains",
            ),
            (
                "projects = { x = { path = '/home/op/code/x', chains = { fixer = ['a'] } } }\n",
                "projects = { x = { path = '/home/op/code/x', chains = { builder = ['a'] } } }\n",
                "projects.x.chains",
            ),
            (
                "projects . x . chains . fixer = [ 'a' ] # tail\n",
                "projects . x . chains . builder = [ 'a' ] # tail\n",
                "projects.x.chains",
            ),
            (
                "projects = { x . chains . fixer = [ 'a' ] } # tail\n",
                "projects = { x . chains . builder = [ 'a' ] } # tail\n",
                "projects.x.chains",
            ),
            (
                "[accounts]\na = { kind = 'codex', roles_allowed = [ 'fixer',  'council' ] } # tail\n",
                "[accounts]\na = { kind = 'codex', roles_allowed = [ \"builder\",  'council' ] } # tail\n",
                "accounts.a.roles_allowed",
            ),
            (
                "accounts = { a = { kind = 'codex', roles_allowed = [ 'fixer',  'council' ] } }\n",
                "accounts = { a = { kind = 'codex', roles_allowed = [ \"builder\",  'council' ] } }\n",
                "accounts.a.roles_allowed",
            ),
            (
                "accounts = { a . roles_allowed = [ 'fixer' ] } # tail\n",
                "accounts = { a . roles_allowed = [ \"builder\" ] } # tail\n",
                "accounts.a.roles_allowed",
            ),
            (
                "accounts . a . roles_allowed = [\n # eligibility\n 'fixer', # keep this\n 'council',\n] # tail\n",
                "accounts . a . roles_allowed = [\n # eligibility\n \"builder\", # keep this\n 'council',\n] # tail\n",
                "accounts.a.roles_allowed",
            ),
        ];
        for (input, expected, location) in fixtures {
            for original in [input.to_string(), input.replace('\n', "\r\n")] {
                let mut doc: DocumentMut = original.parse().unwrap();
                let report = migrate_role_keys(&mut doc);
                assert_eq!(
                    report.renames,
                    vec![RoleKeyRename {
                        location: location.into(),
                        old_key: "fixer".into(),
                        new_key: "builder".into(),
                    }],
                    "{original}"
                );
                let rendered =
                    render_migrated(Path::new("/home/op/config.toml"), &original, &doc).unwrap();
                let expected = if original.contains("\r\n") {
                    expected.replace('\n', "\r\n")
                } else {
                    expected.to_string()
                };
                assert_eq!(rendered.as_bytes(), expected.as_bytes(), "{original}");
                assert!(migrate_role_keys(&mut doc).is_empty());
                assert_eq!(
                    render_migrated(Path::new("/home/op/config.toml"), &original, &doc).unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn inline_tables_migrate_configs_that_the_loader_refuses() {
        let fixtures = [
            "roles = { fixer = { models = { codex = 'model' } } }\n",
            "accounts = { a = { kind = 'codex', config_dir_var = 'CODEX_HOME', config_dir = '/home/op/.config/codex' } }\n[projects.x]\npath = '/home/op/code/x'\nchains = { fixer = ['a'] }\n",
            "[accounts]\na = { kind = 'codex', config_dir_var = 'CODEX_HOME', config_dir = '/home/op/.config/codex', roles_allowed = ['fixer'] }\n",
        ];
        for input in fixtures {
            // Without a drive a path is not absolute on Windows.
            let input = if cfg!(windows) {
                input.replace("'/home/", "'C:/home/")
            } else {
                input.to_string()
            };
            let dir = tempdir().unwrap();
            let path = dir.path().join("config.toml");
            fixture_write(&path, &input).unwrap();
            let error = crate::load::load_config(&path).unwrap_err();
            assert!(error.message().contains("retired role key"), "{error}");
            let report = migrate_file(&path).unwrap();
            assert_eq!(report.renames.len(), 1, "{input}");
            assert_eq!(
                fs::read_to_string(dir.path().join("config.toml.pre-rename")).unwrap(),
                input
            );
            let migrated = fs::read_to_string(&path).unwrap();
            assert!(!migrated.contains("fixer"));
            crate::load::load_config(&path).unwrap();
        }
    }

    #[test]
    fn inline_tables_report_conflicts_and_keep_unrelated_retired_words_untouched() {
        for input in [
            "roles = { fixer = {}, builder = {} }\n",
            "chains = { fixer = ['a'], builder = ['b'] }\n",
            "projects = { x = { chains = { fixer = ['a'], builder = ['b'] } } }\n",
            "accounts = { a = { roles_allowed = ['fixer', 'builder'] } }\n",
            "roles = { fixer.models = {}, builder.models = {} }\n",
            "roles = { builder = { models = { fixer = 'fixer' } } }\nnotes = { fixer = 'fixer' }\n",
        ] {
            let mut doc: DocumentMut = input.parse().unwrap();
            let report = migrate_role_keys(&mut doc);
            assert!(report.renames.is_empty(), "{input}");
            let has_conflict = !input.starts_with("roles = { builder =");
            assert_eq!(report.conflicts.len(), usize::from(has_conflict), "{input}");
            assert_eq!(report.is_empty(), !has_conflict, "{input}");
            assert_eq!(doc.to_string(), input);
        }
    }

    #[test]
    fn renames_a_retired_role_table_preserving_its_comment() {
        let input = r#"# fixer tuning
[roles.fixer]
write_scope = "declared"
# a nested comment
effort = "medium"
"#;
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);

        assert_eq!(report.renames.len(), 1);
        assert_eq!(report.renames[0].old_key, "fixer");
        assert_eq!(report.renames[0].new_key, "builder");

        let rendered = doc.to_string();
        assert!(rendered.contains("# fixer tuning"));
        assert!(rendered.contains("[roles.builder]"));
        assert!(!rendered.contains("[roles.fixer]"));
        assert!(rendered.contains("# a nested comment"));
        assert!(rendered.contains(r#"write_scope = "declared""#));
    }

    #[test]
    fn renames_chain_entries_under_a_project() {
        let input = "[projects.example.chains]\n# only claude for now\nfixer = [\"claude-work\"]\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);

        assert_eq!(report.renames.len(), 1);
        assert_eq!(report.renames[0].location, "projects.example.chains");
        let rendered = doc.to_string();
        assert!(rendered.contains("builder = [\"claude-work\"]"));
        assert!(rendered.contains("# only claude for now"));
    }

    #[test]
    fn renames_chains_in_a_roster_toml_shaped_document() {
        let input = "[chains]\nreviewer = [\"codex-work\"]\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);

        assert_eq!(report.renames.len(), 1);
        assert_eq!(report.renames[0].location, "chains");
        assert!(doc.to_string().contains("critic = [\"codex-work\"]"));
    }

    #[test]
    fn renames_a_retired_role_name_inside_roles_allowed_preserving_comment_and_siblings() {
        let input = "[accounts.local]\n# floor seat: quick, bounded roles only\nroles_allowed = [\"explorer\", \"fixer\"]\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);

        assert_eq!(report.renames.len(), 2);
        assert_eq!(report.renames[0].location, "accounts.local.roles_allowed");
        assert_eq!(report.renames[0].old_key, "explorer");
        assert_eq!(report.renames[0].new_key, "scout");
        assert_eq!(report.renames[1].old_key, "fixer");
        assert_eq!(report.renames[1].new_key, "builder");

        let rendered = doc.to_string();
        assert!(rendered.contains("roles_allowed = [\"scout\", \"builder\"]"));
        assert!(rendered.contains("# floor seat: quick, bounded roles only"));
    }

    #[test]
    fn roles_allowed_with_both_spellings_present_reports_a_conflict() {
        let input = "[accounts.local]\nroles_allowed = [\"fixer\", \"builder\"]\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);

        assert!(!report.is_empty());
        assert!(report.renames.is_empty());
        assert_eq!(report.conflicts.len(), 1);
        assert_eq!(report.conflicts[0].location, "accounts.local.roles_allowed");
        assert!(doc
            .to_string()
            .contains("roles_allowed = [\"fixer\", \"builder\"]"));
    }

    #[test]
    fn roles_allowed_already_on_current_names_is_a_no_op() {
        let input = "[accounts.local]\nroles_allowed = [\"scout\", \"archivist\"]\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);
        assert!(report.is_empty());
    }

    #[test]
    fn running_the_roles_allowed_migration_twice_is_a_no_op_the_second_time() {
        let input = "[accounts.local]\nroles_allowed = [\"fixer\"]\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let first = migrate_role_keys(&mut doc);
        assert_eq!(first.renames.len(), 1);
        let second = migrate_role_keys(&mut doc);
        assert!(second.is_empty());
    }

    #[test]
    fn council_s_key_is_left_untouched() {
        let input = "[roles.council]\nwrite_scope = \"none\"\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);
        assert!(report.is_empty());
        assert!(doc.to_string().contains("[roles.council]"));
    }

    #[test]
    fn running_the_migrator_twice_is_a_no_op_the_second_time() {
        let input = "[roles.fixer]\nwrite_scope = \"declared\"\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let first = migrate_role_keys(&mut doc);
        assert_eq!(first.renames.len(), 1);
        let second = migrate_role_keys(&mut doc);
        assert!(second.is_empty());
    }

    #[test]
    fn a_config_already_on_new_keys_is_left_alone() {
        let input = "[roles.builder]\nwrite_scope = \"declared\"\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);
        assert!(report.is_empty());
    }

    #[test]
    fn migrate_file_writes_a_pre_rename_backup_and_rewrites_in_place() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# header comment\n[roles.fixer]\nwrite_scope = \"declared\"\n";
        fixture_write(&path, original).unwrap();

        let report = migrate_file(&path).unwrap();
        assert_eq!(report.renames.len(), 1);

        let backup = dir.path().join("config.toml.pre-rename");
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);

        let migrated = fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("[roles.builder]"));
        assert!(migrated.contains("# header comment"));
    }

    #[test]
    fn migrate_file_refuses_to_overwrite_an_existing_backup() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fixture_write(&path, "[roles.fixer]\nwrite_scope = \"declared\"\n").unwrap();

        let backup = dir.path().join("config.toml.pre-rename");
        fixture_write(&backup, "the pre-cutover original, from an earlier run").unwrap();

        let err = migrate_file(&path).unwrap_err();
        assert!(
            err.to_string().contains("already exists"),
            "expected a refusal mentioning the existing backup, got: {err}"
        );

        // Neither the stale backup nor the live config may be touched.
        assert_eq!(
            fs::read_to_string(&backup).unwrap(),
            "the pre-cutover original, from an earlier run"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "[roles.fixer]\nwrite_scope = \"declared\"\n"
        );
    }

    #[test]
    fn migrate_file_does_not_write_a_backup_when_nothing_changed() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fixture_write(&path, "[roles.builder]\nwrite_scope = \"declared\"\n").unwrap();

        let report = migrate_file(&path).unwrap();
        assert!(report.is_empty());
        assert!(!dir.path().join("config.toml.pre-rename").exists());
    }

    /// A fixture shaped like a real fleet config: several accounts (one
    /// with a `roles_allowed` floor-seat eligibility list, spelled the
    /// retired way), every `[roles.*]` table, and both a global
    /// `[projects.<name>.chains]` table and a `roster.toml`-shaped
    /// `[chains]` table — every surface this module rewrites, all in
    /// one document, each with its own comment to prove none are lost.
    #[test]
    fn migrates_a_fixture_shaped_like_a_real_fleet_config() {
        let fixture = r#"# fleet-wide tuning
max_concurrent = 3

# --- accounts ----------------------------------------------------------
[accounts.claude-work]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/home/ops/.config/claude-work"
pool = "claude:work"

# floor seat: quick, bounded roles only — see config.example.toml
[accounts.local]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "/home/ops/.config/codex-local"
pool = "local"
roles_allowed = ["explorer", "librarian"]

# --- roles ---------------------------------------------------------------
# fixer is the first writer
[roles.fixer]
write_scope = "declared"

# oracle takes the hardest questions
[roles.oracle]
on_exhausted = "queue"

# --- chains ----------------------------------------------------------------
[projects.example.chains]
# scout's only seat for now
fixer = ["claude-work"]

[projects.example2.chains]
reviewer = ["claude-work"]
"#;
        let mut doc: DocumentMut = fixture.parse().unwrap();
        let report = migrate_role_keys(&mut doc);

        assert_eq!(report.renames.len(), 6, "{report:?}");

        let rendered = doc.to_string();
        for comment in [
            "# fleet-wide tuning",
            "# floor seat: quick, bounded roles only — see config.example.toml",
            "# fixer is the first writer",
            "# oracle takes the hardest questions",
            "# scout's only seat for now",
        ] {
            assert!(rendered.contains(comment), "lost comment: {comment:?}");
        }
        assert!(rendered.contains("roles_allowed = [\"scout\", \"archivist\"]"));
        assert!(rendered.contains("[roles.builder]"));
        assert!(rendered.contains("[roles.seer]"));
        assert!(rendered.contains("builder = [\"claude-work\"]"));
        assert!(rendered.contains("critic = [\"claude-work\"]"));
        assert!(!rendered.contains("\"explorer\""));
        assert!(!rendered.contains("\"librarian\""));
        assert!(!rendered.contains("[roles.fixer]"));
        assert!(!rendered.contains("[roles.oracle]"));

        // Re-running against the migrated document is a true no-op.
        let second = migrate_role_keys(&mut doc);
        assert!(second.is_empty());
    }

    // -- finding 5: ordering ------------------------------------------

    #[test]
    fn a_renamed_role_table_stays_in_its_original_position_among_siblings() {
        let input = "[roles.archivist]\nwrite_scope = \"none\"\n\n\
                      [roles.fixer]\nwrite_scope = \"declared\"\n\n\
                      [roles.seer]\non_exhausted = \"queue\"\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);
        assert_eq!(report.renames.len(), 1);

        let rendered = doc.to_string();
        let archivist_pos = rendered.find("[roles.archivist]").unwrap();
        let builder_pos = rendered.find("[roles.builder]").unwrap();
        let seer_pos = rendered.find("[roles.seer]").unwrap();
        assert!(
            archivist_pos < builder_pos,
            "builder should stay after archivist: {rendered}"
        );
        assert!(
            builder_pos < seer_pos,
            "builder should stay before seer, not move to the end: {rendered}"
        );
    }

    #[test]
    fn a_renamed_chain_entry_stays_in_its_original_position_among_siblings() {
        let input =
            "[projects.example.chains]\narchivist = [\"a\"]\nfixer = [\"b\"]\nseer = [\"c\"]\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);
        assert_eq!(report.renames.len(), 1);

        let rendered = doc.to_string();
        let archivist_pos = rendered.find("archivist = ").unwrap();
        let builder_pos = rendered.find("builder = ").unwrap();
        let seer_pos = rendered.find("seer = ").unwrap();
        assert!(archivist_pos < builder_pos);
        assert!(
            builder_pos < seer_pos,
            "builder should stay before seer, not move to the end: {rendered}"
        );
    }

    // -- finding 5: atomic write ---------------------------------------

    #[test]
    fn migrate_file_never_leaves_the_live_path_truncated_on_a_simulated_crash() {
        // `write_atomic` writes to a same-directory temp file and only
        // then renames it over `path` — so even if this test can't
        // simulate a real kill -9, the invariant it buys is directly
        // checkable: after `migrate_file`, there is no leftover temp
        // file next to `config.toml`, and the live file is never the
        // partially-written intermediate state (it is either the
        // original or the fully migrated text, nothing in between).
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "[roles.fixer]\nwrite_scope = \"declared\"\n";
        fixture_write(&path, original).unwrap();

        migrate_file(&path).unwrap();

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|name| {
                name != "config.toml"
                    && name != "config.toml.pre-rename"
                    && name != "config.toml.lock"
            })
            .collect();
        assert!(leftovers.is_empty(), "leftover temp file(s): {leftovers:?}");

        let migrated = fs::read_to_string(&path).unwrap();
        assert!(migrated.contains("[roles.builder]"));
    }

    // -- finding 7: project roster.toml discovery/migration -----------

    #[test]
    fn discover_project_roster_paths_finds_an_existing_roster_and_skips_a_missing_one() {
        let dir = tempdir().unwrap();
        let with_roster = dir.path().join("with-roster");
        let without_roster = dir.path().join("without-roster");
        fs::create_dir_all(with_roster.join(".multiverse")).unwrap();
        fs::create_dir_all(&without_roster).unwrap();
        fixture_write(
            with_roster.join(".multiverse").join("roster.toml"),
            "[chains]\n",
        )
        .unwrap();

        let config = format!(
            r#"
[projects.has-one]
path = '{with_roster}'

[projects.has-none]
path = '{without_roster}'

[projects.placeholder]
path = "<<PLACEHOLDER: absolute path to the project root>>"
"#,
            with_roster = with_roster.display(),
            without_roster = without_roster.display(),
        );

        let found = discover_project_roster_paths(&config);
        assert_eq!(found, vec![with_roster.join(".multiverse/roster.toml")]);
    }

    #[test]
    fn migrate_file_and_project_rosters_migrates_the_config_and_every_roster_it_names() {
        let dir = tempdir().unwrap();
        let project_root = dir.path().join("example-project");
        fs::create_dir_all(project_root.join(".multiverse")).unwrap();
        fixture_write(
            project_root.join(".multiverse").join("roster.toml"),
            "[chains]\nfixer = [\"claude-work\"]\n",
        )
        .unwrap();

        let config_path = dir.path().join("config.toml");
        fixture_write(
            &config_path,
            format!(
                "[roles.fixer]\nwrite_scope = \"declared\"\n\n[projects.example]\npath = '{path}'\n",
                path = project_root.display()
            ),
        )
        .unwrap();

        let (config_report, roster_reports) =
            migrate_file_and_project_rosters(&config_path).unwrap();
        assert_eq!(config_report.renames.len(), 1);
        assert_eq!(roster_reports.len(), 1);
        assert_eq!(roster_reports[0].1.renames.len(), 1);

        let migrated_config = fs::read_to_string(&config_path).unwrap();
        assert!(migrated_config.contains("[roles.builder]"));
        let migrated_roster =
            fs::read_to_string(project_root.join(".multiverse").join("roster.toml")).unwrap();
        assert!(migrated_roster.contains("builder = [\"claude-work\"]"));
    }

    // -- card 20261221-b-888ed4: exact bytes, edge cases, all-or-nothing --

    /// Every TOML shape an operator's hand-kept config can carry, around
    /// every surface the migrator rewrites: a header block, inline and
    /// trailing comments, blank-line runs, a quoted retired key, quoted
    /// unrelated keys, inline tables (one holding a retired *word* that
    /// is not a role key and must stay), and an array of tables.
    const COMBINED_FIXTURE: &str = r#"# Fleet config — hand-kept header
# second header line, then two blank lines


max_concurrent = 3 # inline comment on a top-level key
"quoted top" = { note = "fixer stays inside an inline table", n = 1 }

[accounts."claude work"] # quoted account key
kind = "claude"
config_dir = "/home/op/.config/claude-work"
roles_allowed = [ "explorer",   "builder" ] # odd spacing kept

[[hooks]] # array of tables
name = "first"
argv = ["true", "fixer"]

[[hooks]]
name = "second"

# retired key, spelled quoted
[roles."fixer"] # trailing comment on the header
write_scope = "declared"
models = { default = "fixer-model" } # inline table inside a role

[roles.council]
write_scope = "none"

[projects."my project"]
path = "/home/op/code/my-project"

[projects."my project".chains]
oracle = ["claude work"]   # trailing comment on an entry
"council" = ["claude work"]
# final trailing comment
"#;

    /// [`COMBINED_FIXTURE`] after migration, written out by hand: the
    /// only bytes that differ are the three retired role names.
    const COMBINED_MIGRATED: &str = r#"# Fleet config — hand-kept header
# second header line, then two blank lines


max_concurrent = 3 # inline comment on a top-level key
"quoted top" = { note = "fixer stays inside an inline table", n = 1 }

[accounts."claude work"] # quoted account key
kind = "claude"
config_dir = "/home/op/.config/claude-work"
roles_allowed = [ "scout",   "builder" ] # odd spacing kept

[[hooks]] # array of tables
name = "first"
argv = ["true", "fixer"]

[[hooks]]
name = "second"

# retired key, spelled quoted
[roles.builder] # trailing comment on the header
write_scope = "declared"
models = { default = "fixer-model" } # inline table inside a role

[roles.council]
write_scope = "none"

[projects."my project"]
path = "/home/op/code/my-project"

[projects."my project".chains]
seer = ["claude work"]   # trailing comment on an entry
"council" = ["claude work"]
# final trailing comment
"#;

    #[test]
    fn migrate_file_changes_only_the_retired_role_bytes_of_a_combined_fixture() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fixture_write(&path, COMBINED_FIXTURE).unwrap();

        let report = migrate_file(&path).unwrap();

        let renames: Vec<_> = report
            .renames
            .iter()
            .map(|r| (r.location.as_str(), r.old_key.as_str(), r.new_key.as_str()))
            .collect();
        assert_eq!(
            renames,
            vec![
                ("roles", "fixer", "builder"),
                ("projects.my project.chains", "oracle", "seer"),
                ("accounts.claude work.roles_allowed", "explorer", "scout"),
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), COMBINED_MIGRATED);
        assert_eq!(
            fs::read(dir.path().join("config.toml.pre-rename")).unwrap(),
            COMBINED_FIXTURE.as_bytes()
        );
    }

    /// CRLF line endings are preserved byte for byte: the only bytes that
    /// change are the retired role names, and no `\r\n` is lost or added.
    #[test]
    fn migrate_file_preserves_every_crlf_byte() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let crlf = COMBINED_FIXTURE.replace('\n', "\r\n");
        fixture_write(&path, &crlf).unwrap();

        migrate_file(&path).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            COMBINED_MIGRATED.replace('\n', "\r\n")
        );
    }

    /// A file mixing CRLF and LF has no one ending that reproduces it,
    /// so it is refused rather than silently normalised.
    #[test]
    fn migrate_file_refuses_mixed_line_endings_without_touching_the_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mixed = "# header\r\n[roles.fixer]\nwrite_scope = \"declared\"\r\n";
        fixture_write(&path, mixed).unwrap();

        let err = migrate_file(&path).unwrap_err();

        assert!(err.to_string().contains("mixes CRLF and LF"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), mixed);
        assert!(!dir.path().join("config.toml.pre-rename").exists());
    }

    #[test]
    fn restore_line_endings_keeps_lf_restores_crlf_and_refuses_mixed() {
        assert_eq!(
            restore_line_endings("a = 1\n", "a = 1\nb = 2\n".into()).as_deref(),
            Some("a = 1\nb = 2\n")
        );
        // New lines toml_edit added take the file's CRLF too.
        assert_eq!(
            restore_line_endings("a = 1\r\n", "a = 1\nb = 2\n".into()).as_deref(),
            Some("a = 1\r\nb = 2\r\n")
        );
        assert_eq!(
            restore_line_endings("a = 1\r\n", "a = 1\r\nb = 2\n".into()).as_deref(),
            Some("a = 1\r\nb = 2\r\n"),
            "an already-CRLF line is not doubled"
        );
        assert_eq!(
            restore_line_endings("a = 1\r\nb = 2\n", String::new()),
            None
        );
    }

    #[test]
    fn migrate_file_refuses_non_utf8_without_touching_the_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut bytes = b"[roles.fixer]\nwrite_scope = \"declared\"\n# caf".to_vec();
        bytes.extend([0xE9, b'\n']);
        fixture_write(&path, &bytes).unwrap();

        let err = migrate_file(&path).unwrap_err();

        assert!(err.to_string().contains("could not read"), "{err}");
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(!dir.path().join("config.toml.pre-rename").exists());
    }

    #[test]
    fn migrate_file_refuses_malformed_toml_without_touching_the_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let bytes = "[roles.fixer]\nwrite_scope = \"declared\n";
        fixture_write(&path, bytes).unwrap();

        let err = migrate_file(&path).unwrap_err();

        assert!(err.to_string().contains("malformed TOML"), "{err}");
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
        assert!(!dir.path().join("config.toml.pre-rename").exists());
    }

    /// A symlinked live config stays a symlink: the migrated bytes land
    /// in its target, and the backup sits next to the link the operator
    /// named. Revert check: write to `path` instead of its resolved
    /// target and the link is replaced by a regular file.
    #[test]
    fn migrate_file_keeps_a_symlinked_config_a_symlink() {
        let dir = tempdir().unwrap();
        let real_dir = dir.path().join("dotfiles");
        fs::create_dir(&real_dir).unwrap();
        let target = real_dir.join("config.toml");
        let original = "[roles.fixer]\nwrite_scope = \"declared\"\n";
        fixture_write(&target, original).unwrap();
        let link = dir.path().join("config.toml");
        symlink(&target, &link).unwrap();

        migrate_file(&link).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "[roles.builder]\nwrite_scope = \"declared\"\n"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("config.toml.pre-rename")).unwrap(),
            original
        );
        assert!(!real_dir.join("config.toml.pre-rename").exists());
    }

    /// A config naming two stale project rosters, `alpha` then `beta`.
    /// Returns `(config, alpha roster, beta roster)` paths.
    fn config_with_two_stale_rosters(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let mut rosters = Vec::new();
        for name in ["alpha", "beta"] {
            let root = dir.join(name);
            fs::create_dir_all(root.join(".multiverse")).unwrap();
            let roster = root.join(".multiverse").join("roster.toml");
            fixture_write(&roster, "[chains]\nfixer = [\"claude-work\"]\n").unwrap();
            rosters.push(roster);
        }
        let config = dir.join("config.toml");
        fixture_write(
            &config,
            format!(
                "[roles.fixer]\nwrite_scope = \"declared\"\n\n\
                 [projects.alpha]\npath = '{}'\n\n[projects.beta]\npath = '{}'\n",
                dir.join("alpha").display(),
                dir.join("beta").display(),
            ),
        )
        .unwrap();
        let beta = rosters.pop().unwrap();
        let alpha = rosters.pop().unwrap();
        (config, alpha, beta)
    }

    /// Each file's bytes and identity: an atomic replace
    /// changes the inode even when a rollback restores the bytes, so an
    /// equal snapshot proves the file was never written at all.
    fn snapshot(paths: &[&Path]) -> Vec<(Vec<u8>, Source)> {
        // Source retains the Windows handle, so ids cannot be reused while
        // the before/after snapshots are compared.
        paths
            .iter()
            .map(|p| (fs::read(p).unwrap(), read_source(p).unwrap().1))
            .collect()
    }

    /// Card `20261221-b-888ed4`: the second roster's `.pre-rename` is
    /// taken. The refusal must come before the global config or the
    /// first roster is written — not written and then rolled back.
    /// Revert check: drop `write_rewrites`'s up-front backup check and the
    /// inodes change (and, without the rollback too, the bytes).
    #[test]
    fn a_later_roster_backup_collision_writes_nothing() {
        let dir = tempdir().unwrap();
        let (config, alpha, beta) = config_with_two_stale_rosters(dir.path());
        let taken = beta.with_file_name("roster.toml.pre-rename");
        fixture_write(&taken, "an earlier generation").unwrap();
        let before = snapshot(&[&config, &alpha, &beta]);

        let err = migrate_file_and_project_rosters(&config).unwrap_err();

        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(!err.to_string().contains("restored"), "{err}");
        assert_eq!(snapshot(&[&config, &alpha, &beta]), before);
        assert!(!dir.path().join("config.toml.pre-rename").exists());
        assert!(!alpha.with_file_name("roster.toml.pre-rename").exists());
        assert_eq!(fs::read_to_string(&taken).unwrap(), "an earlier generation");
    }

    #[test]
    fn a_later_malformed_roster_writes_nothing() {
        let dir = tempdir().unwrap();
        let (config, alpha, beta) = config_with_two_stale_rosters(dir.path());
        fixture_write(&beta, "[chains\nfixer = [\"claude-work\"]\n").unwrap();
        let before = snapshot(&[&config, &alpha, &beta]);

        let err = migrate_file_and_project_rosters(&config).unwrap_err();

        assert!(err.to_string().contains("malformed TOML"), "{err}");
        assert_eq!(snapshot(&[&config, &alpha, &beta]), before);
        assert!(!dir.path().join("config.toml.pre-rename").exists());
        assert!(!alpha.with_file_name("roster.toml.pre-rename").exists());
    }

    /// A pre-publication error on a later file restores the prefix and
    /// removes the current backup only after verifying the original state.
    #[test]
    #[cfg(unix)]
    fn a_failed_later_write_restores_every_earlier_file() {
        let dir = tempdir().unwrap();
        let mut rewrites = [
            rewrite_fixture(dir.path(), "config.toml"),
            rewrite_fixture(dir.path(), "roster.toml"),
        ];
        for rewrite in &mut rewrites {
            set_mode(rewrite);
        }
        let mut calls = 0;
        let error = write_rewrites_with(
            &rewrites,
            |_| {},
            |path, bytes, mode| {
                calls += 1;
                if calls == 2 {
                    return Err(std::io::Error::other("injected before publication"));
                }
                mv_core::atomic::write_atomic_with_mode(path, bytes, mode)
            },
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("could not write migrated roster"),
            "{message}"
        );
        assert!(message.contains("restored the 1 file(s)"), "{message}");
        for rewrite in rewrites {
            assert_eq!(fs::read_to_string(&rewrite.path).unwrap(), rewrite.original);
            assert_mode(&rewrite.path, 0o640);
            assert!(!rewrite.backup_path.exists());
        }
    }

    #[test]
    fn two_rewrites_sharing_a_backup_path_refuse_before_writing() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.toml");
        let b = dir.path().join("b.toml");
        fixture_write(&a, "a").unwrap();
        fixture_write(&b, "b").unwrap();
        let shared = dir.path().join("shared.bak");
        let rewrite = |path: &Path, original: &str| Rewrite {
            path: path.to_path_buf(),
            source: read_source(path).unwrap().1,
            backup_path: shared.clone(),
            original: original.into(),
            migrated: "migrated".into(),
            noun: "config",
        };

        let err = write_rewrites(&[rewrite(&a, "a"), rewrite(&b, "b")]).unwrap_err();

        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(fs::read_to_string(&a).unwrap(), "a");
        assert_eq!(fs::read_to_string(&b).unwrap(), "b");
        assert!(!shared.exists());
    }

    #[test]
    fn two_projects_sharing_a_root_discover_its_roster_once() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("shared");
        fs::create_dir_all(root.join(".multiverse")).unwrap();
        fixture_write(root.join(".multiverse/roster.toml"), "[chains]\n").unwrap();
        let config = format!(
            "[projects.one]\npath = '{0}'\n\n[projects.two]\npath = '{0}'\n",
            root.display()
        );

        let found = discover_project_roster_paths(&config);

        assert_eq!(found, vec![root.join(".multiverse/roster.toml")]);
    }
    fn rewrite_fixture(dir: &Path, name: &str) -> Rewrite {
        let path = dir.join(name);
        fixture_write(&path, "[chains]\nfixer = []\n").unwrap();
        let (original, source) = read_source(&path).unwrap();
        Rewrite {
            backup_path: backup_path_for(&path),
            path,
            source,
            original,
            migrated: "[chains]\nbuilder = []\n".into(),
            noun: "roster",
        }
    }

    #[cfg(unix)]
    fn set_mode(rewrite: &mut Rewrite) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&rewrite.path, fs::Permissions::from_mode(0o640)).unwrap();
        rewrite.source = read_source(&rewrite.path).unwrap().1;
    }

    #[cfg(unix)]
    fn assert_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            mode
        );
    }

    // Unix mode preservation; Windows private rewrite/rollback tests below.
    #[cfg(unix)]
    #[test]
    fn success_keeps_original_modes_and_private_backups() {
        let dir = tempdir().unwrap();
        let mut rewrites = [
            rewrite_fixture(dir.path(), "config.toml"),
            rewrite_fixture(dir.path(), "roster.toml"),
        ];
        for rewrite in &mut rewrites {
            set_mode(rewrite);
        }
        write_rewrites(&rewrites).unwrap();
        for rewrite in rewrites {
            assert_eq!(fs::read_to_string(&rewrite.path).unwrap(), rewrite.migrated);
            assert_eq!(
                fs::read_to_string(&rewrite.backup_path).unwrap(),
                rewrite.original
            );
            assert_mode(&rewrite.path, 0o640);
            assert_mode(&rewrite.backup_path, 0o600);
        }
    }

    // Atomic's own FsyncDir test pins the underlying ordering. This writer
    // seam returns the same error after a whole publish, once on the first
    // file and once on a later file, without global environment hooks.
    // Unix mode preservation; Windows private rewrite/rollback tests below.
    #[cfg(unix)]
    #[test]
    fn directory_fsync_errors_on_first_and_later_writes_restore_current_file() {
        for fail_on in [0, 1] {
            let dir = tempdir().unwrap();
            let mut rewrites = [
                rewrite_fixture(dir.path(), "config.toml"),
                rewrite_fixture(dir.path(), "roster.toml"),
            ];
            for rewrite in &mut rewrites {
                set_mode(rewrite);
            }
            let mut calls = 0;
            let error = write_rewrites_with(
                &rewrites,
                |_| {},
                |path, bytes, mode| {
                    mv_core::atomic::write_atomic_with_mode(path, bytes, mode)?;
                    let call = calls;
                    calls += 1;
                    if call == fail_on {
                        Err(std::io::Error::other(
                            "injected directory fsync failure after publication",
                        ))
                    } else {
                        Ok(())
                    }
                },
            )
            .unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains("injected directory fsync failure"),
                "{message}"
            );
            assert!(
                message.contains(&format!("restored the {} file(s)", fail_on + 1)),
                "{message}"
            );
            for rewrite in rewrites {
                assert_eq!(fs::read_to_string(&rewrite.path).unwrap(), rewrite.original);
                assert_mode(&rewrite.path, 0o640);
                assert!(!rewrite.backup_path.exists());
            }
        }
    }

    // Unix mode preservation; Windows private rewrite/rollback tests below.
    #[cfg(unix)]
    #[test]
    fn failed_rollback_keeps_backup_and_reports_recovery_path() {
        let dir = tempdir().unwrap();
        let mut rewrite = rewrite_fixture(dir.path(), "config.toml");
        set_mode(&mut rewrite);
        let error = write_rewrites_with(
            std::slice::from_ref(&rewrite),
            |_| {},
            |path, bytes, mode| {
                if bytes == rewrite.original.as_bytes() {
                    return Err(std::io::Error::other("injected rollback failure"));
                }
                mv_core::atomic::write_atomic_with_mode(path, bytes, mode)?;
                Err(std::io::Error::other("injected directory fsync failure"))
            },
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("rollback incomplete"), "{message}");
        assert!(message.contains("injected rollback failure"), "{message}");
        assert!(
            message.contains(&rewrite.backup_path.display().to_string()),
            "{message}"
        );
        assert_eq!(fs::read_to_string(&rewrite.path).unwrap(), rewrite.migrated);
        assert_eq!(
            fs::read_to_string(&rewrite.backup_path).unwrap(),
            rewrite.original
        );
        assert_mode(&rewrite.path, 0o640);
        assert_mode(&rewrite.backup_path, 0o600);
    }

    // Unix mode preservation; Windows private rewrite/rollback tests below.
    #[cfg(unix)]
    #[test]
    fn uncertain_publication_keeps_external_bytes_and_backup_even_on_first_write() {
        let dir = tempdir().unwrap();
        let mut rewrite = rewrite_fixture(dir.path(), "config.toml");
        set_mode(&mut rewrite);
        let error = write_rewrites_with(
            std::slice::from_ref(&rewrite),
            |_| {},
            |path, _, _| {
                fixture_write(path, "external edit")?;
                Err(std::io::Error::other("injected write failure"))
            },
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("uncertain publication state"), "{message}");
        assert!(
            message.contains(&rewrite.backup_path.display().to_string()),
            "{message}"
        );
        assert_eq!(fs::read_to_string(&rewrite.path).unwrap(), "external edit");
        assert_eq!(
            fs::read_to_string(&rewrite.backup_path).unwrap(),
            rewrite.original
        );
        assert_mode(&rewrite.path, 0o640);
        assert_mode(&rewrite.backup_path, 0o600);
    }

    // Unix mode preservation; Windows private rewrite/rollback tests below.
    #[cfg(unix)]
    #[test]
    fn later_roster_edit_between_planning_and_commit_survives_and_rolls_back_prefix() {
        let dir = tempdir().unwrap();
        let mut rewrites = [
            rewrite_fixture(dir.path(), "config.toml"),
            rewrite_fixture(dir.path(), "roster.toml"),
        ];
        for rewrite in &mut rewrites {
            set_mode(rewrite);
        }
        let error = write_rewrites_with(
            &rewrites,
            |i| {
                if i == 1 {
                    fixture_write(&rewrites[1].path, "# external edit\n[chains]\nfixer = []\n")
                        .unwrap();
                }
            },
            mv_core::atomic::write_atomic_with_mode,
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("changed since migration planning"),
            "{message}"
        );
        assert!(message.contains("restored the 1 file(s)"), "{message}");
        assert_eq!(
            fs::read_to_string(&rewrites[0].path).unwrap(),
            rewrites[0].original
        );
        assert_eq!(
            fs::read_to_string(&rewrites[1].path).unwrap(),
            "# external edit\n[chains]\nfixer = []\n"
        );
        for rewrite in rewrites {
            assert!(!rewrite.backup_path.exists());
            assert_mode(&rewrite.path, 0o640);
        }
    }

    #[test]
    fn replacement_inode_with_identical_bytes_is_refused() {
        let dir = tempdir().unwrap();
        let rewrite = rewrite_fixture(dir.path(), "roster.toml");
        mv_core::atomic::write_atomic(&rewrite.path, rewrite.original.as_bytes()).unwrap();
        let before = snapshot(&[&rewrite.path]);
        let error = write_rewrites(std::slice::from_ref(&rewrite)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed since migration planning"),
            "{error}"
        );
        assert_eq!(snapshot(&[&rewrite.path]), before);
        assert!(!rewrite.backup_path.exists());
    }

    #[test]
    fn outside_config_and_roster_symlinks_are_allowed_but_duplicate_targets_refuse() {
        let dir = tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        fs::create_dir(&dotfiles).unwrap();
        let mut rewrites = [
            rewrite_fixture(&dotfiles, "config.toml"),
            rewrite_fixture(&dotfiles, "roster.toml"),
        ];
        for (i, rewrite) in rewrites.iter_mut().enumerate() {
            let named = dir.path().join(format!("project-{i}/.multiverse"));
            fs::create_dir_all(&named).unwrap();
            let link = named.join("linked.toml");
            symlink(&rewrite.path, &link).unwrap();
            rewrite.path = link;
            rewrite.backup_path = backup_path_for(&rewrite.path);
        }
        let mut duplicate = rewrites[0].clone();
        duplicate.path = dir.path().join("alias.toml");
        symlink(&rewrites[0].path, &duplicate.path).unwrap();
        duplicate.backup_path = backup_path_for(&duplicate.path);
        let error = write_rewrites(&[rewrites[0].clone(), duplicate]).unwrap_err();
        assert!(error.to_string().contains("duplicate canonical"), "{error}");
        assert!(!rewrites[0].backup_path.exists());
        write_rewrites(&rewrites).unwrap();
        for rewrite in rewrites {
            assert!(rewrite
                .path
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(fs::read_to_string(&rewrite.path).unwrap(), rewrite.migrated);
            assert_eq!(
                fs::read_to_string(&rewrite.backup_path).unwrap(),
                rewrite.original
            );
        }
    }

    #[test]
    fn link_to_a_directory_is_refused_without_backup() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("config.toml");
        #[cfg(unix)]
        symlink(dir.path(), &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(dir.path(), &link).unwrap();
        let error = migrate_file(&link).unwrap_err();
        assert!(error.to_string().contains("regular file"), "{error}");
        assert!(!backup_path_for(&link).exists());
    }

    #[cfg(windows)]
    fn assert_private(path: &Path) {
        let mut file = mv_core::secure_open::open_private_regular(path).unwrap();
        // Reopen for write too: the Unix mode requested of the Windows writer
        // must not turn a formerly read-only source into an unreadable backup.
        let write = fs::OpenOptions::new().write(true).open(path).unwrap();
        use std::io::Read;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        drop(write);
    }

    /// Fails if a public source's ACL is retained, the backup is public, the
    /// source invents Unix permissions, or source identity changes when read.
    /// Stored-list validation works on administrator CI as well as normal users.
    #[cfg(windows)]
    #[test]
    fn windows_rewrites_and_backups_are_private_and_user_owned() {
        let dir = tempdir().unwrap();
        let mut rewrites = [
            rewrite_fixture(dir.path(), "config.toml"),
            rewrite_fixture(dir.path(), "roster.toml"),
        ];
        for rewrite in &mut rewrites {
            crate::load::set_fixture_acl(
                &rewrite.path,
                "O:@USER@D:P(A;;FR;;;@USER@)(A;;FA;;;BA)(A;;FA;;;SY)(A;;FR;;;WD)",
            );
            assert!(mv_core::secure_open::open_private_regular(&rewrite.path).is_err());
            rewrite.source = read_source(&rewrite.path).unwrap().1;
            assert_eq!(read_source(&rewrite.path).unwrap().1, rewrite.source);
        }
        write_rewrites(&rewrites).unwrap();
        for rewrite in &rewrites {
            assert_eq!(fs::read_to_string(&rewrite.path).unwrap(), rewrite.migrated);
            assert_eq!(
                fs::read_to_string(&rewrite.backup_path).unwrap(),
                rewrite.original
            );
            assert_private(&rewrite.path);
            assert_private(&rewrite.backup_path);
            assert_ne!(read_source(&rewrite.path).unwrap().1, rewrite.source);
        }
    }

    /// Fails if either failure position leaves a migrated prefix, loses its
    /// original bytes, leaks a backup, or restores a loose list. The after-write
    /// case represents the Windows post-publication error, not directory fsync.
    #[cfg(windows)]
    #[test]
    fn windows_failures_before_and_after_publication_restore_private_files() {
        for fail_on in [0, 1] {
            for after in [false, true] {
                let dir = tempdir().unwrap();
                let rewrites = [
                    rewrite_fixture(dir.path(), "config.toml"),
                    rewrite_fixture(dir.path(), "roster.toml"),
                ];
                let mut calls = 0;
                let error = write_rewrites_with(
                    &rewrites,
                    |_| {},
                    |path, bytes, mode| {
                        let call = calls;
                        calls += 1;
                        if call == fail_on && !after {
                            return Err(std::io::Error::other("injected before publication"));
                        }
                        mv_core::atomic::write_atomic_with_mode(path, bytes, mode)?;
                        if call == fail_on {
                            return Err(std::io::Error::other("injected after publication"));
                        }
                        Ok(())
                    },
                )
                .unwrap_err();
                assert!(error.to_string().contains("injected"), "{error}");
                for rewrite in &rewrites {
                    assert_eq!(fs::read_to_string(&rewrite.path).unwrap(), rewrite.original);
                    assert!(!rewrite.backup_path.exists());
                    assert_private(&rewrite.path);
                }
            }
        }
    }

    /// Fails if failed restoration or an ambiguous external write loses the
    /// original backup, overwrites outside bytes, or omits recovery information.
    #[cfg(windows)]
    #[test]
    fn windows_uncertain_publication_and_failed_restore_keep_private_backups() {
        for external in [false, true] {
            let dir = tempdir().unwrap();
            let rewrite = rewrite_fixture(dir.path(), "config.toml");
            let error = write_rewrites_with(
                std::slice::from_ref(&rewrite),
                |_| {},
                |path, bytes, mode| {
                    if external {
                        fs::write(path, "external edit")?;
                    } else {
                        if bytes == rewrite.original.as_bytes() {
                            return Err(std::io::Error::other("injected rollback failure"));
                        }
                        mv_core::atomic::write_atomic_with_mode(path, bytes, mode)?;
                    }
                    Err(std::io::Error::other("injected write failure"))
                },
            )
            .unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains(if external {
                    "uncertain publication state"
                } else {
                    "rollback incomplete"
                }),
                "{message}"
            );
            assert!(message.contains(&rewrite.backup_path.display().to_string()));
            assert_eq!(
                fs::read_to_string(&rewrite.path).unwrap(),
                if external {
                    "external edit"
                } else {
                    &rewrite.migrated
                }
            );
            assert_eq!(
                fs::read_to_string(&rewrite.backup_path).unwrap(),
                rewrite.original
            );
            assert_private(&rewrite.backup_path);
        }
    }

    /// Fails if a later edit is overwritten or earlier files are not restored
    /// privately when the live-byte check catches that edit under the locks.
    #[cfg(windows)]
    #[test]
    fn windows_later_edit_survives_and_rolls_back_the_prefix() {
        let dir = tempdir().unwrap();
        let rewrites = [
            rewrite_fixture(dir.path(), "config.toml"),
            rewrite_fixture(dir.path(), "roster.toml"),
        ];
        let error = write_rewrites_with(
            &rewrites,
            |index| {
                if index == 1 {
                    fs::write(&rewrites[1].path, "external edit").unwrap();
                }
            },
            mv_core::atomic::write_atomic_with_mode,
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("changed since migration planning"));
        assert_eq!(
            fs::read_to_string(&rewrites[0].path).unwrap(),
            rewrites[0].original
        );
        assert_eq!(
            fs::read_to_string(&rewrites[1].path).unwrap(),
            "external edit"
        );
        for rewrite in &rewrites {
            assert!(!rewrite.backup_path.exists());
            assert_private(&rewrite.path);
        }
    }

    #[test]
    fn library_migration_waits_for_a_roster_sidecar_and_refuses_a_stale_plan() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = tempdir().unwrap();
        let rewrite = rewrite_fixture(dir.path(), "roster.toml");
        let sidecar = rewrite.path.with_file_name("roster.toml.lock");
        let guard = mv_core::lock::acquire_default(&sidecar, "test roster writer").unwrap();
        let worker_rewrite = rewrite.clone();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            entered_tx.send(()).unwrap();
            result_tx.send(write_rewrites(&[worker_rewrite])).unwrap();
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let early = result_rx.recv_timeout(Duration::from_millis(150));
        fixture_write(&rewrite.path, "# cooperating edit\n[chains]\nfixer = []\n").unwrap();
        drop(guard);
        let result = early.as_ref().ok().cloned().unwrap_or_else(|| {
            result_rx
                .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
                .unwrap()
        });
        worker.join().unwrap();
        assert!(early.is_err(), "library migration bypassed the roster lock");
        let error = result.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed since migration planning"),
            "{error}"
        );
        assert_eq!(
            fs::read_to_string(&rewrite.path).unwrap(),
            "# cooperating edit\n[chains]\nfixer = []\n"
        );
        assert!(!rewrite.backup_path.exists());
    }
}
