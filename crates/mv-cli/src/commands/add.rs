//! `multiverse add <path> [--name NAME] [--seat SEAT] [--dry-run]`: register
//! an existing project by appending a `[projects.<name>]` table to
//! `config.toml`.
//!
//! `--seat` pins the new project to one configured seat by writing
//! `seat = "<seat>"` into that table, and nothing else: `queue` already
//! defaults to `"own"` (with `max_lanes` 2) once `seat` is set, so neither is
//! written. A seat that names no configured account is refused (exit 2)
//! before anything is read from the project path or written
//! ([`require_configured_seat`]).
//!
//! Validation (duplicate name/path checks) goes through the real
//! `mv_config::load::Config`. The write goes through
//! [`mv_config::edit::append_project`] on a `toml_edit::DocumentMut` of the
//! file's current text (card `20261206-b-699b5b`), not a hand-escaped text
//! append: `toml_edit` keeps every comment and the formatting of everything
//! it does not touch, quotes the key and path itself, and places the new
//! table under the existing `projects` table however that was spelled
//! (`[projects.x]` headers, or `projects.x.path` dotted keys). A config
//! whose `projects` is an inline table is refused rather than rewritten.
//! The edited text is re-parsed with [`mv_config::load::load_config_str`]
//! before anything is written, so a refusal at any step leaves
//! `config.toml` byte-identical.
//!
//! The write itself goes through [`mv_core::atomic::write_atomic`] (same
//! temp-file-plus-rename helper `mv_config::migrate::migrate_file` uses for
//! its own live-config write) rather than an in-place `OpenOptions::append`,
//! so a crash mid-write can never leave `config.toml` holding a truncated
//! block — the live path is always either the old bytes or the full new
//! bytes. `write_atomic` sets its temp file to mode `0600` before the
//! rename; `register` restores the config file's own prior mode afterward
//! so this write does not silently narrow permissions on a config that was
//! e.g. group-readable.

use std::path::{Path, PathBuf};

use clap::ArgMatches;
use mv_config::edit;
use mv_config::load::Config;
use toml_edit::{DocumentMut, Item, Table};

use super::doctor::{project_path, resolve_config_path};
use super::onboard::recommended_chain_lines;
use super::{is_retired_role_key_error, MIGRATE_FIX_LINE};
use crate::exit::{Failure, NEEDS_CONFIG, UNKNOWN};

/// Same fix as `start.rs`'s `print_config_load_error` (card
/// `20261102-b-5c41bb`): this file owns only this call site, so it keeps
/// its own copy rather than a cross-file shared helper.
fn print_config_load_error(message: &str) {
    println!("config error: {message}");
    if is_retired_role_key_error(message) {
        println!("{MIGRATE_FIX_LINE}");
    } else {
        println!("Run `multiverse doctor` for a full readiness check.");
    }
}

/// Refuses a `--seat` value that names no configured seat, with exit 2 —
/// the code a bad flag value gets from argument parsing, since the set of
/// valid seats is only known once the config is loaded. Every seat is an
/// `[accounts.<name>]` table (a `[seats.<name>]` table must itself name
/// one), so the accounts are the whole set.
pub(crate) fn require_configured_seat(config: &Config, seat: &str) -> Result<(), Failure> {
    if config.accounts.contains_key(seat) {
        return Ok(());
    }
    let known: Vec<&str> = config.accounts.keys().map(String::as_str).collect();
    eprintln!(
        "error: --seat {seat:?} is not a configured seat; known seats: {}",
        if known.is_empty() {
            "(none)".to_owned()
        } else {
            known.join(", ")
        }
    );
    Err(Failure::Reported(UNKNOWN))
}

/// Append a `[projects.<name>]` table naming `canonical_path` to
/// `config_path`. Shared by `add` and `new` (new calls this in-process
/// after `git init`, matching spec-cli.md §2's description of the Python
/// original: "`new`... calls `cmd_add`/`cmd_start` directly (in-process)").
///
/// The `[projects.<name>.chains]` body is `onboard`'s recommended set
/// ([`recommended_chain_lines`], `docs/ONBOARDING.md` "A recommended
/// default set"), so `add`, `new` and `onboard` write the same chains for
/// the same seats. This is an intentional break from the Python original's
/// `_cmd_add_locked` vendor-family ordering (card `20261123-b-4700bb`).
///
/// The write rereads `config_path`'s current text, adds the table with
/// [`append_project_table`], re-parses the result with
/// [`mv_config::load::load_config_str`], and only then rewrites the whole
/// file through [`mv_core::atomic::write_atomic`] — a same-directory temp
/// file, fsync, rename, directory fsync — so a crash partway through never
/// leaves the live file holding a truncated block, and a refusal at any
/// step leaves it byte-identical.
///
/// `seat`, when set, is written as `seat = "<seat>"` right after `path`;
/// the caller validates it first with [`require_configured_seat`].
///
/// Returns the rendered block (for `--dry-run` display) without reading or
/// writing `config_path` when `dry_run` is true.
pub(crate) fn register(
    config_path: &Path,
    config: &Config,
    canonical_path: &Path,
    name: &str,
    seat: Option<&str>,
    dry_run: bool,
) -> Result<String, Failure> {
    register_block(
        config_path,
        config,
        canonical_path,
        name,
        recommended_chain_lines(config),
        seat,
        dry_run,
    )
}

/// Sidecar lock `add` holds around the load/validate/append write.
/// Onboard's first-project write takes the same lock on the same path
/// (`<config>.lock`) so the two cannot interleave.
pub(crate) fn lock_config(config_path: &Path) -> Result<mv_core::lock::LockGuard, Failure> {
    let mut lock_path = config_path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = Path::new(&lock_path);
    mv_core::lock::acquire_sidecar_preserving_parent(lock_path, "config add").map_err(|error| {
        Failure::AccountSelection(format!("{error}; retry when the other add finishes"))
    })
}

/// [`register`] with the chain table body supplied by the caller rather
/// than derived here. `None` (no role has a seat) is refused rather than
/// appended as an empty table.
pub(crate) fn register_with_chains(
    config_path: &Path,
    config: &Config,
    canonical_path: &Path,
    name: &str,
    chains: Option<String>,
    dry_run: bool,
) -> Result<String, Failure> {
    register_block(
        config_path,
        config,
        canonical_path,
        name,
        chains,
        None,
        dry_run,
    )
}

