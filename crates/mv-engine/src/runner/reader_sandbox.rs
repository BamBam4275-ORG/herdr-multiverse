//! The macOS sandbox around a critic or scout launch, off unless the
//! project sets `reader_sandbox = true` (card `20261226-b-60cb37`).
//!
//! A reader runs in the shared checkout, and the vendors' own path rules
//! cannot stop a redirect to a computed path (`D=README; echo > $D.md`).
//! This runs the whole vendor process, its shells included, under
//! `sandbox-exec` with a profile that denies every file write except to the
//! project's `.multiverse/`, the seat's own state, and temp directories.
//! The vendor rules stay in place as defence in depth.
//!
//! `sandbox-exec` is deprecated by Apple but has no unprivileged
//! replacement. When it is missing or refuses the profile the launch is
//! refused; nothing here ever falls back to an unsandboxed launch.
//!
//! Observed on macOS 26 and relied on below:
//!
//! - The last matching rule wins, on the path a symlink resolves to.
//! - `subpath`, `literal` and `regex` all ignore case, on a case-sensitive
//!   volume too. No rule can allow `.multiverse/` and deny a separate
//!   `.Multiverse/`, which any other process could create after the launch,
//!   so a project on such a volume is refused
//!   ([`refuse_case_sensitive_volume`]).
//! - A sandboxed process cannot apply a second profile, which is how Codex
//!   runs every command, so a Codex seat is refused ([`applies`]).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use mv_config::roles::Role;
use mv_core::proc::{run_bounded, Limits};

use super::guards::write_guard_files;
use super::platform::{native_program, quote};
use super::{PreparedLaunch, RunnerError};

/// The only `sandbox-exec` a real dispatch uses.
pub const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";

/// The generated profile and the script that applies it, in the lane guard
/// directory: fleet state, which the sandbox itself cannot write.
const PROFILE_FILE: &str = "reader.sb";
const LAUNCHER_FILE: &str = "reader-launch.sh";

const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(10);

/// Writable for every sandboxed launch: terminals and `/dev/null`, the
/// shared temp directories, and the per-user `T` and `C` directories
/// `$TMPDIR` lives in.
const SHARED_WRITABLE: &str = r#"(allow file-write*
  (subpath "/dev")
  (subpath "/private/tmp")
  (subpath "/private/var/tmp")
  (regex "^/private/var/folders/[^/]+/[^/]+/[TC](/|$)"))
"#;

/// A profile `sandbox-exec` has already accepted, and the binary to run it.
#[derive(Debug)]
pub(super) struct ReaderSandbox {
    exec: PathBuf,
    profile: String,
}

fn refused(reason: impl std::fmt::Display) -> RunnerError {
    RunnerError::Refused(format!(
        "reader_sandbox is on for this project, so this launch was refused: {reason}"
    ))
}

/// Whether a project with the switch on sandboxes this role. An error is a
/// role that must be sandboxed but cannot be here.
pub fn applies(role: &str, kind: &str) -> Result<bool, RunnerError> {
    if ![Role::Critic, Role::Scout]
        .iter()
        .any(|reader| reader.config_key() == role)
    {
        return Ok(false);
    }
    if kind == "codex" {
        return Err(refused(
            "a Codex seat cannot run in it, because Codex sandboxes each of its own commands and \
             macOS does not allow one sandbox inside another; use a seat of another vendor",
        ));
    }
    if !cfg!(target_os = "macos") {
        return Err(refused(if cfg!(windows) {
            "the reader sandbox is not supported on Windows yet; only macOS has a sandbox backend \
             so far"
        } else {
            "only macOS has a sandbox backend so far"
        }));
    }
    Ok(true)
}

