//! Flat command dispatch. Every registered command below is wired to a
//! real handler backed by `mv-state`/`mv-engine`; none remain stubs.

use std::path::{Path, PathBuf};

mod council;
mod dispatch;
mod migrate;

use clap::ArgMatches;

use crate::{args::WORKER_ROLES, exit::Failure};

mod accounts;
mod activity;
mod add;
mod backlog;
mod board;
mod board_data;
mod check;
mod directives;
mod doctor;
mod fleet_facts;
mod grant;
mod halt;
mod health;
mod heavy;
mod import_python;
mod inspect;
#[cfg(windows)]
mod lane_run;
mod lifecycle;
mod new;
mod notify;
mod onboard;
mod pickers;
mod plugin;
mod presence;
mod projects;
mod queue;
mod result;
mod review_policy;
mod scratch;
mod seat;
mod start;
mod status;
mod stop;
mod sweep;
mod tasks;
mod timer;
mod web;
/// `pub(crate)`, not private: `args.rs`'s own blanket-invocation test reaches
/// this module's `herdr_env` lock across the `commands`/`args` module
/// boundary (task `20261105-fixer-e1b6cc`).
pub(crate) mod worktrees;

/// Refuse a command that Windows cannot run yet, before it does anything.
/// Always `Ok` on Unix.
pub(crate) fn refuse_on_windows(what: &str) -> Result<(), Failure> {
    if cfg!(windows) {
        return Err(Failure::Operation(format!(
            "{what} is not supported on Windows yet"
        )));
    }
    Ok(())
}

/// [`std::fs::canonicalize`], on Windows without the `\\?\` in front: `git`
/// does not take that everywhere, and no path from the current folder or the
/// config has it, so a comparison with one would always fail.
pub(crate) fn canonical(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path).map(plain)
}

/// `\\?\C:\folder` as `C:\folder` on Windows. Any other path stays as it is.
fn plain(path: PathBuf) -> PathBuf {
    let on_drive = path
        .to_str()
        .filter(|_| cfg!(windows))
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
        .map(PathBuf::from);
    on_drive.unwrap_or(path)
}

/// The current folder with links resolved, to compare with [`canonical`]. Unix
/// always gives it that way; Windows gives it as it was entered.
pub(crate) fn current_dir() -> std::io::Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    if cfg!(windows) {
        canonical(cwd)
    } else {
        Ok(cwd)
    }
}

/// Goes before a made-up absolute path in a test constant: Windows wants a
/// drive there. For a text built at run time there is [`native_paths`].
#[cfg(all(test, unix))]
macro_rules! drive {
    () => {
        ""
    };
}
#[cfg(all(test, windows))]
macro_rules! drive {
    () => {
        "C:"
    };
}
#[cfg(test)]
pub(crate) use drive;