fn register_block(
    config_path: &Path,
    config: &Config,
    canonical_path: &Path,
    name: &str,
    chains: Option<String>,
    seat: Option<&str>,
    dry_run: bool,
) -> Result<String, Failure> {
    reject_duplicate_project(config, canonical_path, name)?;
    let Some(chains) = chains else {
        return Err(Failure::AccountSelection(
            "No role can be served by any available account, so a chain table \
             would be empty.\nCheck `multiverse accounts` and your roles' \
             `models` tables."
                .into(),
        ));
    };
    let block = write_project_table(
        config_path,
        config,
        canonical_path,
        name,
        seat,
        Some(&chains),
        dry_run,
    )?;
    if dry_run {
        println!("Would append to {}:{block}", config_path.display());
    } else {
        println!("Added to {}:{block}", config_path.display());
    }
    Ok(block)
}

/// Like [`register_with_chains`], but `None` omits the chain table
/// instead of refusing. Used by onboard when the operator declines the
/// recommended chains. Does not print; the caller previews the returned
/// block, which is the same table rendered on its own so quotes and
/// escapes match the bytes that land in the file.
pub(crate) fn register_project(
    config_path: &Path,
    config: &Config,
    canonical_path: &Path,
    name: &str,
    chains: Option<&str>,
    dry_run: bool,
) -> Result<String, Failure> {
    reject_duplicate_project(config, canonical_path, name)?;
    write_project_table(
        config_path,
        config,
        canonical_path,
        name,
        None,
        chains,
        dry_run,
    )
}

/// Whether a configured path names the folder `canonical_path`. Windows opens
/// one folder by many spellings, `c:/code` and `C:\Code` among them, so there
/// the folder that the configured path leads to is compared.
fn names_folder(configured: &Path, canonical_path: &Path) -> bool {
    configured == canonical_path
        || (cfg!(windows) && super::canonical(configured).is_ok_and(|path| path == canonical_path))
}