/// The sandbox `launch` must run in, or `None` when the switch is off
/// (`exec` is `None`) or the role is not a reader. The profile is applied to
/// a harmless command first, so a missing or refusing `sandbox-exec` is an
/// error here, before anything runs.
pub(super) fn prepare(
    exec: Option<&Path>,
    launch: &PreparedLaunch,
    hub_root: Option<&Path>,
) -> Result<Option<ReaderSandbox>, RunnerError> {
    let Some(exec) = exec else {
        return Ok(None);
    };
    if !applies(&launch.role, &launch.kind)? {
        return Ok(None);
    }
    if launch.command.is_none() && native_program(&launch.kind).is_none() {
        return Err(refused(format!(
            "seat kind {:?} has no `command`, and its program is not known",
            launch.kind
        )));
    }
    refuse_case_sensitive_volume(&launch.project_root)?;
    let home = mv_config::load::resolve_home_dir();
    let profile = profile(launch, home.as_deref(), hub_root)?;
    preflight(exec, &profile)?;
    Ok(Some(ReaderSandbox {
        exec: exec.to_path_buf(),
        profile,
    }))
}

fn preflight(exec: &Path, profile: &str) -> Result<(), RunnerError> {
    let output = run_bounded(
        Command::new(exec)
            .arg("-p")
            .arg(profile)
            .arg("/usr/bin/true"),
        None,
        Limits::within(PREFLIGHT_TIMEOUT),
    )
    .map_err(|error| refused(format!("cannot run {}: {error}", exec.display())))?;
    match output.status {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(refused(format!(
            "{} could not apply the profile ({status}): {}",
            exec.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))),
        None => Err(refused(format!(
            "{} did not finish within {} s",
            exec.display(),
            PREFLIGHT_TIMEOUT.as_secs()
        ))),
    }
}

/// Write the profile and a script that sources `launch_script` inside it,
/// and return that script for the pane to source in its place.
///
/// The sandbox starts a fresh interactive shell because a seat's `command`
/// may be a function or alias from the user's startup files, which
/// `sandbox-exec` could not find. Everything `launch.sh` does, clearing auth
/// variables included, happens in that shell after its startup files, as it
/// does in the pane's own shell without the sandbox.
pub(super) fn write_launcher(
    guard: &Path,
    sandbox: &ReaderSandbox,
    launch_script: &Path,
) -> Result<PathBuf, RunnerError> {
    let source = format!(". {}", quote(&launch_script.to_string_lossy()));
    let launcher = format!(
        "{} -f {} \"${{SHELL:-/bin/sh}}\" -i -c {}\n",
        quote(&sandbox.exec.to_string_lossy()),
        quote(&guard.join(PROFILE_FILE).to_string_lossy()),
        quote(&source),
    );
    write_guard_files(
        guard,
        &[
            (PROFILE_FILE, sandbox.profile.as_bytes(), 0o600),
            (LAUNCHER_FILE, launcher.as_bytes(), 0o600),
        ],
    )?;
    Ok(guard.join(LAUNCHER_FILE))
}

/// The Seatbelt profile for `launch`. The project rules come last, so no
/// writable directory around the checkout can reopen it.
fn profile(
    launch: &PreparedLaunch,
    home: Option<&Path>,
    hub_root: Option<&Path>,
) -> Result<String, RunnerError> {
    let project = fs::canonicalize(&launch.project_root).map_err(|error| {
        refused(format!(
            "cannot resolve {}: {error}",
            launch.project_root.display()
        ))
    })?;
    refuse_case_variants(&project)?;
    let state = project.join(".multiverse");
    let home = home.map(resolve);

    let mut profile =
        format!("(version 1)\n(allow default)\n(deny file-write*)\n{SHARED_WRITABLE}");
    for dir in seat_dirs(launch, home.as_deref()) {
        let dir = resolve(&dir);
        if home.as_ref().is_some_and(|home| home.starts_with(&dir)) {
            return Err(refused(format!(
                "the seat's state directory {} holds the whole home directory",
                dir.display()
            )));
        }
        if dir.starts_with(&project) && !dir.starts_with(&state) {
            return Err(refused(format!(
                "the seat's state directory {} is inside the read-only project",
                dir.display()
            )));
        }
        profile.push_str(&allow(&dir)?);
    }
    // What the lane-side `multiverse` commands write outside the project,
    // the same two directories a Codex reader is granted.
    if let Some(fleet_state) = environment(launch, "MULTIVERSE_STATE_DIR") {
        profile.push_str(&allow(&resolve(&fleet_state).join("heavy"))?);
    }
    if let Some(hub) = hub_root {
        let mail = resolve(hub)
            .join(".multiverse")
            .join(mv_state::log::HUB_MAIL_SUBDIR);
        profile.push_str(&allow(&mail)?);
    }
    let quoted_state = sbpl_string(&state)?;
    profile.push_str(&format!(
        "(deny file-write* (subpath {}))\n\
         (allow file-write* (subpath {quoted_state}))\n\
         (deny file-write-create file-write-unlink (literal {quoted_state}))\n",
        sbpl_string(&project)?
    ));
    Ok(profile)
}