/// Test configs name made-up projects and accounts below `/`. The loader wants
/// absolute paths, and on Windows those start with a drive. Links in JSON and
/// the paths of temporary folders are left alone.
#[cfg(test)]
pub(crate) fn native_paths(text: &str) -> String {
    let mut text = text.to_owned();
    if cfg!(windows) {
        for key in [
            "path",
            "config_dir",
            "usage_file",
            "auth_file",
            "lane_env_file",
            "host_lock",
            "suite_state_dir",
        ] {
            for quote in ['\'', '"'] {
                text = text.replace(&format!("{key} = {quote}/"), &format!("{key} = {quote}C:/"));
            }
        }
        // `"C:\folder"` is no TOML string, `'C:\folder'` is; `"C:\\folder"` stays.
        let lines = text.split('\n').map(|line| {
            let folder = line
                .split_once(" = \"")
                .and_then(|(key, rest)| Some((key, rest.strip_suffix('"')?)))
                .filter(|(_, path)| path.get(1..3) == Some(r":\") && !path.contains(r"\\"));
            folder.map_or(line.to_owned(), |(key, path)| format!("{key} = '{path}'"))
        });
        text = lines.collect::<Vec<_>>().join("\n");
    }
    text
}

/// [`mv_config::load::load_config_str`] for a test config: see
/// [`native_paths`].
#[cfg(test)]
pub(crate) fn load_config_str(
    text: &str,
    source: &Path,
) -> Result<mv_config::load::Config, mv_config::error::ConfigError> {
    mv_config::load::load_config_str(&native_paths(text), source)
}

fn config_override(args: &ArgMatches) -> Option<PathBuf> {
    args.get_one::<String>("config").map(PathBuf::from)
}

/// Resolve and load `config.toml` the way `mv-config`'s own doc comment
/// says `mv-cli` should (`resolve_config_path_from_env` is "the one entry
/// point in this module mv-cli should call for an ordinary run").
pub(crate) fn load_config(args: &ArgMatches) -> Result<mv_config::load::Config, Failure> {
    let override_path = config_override(args);
    let path = mv_config::load::resolve_config_path_from_env(override_path.as_deref())
        .map_err(|e| Failure::Config(format!("cannot resolve config path: {e}")))?;
    doctor::check_state_dir(&path)?;
    mv_config::load::load_config(&path).map_err(|e| Failure::Config(e.to_string()))
}

/// Whether a `mv-config` refusal is the one `load_config` raises for a
/// Python-era role key (`[roles.fixer]`, `fixer = [...]`) that predates
/// the role rename and has never been migrated (card `20261102-b-4a5e3c`).
/// Matched by message content, not a structured kind: `ConfigError` (see
/// its own module docs) carries one formatted string on purpose, and
/// every one of `mv-config`'s retired-key refusals already names "retired
/// role key" verbatim (`crates/mv-config/src/load.rs`'s `roles_allowed`,
/// `chains`, and `[roles.<key>]` refusals).
pub(crate) fn is_retired_role_key_error(message: &str) -> bool {
    message.contains("retired role key")
}

/// The one line every retired-role-key refusal should end with, so an
/// operator on an unmigrated Python-era config sees the fix instead of
/// having to parse it out of the raw `ConfigError` text themselves.
pub(crate) const MIGRATE_FIX_LINE: &str =
    "run: multiverse config migrate --dry-run, then multiverse config migrate";

#[cfg(test)]
mod config_error_mapping_tests {
    use super::*;

    #[test]
    fn retired_role_key_messages_are_detected() {
        assert!(is_retired_role_key_error(
            "roles.fixer: \"fixer\" is a retired role key; run the config migrator \
             (`multiverse config migrate`) to rewrite it before loading this file"
        ));
        assert!(is_retired_role_key_error(
            "project.chains: \"explorer\" is a retired role key; run the config migrator \
             (`multiverse config migrate`) before adding new chains"
        ));
    }

    #[test]
    fn an_unrelated_config_error_is_not_mistaken_for_one() {
        assert!(!is_retired_role_key_error("malformed TOML: oops"));
        assert!(!is_retired_role_key_error("no such project: demo"));
    }

    /// Scout finding `20261117-scout-9077fc`#1: `load_config` used to map
    /// an unresolvable config *path* to `Failure::Operation` (exit 1),
    /// unlike `migrate.rs`/`review_policy.rs`'s identical failure, which
    /// already used `Failure::Config` (exit 3) — `exit.rs`'s own
    /// `NEEDS_CONFIG` doc places "bad config" here. Reached by the
    /// `.cargo/config.toml`-forced `MULTIVERSE_CONFIG` sentinel with no
    /// `--config` override, the same mechanism `mv-config`'s own
    /// `resolve_config_path_from_env_refuses_the_forced_sentinel_when_unguarded`
    /// test uses, so no cwd manipulation is needed. Revert-checked: this
    /// failed (`code 1`) while the mapping above was still `Operation`.
    #[test]
    fn an_unresolvable_config_path_is_needs_config_not_operation() {
        use crate::commands::worktrees::herdr_env::HerdrEnvGuard;

        struct ForbiddenConfigEnvGuard {
            _herdr: HerdrEnvGuard,
            previous: Option<std::ffi::OsString>,
        }
        impl ForbiddenConfigEnvGuard {
            fn set() -> Self {
                let herdr = HerdrEnvGuard::unreachable();
                let previous = std::env::var_os("MULTIVERSE_CONFIG");
                std::env::set_var(
                    "MULTIVERSE_CONFIG",
                    mv_config::load::FORBIDDEN_LIVE_CONFIG_SENTINEL,
                );
                Self {
                    _herdr: herdr,
                    previous,
                }
            }
        }
        impl Drop for ForbiddenConfigEnvGuard {
            fn drop(&mut self) {
                match self.previous.take() {
                    Some(value) => std::env::set_var("MULTIVERSE_CONFIG", value),
                    None => std::env::remove_var("MULTIVERSE_CONFIG"),
                }
            }
        }

        let _guard = ForbiddenConfigEnvGuard::set();
        let matches = crate::args::command()
            .try_get_matches_from(["multiverse", "projects"])
            .unwrap();
        let err = load_config(matches.subcommand_matches("projects").unwrap()).unwrap_err();
        assert_eq!(err.code(), 3);
        assert!(err.to_string().contains("cannot resolve config path"));
    }
}

#[cfg(test)]
mod project_for_path_tests {
    use super::*;
    use std::fs;

    fn config_with_nested_projects(root: &Path) -> mv_config::load::Config {
        let parent = root.join("parent");
        let child = parent.join("child");
        fs::create_dir_all(child.join(".multiverse").join("worktrees").join("lane")).unwrap();
        let toml = format!(
            "[projects.parent]\npath = {:?}\n\n[projects.child]\npath = {:?}\n",
            parent.to_str().unwrap(),
            child.to_str().unwrap(),
        );
        mv_config::load::load_config_str(&toml, Path::new("config.toml")).unwrap()
    }

    #[test]
    fn a_lane_worktree_resolves_to_the_containing_project() {
        let tmp = mv_core::test_support::private_tempdir();
        let config = config_with_nested_projects(tmp.path());
        let lane = tmp
            .path()
            .join("parent")
            .join("child")
            .join(".multiverse")
            .join("worktrees")
            .join("lane");
        let lane = canonical(&lane).unwrap();
        let (name, root) = project_for_path(&config, &lane).expect("worktree is inside child");
        assert_eq!(name, "child");
        assert_eq!(
            root,
            canonical(tmp.path().join("parent").join("child")).unwrap()
        );
    }

    #[test]
    fn a_nested_project_beats_its_parent() {
        let tmp = mv_core::test_support::private_tempdir();
        let config = config_with_nested_projects(tmp.path());
        let child = canonical(tmp.path().join("parent").join("child")).unwrap();
        let (name, root) = project_for_path(&config, &child).expect("child root matches");
        assert_eq!(name, "child");
        assert_eq!(root, child);
    }

    #[test]
    fn a_path_outside_every_project_is_none() {
        let tmp = mv_core::test_support::private_tempdir();
        let config = config_with_nested_projects(tmp.path());
        let outside = tmp.path().join("elsewhere");
        fs::create_dir_all(&outside).unwrap();
        let outside = canonical(&outside).unwrap();
        assert!(project_for_path(&config, &outside).is_none());
    }
}

/// Walk up from the current directory looking for `.multiverse/`, the same
/// way `git` finds a repository root.
///
/// No Rust crate yet resolves "the current project" from the configured
/// project list and cwd — `spec-tasks-worktrees.md` §7 says "project scope
/// is inferred from cwd" but the resolver that would do that has not
/// landed in `mv-config` or `mv-engine`. This is the bounded, read-only,
/// dependency-free stand-in commands in this lane use instead; see this
/// task's `result.md` for the gap.
///
/// Refuses outright when [`config_available`] is true for `args`: a loaded
/// config is authoritative for "which project is this" (via
/// [`current_project`]), and a `.multiverse/` this walk finds instead is
/// never one that config vouched for — most often a dev lane's sandbox
/// config nested inside a real project's checkout, where the walk would
/// otherwise find the real project's own `.multiverse/` one level up and
/// hand it to a caller's write path (the dev/use hazard task
/// `20261106-fixer-dabb0d` fixed at its one call site; folded in here so no
/// future caller can reintroduce it by forgetting the same guard). Only
/// when no config loads at all does the walk run, same as before.
pub(crate) fn current_project_root(args: &ArgMatches) -> Result<PathBuf, Failure> {
    if config_available(args) {
        return Err(Failure::Config(
            "a project config loaded; resolve the current project through it instead of \
             walking cwd for an unvouched .multiverse/"
                .into(),
        ));
    }
    let cwd = std::env::current_dir()
        .map_err(|e| Failure::Operation(format!("cannot read current directory: {e}")))?;
    let mut dir = cwd.as_path();
    loop {
        if dir.join(".multiverse").is_dir() {
            return Ok(dir.to_path_buf());
        }
        match dir.parent() {
            Some(parent) => dir = parent,
            None => {
                return Err(Failure::Config(
                    "no project found above the current directory (no .multiverse/ found); \
                     run this from inside a registered project"
                        .into(),
                ))
            }
        }
    }
}

/// If `token` is a recorded `previous_names` alias of a renamed project,
/// returns an exit-3 `Failure::Config` with a clear `renamed to <new>` message.
pub(crate) fn renamed_project_error(
    config: &mv_config::load::Config,
    token: &str,
) -> Option<Failure> {
    config.renamed_to(token).map(|current| {
        Failure::Config(format!(
            "project {token} was renamed to {current}; use {current} instead"
        ))
    })
}

/// First renamed-project error among `tokens`, if any.
pub(crate) fn renamed_projects_error<S: AsRef<str>>(
    config: &mv_config::load::Config,
    tokens: &[S],
) -> Option<Failure> {
    tokens
        .iter()
        .find_map(|token| renamed_project_error(config, token.as_ref()))
}

/// A configured project's root, by name, from an already-loaded config.
pub(crate) fn project_root_by_name(
    config: &mv_config::load::Config,
    name: &str,
) -> Result<PathBuf, Failure> {
    let project = match config.projects.get(name) {
        Some(project) => project,
        None => {
            if let Some(err) = renamed_project_error(config, name) {
                return Err(err);
            }
            return Err(Failure::Config(format!("unknown project {name:?}")));
        }
    };
    let value = project.path.value().ok_or_else(|| {
        Failure::Config(format!("project {name:?} has an unfilled path placeholder"))
    })?;
    Ok(PathBuf::from(value))
}

/// Python's `Config.project_for_path`: longest-prefix containment.
/// Every `[projects.<name>]` whose canonical `path` is `target` or an
/// ancestor of it is a candidate; the deepest one wins, so a nested
/// project beats its parent and a lane worktree resolves to the project
/// that contains it. On Windows either form of an absolute `target` will do,
/// and the root comes back in the form of [`canonical`].
pub(crate) fn project_for_path<'c>(
    config: &'c mv_config::load::Config,
    target: &Path,
) -> Option<(&'c str, PathBuf)> {
    let target = plain(target.to_path_buf());
    let mut best: Option<(&str, PathBuf)> = None;
    for (name, project) in &config.projects {
        let Some(raw) = project.path.value() else {
            continue;
        };
        let Ok(root) = canonical(raw) else {
            continue;
        };
        if target == root || target.starts_with(&root) {
            let is_deeper = best
                .as_ref()
                .is_none_or(|(_, prior)| root.components().count() > prior.components().count());
            if is_deeper {
                best = Some((name.as_str(), root));
            }
        }
    }
    best
}

/// The configured project that contains the current directory, after
/// canonicalization — the current project's registered *name* (for
/// routing-log `from`/`to` fields) alongside its configured root.
///
/// Deliberately matches against cwd directly rather than going through
/// [`current_project_root`]: that helper requires an existing
/// `.multiverse/` directory, which is exactly what a project's *first*
/// write (its first `activity send`, its first `backlog add`) has not
/// created yet. The config registry is authoritative for "which project
/// is this" regardless of whether anything has been written there.
pub(crate) fn current_project(args: &ArgMatches) -> Result<(String, PathBuf), Failure> {
    let cwd = std::env::current_dir()
        .map_err(|e| Failure::Operation(format!("cannot read current directory: {e}")))?;
    let canonical_cwd = canonical(&cwd)
        .map_err(|e| Failure::Operation(format!("cannot resolve current directory: {e}")))?;
    let config = load_config(args)?;
    match project_for_path(&config, &canonical_cwd) {
        Some((name, root)) => Ok((name.to_owned(), root)),
        None => Err(Failure::Config(format!(
            "{} is not inside any configured project; configured: {}",
            canonical_cwd.display(),
            config
                .projects
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Whether `load_config` resolves to a real, loadable config for `args` —
/// independent of whether cwd lands inside any project that config
/// registers. [`current_project_root`] refuses outright when this is true,
/// so a caller falling back to it after `current_project` fails no longer
/// needs to check this itself first (task `20261106-fixer-dabb0d` guarded
/// its one call site by hand; folded into `current_project_root` itself by
/// card `20261106-b-fd2d3e` so a future caller cannot forget it). Kept
/// `pub(crate)` for callers that need the distinction on its own terms.
pub(crate) fn config_available(args: &ArgMatches) -> bool {
    load_config(args).is_ok()
}

/// Run one Herdr command against `binary` (`argv[0]` overridden, the same
/// way `mv_state::worktrees::agent_list_snapshot` pins its own binary)
/// through `mv_herdr::run::run`. Cards `20261119-b-c1bb46` (board) and
/// `20261119-b-5f7cf6` (workers, doctor): a raw `std::process::Command`
/// spawn skipped that runner's bounded retry on `ExecutableFileBusy`, so
/// a Linux `execve` that raced another process's write fd on the binary —
/// a concurrent test thread's fake Herdr, or a real install replaced
/// mid-upgrade — read as an unreachable Herdr on the first attempt.
pub(crate) fn run_herdr(
    mut command: mv_engine::mv_herdr::argv::HerdrCommand,
    binary: &str,
) -> Result<mv_engine::mv_herdr::envelope::CommandResult, mv_engine::mv_herdr::error::HerdrError> {
    binary.clone_into(&mut command.argv[0]);
    mv_engine::mv_herdr::run::run(&command, None)
}

/// A Herdr command with no dedicated `mv_herdr::argv` builder: `args`
/// after a placeholder `argv[0]` that [`run_herdr`] replaces. `is_herdr`
/// is set so the runner still applies its bounded default timeout, as it
/// does for every builder-made command.
pub(crate) fn herdr_command<S: AsRef<str>>(args: &[S]) -> mv_engine::mv_herdr::argv::HerdrCommand {
    let mut argv = vec![String::new()];
    argv.extend(args.iter().map(|arg| arg.as_ref().to_string()));
    mv_engine::mv_herdr::argv::HerdrCommand {
        argv,
        is_herdr: true,
        ..Default::default()
    }
}
mod workers;

/// Checks the `--yes`/`--dry-run` gate `dispatch` and `council` share
/// before `run` reaches their handlers; every other command is a no-op
/// here. Called separately from `run` itself (see `main.rs`'s
/// `MissingRequiredArgument` handling) so the authorization refusal still
/// surfaces even when a required positional is missing.
pub fn authorization(command: &str, args: &ArgMatches) -> Result<(), Failure> {
    let needs_yes = matches!(command, "dispatch" | "council")
        && !args.get_flag("yes")
        && !args.get_flag("dry-run");
    if !needs_yes {
        return Ok(());
    }
    // `council` seats the real council and prints its roster before
    // refusing (see `council::refuse_without_yes`'s own doc comment);
    // `dispatch` keeps the plain generic refusal below.
    if command == "council" {
        return council::refuse_without_yes(args);
    }
    Err(Failure::Operation(format!(
        "{command} requires --yes to execute; use --dry-run to preview"
    )))
}

fn validate(args: &ArgMatches) -> Result<(), Failure> {
    if let Ok(Some(role)) = args.try_get_one::<String>("role") {
        if !WORKER_ROLES.contains(&role.as_str()) {
            return Err(Failure::UnknownRole(format!(
                "unknown role {role:?}; expected one of: {}",
                WORKER_ROLES.join(", ")
            )));
        }
    }
    for (name, allow_zero) in [("timeout", false), ("wait-for-seat-seconds", true)] {
        if let Ok(Some(raw)) = args.try_get_one::<String>(name) {
            let valid = raw
                .parse::<f64>()
                .is_ok_and(|n| n.is_finite() && if allow_zero { n >= 0.0 } else { n > 0.0 });
            if !valid {
                let constraint = if allow_zero {
                    "non-negative"
                } else {
                    "positive"
                };
                return Err(Failure::Operation(format!(
                    "--{name} must be a finite, {constraint} number of seconds"
                )));
            }
        }
    }
    if let Some((_, nested)) = args.subcommand() {
        validate(nested)?;
    }
    Ok(())
}

fn flag(args: &ArgMatches, key: &str) -> bool {
    args.try_get_one::<bool>(key)
        .ok()
        .flatten()
        .copied()
        .unwrap_or(false)
}

fn supplied(args: &ArgMatches, key: &str) -> bool {
    if let Ok(value) = args.try_get_one::<bool>(key) {
        return value.copied().unwrap_or(false);
    }
    args.try_contains_id(key).unwrap_or(false)
}

/// The sole classification of claim-guarded writes. Read-only and preview
/// modes remain available to a retired session for diagnosis.
fn nexus_write(command: &str, args: &ArgMatches) -> bool {
    if flag(args, "read-only") || flag(args, "dry-run") {
        return false;
    }
    match command {
        "dispatch" | "start" | "up" | "stop" | "down" | "upgrade-prep" | "council" => true,
        "halt" => args.subcommand_name() != Some("status"),
        "grant" => !flag(args, "list"),
        "tasks" => {
            flag(args, "reconcile")
                || (flag(args, "yes")
                    && ["supersede", "acknowledge", "close-stranded", "reclaimable"]
                        .iter()
                        .any(|key| supplied(args, key)))
        }
        // A prune without `--yes` is a plan.
        "worktrees" => {
            (flag(args, "yes") && supplied(args, "prune"))
                || ["merge", "rescue", "restore"]
                    .iter()
                    .any(|key| supplied(args, key))
        }
        "pickers" => supplied(args, "pass-on"),
        "activity" => args.subcommand_name().is_some_and(|name| {
            matches!(
                name,
                "send" | "reply" | "close" | "broadcast" | "nudge" | "update"
            )
        }),
        "backlog" => {
            args.subcommand_name()
                .is_some_and(|name| !matches!(name, "list" | "show"))
                && !args
                    .subcommand()
                    .is_some_and(|(_, nested)| flag(nested, "dry-run"))
        }
        _ => false,
    }
}

fn guard_nexus(command: &str, args: &ArgMatches) -> Result<(), Failure> {
    guard_nexus_token(
        command,
        args,
        std::env::var_os(mv_state::nexus_claim::TOKEN_ENV),
    )
}

fn guard_nexus_token(
    command: &str,
    args: &ArgMatches,
    token: Option<std::ffi::OsString>,
) -> Result<(), Failure> {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(());
    };
    if !nexus_write(command, args)
        || (command == "tasks" && std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1"))
    {
        return Ok(());
    }
    let token = token.to_string_lossy();
    let config = load_config(args)?;
    let mut projects = Vec::new();
    if let Ok(cwd) = std::env::current_dir().and_then(canonical) {
        if let Some((name, root)) = project_for_path(&config, &cwd) {
            projects.push((name.to_string(), root));
        }
    }
    // Mail acts as its sender. A hub session acts for the fleet using the
    // hub's own claim; a leaf token is scoped to the selected project too.
    let is_hub = projects
        .iter()
        .any(|(name, _)| name == mv_state::activity::HUB_PROJECT_NAME);
    if !is_hub && command != "activity" && command != "backlog" {
        for key in ["path", "project", "projects"] {
            if let Ok(Some(values)) = args.try_get_many::<String>(key) {
                for value in values {
                    if let Some(project) = config.projects.get(value) {
                        if let Some(path) = project.path.value() {
                            projects.push((project.name.clone(), PathBuf::from(path)));
                        }
                    } else if let Ok(path) = canonical(value) {
                        let name = project_for_path(&config, &path)
                            .map(|(n, _)| n.to_string())
                            .unwrap_or_else(|| path.display().to_string());
                        projects.push((name, path));
                    }
                }
            }
        }
        // Fleet-wide lifecycle calls act on every configured project.
        if matches!(command, "start" | "up" | "stop" | "down" | "upgrade-prep")
            && (flag(args, "all") || (!supplied(args, "projects") && command != "start"))
        {
            projects.extend(config.projects.values().filter_map(|p| {
                p.path
                    .value()
                    .map(|path| (p.name.clone(), PathBuf::from(path)))
            }));
        }
    }
    for (name, root) in projects {
        if let Err(error) = mv_state::nexus_claim::check(&root, &name, &token) {
            eprintln!("{error}");
            return Err(Failure::Reported(crate::exit::UNKNOWN));
        }
    }
    Ok(())
}

/// The one routing table from a clap subcommand name to its handler.
/// Validates shared argument constraints and the `--yes`/`--dry-run` gate
/// first, then dispatches — every registered command is wired to a real
/// handler, so reaching the final `unreachable!()` means clap accepted a
/// name this table does not know, which is a bug in the two staying in
/// sync, not a runtime condition.
pub fn run(matches: &ArgMatches) -> Result<(), Failure> {
    let (name, args) = matches.subcommand().expect("clap requires a subcommand");
    validate(args)?;
    guard_nexus(name, args)?;
    authorization(name, args)?;
    // Keep the complete routing table visible here, like Python's handlers dict.
    match name {
        "dispatch" => dispatch::run_default(args),
        "halt" => halt::run(args),
        "scratch" => scratch::run(args),
        "start" => start::run(args),
        "down" => lifecycle::run_down(args),
        "upgrade-prep" => lifecycle::run_upgrade_prep(args),
        "up" => lifecycle::run_up(args),
        "projects" => projects::run(args),
        "stop" => stop::run(args),
        "add" => add::run(args),
        "new" => new::run(args),
        "onboard" => onboard::run(args),
        "tasks" => tasks::run(args),
        "board" => board::run(args),
        "council" => council::run_default(args),
        "accounts" => accounts::run(args),
        "seat" => seat::run(args),
        "worktrees" => worktrees::run(args),
        "check" => check::run(args),
        "doctor" => doctor::run(args),
        "import-python" => import_python::run_default(args),
        "presence" => presence::run(args),
        "health" => health::run(args),
        "status" => status::run(args),
        "review-policy" => review_policy::run(args),
        "sweep" => sweep::run(args),
        "timer" => timer::run(args),
        "result" => result::run(args),
        "activity" => activity::run(args),
        "backlog" => backlog::run(args),
        "notify" => notify::run(args),
        "inspect" => inspect::run(args),
        "directives" => directives::run(args),
        "workers" => workers::run(args),
        "pickers" => pickers::run(args),
        "plugin" => plugin::run(args),
        "web" => web::run(args),
        "queue" => queue::run(args),
        "grant" => grant::run(args),
        "heavy" => heavy::run(args),
        "config" => migrate::run_default(args),
        #[cfg(windows)]
        mv_engine::runner::LANE_RUN => lane_run::run(),
        _ => unreachable!("clap only accepts commands in the routing table"),
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    /// Fails when one of these gets as far as the config, which does not exist.
    #[test]
    fn what_windows_cannot_do_yet_is_refused_first() {
        for (argv, what) in [
            (&["start", "--all"][..], "start"),
            (&["up"], "up"),
            (&["timer", "install"], "timer install"),
            (&["timer", "uninstall"], "timer uninstall"),
            (&["timer", "refresh"], "timer refresh"),
            (
                &["accounts", "statusline", "--install", "seat"],
                "accounts statusline --install",
            ),
            (
                &["onboard", "--non-interactive", "--start"],
                "onboard --start",
            ),
            (
                &["plugin", "pane", "dashboard"],
                "plugin pane: leaving a shell in the pane",
            ),
        ] {
            let matches = crate::args::command()
                .try_get_matches_from(std::iter::once("multiverse").chain(argv.iter().copied()))
                .unwrap();
            let refusal = super::run(&matches).unwrap_err();
            assert_eq!(
                refusal.to_string(),
                format!("{what} is not supported on Windows yet")
            );
            assert_eq!(refusal.code(), 1, "{what}");
        }
    }
}

#[cfg(test)]
mod nexus_guard_tests {
    use super::*;

    #[test]
    fn empty_token_is_absent_for_guard() {
        // No config arguments: reaching load_config would fail. Both callers
        // must return before reading config or comparing a project claim.
        let args = clap::Command::new("start").get_matches_from(["start"]);
        assert!(super::guard_nexus_token("start", &args, None).is_ok());
        assert!(super::guard_nexus_token("start", &args, Some("".into())).is_ok());
    }

    #[test]
    fn the_single_write_classification_covers_the_requested_surface() {
        for argv in [
            vec!["dispatch", ".", "task", "--yes"],
            vec!["tasks", "--reconcile"],
            vec!["tasks", "--supersede", "task", "--yes"],
            vec!["tasks", "--acknowledge", "task", "--yes"],
            vec!["tasks", "--close-stranded", "--yes"],
            vec!["backlog", "add", "title"],
            vec!["backlog", "done", "card"],
            vec!["backlog", "ask", "question", "--recommend", "1"],
            vec!["worktrees", ".", "--merge", "task"],
            vec!["worktrees", ".", "--prune", "--yes"],
            vec!["worktrees", ".", "--rescue"],
            vec!["worktrees", ".", "--restore", "task"],
            vec!["activity", "send", "other", "body"],
            vec!["activity", "reply", "1", "body"],
            vec!["activity", "close", "1", "--reason", "done"],
            vec!["activity", "broadcast", "body"],
            vec!["activity", "nudge"],
            vec!["activity", "update", "card", "--phase", "working"],
            vec!["start"],
            vec!["stop"],
            vec!["up"],
            vec!["down"],
            vec!["upgrade-prep"],
            vec!["halt", "on"],
            vec!["halt", "off"],
            vec!["grant", "demo"],
            vec!["council", ".", "question", "--yes"],
            vec!["pickers", "--pass-on", "card"],
        ] {
            let mut full = vec!["multiverse"];
            full.extend(argv);
            let matches = crate::args::command().try_get_matches_from(&full).unwrap();
            let (name, args) = matches.subcommand().unwrap();
            assert!(nexus_write(name, args), "{full:?}");
        }
        for argv in [
            vec!["dispatch", ".", "task", "--dry-run"],
            vec!["tasks"],
            vec!["tasks", "--supersede", "task"],
            vec!["tasks", "--acknowledge", "task"],
            vec!["tasks", "--close-stranded"],
            vec!["tasks", "--read-only", "--reconcile"],
            vec!["backlog", "list"],
            vec!["backlog", "show", "card"],
            vec!["worktrees", "."],
            vec!["worktrees", ".", "--prune"],
            vec!["worktrees", ".", "--prune", "--force"],
            vec!["worktrees", ".", "--prune", "--yes", "--dry-run"],
            vec!["activity", "inbox"],
            vec!["activity", "show", "1"],
            vec!["halt", "status"],
            vec!["grant", "--list"],
            vec!["council", ".", "question", "--dry-run"],
            vec!["down", "--dry-run"],
            vec!["pickers"],
            vec!["pickers", "--focus", "1"],
            vec!["pickers", "--decisions"],
            vec!["web"],
        ] {
            let mut full = vec!["multiverse"];
            full.extend(argv);
            let matches = crate::args::command().try_get_matches_from(&full).unwrap();
            let (name, args) = matches.subcommand().unwrap();
            assert!(!nexus_write(name, args), "{full:?}");
        }
    }
}