fn reject_duplicate_project(
    config: &Config,
    canonical_path: &Path,
    name: &str,
) -> Result<(), Failure> {
    if config.projects.contains_key(name) {
        println!("config error: a project named {name:?} is already configured.");
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    if config
        .projects
        .values()
        .any(|project| project_path(project).is_some_and(|path| names_folder(path, canonical_path)))
    {
        println!(
            "config error: {} is already registered as a project.",
            canonical_path.display()
        );
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    Ok(())
}

/// Preview, re-parse through [`mv_config::load::load_config_str`], then
/// atomically replace `config_path`. Callers print the returned block.
fn write_project_table(
    config_path: &Path,
    config: &Config,
    canonical_path: &Path,
    name: &str,
    seat: Option<&str>,
    chains: Option<&str>,
    dry_run: bool,
) -> Result<String, Failure> {
    let path_value = canonical_path.display().to_string();
    // The displayed block is the same table rendered on its own, so the
    // preview and the `Added to` echo show exactly what lands in the file.
    let mut preview = DocumentMut::new();
    append_project_table(&mut preview, name, &path_value, seat, chains).map_err(|message| {
        Failure::Operation(format!("could not render the project block: {message}"))
    })?;
    let block = preview.to_string();

    if dry_run {
        return Ok(block);
    }

    // Resolve symlinks first: the atomic write renames a temp file over
    // its destination, and a rename onto a symlink replaces the link
    // itself. A config.toml symlinked into a dotfiles repo must keep
    // being a link, with the new bytes landing in its target.
    let resolved = super::canonical(config_path).map_err(|error| {
        Failure::Operation(format!(
            "could not resolve {}: {error}",
            config_path.display()
        ))
    })?;
    let config_path = resolved.as_path();
    #[cfg(unix)]
    let original_mode = file_mode(config_path)?;
    let text = std::fs::read_to_string(config_path).map_err(|error| {
        Failure::Operation(format!("could not read {}: {error}", config_path.display()))
    })?;
    let mut doc: DocumentMut = text.parse().map_err(|error| {
        println!(
            "config error: could not parse {}: {error}",
            config_path.display()
        );
        Failure::Reported(NEEDS_CONFIG)
    })?;
    if doc.get("projects").is_some_and(Item::is_inline_table) {
        println!(
            "config error: `projects` in {} is an inline table, so a [projects.{name}] \
             table cannot be added to it without rewriting that line.\nRewrite it as \
             one [projects.<name>] table per project, then add this project again.",
            config_path.display()
        );
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    append_project_table(&mut doc, name, &path_value, seat, chains).map_err(|message| {
        println!("config error: {message}");
        Failure::Reported(NEEDS_CONFIG)
    })?;
    let new_contents = edit::restore_line_endings(&text, doc.to_string()).ok_or_else(|| {
        Failure::Config(format!(
            "{} mixes CRLF and LF line endings; convert the file to one style and re-run",
            config_path.display()
        ))
    })?;

    // Validate before writing: the edited text must load, hold exactly the
    // projects it held before plus this one, and name this one at this path.
    let reloaded = mv_config::load::load_config_str(&new_contents, config_path);
    let valid = match &reloaded {
        Ok(reloaded) => {
            reloaded
                .projects
                .keys()
                .filter(|key| key.as_str() != name)
                .eq(config.projects.keys())
                && reloaded.projects.get(name).and_then(project_path) == Some(canonical_path)
                && reloaded.placement(name).seat.as_deref() == seat
        }
        Err(_) => false,
    };
    if !valid {
        let reason = match reloaded {
            Err(error) => error.to_string(),
            Ok(_) => format!("project {name:?} did not read back at {path_value}"),
        };
        println!(
            "config error: refusing to write {}: the edited config would not load back: {reason}",
            config_path.display()
        );
        return Err(Failure::Reported(NEEDS_CONFIG));
    }

    mv_core::atomic::write_atomic(config_path, new_contents.as_bytes()).map_err(|error| {
        Failure::Operation(format!(
            "could not write {}: {error}",
            config_path.display()
        ))
    })?;
    #[cfg(unix)]
    restore_file_mode(config_path, original_mode)?;

    Ok(block)
}

/// Adds `[projects.<name>]` (`path = <path>`, then `seat = <seat>` when
/// pinned) and, when `chains` is `Some`, its `[projects.<name>.chains]`
/// table (`chains`, rendered TOML lines, comments included) to `doc`
/// through [`edit::append_project`],
/// which refuses an existing `projects.<name>` and a non-table
/// `projects`. A missing `projects` parent is created implicit, so it
/// prints no empty `[projects]` header of its own. Each new table is
/// preceded by a blank line, the same shape the hand-written append
/// produced.
fn append_project_table(
    doc: &mut DocumentMut,
    name: &str,
    path: &str,
    seat: Option<&str>,
    chains: Option<&str>,
) -> Result<(), String> {
    let chains_table = match chains {
        Some(chains) => {
            let chains_doc: DocumentMut = format!("[chains]\n{chains}")
                .parse()
                .map_err(|error| format!("the chain table is not valid TOML: {error}"))?;
            if !chains_doc
                .trailing()
                .as_str()
                .unwrap_or("")
                .trim()
                .is_empty()
            {
                return Err("the chain table ends in a comment with no key to attach it to".into());
            }
            let Some(Item::Table(mut chains_table)) = chains_doc.into_table().remove("chains")
            else {
                return Err("the chain table did not parse as a table".into());
            };
            chains_table.set_position(None);
            chains_table.decor_mut().set_prefix("\n");
            Some(chains_table)
        }
        None => None,
    };

    let root = doc.as_table_mut();
    if !root.contains_key("projects") {
        let mut projects = Table::new();
        projects.set_implicit(true);
        root.insert("projects", Item::Table(projects));
    }
    let mut fields = vec![("path", path)];
    fields.extend(seat.map(|seat| ("seat", seat)));
    edit::append_project(doc, name, &fields).map_err(|error| error.to_string())?;
    let project = doc["projects"][name]
        .as_table_mut()
        .ok_or_else(|| format!("projects.{name} was not added as a table"))?;
    project.decor_mut().set_prefix("\n");
    if let Some(chains_table) = chains_table {
        project.insert("chains", Item::Table(chains_table));
    }
    Ok(())
}

/// `config_path`'s current permission mode, read before [`write_atomic`]
/// replaces the file — `write_atomic` always leaves its temp file at mode
/// `0600`, so the caller restores the original afterward rather than
/// silently narrowing a config that was, say, group-readable. Windows has no
/// mode: there a written config is always private to this user, SYSTEM and
/// Administrators, whatever access list it had.
///
/// [`write_atomic`]: mv_core::atomic::write_atomic
#[cfg(unix)]
fn file_mode(config_path: &Path) -> Result<u32, Failure> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(config_path)
        .map(|metadata| metadata.permissions().mode())
        .map_err(|error| {
            Failure::Operation(format!("could not stat {}: {error}", config_path.display()))
        })
}

#[cfg(unix)]
fn restore_file_mode(config_path: &Path, mode: u32) -> Result<(), Failure> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(config_path, std::fs::Permissions::from_mode(mode)).map_err(|error| {
        Failure::Operation(format!(
            "could not restore permissions on {}: {error}",
            config_path.display()
        ))
    })
}

/// Resolve `raw_path` to an existing directory, or report why not.
pub(crate) fn canonicalize_project_path(raw_path: &str) -> Result<PathBuf, Failure> {
    match super::canonical(raw_path) {
        Ok(path) if path.is_dir() => Ok(path),
        _ => {
            println!("config error: {raw_path:?} is not an existing directory.");
            Err(Failure::Reported(NEEDS_CONFIG))
        }
    }
}

/// `multiverse add`'s command handler: resolve and lock the config file,
/// load it, verify `path` is an existing git repository (a project's first
/// worktree write would otherwise fail later, far from this check), derive
/// a project name when `--name` is absent, and hand off to [`register`].
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    if !config_path.is_file() {
        println!(
            "config error: no config file found at {}\nRun `multiverse doctor` for a full readiness check.",
            config_path.display()
        );
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    let config_path =
        super::canonical(&config_path).map_err(|error| Failure::Config(error.to_string()))?;
    // A stable sidecar protects the entire load/validate/append transaction,
    // including against an editor replacing the config inode.
    let _lock = if args.get_flag("dry-run") {
        None
    } else {
        Some(lock_config(&config_path)?)
    };
    let config = mv_config::load::load_config(&config_path).map_err(|error| {
        print_config_load_error(&error.to_string());
        Failure::Reported(NEEDS_CONFIG)
    })?;

    let seat = args.get_one::<String>("seat").map(String::as_str);
    if let Some(seat) = seat {
        require_configured_seat(&config, seat)?;
    }
    let raw_path = args.get_one::<String>("path").expect("path is required");
    let dry_run = args.get_flag("dry-run");
    let canonical = canonicalize_project_path(raw_path)?;
    let git = std::process::Command::new("git")
        .args(["-C"])
        .arg(&canonical)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output();
    if !git.is_ok_and(|output| output.status.success() && output.stdout == b"true\n") {
        return Err(Failure::AccountSelection(format!(
            "{} is not a git repository. Writing roles need a git worktree to work in, and this project's first one would fail on that — minutes or days after `add` said this succeeded.\nRun `git init` in {} (or point `add` at the real repository root), then add it again.",
            canonical.display(), canonical.display()
        )));
    }

    let name = args
        .get_one::<String>("name")
        .cloned()
        .or_else(|| {
            canonical
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .ok_or_else(|| {
            Failure::Operation("could not derive a project name from the path".into())
        })?;

    register(&config_path, &config, &canonical, &name, seat, dry_run)?;
    Ok(())
}

// Shared by the add/new byte-preservation tests. Keep the expected block
// independent of the writer and its preview so a mutation cannot bless itself.
#[cfg(test)]
pub(super) const REGISTRATION_FIXTURE: &str = concat!(
    r#"# Operator's hand-formatted config
max_concurrent  =  3 # keep spacing
notes = { "z key" = 'last', first = [ 2, 1 ] } # inline table

[[registration_notes]] # array of tables
message = 'first'

[[registration_notes]]
message = "second" # keep order

[roles.scout.models]
codex = "m"

[projects."old.repo"] # quoted existing key
path  =  '"#,
    super::drive!(),
    r#"/home/op/old.repo' # literal string

[accounts."seat"]
pool = "codex:a" # unusual field order
config_dir = ""#,
    super::drive!(),
    r#"/home/op/codex"
kind = "codex"
config_dir_var = "CODEX_HOME"
# trailing operator comment
"#
);

#[cfg(test)]
pub(super) fn registration_expected(before: &str, path: &Path, seat: bool) -> String {
    let marker = "\n[accounts.\"seat\"]";
    let (head, tail) = before.split_once(marker).unwrap();
    let pin = if seat { "seat = \"seat\"\n" } else { "" };
    // A Windows path is written as a literal string, for its `\`.
    let path = path.display().to_string();
    let quote = if path.contains('\\') { '\'' } else { '"' };
    format!(
        "{head}\n[projects.\"new.repo\"]\npath = {quote}{path}{quote}\n{pin}\n[projects.\"new.repo\".chains]\n\
# Recommended set: critic off builder's vendor, artisan off the house vendor (builder's lead), read-only roles on the cheap seat first, local only last in scout and archivist.\n\
scout = [\"seat\"]\n{marker}{tail}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{drive, native_paths};

    const NEW_REPO: &str = concat!(drive!(), "/home/op/new.repo");

    #[cfg(unix)]
    #[test]
    fn lock_config_preserves_existing_directory_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = mv_core::test_support::private_tempdir();
        let parent = dir.path().join("config");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let parent = std::fs::canonicalize(parent).unwrap();
        let config_path = parent.join("config.toml");
        std::fs::write(&config_path, REGISTRATION_FIXTURE).unwrap();
        let config_path = std::fs::canonicalize(config_path).unwrap();

        let _lock = lock_config(&config_path).unwrap();

        assert_eq!(
            std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            std::fs::metadata(parent.join("config.toml.lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_to_string(config_path).unwrap(),
            REGISTRATION_FIXTURE
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_config_creates_private_missing_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = mv_core::test_support::private_tempdir();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let parent = root.join("config");
        assert!(!parent.exists());

        let lock = lock_config(&parent.join("config.toml")).unwrap();

        assert_eq!(std::fs::canonicalize(&parent).unwrap(), parent);
        assert_eq!(
            std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(parent.join("config.toml.lock"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        drop(lock);
        let _lock = lock_config(&parent.join("config.toml")).unwrap();
        assert_eq!(
            std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn register_preserves_combined_fixture_bytes() {
        let dir = mv_core::test_support::private_tempdir();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, REGISTRATION_FIXTURE).unwrap();
        let config = mv_config::load::load_config(&path).unwrap();
        let project = Path::new(NEW_REPO);
        register(&path, &config, project, "new.repo", Some("seat"), false).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            registration_expected(REGISTRATION_FIXTURE, project, true).as_bytes()
        );
    }

    #[test]
    fn register_preserves_crlf_without_other_changes() {
        let dir = mv_core::test_support::private_tempdir();
        let path = dir.path().join("config.toml");
        let before = REGISTRATION_FIXTURE.replace('\n', "\r\n");
        std::fs::write(&path, &before).unwrap();
        let config = mv_config::load::load_config(&path).unwrap();
        let project = Path::new(NEW_REPO);
        register(&path, &config, project, "new.repo", None, false).unwrap();
        let expected =
            registration_expected(REGISTRATION_FIXTURE, project, false).replace('\n', "\r\n");
        assert_eq!(std::fs::read(&path).unwrap(), expected.as_bytes());
    }

    #[test]
    fn register_refuses_mixed_line_endings_without_other_changes() {
        let dir = mv_core::test_support::private_tempdir();
        let path = dir.path().join("config.toml");
        let before = REGISTRATION_FIXTURE.replacen('\n', "\r\n", 1);
        std::fs::write(&path, &before).unwrap();
        let config = mv_config::load::load_config(&path).unwrap();
        let error =
            register(&path, &config, Path::new(NEW_REPO), "new.repo", None, false).unwrap_err();
        assert_eq!(error.code(), NEEDS_CONFIG);
        let message = error.to_string();
        assert!(
            message.contains("mixes CRLF and LF line endings"),
            "{message}"
        );
        assert!(
            message.contains("convert the file to one style and re-run"),
            "{message}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before.as_bytes());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn register_refuses_unreadable_or_malformed_live_config_without_writes() {
        // A valid caller snapshot must never authorize replacement of a bad
        // live file. Exercise register's own reread, bypassing run's precheck.
        for (label, before, code) in [
            (
                "malformed",
                Some(b"# keep\n[broken\n".as_slice()),
                NEEDS_CONFIG,
            ),
            (
                "non-utf8",
                Some(b"# keep \xff\n".as_slice()),
                crate::exit::ERROR,
            ),
            ("missing", None, crate::exit::ERROR),
        ] {
            let dir = mv_core::test_support::private_tempdir();
            let path = dir.path().join("config.toml");
            let config = crate::commands::load_config_str(REGISTRATION_FIXTURE, &path).unwrap();
            if let Some(before) = before {
                std::fs::write(&path, before).unwrap();
            }
            let error =
                register(&path, &config, Path::new(NEW_REPO), "new.repo", None, false).unwrap_err();
            assert_eq!(error.code(), code, "{label}: {error}");
            if let Some(before) = before {
                assert_eq!(std::fs::read(&path).unwrap(), before, "{label}");
            } else {
                assert!(!path.exists(), "missing config must not be created");
            }
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                usize::from(before.is_some()),
                "no temporary writer files: {label}"
            );
        }
    }

    // Unix only: the wait counts open descriptors.
    #[cfg(unix)]
    #[test]
    fn add_waits_for_config_sidecar_then_loads_the_latest_config() {
        use std::sync::mpsc;
        let dir = mv_core::test_support::private_tempdir();
        let config = dir.path().join("config.toml");
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        assert!(mv_state::worktrees::test_support::git()
            .args(["init", "-q"])
            .arg(&project)
            .status()
            .unwrap()
            .success());
        std::fs::write(&config, "# initial config\n").unwrap();
        let lock =
            mv_core::lock::acquire_default(&dir.path().join("config.toml.lock"), "test").unwrap();
        let argv = vec![
            "multiverse".to_owned(),
            "--config".to_owned(),
            config.display().to_string(),
            "add".to_owned(),
            project.display().to_string(),
            "--name".to_owned(),
            "added".to_owned(),
        ];
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let args = crate::args::command().try_get_matches_from(argv).unwrap();
            tx.send(run(args.subcommand_matches("add").unwrap()).map_err(|e| e.code()))
                .unwrap();
        });
        // Card `20261212-b-dd1ba7`: a positive signal that add opened the
        // sidecar inside `acquire` (an add that skipped the lock never does,
        // and this wait fails), then a short window for it to poll the flock.
        mv_state::worktrees::test_support::wait_for_open_descriptors(
            &dir.path().join("config.toml.lock"),
            2,
        );
        let premature = rx.recv_timeout(std::time::Duration::from_millis(150));
        std::fs::write(
            &config,
            format!(
                "# concurrent edit\n[projects.added]\npath = {:?}\n",
                project.display().to_string()
            ),
        )
        .unwrap();
        drop(lock);
        let result = premature.as_ref().ok().cloned().unwrap_or_else(|| {
            rx.recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
                .unwrap()
        });
        worker.join().unwrap();
        assert!(premature.is_err(), "add must wait for the config sidecar");
        assert_eq!(
            result,
            Err(3),
            "the latest config already registered this project"
        );
        assert_eq!(
            std::fs::read_to_string(config)
                .unwrap()
                .matches("[projects.added]")
                .count(),
            1
        );
    }

    /// Scout finding `da3b15` item 4, as amended by card `20261206-b-699b5b`:
    /// every old byte, comments included, survives untouched. The block
    /// now goes through `toml_edit`, which keeps the document's trailing
    /// comment at the end of the file, so the block lands just before
    /// that comment rather than after it.
    #[test]
    fn register_appends_the_block_byte_identically_to_a_config_with_comments() {
        let dir = mv_core::test_support::private_tempdir();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        let toml = native_paths(
            "\
# leading comment, must survive untouched
[accounts.seat]
kind = \"codex\" # inline comment
config_dir_var = \"CODEX_HOME\"
config_dir = \"/tmp\"
pool = \"codex:a\"

[roles.scout]
[roles.scout.models]
codex = \"m\"
# trailing comment, must survive untouched
",
        );
        std::fs::write(&config_path, &toml).unwrap();
        let config = crate::commands::load_config_str(&toml, &config_path).unwrap();

        let block = register(&config_path, &config, &project_dir, "newrepo", None, false).unwrap();

        let trailing = "# trailing comment, must survive untouched\n";
        let head = toml.strip_suffix(trailing).unwrap();
        let expected = format!("{head}{block}{trailing}");
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            expected,
            "old bytes untouched, block before the document's trailing comment"
        );
    }

    /// Scout finding `da3b15` item 4, proof (2): modeled on
    /// `migrate_file_never_leaves_the_live_path_truncated_on_a_simulated_crash`
    /// (`crates/mv-config/src/migrate.rs`). That test can't simulate a real
    /// `kill -9` either — the invariant it checks is structural: a
    /// same-directory temp file plus `rename` can only ever expose the old,
    /// fully-written file or the new, fully-written file at `config_path`,
    /// because a rename is the one filesystem operation that swaps a
    /// directory entry's target atomically. An in-place `OpenOptions::append`
    /// has no such guarantee — a crash partway through its `write_all` can
    /// leave the live path holding a truncated block.
    ///
    /// This is checked two ways: no leftover temp file, and — the part a
    /// raw append cannot pass — the live path's inode changes, proving the
    /// write replaced the file via rename rather than mutating it in place.
    /// Revert `register` to the raw append and the inode assertion fails,
    /// because an in-place append never changes the file's inode.
    #[test]
    #[cfg(unix)]
    fn register_replaces_the_live_config_by_atomic_rename_never_in_place() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = mv_core::test_support::private_tempdir();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        let toml = "# comment\n[accounts.seat]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:a\"\n\n[roles.scout]\n[roles.scout.models]\ncodex = \"m\"\n";
        std::fs::write(&config_path, toml).unwrap();
        std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let config = crate::commands::load_config_str(toml, &config_path).unwrap();

        let before = std::fs::metadata(&config_path).unwrap();

        let block = register(&config_path, &config, &project_dir, "newrepo", None, false).unwrap();

        let after = std::fs::metadata(&config_path).unwrap();
        assert_ne!(
            before.ino(),
            after.ino(),
            "register must replace the live config via a same-directory \
             temp-file-then-rename, not an in-place write — only a rename \
             guarantees the live path is never observed mid-write"
        );
        assert_eq!(
            before.permissions().mode() & 0o777,
            after.permissions().mode() & 0o777,
            "register must restore the config file's own mode after the \
             atomic write, which always leaves its temp file at 0600"
        );

        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != "config.toml" && name != "newrepo")
            .collect();
        assert!(leftovers.is_empty(), "leftover temp file(s): {leftovers:?}");

        let final_contents = std::fs::read(&config_path).unwrap();
        assert_eq!(final_contents, format!("{toml}{block}").as_bytes());
    }

    /// The shared writer also accepts an unresolved config path. A
    /// `config.toml` that is a symlink (for example into a dotfiles
    /// repo) must stay a symlink after the atomic write, with the new
    /// block written into the link's target.
    #[test]
    #[cfg(unix)]
    fn register_keeps_a_symlinked_config_a_symlink_and_writes_its_target() {
        let dir = mv_core::test_support::private_tempdir();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let dotfiles = dir.path().join("dotfiles");
        std::fs::create_dir(&dotfiles).unwrap();
        let target = dotfiles.join("config.toml");
        let toml = REGISTRATION_FIXTURE;
        std::fs::write(&target, toml).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let config = crate::commands::load_config_str(toml, &link).unwrap();

        register(
            &link,
            &config,
            &project_dir,
            "new.repo",
            Some("seat"),
            false,
        )
        .unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlinked config must still be a symlink after register"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            registration_expected(toml, &project_dir, true).as_bytes(),
            "the new block must land in the symlink's target"
        );
    }

    /// Spec-cli.md §7's `toml_quote_key` regression, but for the
    /// *value* rather than the key: a project directory whose name
    /// contains a `"` must still produce a `config.toml` fragment the
    /// loader can read back, not one that breaks mid-string the way a
    /// raw `canonical_path.display()` interpolation does.
    // Unix only: Windows takes no `"` in a file name.
    #[cfg(unix)]
    #[test]
    fn register_escapes_a_quote_in_the_project_path_so_reload_succeeds() {
        let dir = mv_core::test_support::private_tempdir();
        let project_dir = dir.path().join("proj\"x");
        std::fs::create_dir(&project_dir).unwrap();

        let toml = r#"
[accounts.seat]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "/tmp"
pool = "codex:a"

[roles.scout]
[roles.scout.models]
codex = "m"
"#;
        let config = crate::commands::load_config_str(toml, Path::new("config.toml")).unwrap();
        let block = register(
            Path::new("config.toml"),
            &config,
            &project_dir,
            "projx",
            None,
            true,
        )
        .unwrap();

        let reloaded =
            crate::commands::load_config_str(&format!("{toml}{block}"), Path::new("config.toml"))
                .expect("the appended block must itself be loadable TOML");
        let project = &reloaded.projects["projx"];
        assert_eq!(project_path(project), Some(project_dir.as_path()));
    }

    fn dry_run_block(toml: &str) -> Result<String, Failure> {
        let dir = mv_core::test_support::private_tempdir();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let config = crate::commands::load_config_str(toml, Path::new("config.toml")).unwrap();
        register(
            Path::new("config.toml"),
            &config,
            &project_dir,
            "newrepo",
            None,
            true,
        )
    }

    fn role_models(roles: &[&str], kinds: &str) -> String {
        roles
            .iter()
            .map(|role| format!("[roles.{role}]\n[roles.{role}.models]\n{kinds}\n"))
            .collect()
    }

    /// Card `20261123-b-4700bb`: `add` (and `new`, which calls
    /// [`register`]) writes `onboard`'s recommended set, not the Python
    /// original's vendor-family order. Neutral seats: ChatGPT `seat-a`,
    /// Grok `seat-b`, Claude only on the interactive `seat-i`. The old
    /// order led Artisan on Builder's vendor (`["seat-a", "seat-b"]`) and
    /// Scout on ChatGPT; the recommended set takes Artisan off the house
    /// vendor and puts Scout on the cheap seat.
    #[test]
    fn add_writes_onboards_recommended_chains_byte_for_byte() {
        let toml = format!(
            r#"
[accounts.seat-a]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "/abs/seat-a"
pool = "chatgpt:a"
short = "sa"

[accounts.seat-b]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "/abs/seat-b"
pool = "grok"
short = "sb"

[accounts.seat-i]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/abs/seat-i"
pool = "claude:i"
short = "si"
command = "seat-i"
interactive = true

{roles}
"#,
            roles = role_models(
                &[
                    "nexus",
                    "scout",
                    "seer",
                    "builder",
                    "critic",
                    "council",
                    "archivist",
                    "artisan",
                    "watcher",
                ],
                "claude = \"m\"\ncodex = \"m\"\ngrok = \"m\"",
            )
        );
        let config = crate::commands::load_config_str(&toml, Path::new("config.toml")).unwrap();
        let block = dry_run_block(&toml).unwrap();
        let chains = block.split("[projects.newrepo.chains]\n").nth(1).unwrap();

        assert_eq!(
            chains,
            "# Recommended set: critic off builder's vendor, artisan off the house vendor \
             (builder's lead), read-only roles on the cheap seat first, local only last in \
             scout and archivist.\n\
             nexus = [\"seat-i\"]\n\
             builder = [\"seat-a\"]\n\
             seer = [\"seat-a\"]\n\
             critic = [\"seat-b\", \"seat-a\"]\n\
             artisan = [\"seat-b\", \"seat-a\"]\n\
             scout = [\"seat-b\"]\n\
             archivist = [\"seat-b\", \"seat-a\"]\n\
             watcher = [\"seat-a\"]\n\
             council = [\"seat-a\", \"seat-b\"]\n"
        );
        assert_eq!(Some(chains), recommended_chain_lines(&config).as_deref());
    }

    /// Local goes last and only into Scout and Archivist; Council keeps
    /// one seat per vendor; the interactive seat stays out of worker
    /// chains (no `lend_interactive_to_workers` here).
    #[test]
    fn add_puts_local_last_and_only_in_scout_and_archivist() {
        let toml = format!(
            r#"
[accounts.claude-work]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/abs/claude-work"
pool = "claude:work"

[accounts.chatgpt-personal]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "/abs/chatgpt-personal"
pool = "chatgpt:personal"
short = "gp"

[accounts.chatgpt-work]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "/abs/chatgpt-work"
pool = "chatgpt:work"
short = "gw"

[accounts.grok]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "/abs/grok"
pool = "grok"

[accounts.local]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "/abs/local"
pool = "local"

{roles}
"#,
            roles = role_models(
                &[
                    "scout",
                    "seer",
                    "builder",
                    "critic",
                    "council",
                    "archivist",
                    "artisan",
                    "watcher",
                ],
                "claude = \"m\"\ncodex = \"m\"\ngrok = \"m\"",
            )
        );
        let block = dry_run_block(&toml).unwrap();
        let chains = block.split("[projects.newrepo.chains]").nth(1).unwrap();
        for expected in [
            "builder = [\"claude-work\", \"chatgpt-personal\", \"chatgpt-work\"]",
            "seer = [\"chatgpt-personal\", \"chatgpt-work\", \"claude-work\"]",
            "critic = [\"chatgpt-personal\", \"chatgpt-work\", \"grok\"]",
            "artisan = [\"grok\", \"chatgpt-personal\", \"chatgpt-work\"]",
            "scout = [\"grok\", \"claude-work\", \"local\"]",
            "archivist = [\"grok\", \"chatgpt-personal\", \"chatgpt-work\", \"local\"]",
            "watcher = [\"claude-work\", \"chatgpt-personal\", \"chatgpt-work\"]",
            "council = [\"claude-work\", \"chatgpt-personal\", \"grok\"]",
        ] {
            assert!(chains.contains(expected), "missing {expected}:\n{chains}");
        }
        let with_local: Vec<&str> = chains
            .lines()
            .filter(|line| line.contains("\"local\""))
            .collect();
        assert_eq!(with_local.len(), 2, "{chains}");
        assert!(
            with_local.iter().all(|line| line.ends_with("\"local\"]")),
            "{chains}"
        );
    }

    /// Critic leads off Builder's vendor. Nothing moves Seer off Critic's
    /// lead any more: that Python-order rule (and its `# seer:` comment)
    /// is gone with the switch to the recommended set.
    #[test]
    fn add_forces_critic_off_builders_vendor_without_moving_seer() {
        let toml = r#"
[accounts.aa-grok]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "/abs/gr"
pool = "grok"

[accounts.zz-chatgpt]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "/abs/cg"
pool = "chatgpt:work"

[roles.builder]
[roles.builder.models]
codex = "m"
[roles.critic]
[roles.critic.models]
codex = "m"
grok = "m"
[roles.seer]
[roles.seer.models]
codex = "m"
grok = "m"
"#;
        let block = dry_run_block(toml).unwrap();
        let chains = block.split("[projects.newrepo.chains]").nth(1).unwrap();
        assert!(chains.contains("builder = [\"zz-chatgpt\"]"), "{chains}");
        assert!(
            chains.contains("critic = [\"aa-grok\", \"zz-chatgpt\"]"),
            "{chains}"
        );
        assert!(chains.contains("seer = [\"zz-chatgpt\"]"), "{chains}");
        assert!(!chains.contains("# seer:"), "{chains}");
        assert!(!chains.contains("# critic:"), "{chains}");
    }

    /// One vendor cannot take Critic off Builder's vendor, and the block
    /// says so (onboard's wording, which also covers Artisan).
    #[test]
    fn add_says_when_critic_cannot_leave_builders_vendor() {
        let toml = format!(
            r#"
[accounts.cl1]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/abs/cl1"
pool = "claude:one"

[accounts.cl2]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/abs/cl2"
pool = "claude:two"
short = "c2"

{roles}
"#,
            roles = role_models(&["builder", "critic"], "claude = \"m\"")
        );
        let block = dry_run_block(&toml).unwrap();
        let chains = block.split("[projects.newrepo.chains]").nth(1).unwrap();
        assert!(chains.contains("builder = [\"cl1\", \"cl2\"]"), "{chains}");
        assert!(chains.contains("critic = [\"cl1\", \"cl2\"]"), "{chains}");
        assert!(
            chains.contains("# critic: every eligible seat is claude, builder's vendor"),
            "{chains}"
        );
    }

    /// Row #26: Nexus names the interactive seat only; other roles skip it.
    #[test]
    fn add_names_the_interactive_account_for_nexus_only() {
        let toml = format!(
            r#"
[accounts.seat-ix]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/abs/seat-ix"
pool = "claude:interactive"
command = "seat-ix"
interactive = true

[accounts.claude]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/abs/claude"
pool = "claude:work"

{roles}
"#,
            roles = role_models(&["nexus", "scout"], "claude = \"m\"")
        );
        let block = dry_run_block(&toml).unwrap();
        let chains = block.split("[projects.newrepo.chains]").nth(1).unwrap();
        assert!(chains.contains("nexus = [\"seat-ix\"]"), "{chains}");
        assert!(!chains.contains("nexus = [\"claude\"]"), "{chains}");
        assert!(chains.contains("scout = [\"claude\"]"), "{chains}");
        assert!(!chains.contains("scout = [\"seat-ix\"]"), "{chains}");
    }

    /// Row #26: an empty chain table is refused rather than written.
    #[test]
    fn add_refuses_when_no_role_can_be_served() {
        let toml = r#"
[accounts.down]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/abs/down"
pool = "claude:p"
available = false

[roles.scout]
[roles.scout.models]
claude = "m"
"#;
        let err = dry_run_block(toml).unwrap_err();
        assert_eq!(err.code(), 3);
        assert!(err.to_string().contains("No role can be served"), "{err}");
    }
    /// Card `20261206-b-699b5b` fixtures: one seat and one role, so the
    /// recommended chain table is non-empty and every config below loads.
    const SEAT: &str = concat!(
        "[accounts.seat]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"",
        drive!(),
        "/tmp\"\npool = \"codex:a\"\n"
    );
    const ROLE: &str = "[roles.scout]\n[roles.scout.models]\ncodex = \"m\"\n";

    /// Writes `toml` to a temp `config.toml`, makes a `newrepo` project
    /// directory beside it, and runs a real (non-dry-run) [`register`]
    /// against the config `toml` loads as.
    fn register_into(toml: &str) -> (tempfile::TempDir, PathBuf, Result<String, Failure>) {
        let dir = mv_core::test_support::private_tempdir();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, toml).unwrap();
        let config = crate::commands::load_config_str(toml, &config_path).unwrap();
        let result = register(&config_path, &config, &project_dir, "newrepo", None, false);
        (dir, config_path, result)
    }

    /// Every `#` comment line in `before` still appears in `after`.
    fn assert_comments_kept(before: &str, after: &str) {
        for line in before.lines().filter(|line| line.contains('#')) {
            let comment = &line[line.find('#').unwrap()..];
            assert!(after.contains(comment), "lost {comment:?}:\n{after}");
        }
    }

    /// Reloads `config_path` and checks `newrepo` and every name in
    /// `others` are registered, `newrepo` at its own directory.
    fn assert_reloads_with(config_path: &Path, others: &[&str]) -> String {
        let text = std::fs::read_to_string(config_path).unwrap();
        let reloaded = crate::commands::load_config_str(&text, config_path)
            .unwrap_or_else(|error| panic!("written config must load: {error}\n{text}"));
        let project_dir = config_path.parent().unwrap().join("newrepo");
        assert_eq!(
            reloaded.projects.get("newrepo").and_then(project_path),
            Some(project_dir.as_path()),
            "{text}"
        );
        for other in others {
            assert!(reloaded.projects.contains_key(*other), "{other}:\n{text}");
        }
        assert_eq!(reloaded.projects.len(), others.len() + 1, "{text}");
        assert!(
            reloaded.projects["newrepo"]
                .chains
                .contains_key(&mv_config::roles::Role::Scout),
            "{text}"
        );
        text
    }

    /// An inline `projects = { ... }` table cannot take a new header table
    /// without rewriting it; the raw append wrote a second definition of
    /// `projects` the loader could not parse. Now refused, file untouched.
    #[test]
    fn register_refuses_an_inline_projects_table_and_leaves_the_file_byte_identical() {
        let toml = native_paths(&format!(
            "# inline projects, must survive\nprojects = {{ other = {{ path = \"/tmp\" }} }}\n\n{SEAT}\n{ROLE}"
        ));
        let (_dir, config_path, result) = register_into(&toml);
        assert_eq!(result.unwrap_err().code(), NEEDS_CONFIG);
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), toml);
    }

    /// Dotted `projects.<x>.path` keys define the `projects` table at the
    /// root; the new project joins it as a header table and both load.
    #[test]
    fn register_adds_beside_dotted_project_keys_and_keeps_comments() {
        let toml = native_paths(&format!(
            "# dotted projects, must survive\nprojects.other.path = \"/tmp\" # inline note\n\n{SEAT}\n{ROLE}# end of file\n"
        ));
        let (_dir, config_path, result) = register_into(&toml);
        result.unwrap();
        let text = assert_reloads_with(&config_path, &["other"]);
        assert_comments_kept(&toml, &text);
        assert!(
            text.contains(&native_paths(
                "projects.other.path = \"/tmp\" # inline note"
            )),
            "{text}"
        );
    }

    /// A config whose last section is not `projects` (and whose earlier
    /// sections include a project with its own chains): the new project
    /// joins the `projects` table and none of its keys land in, or take
    /// keys from, the trailing section.
    #[test]
    fn register_keeps_a_trailing_section_intact_and_its_keys_its_own() {
        let toml = native_paths(&format!(
            "{SEAT}\n# projects\n[projects.other]\npath = \"/tmp\"\n\n[projects.other.chains]\nscout = [\"seat\"]\n\n# roles last\n{ROLE}# trailing comment\n"
        ));
        let (_dir, config_path, result) = register_into(&toml);
        result.unwrap();
        let text = assert_reloads_with(&config_path, &["other"]);
        assert_comments_kept(&toml, &text);
        let doc: DocumentMut = text.parse().unwrap();
        assert_eq!(
            doc["roles"]["scout"]["models"]
                .as_table()
                .unwrap()
                .iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>(),
            ["codex"],
            "{text}"
        );
    }

    /// Comments throughout a config, including inline ones and one inside
    /// an existing project table, all survive the write.
    #[test]
    fn register_preserves_every_comment_in_the_config() {
        let toml = native_paths(&format!(
            "# top\n{SEAT}# after seat\n\n[projects.other] # header note\n# inside other\npath = \"/tmp\" # path note\n\n{ROLE}# bottom\n"
        ));
        let (_dir, config_path, result) = register_into(&toml);
        result.unwrap();
        let text = assert_reloads_with(&config_path, &["other"]);
        assert_comments_kept(&toml, &text);
    }

    /// A duplicate key the in-memory config already knows is refused by
    /// the config check, and one only the file knows (a stale config) is
    /// refused by `mv_config::edit` — both in the existing error style,
    /// with the file left byte-identical.
    #[test]
    fn register_refuses_a_duplicate_key_and_leaves_the_file_byte_identical() {
        let toml = native_paths(&format!(
            "# keep\n{SEAT}\n[projects.newrepo]\npath = \"/tmp\"\n\n{ROLE}"
        ));
        let (_dir, config_path, result) = register_into(&toml);
        assert_eq!(result.unwrap_err().code(), NEEDS_CONFIG);
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), toml);

        // Stale config: the caller's view has no `newrepo`, the file does.
        let stale = format!("{SEAT}\n{ROLE}");
        let dir = mv_core::test_support::private_tempdir();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, &toml).unwrap();
        let config = crate::commands::load_config_str(&stale, &config_path).unwrap();
        let err =
            register(&config_path, &config, &project_dir, "newrepo", None, false).unwrap_err();
        assert_eq!(err.code(), NEEDS_CONFIG);
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), toml);
    }

    /// A project name that is not a bare TOML key is quoted by `toml_edit`
    /// and reads back under the same name.
    #[test]
    fn register_quotes_a_name_that_is_not_a_bare_key() {
        let toml = format!("{SEAT}\n{ROLE}");
        let dir = mv_core::test_support::private_tempdir();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, &toml).unwrap();
        let config = crate::commands::load_config_str(&toml, &config_path).unwrap();
        register(
            &config_path,
            &config,
            &project_dir,
            "my.repo \"x\"",
            None,
            false,
        )
        .unwrap();
        let text = std::fs::read_to_string(&config_path).unwrap();
        let reloaded = crate::commands::load_config_str(&text, &config_path).unwrap();
        assert_eq!(
            reloaded
                .projects
                .get("my.repo \"x\"")
                .and_then(project_path),
            Some(project_dir.as_path()),
            "{text}"
        );
    }
    #[test]
    fn register_preserves_crlf_and_refuses_mixed_endings_without_writing() {
        let dir = mv_core::test_support::private_tempdir();
        let project = dir.path().join("new-project");
        std::fs::create_dir(&project).unwrap();
        let config_path = dir.path().join("config.toml");
        let lf = native_paths("# comment\n[accounts.seat]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/home/op/codex\"\npool = \"codex:a\"\n[roles.scout.models]\ncodex = \"m\"\n");
        for (original, valid) in [
            (lf.replace('\n', "\r\n"), true),
            (lf.replacen('\n', "\r\n", 1), false),
        ] {
            std::fs::write(&config_path, &original).unwrap();
            let config = crate::commands::load_config_str(&original, &config_path).unwrap();
            let result = register(&config_path, &config, &project, "new-project", None, false);
            if valid {
                result.unwrap();
                let rendered = std::fs::read_to_string(&config_path).unwrap();
                assert!(rendered.starts_with(&original));
                assert!(rendered.contains("[projects.new-project]\r\n"));
                assert_eq!(
                    rendered.matches('\n').count(),
                    rendered.matches("\r\n").count()
                );
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.code(), 3);
                assert!(error.to_string().contains("mixes CRLF and LF"), "{error}");
                assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
            }
        }
    }
}