fn allow(dir: &Path) -> Result<String, RunnerError> {
    Ok(format!(
        "(allow file-write* (subpath {}))\n",
        sbpl_string(dir)?
    ))
}

fn environment(launch: &PreparedLaunch, name: &str) -> Option<PathBuf> {
    launch
        .environment
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| PathBuf::from(value))
        .filter(|path| path.is_absolute())
}

/// The seat's own state and cache directories: the account's config
/// directory, plus what the vendor keeps below the home directory whatever
/// that is. The directories vendors install themselves into are left out: a
/// program planted there would later run outside the sandbox.
fn seat_dirs(launch: &PreparedLaunch, home: Option<&Path>) -> Vec<PathBuf> {
    let below_home: &[&str] = match launch.kind.as_str() {
        // Not `Library/Keychains`, where Claude keeps its login: the same
        // files hold credentials that are not this seat's.
        "claude" => &[
            ".cache/claude",
            ".local/state/claude",
            "Library/Caches/claude-cli-nodejs",
        ],
        "antigravity" | "agy" => &[".gemini"],
        _ => &[],
    };
    // Beside its config directory, `prepare` sets only `MULTIVERSE_*`.
    let config_dirs = launch
        .environment
        .iter()
        .filter(|(key, _)| key != "HOME" && !key.starts_with("MULTIVERSE_"))
        .map(|(_, value)| PathBuf::from(value))
        .filter(|path| path.is_absolute());
    config_dirs
        .chain(home.into_iter().flat_map(|home| {
            let below = below_home.iter();
            below.map(move |name| mv_core::path::join(home, name))
        }))
        .collect()
}

