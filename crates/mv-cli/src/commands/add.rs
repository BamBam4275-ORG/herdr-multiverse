//! `multiverse add <path> [--name NAME] [--dry-run]`: register an existing
//! project by appending a `[projects.<name>]` table to `config.toml`.
//!
//! Validation (duplicate name/path checks) goes through the real
//! `mv_config::load::Config` merged in from `main` partway through this
//! task. The actual *write* still renders plain text rather than using
//! `mv_config::edit`'s `toml_edit`-based appender: that appender needs a
//! `toml_edit::DocumentMut` in the caller's own code, and `toml_edit` is
//! not a declared `mv-cli` dependency (unlike `mv-config` itself, which
//! `mv-cli` already depends on for reading). Adding it was judged outside
//! this task's scope — see `result.md`'s undecided-calls list — so this
//! keeps the same "append, never rewrite" *content* discipline as a
//! plain-text append, without `toml_edit`'s comment-preserving round-trip.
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
use mv_config::load::Config;

use super::doctor::{project_path, resolve_config_path};
use super::onboard::recommended_chain_lines;
use super::{is_retired_role_key_error, MIGRATE_FIX_LINE};
use crate::exit::{Failure, NEEDS_CONFIG};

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

/// Escapes `s` for use inside a TOML basic string (`"…"`): backslash,
/// double quote, and any control byte — a basic string cannot contain a
/// literal newline, tab, or other control character any more than it can
/// contain an unescaped quote. Shared by `toml_quote_key`'s quoted branch
/// and by `register`'s `path = "…"` value, since a project directory's
/// name can legally contain any of these on a real filesystem.
fn toml_escape_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\u{8}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{c}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Bare TOML keys allow `[A-Za-z0-9_-]`; quote anything else. Spec-cli.md
/// §7 (commit `4dc61bb`) flags exactly this as a port-breaking regression
/// in the Python original: "`add` not quoting/escaping a project name that
/// the config reload then couldn't parse back."
fn toml_quote_key(name: &str) -> String {
    let is_bare = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if is_bare {
        name.to_string()
    } else {
        format!("\"{}\"", toml_escape_string(name))
    }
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
/// The write rereads `config_path`'s current bytes, appends the block in
/// memory, and rewrites the whole file through
/// [`mv_core::atomic::write_atomic`] — a same-directory temp file, fsync,
/// rename, directory fsync — rather than opening `config_path` and
/// appending to it directly, so a crash partway through never leaves the
/// live file holding a truncated block.
///
/// Returns the rendered block (for `--dry-run` display) without writing
/// when `dry_run` is true.
pub(crate) fn register(
    config_path: &Path,
    config: &Config,
    canonical_path: &Path,
    name: &str,
    dry_run: bool,
) -> Result<String, Failure> {
    register_with_chains(
        config_path,
        config,
        canonical_path,
        name,
        recommended_chain_lines(config),
        dry_run,
    )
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
    if config.projects.contains_key(name) {
        println!("config error: a project named {name:?} is already configured.");
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    if config
        .projects
        .values()
        .any(|project| project_path(project) == Some(canonical_path))
    {
        println!(
            "config error: {} is already registered as a project.",
            canonical_path.display()
        );
        return Err(Failure::Reported(NEEDS_CONFIG));
    }

    let Some(chains) = chains else {
        return Err(Failure::AccountSelection(
            "No role can be served by any available account, so a chain table \
             would be empty.\nCheck `multiverse accounts` and your roles' \
             `models` tables."
                .into(),
        ));
    };
    let key = toml_quote_key(name);
    let mut block = format!(
        "\n[projects.{key}]\npath = \"{}\"\n",
        toml_escape_string(&canonical_path.display().to_string())
    );
    block.push_str(&format!("\n[projects.{key}.chains]\n{chains}"));

    if dry_run {
        println!("Would append to {}:{block}", config_path.display());
        return Ok(block);
    }

    // Resolve symlinks first: the atomic write renames a temp file over
    // its destination, and a rename onto a symlink replaces the link
    // itself. A config.toml symlinked into a dotfiles repo must keep
    // being a link, with the new bytes landing in its target.
    let resolved = std::fs::canonicalize(config_path).map_err(|error| {
        Failure::Operation(format!(
            "could not resolve {}: {error}",
            config_path.display()
        ))
    })?;
    let config_path = resolved.as_path();
    let original_mode = file_mode(config_path)?;
    let mut new_contents = std::fs::read(config_path).map_err(|error| {
        Failure::Operation(format!("could not read {}: {error}", config_path.display()))
    })?;
    new_contents.extend_from_slice(block.as_bytes());

    mv_core::atomic::write_atomic(config_path, &new_contents).map_err(|error| {
        Failure::Operation(format!(
            "could not write {}: {error}",
            config_path.display()
        ))
    })?;
    restore_file_mode(config_path, original_mode)?;

    println!("Added to {}:{block}", config_path.display());
    Ok(block)
}

/// `config_path`'s current permission mode, read before [`write_atomic`]
/// replaces the file — `write_atomic` always leaves its temp file at mode
/// `0600`, so the caller restores the original afterward rather than
/// silently narrowing a config that was, say, group-readable.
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

#[cfg(not(unix))]
fn file_mode(_config_path: &Path) -> Result<(), Failure> {
    Ok(())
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

#[cfg(not(unix))]
fn restore_file_mode(_config_path: &Path, _mode: ()) -> Result<(), Failure> {
    Ok(())
}

/// Resolve `raw_path` to an existing directory, or report why not.
pub(crate) fn canonicalize_project_path(raw_path: &str) -> Result<PathBuf, Failure> {
    match std::fs::canonicalize(raw_path) {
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
        std::fs::canonicalize(&config_path).map_err(|error| Failure::Config(error.to_string()))?;
    // A stable sidecar protects the entire load/validate/append transaction,
    // including against an editor replacing the config inode.
    let _lock = if args.get_flag("dry-run") {
        None
    } else {
        let mut lock_path = config_path.as_os_str().to_owned();
        lock_path.push(".lock");
        Some(
            mv_core::lock::acquire_default(Path::new(&lock_path), "config add").map_err(
                |error| {
                    Failure::AccountSelection(format!("{error}; retry when the other add finishes"))
                },
            )?,
        )
    };
    let config = mv_config::load::load_config(&config_path).map_err(|error| {
        print_config_load_error(&error.to_string());
        Failure::Reported(NEEDS_CONFIG)
    })?;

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

    register(&config_path, &config, &canonical, &name, dry_run)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_waits_for_config_sidecar_then_loads_the_latest_config() {
        use std::sync::mpsc;
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        assert!(std::process::Command::new("git")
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
        let result = premature
            .as_ref()
            .ok()
            .cloned()
            .unwrap_or_else(|| rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap());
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

    /// Scout finding `da3b15` item 4: `register`'s write must produce the
    /// same bytes a plain-text append always did — old bytes, comments
    /// included, untouched, with the rendered block tacked on at the
    /// end — even though it now goes through a read-whole-file-then-
    /// atomic-rewrite path rather than `OpenOptions::append`.
    #[test]
    fn register_appends_the_block_byte_identically_to_a_config_with_comments() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        let toml = "\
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
";
        std::fs::write(&config_path, toml).unwrap();
        let config = mv_config::load::load_config_str(toml, &config_path).unwrap();

        let block = register(&config_path, &config, &project_dir, "newrepo", false).unwrap();

        let expected = format!("{toml}{block}");
        assert_eq!(std::fs::read(&config_path).unwrap(), expected.as_bytes());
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

        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let config_path = dir.path().join("config.toml");
        let toml = "# comment\n[accounts.seat]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:a\"\n\n[roles.scout]\n[roles.scout.models]\ncodex = \"m\"\n";
        std::fs::write(&config_path, toml).unwrap();
        std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let config = mv_config::load::load_config_str(toml, &config_path).unwrap();

        let before = std::fs::metadata(&config_path).unwrap();

        let block = register(&config_path, &config, &project_dir, "newrepo", false).unwrap();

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

    /// `new --yes` passes `register` an unresolved config path. A
    /// `config.toml` that is a symlink (for example into a dotfiles
    /// repo) must stay a symlink after the atomic write, with the new
    /// block written into the link's target.
    #[test]
    #[cfg(unix)]
    fn register_keeps_a_symlinked_config_a_symlink_and_writes_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let dotfiles = dir.path().join("dotfiles");
        std::fs::create_dir(&dotfiles).unwrap();
        let target = dotfiles.join("config.toml");
        let toml = "# comment\n[accounts.seat]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/tmp\"\npool = \"codex:a\"\n\n[roles.scout]\n[roles.scout.models]\ncodex = \"m\"\n";
        std::fs::write(&target, toml).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let config = mv_config::load::load_config_str(toml, &link).unwrap();

        let block = register(&link, &config, &project_dir, "newrepo", false).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlinked config must still be a symlink after register"
        );
        assert_eq!(
            std::fs::read(&target).unwrap(),
            format!("{toml}{block}").as_bytes(),
            "the new block must land in the symlink's target"
        );
    }

    /// Spec-cli.md §7's `toml_quote_key` regression, but for the
    /// *value* rather than the key: a project directory whose name
    /// contains a `"` must still produce a `config.toml` fragment the
    /// loader can read back, not one that breaks mid-string the way a
    /// raw `canonical_path.display()` interpolation does.
    #[test]
    fn register_escapes_a_quote_in_the_project_path_so_reload_succeeds() {
        let dir = tempfile::tempdir().unwrap();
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
        let config = mv_config::load::load_config_str(toml, Path::new("config.toml")).unwrap();
        let block = register(
            Path::new("config.toml"),
            &config,
            &project_dir,
            "projx",
            true,
        )
        .unwrap();

        let reloaded =
            mv_config::load::load_config_str(&format!("{toml}{block}"), Path::new("config.toml"))
                .expect("the appended block must itself be loadable TOML");
        let project = &reloaded.projects["projx"];
        assert_eq!(project_path(project), Some(project_dir.as_path()));
    }

    fn dry_run_block(toml: &str) -> Result<String, Failure> {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("newrepo");
        std::fs::create_dir(&project_dir).unwrap();
        let config = mv_config::load::load_config_str(toml, Path::new("config.toml")).unwrap();
        register(
            Path::new("config.toml"),
            &config,
            &project_dir,
            "newrepo",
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
        let config = mv_config::load::load_config_str(&toml, Path::new("config.toml")).unwrap();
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
}
