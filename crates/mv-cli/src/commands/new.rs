//! `multiverse new <name> [--path PATH] [--seat SEAT] [--yes] [--dry-run]`: create,
//! register, and start a project — in-process `add` then `start`, matching
//! spec-cli.md §2's description of the Python original ("`new`... calls
//! `cmd_add`/`cmd_start` directly (in-process)").
//!
//! Git-init/commit steps shell directly to `git`, matching spec-cli.md §4
//! ("`git init -q -b main`, `git add .gitignore`, `git commit -q -m
//! \"Initial commit\"` ... `new` only") — this is `new`'s own documented
//! behavior in the Python original, not a layering violation the way a
//! direct Herdr call from `mv-cli` would be.
//!
//! `--seat` is `add`'s: the registered table gains `seat = "<seat>"`, and an
//! unknown seat exits 2 before any directory is created.
//!
//! `.gitignore`'s exact contents and the Nexus-start step's real seed/pane
//! behavior have no pinned fixture; see `result.md` for what is asserted
//! versus best-effort.

use std::path::{Path, PathBuf};

use clap::ArgMatches;

use super::add::{canonicalize_project_path, register, require_configured_seat};
use super::doctor::{project_path, resolve_config_path};
use super::start::StartOneError;
use super::{is_retired_role_key_error, MIGRATE_FIX_LINE};
use crate::exit::Failure;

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

const COMMIT_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "multiverse"),
    ("GIT_AUTHOR_EMAIL", "multiverse@localhost"),
    ("GIT_COMMITTER_NAME", "multiverse"),
    ("GIT_COMMITTER_EMAIL", "multiverse@localhost"),
];

fn run_git(path: &Path, args: &[&str]) -> Result<(), Failure> {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(path)
        .envs(COMMIT_IDENTITY)
        .status()
        .map_err(|error| Failure::Operation(format!("could not run git: {error}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(Failure::Operation(format!(
            "git {} failed in {}",
            args.join(" "),
            path.display()
        )))
    }
}

/// A leftover directory `new` may resume rather than refuse, per
/// spec-cli.md §7 (commit `9509779`): "`new` refused to resume a directory
/// holding only its own half-finished `git init`+`.gitignore`... as 'not
/// empty'." A resumable leftover has, at most, `.git` and `.gitignore`.
fn is_resumable_leftover(path: &Path) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != ".git" && name != ".gitignore" {
            return Ok(false);
        }
    }
    Ok(true)
}