/// `path` as Seatbelt will see it: symlinks resolved as far as the path
/// exists, since a vendor may only create the rest on its first run.
fn resolve(path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolve(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// A Seatbelt string literal. A control character has no form checked
/// against the real parser, so such a path is refused, not guessed at.
fn sbpl_string(path: &Path) -> Result<String, RunnerError> {
    let text = path
        .to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .ok_or_else(|| {
            refused(format!(
                "the profile cannot name {path:?}: not UTF-8, or it holds a control character"
            ))
        })?;
    Ok(format!(
        "\"{}\"",
        text.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// Refuse a project whose volume tells `.multiverse` and `.Multiverse`
/// apart: the profile cannot, and looking for a second one before the launch
/// says nothing about later. Whether a volume ignores case never changes, so
/// this answer still holds while the lane runs.
///
/// Judged by looking up one entry of the project under its swapped-case
/// name. A file with several links is passed over, because the other
/// spelling could be a link to the same file. With nothing to judge by, the
/// launch is refused.
#[cfg(unix)]
fn refuse_case_sensitive_volume(project: &Path) -> Result<(), RunnerError> {
    use std::os::unix::fs::MetadataExt;

    for entry in fs::read_dir(project)? {
        let name = entry?.file_name();
        let Some(swapped) = name.to_str().map(swap_case) else {
            continue;
        };
        if name == *swapped {
            continue;
        }
        // An entry deleted since the listing says nothing either way.
        let Ok(entry) = fs::symlink_metadata(project.join(&name)) else {
            continue;
        };
        if !entry.is_dir() && entry.nlink() != 1 {
            continue;
        }
        let ignores_case = match fs::symlink_metadata(project.join(&swapped)) {
            Ok(found) => {
                (found.dev(), found.ino()) == (entry.dev(), entry.ino())
                    && (found.is_dir() || found.nlink() == 1)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        if ignores_case {
            return Ok(());
        }
        return Err(refused(format!(
            "{} is on a case-sensitive volume, where macOS would also let the lane write to any \
             other spelling of .multiverse; move the project to a volume that ignores case",
            project.display()
        )));
    }
    Err(refused(format!(
        "cannot tell whether the volume of {} ignores case, because the project holds no entry \
         to judge by",
        project.display()
    )))
}

/// Never asked: [`applies`] has refused the launch before.
#[cfg(windows)]
fn refuse_case_sensitive_volume(project: &Path) -> Result<(), RunnerError> {
    Err(refused(format!(
        "whether the volume of {} ignores case cannot be determined on Windows yet",
        project.display()
    )))
}

#[cfg(unix)]
fn swap_case(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect()
}

/// Refuse a project holding another spelling of `.multiverse`: the profile
/// would leave it writable. On a volume that ignores case there can only be
/// one such entry, and this refuses it when it is not spelled exactly.
fn refuse_case_variants(project: &Path) -> Result<(), RunnerError> {
    for entry in fs::read_dir(project)? {
        let name = entry?.file_name();
        if is_case_variant(&name.to_string_lossy()) {
            return Err(refused(format!(
                "{} differs from .multiverse only by case, and macOS cannot tell them apart in \
                 a sandbox rule; rename or remove it",
                project.join(&name).display()
            )));
        }
    }
    Ok(())
}

/// Folded through upper case, as file systems do, so that `ſ` equals `s`.
fn is_case_variant(name: &str) -> bool {
    name != ".multiverse" && name.to_uppercase() == ".MULTIVERSE"
}

// Unix only: the profile and its paths are those of macOS. See `windows_tests` for
// the refusal.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn launch(root: &Path, kind: &str) -> PreparedLaunch {
        PreparedLaunch {
            project_root: root.join("project"),
            project: "sandbox".into(),
            cwd: root.join("project"),
            task_id: "20261226-critic-abcdef".into(),
            agent_name: "example-critic".into(),
            role: "critic".into(),
            kind: kind.into(),
            model: "test-model".into(),
            seat: "test-seat".into(),
            brief: "review\n".into(),
            native_args: Vec::new(),
            environment: vec![
                (
                    "SEAT_HOME".into(),
                    root.join("seat").to_string_lossy().into_owned(),
                ),
                (
                    "MULTIVERSE_STATE_DIR".into(),
                    root.join("fleet").to_string_lossy().into_owned(),
                ),
            ],
            clear_auth: Vec::new(),
            command: None,
        }
    }

    /// A canonical temp root with an empty `project/` in it.
    fn root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("project")).unwrap();
        (dir, root)
    }

    /// The exact profile. The project rules come after every other grant,
    /// and neither a quote nor a backslash in a path ends its string.
    #[test]
    fn the_profile_denies_the_project_last_and_escapes_its_paths() {
        let (_dir, root) = root();
        let project = root.join("a\"b\\c");
        fs::create_dir(&project).unwrap();
        let mut launch = launch(&root, "claude");
        launch.project_root.clone_from(&project);
        let shown = root.display();
        let expected = format!(
            "(version 1)\n(allow default)\n(deny file-write*)\n{SHARED_WRITABLE}\
             (allow file-write* (subpath \"{shown}/seat\"))\n\
             (allow file-write* (subpath \"{shown}/home/.cache/claude\"))\n\
             (allow file-write* (subpath \"{shown}/home/.local/state/claude\"))\n\
             (allow file-write* (subpath \"{shown}/home/Library/Caches/claude-cli-nodejs\"))\n\
             (allow file-write* (subpath \"{shown}/fleet/heavy\"))\n\
             (allow file-write* (subpath \"{shown}/hub/.multiverse/mail\"))\n\
             (deny file-write* (subpath \"{shown}/a\\\"b\\\\c\"))\n\
             (allow file-write* (subpath \"{shown}/a\\\"b\\\\c/.multiverse\"))\n\
             (deny file-write-create file-write-unlink \
             (literal \"{shown}/a\\\"b\\\\c/.multiverse\"))\n"
        );
        assert_eq!(
            profile(&launch, Some(&root.join("home")), Some(&root.join("hub"))).unwrap(),
            expected
        );
    }

    /// The user's keychains hold far more than this seat's login, so no
    /// Claude grant may name them, a directory above them or a file in them.
    #[test]
    fn a_claude_reader_is_not_granted_the_user_keychains() {
        let (_dir, root) = root();
        let home = root.join("home");
        let keychains = home.join("Library/Keychains");
        let dirs = seat_dirs(&launch(&root, "claude"), Some(&home));
        assert!(dirs.contains(&home.join(".cache/claude")), "{dirs:?}");
        for dir in dirs {
            assert!(
                !dir.starts_with(&keychains) && !keychains.starts_with(&dir),
                "{dir:?}"
            );
        }
    }

    #[test]
    fn a_seat_directory_that_would_undo_the_sandbox_is_refused() {
        let (_dir, root) = root();
        let home = root.join("users/me");
        for (seat, reason) in [
            (root.join("project/.seat"), "inside the read-only project"),
            (root.join("users"), "holds the whole home directory"),
            (home.clone(), "holds the whole home directory"),
            (root.join("seat\nhome"), "control character"),
        ] {
            let mut launch = launch(&root, "grok");
            launch.environment[0].1 = seat.to_string_lossy().into_owned();
            let error = profile(&launch, Some(&home), None).unwrap_err().to_string();
            assert!(error.contains(reason), "{seat:?}: {error}");
        }
        let mut launch = launch(&root, "grok");
        launch.environment[0].1 = root
            .join("project/.multiverse/seat")
            .to_string_lossy()
            .into_owned();
        assert!(profile(&launch, Some(&home), None).is_ok());
    }

    /// A rule cannot tell `.Multiverse/` from `.multiverse/`, so a project
    /// that already holds one is refused. This entry stands alone, which any
    /// volume allows.
    #[test]
    fn a_project_with_another_spelling_of_the_state_directory_is_refused() {
        for name in [".Multiverse", ".MULTIVERSE", ".multiverſe"] {
            assert!(is_case_variant(name), "{name}");
        }
        for name in [".multiverse", ".multiverse2", "multiverse", "README.md"] {
            assert!(!is_case_variant(name), "{name}");
        }
        let (_dir, root) = root();
        let launch = launch(&root, "grok");
        assert!(profile(&launch, None, None).is_ok());
        fs::create_dir(root.join("project/.Multiverse")).unwrap();
        let error = profile(&launch, None, None).unwrap_err().to_string();
        assert!(error.contains("differs from .multiverse only by case"));
    }

    /// The volume regression must stay isolated even when its refusal is
    /// removed: preflight must never reach the host's sandbox facility.
    #[test]
    fn the_case_sensitive_volume_regression_does_not_use_the_host_sandbox() {
        let (_, regression) = include_str!("reader_sandbox.rs")
            .split_once(concat!(
                "fn ",
                "a_project_on_a_case_sensitive_volume_is_refused_before_any_variant_exists()"
            ))
            .unwrap();
        let (regression, _) = regression.split_once("\n    }\n").unwrap();
        assert!(!regression.contains("SANDBOX_EXEC_PATH"));
        assert!(!regression.contains(SANDBOX_EXEC_PATH));
    }

    /// On a case-sensitive volume another process can create `.Multiverse/`
    /// after every check has passed, and the profile would leave it
    /// writable. No such directory exists here, so only the volume can be
    /// the reason to refuse. `/dev` is the one case-sensitive volume every
    /// Mac has mounted; nothing is written to it.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_project_on_a_case_sensitive_volume_is_refused_before_any_variant_exists() {
        let (_dir, root) = root();
        let mut launch = launch(&root, "grok");
        launch.project_root = "/dev".into();
        let exec = root.join("missing-sandbox-exec");
        assert!(!exec.exists());
        let error = prepare(Some(&exec), &launch, None).unwrap_err().to_string();
        assert!(error.contains("is on a case-sensitive volume"), "{error}");
    }

    /// The answer follows the volume the tests run on, so a case-sensitive
    /// host covers the refusal and a normal Mac the acceptance.
    #[test]
    fn the_volume_is_judged_by_an_entry_with_one_link() {
        let (_dir, root) = root();
        let project = root.join("project");
        let error = refuse_case_sensitive_volume(&project)
            .unwrap_err()
            .to_string();
        assert!(error.contains("no entry to judge by"), "{error}");

        fs::write(project.join("README.md"), "original\n").unwrap();
        let ignores_case = project.join("readme.MD").exists();
        let judged = refuse_case_sensitive_volume(&project);
        assert_eq!(judged.is_ok(), ignores_case, "{judged:?}");
        if !ignores_case {
            // Both spellings now lead to one file, as if case were ignored.
            fs::hard_link(project.join("README.md"), project.join("readme.MD")).unwrap();
            assert!(refuse_case_sensitive_volume(&project).is_err());
        }
    }

    #[test]
    fn only_critics_and_scouts_are_sandboxed_and_never_on_codex() {
        for role in ["builder", "seer", "council", "archivist", "nexus"] {
            assert!(!applies(role, "codex").unwrap(), "{role}");
        }
        for role in ["critic", "scout"] {
            let error = applies(role, "codex").unwrap_err().to_string();
            assert!(error.contains("Codex seat cannot run in it"), "{error}");
            assert_eq!(
                applies(role, "claude").is_ok_and(|sandboxed| sandboxed),
                cfg!(target_os = "macos"),
                "{role}"
            );
        }
        let (_dir, root) = root();
        assert!(prepare(None, &launch(&root, "codex"), None)
            .unwrap()
            .is_none());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::runner::test_support::fixture;

    /// With the switch on, a reader is refused and never started without the
    /// sandbox. A writer needs none.
    #[test]
    fn windows_refuses_a_reader_that_must_be_sandboxed() {
        let (sandbox, mut store, _fake) = fixture();
        let exec = sandbox.0.join("missing-sandbox-exec");
        store.launch.kind = "grok".into();
        for role in ["critic", "scout"] {
            store.launch.role = role.into();
            let error = prepare(Some(&exec), &store.launch, None)
                .unwrap_err()
                .to_string();
            assert!(error.contains("not supported on Windows yet"), "{error}");
            assert!(prepare(None, &store.launch, None).unwrap().is_none());
        }
        assert!(!applies("builder", "grok").unwrap());
    }

    #[test]
    fn windows_writes_no_sandbox_launcher() {
        let (sandbox, _store, _fake) = fixture();
        let guard = sandbox.0.join("guard");
        let sandboxed = ReaderSandbox {
            exec: sandbox.0.join("missing-sandbox-exec"),
            profile: "(version 1)".into(),
        };
        let error = write_launcher(&guard, &sandboxed, &sandbox.0.join("launch.sh")).unwrap_err();
        assert!(error.to_string().contains("not supported on Windows yet"));
        assert!(!guard.exists());
    }
}
