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

use toml_edit::{DocumentMut, Item, Key, Table, Value};

use crate::error::ConfigError;
use crate::roles::Role;

/// One renamed key: where it was, and what it became.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleKeyRename {
    /// The table that held the key, e.g. `"roles"` or
    /// `"projects.example.chains"`.
    pub location: String,
    /// The retired key or role name, exactly as it was on disk.
    pub old_key: String,
    /// The current key or role name it was rewritten to.
    pub new_key: String,
}

/// What [`migrate_role_keys`] did. Empty means the document already
/// used only current role keys — a no-op migration is not an error,
/// since re-running the migrator against an already-migrated file (or
/// one that never had the old keys) must be safe (`architecture.md`
/// calls this "one-shot", not "run exactly once ever").
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Every rewrite this run made, in the order they were found.
    pub renames: Vec<RoleKeyRename>,
}

impl MigrationReport {
    /// True when nothing was rewritten — see this struct's own doc for
    /// why that is a normal, non-error outcome.
    pub fn is_empty(&self) -> bool {
        self.renames.is_empty()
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
/// run). A key already spelled the current way is left alone, so
/// running this twice is a no-op the second time.
pub fn migrate_role_keys(doc: &mut DocumentMut) -> MigrationReport {
    let mut report = MigrationReport::default();

    if let Some(roles) = doc.get_mut("roles").and_then(Item::as_table_mut) {
        rename_role_keys_in(roles, "roles", &mut report);
    }

    // `roster.toml`'s shape: `[chains]` at the document root.
    if let Some(chains) = doc.get_mut("chains").and_then(Item::as_table_mut) {
        rename_role_keys_in(chains, "chains", &mut report);
    }

    // The global config's shape: `[projects.<name>.chains]`.
    if let Some(projects) = doc.get_mut("projects").and_then(Item::as_table_mut) {
        let project_names: Vec<String> = projects.iter().map(|(k, _)| k.to_string()).collect();
        for name in project_names {
            let chains = projects
                .get_mut(&name)
                .and_then(Item::as_table_mut)
                .and_then(|project| project.get_mut("chains"))
                .and_then(Item::as_table_mut);
            if let Some(chains) = chains {
                rename_role_keys_in(chains, &format!("projects.{name}.chains"), &mut report);
            }
        }
    }

    // `[accounts.<name>].roles_allowed` names roles as array VALUES,
    // not keys — the one place in the schema that does.
    if let Some(accounts) = doc.get_mut("accounts").and_then(Item::as_table_mut) {
        let account_names: Vec<String> = accounts.iter().map(|(k, _)| k.to_string()).collect();
        for name in account_names {
            if let Some(account) = accounts.get_mut(&name).and_then(Item::as_table_mut) {
                rename_roles_allowed_values_in(account, &name, &mut report);
            }
        }
    }

    report
}

fn rename_role_keys_in(table: &mut Table, location: &str, report: &mut MigrationReport) {
    // Decide the renames first, exactly as before: a retired key with
    // no current-spelling sibling already present gets renamed; one
    // that does (a half-done hand edit) is left alone for a human to
    // resolve.
    let mut rename_for: BTreeMap<String, &'static str> = BTreeMap::new();
    for role in Role::ALL {
        let old = role.legacy_config_key();
        let new = role.config_key();
        if old == new || !table.contains_key(old) || table.contains_key(new) {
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
    // survive untouched.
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
    for (old_key, item) in entries {
        match rename_for.get(old_key.get()) {
            Some(&new) => {
                let new_key = Key::new(new).with_leaf_decor(old_key.leaf_decor().clone());
                table.insert_formatted(&new_key, item);
                report.renames.push(RoleKeyRename {
                    location: location.to_string(),
                    old_key: old_key.get().to_string(),
                    new_key: new.to_string(),
                });
            }
            None => {
                table.insert_formatted(&old_key, item);
            }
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
/// both spellings is left alone rather than guessed at — a human
/// needs to resolve that by hand, same as a half-renamed table would.
fn rename_roles_allowed_values_in(
    account: &mut Table,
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
/// replacement through [`mv_core::atomic::write_atomic`] (same-directory
/// temp file, fsync, rename), so a kill or ENOSPC mid-write leaves `path`
/// exactly as it was, never truncated (finding 5). A symlinked `path`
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
    let original = fs::read_to_string(path)
        .map_err(|e| ConfigError::at(path, format!("could not read: {e}")))?;
    let mut doc: DocumentMut = original
        .parse()
        .map_err(|e| ConfigError::at(path, format!("malformed TOML: {e}")))?;

    let report = migrate_role_keys(&mut doc);
    if report.is_empty() {
        return Ok((report, None));
    }
    let rewrite = Rewrite {
        path: path.to_path_buf(),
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

/// `rendered` — `original` parsed with `toml_edit`, edited, and
/// rendered — with `original`'s line endings put back. `toml_edit` writes
/// every line break as `\n` whatever it parsed, so a CRLF file would
/// otherwise come back with every line changed, not just the edited ones.
/// A file whose every line break is `\r\n` gets them all back, new lines
/// included; an LF-only file is returned as rendered. `None` when
/// `original` mixes `\r\n` and bare `\n`: no single ending reproduces
/// it, so each config writer refuses rather than normalising it.
///
/// Shared by every targeted config writer in this tree — `config
/// migrate`, `onboard`'s merge, and `projects rename` — so all three keep
/// or refuse line endings the same way.
pub fn restore_line_endings(original: &str, rendered: String) -> Option<String> {
    let crlf = original.matches("\r\n").count();
    if crlf == 0 {
        return Some(rendered);
    }
    if crlf == original.matches('\n').count() {
        return Some(rendered.replace("\r\n", "\n").replace('\n', "\r\n"));
    }
    None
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

/// Applies every [`Rewrite`] as one all-or-nothing step (card
/// `20261221-b-888ed4`): a multi-file migration used to rewrite the
/// global config before it ever looked at a later roster's backup path,
/// so a collision there left the fleet half-migrated.
///
/// Every precondition is checked before the first write: each `path`
/// resolves (symlinks followed, so a linked config stays a link and its
/// target is what changes), and each backup path is free — nothing at it,
/// not even a dangling symlink, and no two rewrites share one. Only then
/// is each file backed up and atomically replaced, in order. If a write
/// still fails partway (ENOSPC, a permission change, a racing creator of
/// a backup path), every file this call already replaced is restored to
/// its original bytes and every backup it created is removed, so the
/// error leaves the set as it found it. A restore that itself fails keeps
/// that file's backup and says so in the error.
pub fn write_rewrites(rewrites: &[Rewrite]) -> Result<(), ConfigError> {
    let mut targets = Vec::with_capacity(rewrites.len());
    for (i, rewrite) in rewrites.iter().enumerate() {
        let target = fs::canonicalize(&rewrite.path)
            .map_err(|e| ConfigError::at(&rewrite.path, format!("could not resolve: {e}")))?;
        let backup = &rewrite.backup_path;
        if backup.symlink_metadata().is_ok()
            || rewrites[..i].iter().any(|r| &r.backup_path == backup)
        {
            return Err(ConfigError::at(backup, BACKUP_EXISTS));
        }
        targets.push(target);
    }

    for (i, (rewrite, target)) in rewrites.iter().zip(&targets).enumerate() {
        if let Err(error) = apply_rewrite(rewrite, target) {
            let failures = roll_back(&rewrites[..i], &targets[..i]);
            return Err(with_rollback_note(error, i, &failures));
        }
    }
    Ok(())
}

fn apply_rewrite(rewrite: &Rewrite, target: &Path) -> Result<(), ConfigError> {
    let backup = &rewrite.backup_path;
    if let Err(e) =
        mv_core::atomic::create_owner_read_write_only(backup, rewrite.original.as_bytes())
    {
        // `AlreadyExists` means something else created it since the
        // check above: it is not ours to remove. Any other error came
        // after our own exclusive create, so the partial copy is ours.
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(ConfigError::at(backup, BACKUP_EXISTS));
        }
        let _ = fs::remove_file(backup);
        return Err(ConfigError::at(
            backup,
            format!("could not write backup: {e}"),
        ));
    }
    if let Err(e) = mv_core::atomic::write_atomic(target, rewrite.migrated.as_bytes()) {
        let _ = fs::remove_file(backup);
        return Err(ConfigError::at(
            &rewrite.path,
            format!("could not write migrated {}: {e}", rewrite.noun),
        ));
    }
    Ok(())
}

/// Restores each already-applied rewrite, newest first. Returns one line
/// per file that could not be restored; its backup is kept.
fn roll_back(applied: &[Rewrite], targets: &[PathBuf]) -> Vec<String> {
    let mut failures = Vec::new();
    for (rewrite, target) in applied.iter().zip(targets).rev() {
        match mv_core::atomic::write_atomic(target, rewrite.original.as_bytes()) {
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
    if applied == 0 {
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
/// projects whose rosters resolve to the same file yield it once, under
/// the first spelling, so a migration never plans one file twice.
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
        if crate::placeholder::is_placeholder(path) || !path.starts_with('/') {
            continue;
        }
        let roster_path = Path::new(path).join(".multiverse").join("roster.toml");
        if !roster_path.is_file() {
            continue;
        }
        let resolved = fs::canonicalize(&roster_path).unwrap_or_else(|_| roster_path.clone());
        if !seen.contains(&resolved) {
            seen.push(resolved);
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
    let content = fs::read_to_string(path)
        .map_err(|e| ConfigError::at(path, format!("could not read: {e}")))?;
    let roster_paths = discover_project_roster_paths(&content);

    // Plan every file before writing any (card `20261221-b-888ed4`): an
    // unreadable or malformed roster, or one whose backup path is taken,
    // must refuse before the global config changes.
    let mut rewrites = Vec::new();
    let (config_report, config_rewrite) = plan_pre_rename(path)?;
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
    fn roles_allowed_with_both_spellings_present_is_left_alone() {
        let input = "[accounts.local]\nroles_allowed = [\"fixer\", \"builder\"]\n";
        let mut doc: DocumentMut = input.parse().unwrap();
        let report = migrate_role_keys(&mut doc);

        assert!(report.is_empty());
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
        fs::write(&path, original).unwrap();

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
        fs::write(&path, "[roles.fixer]\nwrite_scope = \"declared\"\n").unwrap();

        let backup = dir.path().join("config.toml.pre-rename");
        fs::write(&backup, "the pre-cutover original, from an earlier run").unwrap();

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
        fs::write(&path, "[roles.builder]\nwrite_scope = \"declared\"\n").unwrap();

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
        fs::write(&path, original).unwrap();

        migrate_file(&path).unwrap();

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|name| name != "config.toml" && name != "config.toml.pre-rename")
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
        fs::write(
            with_roster.join(".multiverse").join("roster.toml"),
            "[chains]\n",
        )
        .unwrap();

        let config = format!(
            r#"
[projects.has-one]
path = "{with_roster}"

[projects.has-none]
path = "{without_roster}"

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
        fs::write(
            project_root.join(".multiverse").join("roster.toml"),
            "[chains]\nfixer = [\"claude-work\"]\n",
        )
        .unwrap();

        let config_path = dir.path().join("config.toml");
        fs::write(
            &config_path,
            format!(
                "[roles.fixer]\nwrite_scope = \"declared\"\n\n[projects.example]\npath = \"{path}\"\n",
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
        fs::write(&path, COMBINED_FIXTURE).unwrap();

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
        fs::write(&path, &crlf).unwrap();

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
        fs::write(&path, mixed).unwrap();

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
        fs::write(&path, &bytes).unwrap();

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
        fs::write(&path, bytes).unwrap();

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
    #[cfg(unix)]
    fn migrate_file_keeps_a_symlinked_config_a_symlink() {
        let dir = tempdir().unwrap();
        let real_dir = dir.path().join("dotfiles");
        fs::create_dir(&real_dir).unwrap();
        let target = real_dir.join("config.toml");
        let original = "[roles.fixer]\nwrite_scope = \"declared\"\n";
        fs::write(&target, original).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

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
            fs::write(&roster, "[chains]\nfixer = [\"claude-work\"]\n").unwrap();
            rosters.push(roster);
        }
        let config = dir.join("config.toml");
        fs::write(
            &config,
            format!(
                "[roles.fixer]\nwrite_scope = \"declared\"\n\n\
                 [projects.alpha]\npath = \"{}\"\n\n[projects.beta]\npath = \"{}\"\n",
                dir.join("alpha").display(),
                dir.join("beta").display(),
            ),
        )
        .unwrap();
        let beta = rosters.pop().unwrap();
        let alpha = rosters.pop().unwrap();
        (config, alpha, beta)
    }

    /// Each file's bytes and, on Unix, its inode: an atomic replace
    /// changes the inode even when a rollback restores the bytes, so an
    /// equal snapshot proves the file was never written at all.
    fn snapshot(paths: &[&Path]) -> Vec<(Vec<u8>, u64)> {
        paths
            .iter()
            .map(|p| (fs::read(p).unwrap(), inode(p)))
            .collect()
    }

    #[cfg(unix)]
    fn inode(path: &Path) -> u64 {
        std::os::unix::fs::MetadataExt::ino(&fs::metadata(path).unwrap())
    }

    #[cfg(not(unix))]
    fn inode(_path: &Path) -> u64 {
        0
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
        fs::write(&taken, "an earlier generation").unwrap();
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
        fs::write(&beta, "[chains\nfixer = [\"claude-work\"]\n").unwrap();
        let before = snapshot(&[&config, &alpha, &beta]);

        let err = migrate_file_and_project_rosters(&config).unwrap_err();

        assert!(err.to_string().contains("malformed TOML"), "{err}");
        assert_eq!(snapshot(&[&config, &alpha, &beta]), before);
        assert!(!dir.path().join("config.toml.pre-rename").exists());
        assert!(!alpha.with_file_name("roster.toml.pre-rename").exists());
    }

    /// A write that fails after earlier files were already replaced
    /// restores them and removes every backup this call created. The
    /// failure is a read-only directory for the last file's temp file,
    /// with its backup placed somewhere writable so the backup succeeds
    /// and the live write is what fails. Revert check: drop `roll_back`
    /// and the first file stays migrated.
    #[test]
    #[cfg(unix)]
    fn a_failed_later_write_restores_every_earlier_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let first = dir.path().join("config.toml");
        fs::write(&first, "[roles.fixer]\n").unwrap();
        let locked_dir = dir.path().join("locked");
        fs::create_dir(&locked_dir).unwrap();
        let second = locked_dir.join("roster.toml");
        fs::write(&second, "[chains]\nfixer = []\n").unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o500)).unwrap();
        // Root ignores directory permissions; nothing to prove there.
        let writable = fs::write(locked_dir.join("probe"), b"").is_ok();
        if writable {
            fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }

        let rewrites = [
            Rewrite {
                path: first.clone(),
                backup_path: dir.path().join("config.toml.pre-rename"),
                original: "[roles.fixer]\n".into(),
                migrated: "[roles.builder]\n".into(),
                noun: "config",
            },
            Rewrite {
                path: second.clone(),
                backup_path: dir.path().join("roster.toml.pre-rename"),
                original: "[chains]\nfixer = []\n".into(),
                migrated: "[chains]\nbuilder = []\n".into(),
                noun: "roster",
            },
        ];
        let err = write_rewrites(&rewrites).unwrap_err();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let message = err.to_string();
        assert!(
            message.contains("could not write migrated roster"),
            "{message}"
        );
        assert!(message.contains("restored the 1 file(s)"), "{message}");
        assert_eq!(fs::read_to_string(&first).unwrap(), "[roles.fixer]\n");
        assert_eq!(
            fs::read_to_string(&second).unwrap(),
            "[chains]\nfixer = []\n"
        );
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["config.toml", "locked"], "backups removed");
    }

    #[test]
    fn two_rewrites_sharing_a_backup_path_refuse_before_writing() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a.toml");
        let b = dir.path().join("b.toml");
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        let shared = dir.path().join("shared.bak");
        let rewrite = |path: &Path, original: &str| Rewrite {
            path: path.to_path_buf(),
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
        fs::write(root.join(".multiverse/roster.toml"), "[chains]\n").unwrap();
        let config = format!(
            "[projects.one]\npath = \"{0}\"\n\n[projects.two]\npath = \"{0}\"\n",
            root.display()
        );

        let found = discover_project_roster_paths(&config);

        assert_eq!(found, vec![root.join(".multiverse/roster.toml")]);
    }
}