fn has_commits(path: &Path) -> bool {
    std::process::Command::new("git")
        .args([
            "-C",
            &path.to_string_lossy(),
            "rev-parse",
            "--verify",
            "-q",
            "HEAD",
        ])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

/// The form `new` compares a target against each registered project path
/// in: the canonical path when it exists, else the absolute, lexically
/// normalized path (`.`/`..` collapsed, no symlink resolution), so a
/// target that does not exist yet still has a stable key.
fn comparable_path(path: &Path) -> PathBuf {
    super::canonical(path).unwrap_or_else(|_| {
        let cwd = std::env::current_dir().unwrap_or_default();
        mv_config::load::resolve_config_path(path, &cwd)
    })
}

/// Resolves the target path, refuses a non-empty, unregistered directory
/// unless it is only a half-finished `new` resume (see
/// [`is_resumable_leftover`]), then (behind `--yes`, or just prints the
/// plan behind `--dry-run`) creates/git-inits the directory, registers it
/// with `add`'s own [`register`] if needed, and starts it.
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let name = args.get_one::<String>("name").expect("name is required");
    let dry_run = args.get_flag("dry-run");
    let yes = args.get_flag("yes");

    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    if !config_path.is_file() {
        println!(
            "config error: no config file found at {}\nRun `multiverse doctor` for a full readiness check.",
            config_path.display()
        );
        return Err(Failure::Reported(crate::exit::NEEDS_CONFIG));
    }
    let config_path =
        super::canonical(&config_path).map_err(|error| Failure::Config(error.to_string()))?;
    // Same `<canonical config>.lock` sidecar, timeout, and timeout error
    // `add::run` uses. Held from this load through `register` so a racing
    // `add` or `config migrate --backup` cannot validate against a stale
    // snapshot. `--dry-run` does not take it. Dropped before `start`.
    let lock = if dry_run {
        None
    } else {
        Some(super::add::lock_config(&config_path)?)
    };
    let config = mv_config::load::load_config(&config_path).map_err(|error| {
        print_config_load_error(&error.to_string());
        Failure::Reported(crate::exit::NEEDS_CONFIG)
    })?;

    let seat = args.get_one::<String>("seat").map(String::as_str);
    if let Some(seat) = seat {
        require_configured_seat(&config, seat)?;
    }

    let target: PathBuf = match args.get_one::<String>("path") {
        Some(path) => PathBuf::from(path),
        None => mv_config::load::home_dir_from_env().join("Code").join(name),
    };

    // Card `20261207-b-1822c8`: compare spelling-independent forms, so a
    // relative, `..`, or symlinked `--path` naming a registered project
    // takes the already-registered path. Placeholders still never match.
    let target_key = comparable_path(&target);
    let already_registered = config.projects.values().any(|project| {
        project_path(project).is_some_and(|path| comparable_path(path) == target_key)
    });

    if target.exists() && !already_registered {
        let resumable = is_resumable_leftover(&target).map_err(|error| {
            Failure::Operation(format!("could not inspect {}: {error}", target.display()))
        })?;
        if !resumable {
            return Err(Failure::Operation(format!(
                "{} is not empty and is not registered as a project",
                target.display()
            )));
        }
    }

    if dry_run {
        println!("Plan for new project '{name}' at {}:", target.display());
        let make = if cfg!(windows) {
            "create the folder"
        } else {
            "mkdir -p"
        };
        println!(
            "1. {make} {} (if it does not already exist)",
            target.display()
        );
        println!("2. git init -q -b main (if not already a repository)");
        println!("3. write .gitignore and commit it (if there are no commits yet)");
        if already_registered {
            println!("4. start '{name}' (already registered)");
        } else {
            let pin = seat.map_or_else(String::new, |seat| format!(" (seat = {seat:?})"));
            println!(
                "4. register project '{name}' at {} in config.toml{pin}",
                target.display()
            );
            println!("5. start '{name}'");
        }
        if cfg!(windows) {
            println!("note: the start is not supported on Windows yet and will be left out");
        }
        return Ok(());
    }
    if !yes {
        return Err(Failure::Operation(
            "new requires --yes to execute; use --dry-run to preview".to_string(),
        ));
    }

    std::fs::create_dir_all(&target).map_err(|error| {
        Failure::Operation(format!("could not create {}: {error}", target.display()))
    })?;

    if !target.join(".git").is_dir() {
        run_git(&target, &["init", "-q", "-b", "main"])?;
    }
    // Only scaffolding for a repository with no commits yet, as the plan
    // above says: an established project may have no `.gitignore` on purpose.
    if !has_commits(&target) {
        let gitignore = target.join(".gitignore");
        if !gitignore.exists() {
            std::fs::write(&gitignore, "/target/\n").map_err(|error| {
                Failure::Operation(format!("could not write .gitignore: {error}"))
            })?;
        }
        run_git(&target, &["add", ".gitignore"])?;
        run_git(&target, &["commit", "-q", "-m", "Initial commit"])?;
    }

    let canonical = canonicalize_project_path(&target.to_string_lossy())?;
    if !already_registered {
        register(&config_path, &config, &canonical, name, seat, false)?;
    } else if seat.is_some() {
        println!("note: {name} is already registered; --seat was not applied");
    }
    drop(lock);

    match super::start::start_one_by_path(name, &canonical, false, Some(config_path.as_path())) {
        Ok(message) => println!("{message}"),
        // Only a project registered before this run can be blocked.
        Err(StartOneError::Blocked(refusal)) => {
            println!("note: {name} did not start: {refusal}");
            return Err(Failure::Reported(crate::exit::NEEDS_CONFIG));
        }
        Err(StartOneError::Failed(message)) => {
            println!("note: {name} was created and registered, but did not start: {message}")
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{canonical, drive, native_paths};

    const SEAT_AND_ROLE: &str = concat!(
        "\
[accounts.seat-a]
kind = \"codex\"
config_dir_var = \"CODEX_HOME\"
config_dir = \"",
        drive!(),
        "/tmp\"
pool = \"codex:a\"

[roles.scout]
[roles.scout.models]
codex = \"m\"
"
    );

    fn registration_args(command: &str, config: &Path, project: &Path) -> clap::ArgMatches {
        let mut argv = vec![
            "multiverse".to_owned(),
            "--config".to_owned(),
            config.display().to_string(),
            command.to_owned(),
        ];
        if command == "new" {
            argv.extend([
                "new.repo".to_owned(),
                "--path".to_owned(),
                project.display().to_string(),
                "--yes".to_owned(),
            ]);
        } else {
            argv.extend([
                project.display().to_string(),
                "--name".to_owned(),
                "new.repo".to_owned(),
            ]);
        }
        argv.extend(["--seat".to_owned(), "seat".to_owned()]);
        crate::args::command().try_get_matches_from(argv).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn new_preserves_existing_config_directory_mode() {
        use std::os::unix::fs::PermissionsExt;

        use super::super::add::{registration_expected, REGISTRATION_FIXTURE};

        let _herdr = crate::commands::worktrees::herdr_env::HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let parent = dir.path().join("config");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let parent = std::fs::canonicalize(parent).unwrap();
        let config = parent.join("config.toml");
        std::fs::write(&config, REGISTRATION_FIXTURE).unwrap();
        let config = std::fs::canonicalize(config).unwrap();
        let project = dir.path().join("new.repo");
        let args = registration_args("new", &config, &project);

        run(args.subcommand_matches("new").unwrap()).unwrap();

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
        assert!(has_commits(&project), "new must finish git initialization");
        let canonical = std::fs::canonicalize(&project).unwrap();
        assert_eq!(
            std::fs::read(&config).unwrap(),
            registration_expected(REGISTRATION_FIXTURE, &canonical, true).as_bytes()
        );
    }

    #[test]
    fn add_and_new_preserve_combined_fixture_bytes() {
        use super::super::add::{registration_expected, REGISTRATION_FIXTURE};
        let _herdr = crate::commands::worktrees::herdr_env::HerdrEnvGuard::unreachable();
        for command in ["add", "new"] {
            for (label, before) in [
                ("lf", REGISTRATION_FIXTURE.to_owned()),
                ("crlf", REGISTRATION_FIXTURE.replace('\n', "\r\n")),
                ("mixed", REGISTRATION_FIXTURE.replacen('\n', "\r\n", 1)),
            ] {
                let dir = mv_core::test_support::private_tempdir();
                let config = dir.path().join("config.toml");
                let project = dir.path().join("new.repo");
                std::fs::write(&config, &before).unwrap();
                if command == "add" {
                    init_git_repo(&project);
                }
                let args = registration_args(command, &config, &project);
                let args = args.subcommand_matches(command).unwrap();
                let result = if command == "new" {
                    run(args)
                } else {
                    super::super::add::run(args)
                };
                if label == "mixed" {
                    let error = result.unwrap_err();
                    assert_eq!(error.code(), crate::exit::NEEDS_CONFIG, "{command}");
                    let message = error.to_string();
                    assert!(
                        message.contains("mixes CRLF and LF line endings"),
                        "{message}"
                    );
                    assert!(
                        message.contains("convert the file to one style and re-run"),
                        "{message}"
                    );
                    assert_eq!(
                        std::fs::read(&config).unwrap(),
                        before.as_bytes(),
                        "{command}"
                    );
                    continue;
                }
                result.unwrap();
                if command == "new" {
                    assert!(has_commits(&project), "new must finish git initialization");
                }
                let project = canonical(&project).unwrap();
                let expected = registration_expected(REGISTRATION_FIXTURE, &project, true);
                let expected = if label == "crlf" {
                    expected.replace('\n', "\r\n")
                } else {
                    expected
                };
                assert_eq!(
                    std::fs::read(&config).unwrap(),
                    expected.as_bytes(),
                    "{command}: {label}"
                );
            }
        }
    }

    #[test]
    fn add_and_new_refuse_bad_config_before_touching_the_project() {
        for command in ["add", "new"] {
            for (label, before) in [
                ("malformed", Some(b"# keep\n[broken\n".as_slice())),
                ("non-utf8", Some(b"# keep \xff\n".as_slice())),
                ("missing", None),
            ] {
                let dir = mv_core::test_support::private_tempdir();
                let config = dir.path().join("config.toml");
                let project = dir.path().join("new.repo");
                if let Some(before) = before {
                    std::fs::write(&config, before).unwrap();
                }
                let args = registration_args(command, &config, &project);
                let args = args.subcommand_matches(command).unwrap();
                let error = if command == "new" {
                    run(args)
                } else {
                    super::super::add::run(args)
                }
                .unwrap_err();
                assert_eq!(
                    error.code(),
                    crate::exit::NEEDS_CONFIG,
                    "{command}: {label}: {error}"
                );
                if let Some(before) = before {
                    assert_eq!(
                        std::fs::read(&config).unwrap(),
                        before,
                        "{command}: {label}"
                    );
                } else {
                    assert!(!config.exists(), "missing config must stay missing");
                }
                assert!(!project.exists(), "{command}: {label} created a project");
                let names: Vec<_> = std::fs::read_dir(dir.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect();
                assert!(
                    names
                        .iter()
                        .all(|name| name == "config.toml" || name == "config.toml.lock"),
                    "writer leftovers: {names:?}"
                );
            }
        }
    }

    #[test]
    fn resumable_leftover_allows_git_and_gitignore_only() {
        // `tempfile::tempdir()` removes this on drop, including on panic
        // (card `20261115-b-c8065f`: the plain `create_dir_all` this
        // replaced only cleaned up past the assertions below).
        let dir = mv_core::test_support::private_tempdir();
        let dir = dir.path();
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".gitignore"), "x\n").unwrap();
        assert!(is_resumable_leftover(dir).unwrap());
        std::fs::write(dir.join("README.md"), "hi\n").unwrap();
        assert!(!is_resumable_leftover(dir).unwrap());
    }

    fn init_git_repo(path: &Path) {
        std::fs::create_dir(path).unwrap();
        assert!(mv_state::worktrees::test_support::git()
            .args(["init", "-q"])
            .arg(path)
            .status()
            .unwrap()
            .success());
    }

    /// `new` on a registered project that already has commits must not add a
    /// `.gitignore` to it; one with no commits yet still gets the scaffold.
    #[test]
    fn new_leaves_a_registered_project_with_commits_untouched() {
        let _herdr = crate::commands::worktrees::herdr_env::HerdrEnvGuard::unreachable();
        for committed in [true, false] {
            let dir = mv_core::test_support::private_tempdir();
            let root = canonical(dir.path()).unwrap();
            let config = root.join("config.toml");
            let project = root.join("demo");
            init_git_repo(&project);
            std::fs::write(project.join("README.md"), "hi\n").unwrap();
            if committed {
                run_git(&project, &["add", "README.md"]).unwrap();
                run_git(&project, &["commit", "-q", "-m", "existing"]).unwrap();
            }
            std::fs::write(
                &config,
                format!(
                    "{SEAT_AND_ROLE}\n[projects.demo]\npath = '{}'\n",
                    project.display()
                ),
            )
            .unwrap();
            let args = crate::args::command()
                .try_get_matches_from([
                    "multiverse",
                    "--config",
                    config.to_str().unwrap(),
                    "new",
                    "demo",
                    "--path",
                    project.to_str().unwrap(),
                    "--yes",
                ])
                .unwrap();

            run(args.subcommand_matches("new").unwrap()).unwrap();

            assert!(has_commits(&project), "committed: {committed}");
            assert_eq!(
                project.join(".gitignore").exists(),
                !committed,
                "committed: {committed}"
            );
        }
    }

    /// Card `20261207-b-9c74c0`: a writing `new` takes `add`'s own
    /// `config.toml.lock` sidecar from load through register. With the
    /// lock held, neither `new --yes` nor a concurrent `add` may write;
    /// after release both projects land. Revert check: skip the sidecar
    /// acquire and `[projects.project-a]` appears while the lock is held.
    // Unix only: the wait counts open descriptors.
    #[cfg(unix)]
    #[test]
    fn new_waits_for_the_config_lock_and_keeps_a_concurrent_add() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        // Keep `start_one_by_path` from reaching any ambient or sibling-test
        // Herdr binary once `new` threads its explicit config into start.
        let _herdr = crate::commands::worktrees::herdr_env::HerdrEnvGuard::unreachable();

        let dir = mv_core::test_support::private_tempdir();
        let config = dir.path().join("config.toml");
        let project_a = dir.path().join("project-a");
        let project_b = dir.path().join("project-b");
        init_git_repo(&project_b);
        std::fs::write(&config, SEAT_AND_ROLE).unwrap();
        let lock =
            mv_core::lock::acquire_default(&dir.path().join("config.toml.lock"), "test").unwrap();

        let new_argv = vec![
            "multiverse".to_owned(),
            "--config".to_owned(),
            config.display().to_string(),
            "new".to_owned(),
            "project-a".to_owned(),
            "--path".to_owned(),
            project_a.display().to_string(),
            "--yes".to_owned(),
        ];
        let add_argv = vec![
            "multiverse".to_owned(),
            "--config".to_owned(),
            config.display().to_string(),
            "add".to_owned(),
            project_b.display().to_string(),
            "--name".to_owned(),
            "project-b".to_owned(),
        ];
        let (new_tx, new_rx) = mpsc::channel();
        let (add_tx, add_rx) = mpsc::channel();
        let new_worker = std::thread::spawn(move || {
            let args = crate::args::command()
                .try_get_matches_from(new_argv)
                .unwrap();
            new_tx
                .send(run(args.subcommand_matches("new").unwrap()).map_err(|e| e.code()))
                .unwrap();
        });
        let add_worker = std::thread::spawn(move || {
            let args = crate::args::command()
                .try_get_matches_from(add_argv)
                .unwrap();
            add_tx
                .send(
                    super::super::add::run(args.subcommand_matches("add").unwrap())
                        .map_err(|e| e.code()),
                )
                .unwrap();
        });
        // Card `20261212-b-dd1ba7`: a positive signal first. The holder
        // has one descriptor on the sidecar; `new` and `add` each open one
        // inside `acquire`, so three means both reached the flock poll. One
        // that skipped the lock never opens it, and this wait fails.
        mv_state::worktrees::test_support::wait_for_open_descriptors(
            &dir.path().join("config.toml.lock"),
            3,
        );
        // Long enough that an unlocked `new` would have git-init'd and
        // registered (the skipped-lock falsifier writes within this
        // window). A locked `new` must not touch the file until we drop.
        let held_until = Instant::now() + Duration::from_secs(1);
        while Instant::now() < held_until {
            assert_eq!(
                std::fs::read(&config).unwrap(),
                SEAT_AND_ROLE.as_bytes(),
                "new/add changed config bytes while the lock was held"
            );
            assert!(
                new_rx.try_recv().is_err(),
                "new must wait for the config sidecar"
            );
            assert!(
                add_rx.try_recv().is_err(),
                "add must wait for the config sidecar"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(lock);
        let new_result = new_rx
            .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
            .unwrap();
        let add_result = add_rx
            .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT)
            .unwrap();
        new_worker.join().unwrap();
        add_worker.join().unwrap();
        assert_eq!(
            new_result,
            Ok(()),
            "new should register after the lock drops"
        );
        assert_eq!(
            add_result,
            Ok(()),
            "add should register after the lock drops"
        );
        let text = std::fs::read_to_string(&config).unwrap();
        let loaded = crate::commands::load_config_str(&text, &config).unwrap();
        assert!(
            loaded.projects.contains_key("project-a"),
            "new's project was lost: {text}"
        );
        assert!(
            loaded.projects.contains_key("project-b"),
            "the concurrent add was lost: {text}"
        );
    }

    /// `--dry-run` must not take the sidecar, matching `add`. With the
    /// lock held, a writing `new` waits (see the test above); a dry-run
    /// returns immediately. Revert check: acquire the sidecar on dry-run
    /// and this recv times out.
    #[test]
    fn new_dry_run_does_not_take_the_config_lock() {
        use std::sync::mpsc;

        let dir = mv_core::test_support::private_tempdir();
        let config = dir.path().join("config.toml");
        let project_a = dir.path().join("project-a");
        std::fs::write(&config, SEAT_AND_ROLE).unwrap();
        let _lock =
            mv_core::lock::acquire_default(&dir.path().join("config.toml.lock"), "test").unwrap();

        let argv = vec![
            "multiverse".to_owned(),
            "--config".to_owned(),
            config.display().to_string(),
            "new".to_owned(),
            "project-a".to_owned(),
            "--path".to_owned(),
            project_a.display().to_string(),
            "--dry-run".to_owned(),
        ];
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let args = crate::args::command().try_get_matches_from(argv).unwrap();
            tx.send(run(args.subcommand_matches("new").unwrap()).map_err(|e| e.code()))
                .unwrap();
        });
        // Half of `LOCK_ACQUIRE_TIMEOUT`: a dry-run that took the held
        // sidecar would wait the full timeout and then fail.
        let result = rx
            .recv_timeout(mv_core::lock::LOCK_ACQUIRE_TIMEOUT / 2)
            .unwrap();
        worker.join().unwrap();
        assert_eq!(result, Ok(()), "dry-run must not wait on the config lock");
        assert!(
            !project_a.exists(),
            "dry-run must not create the project directory"
        );
        assert_eq!(std::fs::read_to_string(&config).unwrap(), SEAT_AND_ROLE);
    }
    /// `new` delegates registration to the same writer as `add`; exercise
    /// that boundary without starting a fleet or mutating process env.
    #[test]
    fn new_registration_keeps_crlf_and_refuses_mixed_endings() {
        let dir = mv_core::test_support::private_tempdir();
        let project = dir.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let path = dir.path().join("config.toml");
        let lf = native_paths("# keep\n[accounts.seat]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = \"/home/op/codex\"\npool = \"codex:a\"\n[roles.scout.models]\ncodex = \"m\"\n");
        for original in [lf.replace('\n', "\r\n"), lf.replacen('\n', "\r\n", 1)] {
            std::fs::write(&path, &original).unwrap();
            let config = crate::commands::load_config_str(&original, &path).unwrap();
            let result = register(&path, &config, &project, "project", None, false);
            if original.ends_with("\r\n") {
                result.unwrap();
                let edited = std::fs::read_to_string(&path).unwrap();
                assert!(edited.starts_with(&original));
                assert_eq!(edited.matches('\n').count(), edited.matches("\r\n").count());
            } else {
                let error = result.unwrap_err();
                assert_eq!(error.code(), 3);
                assert!(error.to_string().contains("mixes CRLF and LF"), "{error}");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            }
        }
    }
}
