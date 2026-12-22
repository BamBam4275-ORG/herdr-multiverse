//! Port of Python's `herdr.ensure_codex_trusted` (`herdr.py:234-316`),
//! called from [`crate::runner::dispatch`] immediately before a Codex
//! seat is launched.
//!
//! Codex has no launch flag that skips its own interactive
//! directory-trust prompt, so the trust entries it would otherwise ask
//! about are written straight into that seat's `CODEX_HOME/config.toml`
//! first. Existing trusted entries are left alone, a missing project
//! table is appended, and an explicit, conflicting `trust_level` refuses
//! the launch rather than silently overriding a human's prior decision.
//!
//! Python hand-splices new `[projects."<path>"]` blocks into the file's
//! text to avoid disturbing anything else in it. This port uses
//! `toml_edit::DocumentMut` instead — the same format-preserving approach
//! `mv_config::edit` already uses for `config.toml`'s own targeted
//! edits — which keeps every comment and existing table untouched and
//! only appends what is missing, without hand-rolling TOML string
//! escaping or line-splicing.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, Item, Table};

/// Everything that can go wrong persisting Codex trust.
#[derive(Debug, thiserror::Error)]
pub enum CodexTrustError {
    /// `config.toml` exists but is not valid TOML.
    #[error("cannot parse {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml_edit::TomlError,
    },
    /// The `projects` key (or one project's own entry) exists but is not
    /// a TOML table.
    #[error("Codex projects table in {0} is not a table")]
    NotATable(PathBuf),
    /// An existing entry for `path` has a `trust_level` other than
    /// `"trusted"` — refused rather than silently overridden.
    #[error("Codex project {path:?} is explicitly not trusted")]
    ExplicitlyUntrusted { path: PathBuf },
    /// Could not acquire the exclusive lock on `config.toml`.
    #[error(transparent)]
    Lock(#[from] mv_core::lock::LockError),
    /// Any other filesystem failure reading or writing `config.toml`.
    #[error(transparent)]
    Io(#[from] io::Error),
}

const CONFIG_FILENAME: &str = "config.toml";

/// Persist `trust_level = "trusted"` for `worktree` and `project_root` in
/// the Codex `config.toml` under `config_dir`, creating `config_dir` if
/// it does not already exist.
///
/// Both paths are canonicalized before use, so the same worktree reached
/// two different ways (a symlinked `/tmp`, say) collapses to one entry —
/// and a reader-mode dispatch, where `worktree == project_root`, writes
/// only one. Resolves a symlinked config before locking and writing,
/// refusing a dangling link. Holds an exclusive `.<target filename>.lock`
/// beside the target for the duration (`.config.toml.lock` for a regular
/// config), so concurrent launches through aliases share the same lock.
pub fn ensure_codex_trusted(
    config_dir: &Path,
    worktree: &Path,
    project_root: &Path,
) -> Result<(), CodexTrustError> {
    fs::create_dir_all(config_dir)?;
    let config_path = config_dir.join(CONFIG_FILENAME);
    // Resolve before locking so aliases share the target's lock and an
    // atomic write replaces the target, preserving the operator's link.
    let config_path = if config_path.is_symlink() {
        let target = fs::read_link(&config_path)?;
        fs::canonicalize(&config_path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot resolve symlink {} -> {}: {error}",
                    config_path.display(),
                    target.display()
                ),
            )
        })?
    } else {
        fs::canonicalize(config_dir)?.join(CONFIG_FILENAME)
    };
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(config_path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} has no file name", config_path.display()),
        )
    })?);
    lock_name.push(".lock");
    let lock_path = config_path.with_file_name(lock_name);

    let _guard = mv_core::lock::acquire_default(&lock_path, "codex-trust")?;

    let mut paths: Vec<PathBuf> = Vec::new();
    for path in [project_root, worktree] {
        let resolved = fs::canonicalize(path)?;
        if !paths.contains(&resolved) {
            paths.push(resolved);
        }
    }

    let text = match fs::read_to_string(&config_path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let mut doc: DocumentMut = text.parse().map_err(|source| CodexTrustError::Parse {
        path: config_path.clone(),
        source,
    })?;

    let projects = doc
        .entry("projects")
        .or_insert_with(|| Item::Table(Table::new()))
        .as_table_like_mut()
        .ok_or_else(|| CodexTrustError::NotATable(config_path.clone()))?;

    let mut changed = false;
    for path in &paths {
        let key = path.to_string_lossy().into_owned();
        match projects.get_mut(&key) {
            Some(item) => {
                let project = item
                    .as_table_like_mut()
                    .ok_or_else(|| CodexTrustError::NotATable(config_path.clone()))?;
                match project.get("trust_level").and_then(Item::as_str) {
                    Some("trusted") => {}
                    Some(_) => {
                        return Err(CodexTrustError::ExplicitlyUntrusted { path: path.clone() })
                    }
                    None => {
                        project.insert("trust_level", Item::Value("trusted".into()));
                        changed = true;
                    }
                }
            }
            None => {
                let mut table = Table::new();
                table.insert("trust_level", Item::Value("trusted".into()));
                projects.insert(&key, Item::Table(table));
                changed = true;
            }
        }
    }

    if !changed {
        return Ok(());
    }

    // Unlike Python (which preserves an existing `config.toml`'s own
    // mode, falling back to `mkstemp`'s default of `0600` for a brand
    // new one), this always writes at `0600`: `mv_core::atomic::
    // write_atomic` is the one atomic-write helper every other store in
    // this workspace already uses, and a seat's Codex config is exactly
    // the kind of file that should not be group/world-readable regardless
    // of what mode it happened to have before. Not exercised by Python's
    // own `ensure_codex_trusted` test, which only covers content/
    // idempotency — see this task's `result.md`.
    mv_core::atomic::write_atomic(&config_path, doc.to_string().as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds_entries_for_both_paths_without_disturbing_unrelated_content() {
        let home = tempfile::tempdir().unwrap();
        let config_path = home.path().join("config.toml");
        let existing = tempfile::tempdir().unwrap();
        let existing_resolved = fs::canonicalize(existing.path()).unwrap();
        fs::write(
            &config_path,
            format!(
                "model = \"preserve-me\"\n\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                existing_resolved.display()
            ),
        )
        .unwrap();

        let project = tempfile::tempdir().unwrap();
        let lane = tempfile::tempdir().unwrap();

        ensure_codex_trusted(home.path(), lane.path(), project.path()).unwrap();

        let rendered = fs::read_to_string(&config_path).unwrap();
        assert!(rendered.contains("model = \"preserve-me\""));
        let doc: DocumentMut = rendered.parse().unwrap();
        let projects = doc["projects"].as_table().unwrap();
        for path in [existing.path(), project.path(), lane.path()] {
            let resolved = fs::canonicalize(path).unwrap();
            let key = resolved.to_string_lossy().into_owned();
            assert_eq!(
                projects[key.as_str()]["trust_level"].as_str(),
                Some("trusted"),
                "{key} missing or untrusted in {rendered}"
            );
        }
    }

    #[test]
    fn a_second_call_is_a_byte_identical_no_op() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let lane = tempfile::tempdir().unwrap();

        ensure_codex_trusted(home.path(), lane.path(), project.path()).unwrap();
        let first = fs::read(home.path().join("config.toml")).unwrap();
        ensure_codex_trusted(home.path(), lane.path(), project.path()).unwrap();
        let second = fs::read(home.path().join("config.toml")).unwrap();

        assert_eq!(first, second);
    }

    #[test]
    fn a_reader_dispatch_with_one_path_adds_exactly_one_entry() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();

        ensure_codex_trusted(home.path(), project.path(), project.path()).unwrap();

        let rendered = fs::read_to_string(home.path().join("config.toml")).unwrap();
        let doc: DocumentMut = rendered.parse().unwrap();
        assert_eq!(doc["projects"].as_table().unwrap().len(), 1);
    }

    #[test]
    fn refuses_an_explicit_untrusted_entry_rather_than_overriding_it() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("config.toml"),
            format!(
                "[projects.\"{}\"]\ntrust_level = \"untrusted\"\n",
                fs::canonicalize(project.path()).unwrap().display()
            ),
        )
        .unwrap();

        let err = ensure_codex_trusted(home.path(), project.path(), project.path()).unwrap_err();
        assert!(matches!(err, CodexTrustError::ExplicitlyUntrusted { .. }));
        // Refused before any write — the file on disk is untouched.
        let rendered = fs::read_to_string(home.path().join("config.toml")).unwrap();
        assert!(rendered.contains("\"untrusted\""));
    }

    #[test]
    fn creates_config_dir_and_file_when_neither_exists() {
        let home = tempfile::tempdir().unwrap();
        let config_dir = home.path().join("nested").join("codex-home");
        let project = tempfile::tempdir().unwrap();

        ensure_codex_trusted(&config_dir, project.path(), project.path()).unwrap();

        assert!(config_dir.join("config.toml").exists());
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_store_updates_target_and_keeps_link_and_private_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let root = mv_core::test_support::private_tempdir();
        let home = root.path().join("seat");
        let dotfiles = root.path().join("dotfiles");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&dotfiles).unwrap();
        let target = dotfiles.join("seat-trust.toml");
        fs::write(&target, "# kept\nmodel = \"x\"\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let link = home.join("config.toml");
        let destination = Path::new("../dotfiles/seat-trust.toml");
        symlink(destination, &link).unwrap();
        let project = mv_core::test_support::private_tempdir();
        let lane = mv_core::test_support::private_tempdir();

        ensure_codex_trusted(&home, lane.path(), project.path()).unwrap();

        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), destination);
        assert_eq!(
            fs::canonicalize(&link).unwrap(),
            fs::canonicalize(&target).unwrap()
        );
        let rendered = fs::read_to_string(&target).unwrap();
        assert!(rendered.starts_with("# kept\nmodel = \"x\"\n"));
        let doc: DocumentMut = rendered.parse().unwrap();
        assert_eq!(doc["model"].as_str(), Some("x"));
        for path in [project.path(), lane.path()] {
            let resolved = fs::canonicalize(path).unwrap();
            let path_key = resolved.to_string_lossy();
            assert_eq!(
                doc["projects"][path_key.as_ref()]["trust_level"].as_str(),
                Some("trusted")
            );
        }
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(dotfiles.join(".seat-trust.toml.lock").is_file());
        assert!(!home.join(".config.toml.lock").exists());
    }

    #[test]
    #[cfg(unix)]
    fn dangling_store_symlink_is_refused_without_replacing_link() {
        let root = mv_core::test_support::private_tempdir();
        let link = root.path().join("config.toml");
        let destination = Path::new("missing-trust.toml");
        std::os::unix::fs::symlink(destination, &link).unwrap();
        let project = mv_core::test_support::private_tempdir();

        let error = ensure_codex_trusted(root.path(), project.path(), project.path()).unwrap_err();

        let message = error.to_string();
        assert!(message.contains("cannot resolve symlink"), "{message}");
        assert!(message.contains(link.to_str().unwrap()), "{message}");
        assert!(message.contains(destination.to_str().unwrap()), "{message}");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&link).unwrap(), destination);
        assert!(!root.path().join(destination).exists());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }
}
