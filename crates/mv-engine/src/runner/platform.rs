//! What depends on the operating system and its shell: the task directory's private
//! files, fleet-state paths, the host's load, and the quoted launch lines.

use std::fs;
#[cfg(unix)]
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;

use mv_herdr::argv::{self, HerdrCommand};

use super::guards::{install_lane_guard, lane_guard_setup_line};
use super::{PreparedLaunch, RunnerError};

/// Refuse to start an agent on Windows, before anything is created or
/// recorded for it: its pane, lane guard and launch lines are POSIX shell.
pub(super) fn refuse_unsupported_start() -> Result<(), RunnerError> {
    if cfg!(windows) {
        return Err(RunnerError::Refused(
            "starting an agent is not supported on Windows yet (card 20261229-b-ca0f0b); nothing \
             was started"
                .into(),
        ));
    }
    Ok(())
}

/// The 1-minute load average from `/proc/loadavg` (`0.52 0.58 0.59 1/389
/// 12345`) or macOS `sysctl -n vm.loadavg` (`{ 1.88 2.01 2.10 }`): the
/// first number either way.
pub(super) fn parse_loadavg(text: &str) -> Option<f64> {
    text.trim()
        .trim_start_matches('{')
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// This host's 1-minute load average divided by its CPU count, or `None`
/// when either cannot be read, as always on Windows, which has no such
/// average. Production only; tests pass a load to
/// [`Timing::scaled_for_load`](super::Timing::scaled_for_load) instead and never read the real host.
pub fn host_load_per_cpu() -> Option<f64> {
    if cfg!(windows) {
        return None;
    }
    let text = fs::read_to_string("/proc/loadavg").ok().or_else(|| {
        let output = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "vm.loadavg"])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    })?;
    let cpus = thread::available_parallelism().ok()?.get();
    Some(parse_loadavg(&text)? / cpus as f64)
}

/// The task directory [`write_brief`] created exclusively for this run.
/// Holding it open keeps its identity (device and inode on Unix) from being
/// reused, so a directory that later has the same one is this one.
#[derive(Debug)]
pub(super) struct OwnTaskDir(#[cfg(unix)] File, #[cfg(windows)] mv_core::folder::Folder);

impl OwnTaskDir {
    pub(super) fn is_at(&self, path: &Path) -> bool {
        #[cfg(unix)]
        let own = mv_core::secure_open::file_identity(&self.0);
        #[cfg(windows)]
        let own = self.0.identity();
        match (own, mv_core::secure_open::path_identity(path)) {
            (Ok(own), Ok(found)) => own == found,
            _ => false,
        }
    }
}

pub(super) fn task_dir(launch: &PreparedLaunch) -> PathBuf {
    launch
        .cwd
        .join(".multiverse")
        .join("tasks")
        .join(&launch.task_id)
}

/// Fresh task directories prevent accidental overwrite on redispatch. The
/// store must rebind collisions while holding its project lock. Fsync the
/// brief and its directory before any pane or prompt can observe it; Windows
/// flushes the brief and cannot flush a directory. The launch id goes in
/// first, so a directory with a brief always has one.
pub(super) fn write_brief(launch: &PreparedLaunch) -> Result<(PathBuf, OwnTaskDir), RunnerError> {
    let state = launch.cwd.join(".multiverse");
    let tasks = state.join("tasks");
    for path in [&state, &tasks] {
        match mv_core::private::create_dir(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(path)?.is_dir() {
                    return Err(RunnerError::Refused(
                        "task parent is not a real directory".into(),
                    ));
                }
                // Critic finding 11: Python always `chmod(0o700)`s `tasks/`
                // and the task dir, even when they already existed — a
                // pre-existing 0755 `.multiverse`/`tasks` (e.g. the shared
                // checkout a reader uses) must not stay world-readable just
                // because this dispatch did not create it.
                mv_core::private::restrict_dir(path)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let directory = task_dir(launch);
    mv_core::private::create_dir(&directory)?;
    mv_state::tasks::write_launch_id(&directory)?;
    let brief = directory.join("brief.md");
    let own_dir = write_new_brief(&brief, &launch.brief, &directory)?;
    for dir in [&tasks, &state, &launch.cwd] {
        mv_core::atomic::flush_entries(dir)?;
    }
    Ok((brief, own_dir))
}

/// Create the brief in the new task `directory`, and hold that directory.
fn write_new_brief(brief: &Path, text: &str, directory: &Path) -> std::io::Result<OwnTaskDir> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(brief)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        let own_dir = File::open(directory)?;
        own_dir.sync_all()?;
        Ok(OwnTaskDir(own_dir))
    }
    #[cfg(windows)]
    {
        mv_core::atomic::write_atomic_new(brief, |file| file.write_all(text.as_bytes()))?;
        mv_core::folder::Folder::open(directory).map(OwnTaskDir)
    }
}

/// Card `20261124-b-258fad`: the command route's full launch line —
/// `cd`, env-prefix words, the seat command and every native arg, the
/// Codex fleet permission table included — runs to several KB, past the
/// 1024-byte line Herdr will type into a canonical-mode terminal. Write it
/// to `launch.sh` in the task directory instead, byte-for-byte the line
/// that used to be typed, and source it from a short `pane run` line:
/// sourcing (not `exec sh`) keeps today's semantics — same interactive
/// shell, same env and cwd, and a configured shell-function wrapper still
/// resolves. Holds nothing the typed line did not already carry, in the
/// same owner-only task directory as `brief.md`. Rewritten (not
/// `create_new`) so the never-started retry can reuse it — atomically,
/// and kept at `0700`.
///
/// Card `20261220-b-b69dd6`: the script's first line prepends the lane
/// guard (see [`install_lane_guard`]) to `PATH` and installs shell startup
/// hooks via a sourced setup file; `line` follows unchanged
/// on the second, so the dispatch preview's [`command_launch_line`] is
/// still that line byte-for-byte.
pub(super) fn write_launch_script(
    launch: &PreparedLaunch,
    line: &str,
) -> Result<PathBuf, RunnerError> {
    let guard = install_lane_guard(launch)?;
    let path = task_dir(launch).join("launch.sh");
    let script = format!("{}\n{line}\n", lane_guard_setup_line(&guard));
    // Replaced by rename with `0700` already set on the temp fd before
    // fsync and rename, so a pane sourcing `launch.sh` never sees a
    // truncated script or a non-executable `0600` window.
    mv_core::atomic::write_atomic_with_mode(&path, script.as_bytes(), 0o700)?;
    Ok(path)
}

/// The absolute fleet state directory dispatch bound to this launch.
pub(super) fn launch_state_dir(launch: &PreparedLaunch) -> Result<PathBuf, RunnerError> {
    launch
        .environment
        .iter()
        .find(|(key, _)| key == "MULTIVERSE_STATE_DIR")
        .map(|(_, value)| PathBuf::from(value))
        .filter(|path| path.is_absolute())
        .ok_or_else(|| {
            RunnerError::Refused(
                "lane guard requires an absolute MULTIVERSE_STATE_DIR in the launch environment"
                    .into(),
            )
        })
}

/// Whether `name` is one plain path component. A colon on Windows would name
/// a stream of another file.
pub(super) fn is_single_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(std::path::Component::Normal(_)))
        && parts.next().is_none()
        && !name.contains('/')
        && !(cfg!(windows) && name.contains(':'))
}

/// Return the fleet-state directory for `kind`, such as `lane-guard` for
/// "lane guard", and `project`'s `tasks` directory in it, from one canonical
/// state lookup.
pub(super) fn project_state_dirs(
    kind: &str,
    state: &Path,
    project: &Path,
) -> std::io::Result<(PathBuf, PathBuf)> {
    if !state.is_absolute() || !project.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid {kind} path"),
        ));
    }
    let state = fs::canonicalize(state).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("cannot canonicalize {kind} state directory: {error}"),
        )
    })?;
    let root = state.join(kind.replace(' ', "-"));
    let mut dir = root.clone();
    #[cfg(unix)]
    let project = std::os::unix::ffi::OsStrExt::as_bytes(project.as_os_str());
    // The key must stay the same for a project, so only a path with one clear
    // spelling in bytes gets one.
    #[cfg(windows)]
    let project = project
        .to_str()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("a {kind} path that is not valid Unicode is not supported on Windows"),
            )
        })?
        .as_bytes();
    let key: String = project.iter().map(|byte| format!("{byte:02x}")).collect();
    for chunk in key.as_bytes().chunks(120) {
        dir.push(std::str::from_utf8(chunk).expect("hex project key"));
    }
    Ok((root, dir.join("tasks")))
}

/// [`argv::pane_run`], refused with a clear reason instead of handing
/// Herdr a line its canonical-mode terminal would reject (card
/// `20261124-b-258fad`).
pub(super) fn pane_run_checked(pane: &str, script: &str) -> Result<HerdrCommand, RunnerError> {
    if !argv::pane_run_fits(script) {
        return Err(RunnerError::Refused(format!(
            "launch line for pane {pane} is {} bytes; Herdr refuses a typed line of {} \
             bytes or more",
            script.len(),
            argv::PANE_RUN_LINE_LIMIT
        )));
    }
    Ok(argv::pane_run(pane, script))
}

pub(super) fn quote(value: &str) -> String {
    argv::posix_quote(value)
}

/// Shell quote removal and escapes only: expansions, operators and comment
/// markers remain literal data for `quote_command_words` to quote safely.
/// Kept local so this runner-only fix needs no manifest or lockfile changes.
pub(super) fn command_words(command: &str) -> Result<Vec<String>, RunnerError> {
    let invalid =
        |reason| RunnerError::Refused(format!("config error: invalid launch command: {reason}"));
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quoted = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (Some('\''), '\'') | (Some('"'), '"') => quoted = None,
            (Some('\''), _) => word.push(c),
            (Some('"'), '\\') => {
                if matches!(chars.peek(), Some('"' | '\\' | '$' | '`' | '\n')) {
                    let escaped = chars.next().expect("peeked escape");
                    if escaped != '\n' {
                        word.push(escaped);
                    }
                } else {
                    word.push(c);
                }
            }
            (Some(_), _) => word.push(c),
            (None, '\'' | '"') => {
                quoted = Some(c);
                started = true;
            }
            (None, '\\') => {
                let escaped = chars.next().ok_or_else(|| invalid("trailing escape"))?;
                if escaped != '\n' {
                    word.push(escaped);
                    started = true;
                }
            }
            (None, _) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, _) => {
                word.push(c);
                started = true;
            }
        }
    }
    match quoted {
        Some('\'') => return Err(invalid("unbalanced single quote")),
        Some(_) => return Err(invalid("unbalanced double quote")),
        None => {}
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

/// Quotes a config `command` word by word before it is spliced into a
/// `pane run` script (Herdr's own argv takes a single script string; there
/// is no argv seam to hand it instead). A bare `NAME=value` prefix — the
/// documented env-wrapper syntax, e.g. `CACHE=1 claude-interactive` — must
/// keep its `NAME=` unquoted for the shell to recognize it as an
/// assignment at all: quoting the whole word (`'NAME=value'`) makes the
/// shell look for a program literally named that instead of setting a
/// variable. Quoting only the value still blocks injection through it.
/// Every word once the prefix ends, including the binary/function name
/// itself, is quoted in full, the same way `native_args` already are —
/// quoting survives function-name lookup (quote removal happens before a
/// command word is resolved), so a configured shell-function wrapper still
/// runs. Shell quotes and escapes are removed before re-quoting each word;
/// malformed quoting is a configuration error, never a whitespace fallback.
pub(super) fn quote_command_words(command: &str) -> Result<String, RunnerError> {
    let mut quoted = Vec::new();
    let mut in_prefix = true;
    for word in command_words(command)? {
        if in_prefix {
            if let Some((name, value)) = word.split_once('=') {
                if is_shell_identifier(name) {
                    quoted.push(format!("{name}={}", quote(value)));
                    continue;
                }
            }
            in_prefix = false;
        }
        quoted.push(quote(&word));
    }
    Ok(quoted.join(" "))
}

#[cfg(test)]
type CommandLaunchLineHook = fn(&str, &str, &[String]) -> Result<String, RunnerError>;

#[cfg(test)]
std::thread_local! {
    static COMMAND_LAUNCH_LINE_HOOK: std::cell::Cell<Option<CommandLaunchLineHook>> =
        const { std::cell::Cell::new(None) };
}

/// Builds the command route's `launch.sh` line from an already-formatted
/// `cd <cwd>` prefix so `start_agent_in_pane` builds `cd` once and reuses it
/// for both `launch.sh` and the `pane run` sourcing line.
pub(super) fn command_launch_line_with_cd(
    cd: &str,
    command: &str,
    native_args: &[String],
    lane_env_file: Option<&Path>,
) -> Result<String, RunnerError> {
    #[cfg(test)]
    if let Some(hook) = COMMAND_LAUNCH_LINE_HOOK.get() {
        return hook(cd, command, native_args);
    }
    let command = quote_command_words(command)?;
    let args = native_args
        .iter()
        .map(|s| quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    let setup = environment_setup_line(cd, &["MULTIVERSE_NEXUS_TOKEN"], lane_env_file);
    Ok(format!("{setup} && {command} {args}"))
}

/// The command route's full launch line — `cd`, the shell-quoted
/// `command` words and every quoted native arg — byte-for-byte what
/// `start_agent_in_pane` writes to the task's `launch.sh` (card
/// `20261207-b-942d0e`). Public so the dispatch dry-run preview prints this
/// exact line, and refuses malformed quoting with the same error, instead
/// of re-deriving it.
pub fn command_launch_line(
    cwd: &Path,
    command: &str,
    native_args: &[String],
) -> Result<String, RunnerError> {
    let cd = format!("cd {}", quote(&cwd.to_string_lossy()));
    command_launch_line_with_cd(&cd, command, native_args, None)
}

/// The shared preview/runner launch builder with an optional project file.
/// Only its quoted path is included; values never enter a Herdr command.
pub fn command_launch_line_with_env(
    cwd: &Path,
    command: &str,
    native_args: &[String],
    lane_env_file: Option<&Path>,
) -> Result<String, RunnerError> {
    let cd = format!("cd {}", quote(&cwd.to_string_lossy()));
    command_launch_line_with_cd(&cd, command, native_args, lane_env_file)
}

/// Whether `agent start ... -- <args>` is safe for these args (card
/// `20261225-b-0d968f`). Herdr types the agent's command line into the pane
/// itself, and a canonical-mode terminal drops everything past its line
/// limit: a codex permission table or a grok `--deny` list, several KB
/// long, is then cut inside a quoted word, and the shell waits at `quote>`
/// for the rest. The line is measured fully quoted, the longest form Herdr
/// could type. How Herdr quotes is not ours to check, so an apostrophe or a
/// control character (a typed newline submits the line) never goes that way.
pub(super) fn native_args_can_be_typed(kind: &str, args: &[String]) -> bool {
    let line = std::iter::once(argv::herdr_kind(kind))
        .chain(args.iter().map(String::as_str))
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ");
    argv::pane_run_fits(&line)
        && !args
            .iter()
            .any(|arg| arg.chars().any(|c| c == '\'' || c.is_control()))
}

/// The program `agent start --kind <kind>` runs, for the vendors dispatch
/// passes native args to. `None` for any other kind, which keeps `agent
/// start`: its program name would be a guess.
pub(super) fn native_program(kind: &str) -> Option<&'static str> {
    match argv::herdr_kind(kind) {
        "claude" => Some("claude"),
        "codex" => Some("codex"),
        "grok" => Some("grok"),
        "agy" => Some("agy"),
        _ => None,
    }
}

/// The `launch.sh` line for a seat with no `command` whose args Herdr must
/// not type: the setup the `agent start` route types, then the program it
/// would have started with the same args. `program` is a fixed name from
/// [`native_program`], left bare so an alias in the pane's shell applies as
/// it does to a typed command.
pub(super) fn native_launch_line(
    cd: &str,
    program: &str,
    native_args: &[String],
    clear: &[&str],
    lane_env_file: Option<&Path>,
) -> String {
    let args = native_args
        .iter()
        .map(|s| quote(s))
        .collect::<Vec<_>>()
        .join(" ");
    let setup = environment_setup_line(cd, clear, lane_env_file);
    format!("{setup} && {program} {args}")
}

/// Shell setup shared by command launches and Herdr's agent-start route.
/// The group keeps sourcing conditional on a successful cd and refuses the
/// agent unless the snapshot is readable and sourced successfully.
pub fn environment_setup_line(cd: &str, clear: &[&str], lane_env_file: Option<&Path>) -> String {
    let mut line = format!("{cd} && {}", argv::clear_auth_script(clear));
    if let Some(path) = lane_env_file {
        let path = quote(&path.to_string_lossy());
        // A missing dot operand can exit non-interactive POSIX shells before
        // an error branch runs. Check readability first for a fixed diagnostic.
        line.push_str(&format!(
            " && {{ if [ -r {path} ] && set -a && . {path}; then set +a; \
             else printf '%s\\n' 'multiverse: cannot source lane environment snapshot' >&2; false; fi; }}"
        ));
    }
    line
}

fn is_shell_identifier(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

/// Human-readable pane title: the running program (the first word of
/// `launch.command` that isn't an env assignment, falling back to `kind`),
/// alongside the agent/model/seat/role/task identifiers. Words are split by
/// the same shell-aware `command_words` the launch line uses, so a quoted
/// assignment value (`ENV='a b' tool`) is never mistaken for the program
/// (card `20261207-b-942d0e`); an assignment is a word
/// `quote_command_words` keeps as one, a shell-identifier `NAME=`.
pub fn pane_label(launch: &PreparedLaunch) -> String {
    let program = launch
        .command
        .as_deref()
        .and_then(|command| command_words(command).ok())
        .and_then(|words| {
            words.into_iter().find(|word| {
                !word
                    .split_once('=')
                    .is_some_and(|(name, _)| is_shell_identifier(name))
            })
        })
        .unwrap_or_else(|| launch.kind.clone());
    format!(
        "{} · {} · {} · {} · {} {}",
        launch.agent_name, program, launch.model, launch.seat, launch.role, launch.task_id
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::runner::orchestration::{dispatch, start_agent_in_pane};
    use crate::runner::test_support::fixture;
    #[cfg(unix)]
    use crate::runner::test_support::{guarded_launch_script, timing, Sandbox, Store};
    #[cfg(unix)]
    use crate::runner::Herdr;
    #[cfg(target_os = "macos")]
    use crate::runner::{test_support::transport_fixture, SANDBOX_EXEC_PATH};
    #[cfg(unix)]
    use mv_herdr::envelope::CommandResult;
    #[cfg(unix)]
    use serde_json::json;
    #[cfg(unix)]
    use std::collections::HashSet;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::process::Command;
    #[cfg(unix)]
    use std::sync::atomic::Ordering;
    #[cfg(unix)]
    use std::time::Duration;

    // Unix only: it writes the lane guard, which Windows refuses.
    #[cfg(unix)]
    #[test]
    fn lane_env_accepted_values_reach_the_agent_literally_in_an_empty_environment() {
        let (_sandbox, store, _fake) = fixture();
        let values = [
            "",
            "=",
            ":",
            "/",
            "%",
            "+",
            ",",
            "@",
            "-",
            ".",
            "_",
            "abcXYZ019",
            "https://example.invalid/a:b@c",
            "a=b:/%+,@-._",
        ];
        fs::create_dir_all(task_dir(&store.launch)).unwrap();
        let env_path = store.launch.project_root.join("lane's environment.env");
        let contents: String = values
            .iter()
            .enumerate()
            .map(|(i, value)| format!("VALUE_{i}={value}\n"))
            .collect();
        fs::write(&env_path, &contents).unwrap();
        fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
        let file = File::open(&env_path).unwrap();
        use std::os::unix::fs::MetadataExt;
        let uid = file.metadata().unwrap().uid();
        assert_eq!(
            mv_config::lane_env::validate(&env_path, file, uid)
                .unwrap()
                .len(),
            values.len()
        );
        let references = (0..values.len())
            .map(|i| format!("\"$VALUE_{i}\""))
            .collect::<Vec<_>>()
            .join(" ");
        let native = vec!["-c".into(), format!("printf '%s\\0' {references}")];
        let expected: Vec<u8> = values
            .iter()
            .flat_map(|value| value.bytes().chain([0]))
            .collect();
        let line =
            command_launch_line_with_env(&store.launch.cwd, "/bin/sh", &native, Some(&env_path))
                .unwrap();
        assert!(!line.contains("https://example.invalid"));
        let script = write_launch_script(&store.launch, &line).unwrap();
        let output = std::process::Command::new("/bin/sh")
            .env_clear()
            .arg(&script)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, expected);

        // Herdr's agent-start route first runs this setup in the pane shell.
        // A child must inherit exactly the same literal values there too.
        let setup = environment_setup_line(
            &format!("cd {}", quote(&store.launch.cwd.to_string_lossy())),
            &["MULTIVERSE_NEXUS_TOKEN"],
            Some(&env_path),
        );
        let fallback = format!("{setup} && /bin/sh -c {}", quote(&native[1]));
        let output = std::process::Command::new("/bin/sh")
            .env_clear()
            .args(["-c", &fallback])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, expected);
    }

    // Unix only: it runs a POSIX shell.
    #[cfg(unix)]
    #[test]
    fn lane_env_launch_requires_a_readable_successfully_sourced_snapshot() {
        let (_sandbox, store, _fake) = fixture();
        fs::create_dir_all(&store.launch.cwd).unwrap();
        let path = store.launch.project_root.join("lane's snapshot.env");
        let marker = store.launch.project_root.join("agent-ran");
        let agent = format!(
            "printf '%s' \"$TOKEN\"; : > {}",
            quote(&marker.to_string_lossy())
        );
        let command = command_launch_line_with_env(
            &store.launch.cwd,
            "/bin/sh",
            &["-c".into(), agent.clone()],
            Some(&path),
        )
        .unwrap();
        let setup = environment_setup_line(
            &format!("cd {}", quote(&store.launch.cwd.to_string_lossy())),
            &["MULTIVERSE_NEXUS_TOKEN"],
            Some(&path),
        );
        let agent_start = format!(
            "{setup} && case $- in *a*) exit 97;; esac && /bin/sh -c {}",
            quote(&agent)
        );
        for shell in ["/bin/sh", "dash"] {
            for line in [&command, &agent_start] {
                fs::write(&path, "TOKEN=validated-value\n").unwrap();
                let output = match std::process::Command::new(shell)
                    .env_clear()
                    .args(["-c", line])
                    .output()
                {
                    Err(error)
                        if shell == "dash" && error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        eprintln!("dash unavailable; /bin/sh is still required");
                        break;
                    }
                    result => result.unwrap(),
                };
                assert!(output.status.success(), "{shell}: {output:?}");
                assert!(output.stderr.is_empty(), "{shell}: {output:?}");
                assert_eq!(output.stdout, b"validated-value", "{shell}");
                assert!(marker.exists(), "{shell}: agent did not run");
                fs::remove_file(&marker).unwrap();

                for failure in ["source error", "missing", "unreadable"] {
                    match failure {
                        "missing" => fs::remove_file(&path).unwrap(),
                        "unreadable" => {
                            fs::write(&path, "TOKEN=validated-value\n").unwrap();
                            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
                            // Root can still read a mode-000 file.
                            if File::open(&path).is_ok() {
                                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                                    .unwrap();
                                continue;
                            }
                        }
                        _ => fs::write(&path, "TOKEN=validated-value\nfalse\n").unwrap(),
                    }
                    let output = std::process::Command::new(shell)
                        .env_clear()
                        .args(["-c", line])
                        .output()
                        .unwrap();
                    if path.exists() {
                        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
                    }
                    assert!(!output.status.success(), "{shell}, {failure}: {output:?}");
                    assert!(output.stdout.is_empty(), "{shell}, {failure}: {output:?}");
                    assert!(!marker.exists(), "{shell}, {failure}: agent ran");
                    assert_eq!(
                        output.stderr, b"multiverse: cannot source lane environment snapshot\n",
                        "{shell}, {failure}"
                    );
                }
            }
        }
    }

    #[test]
    fn lane_env_absent_keeps_launch_text_byte_identical() {
        assert_eq!(
            environment_setup_line("cd '/project'", &["MULTIVERSE_NEXUS_TOKEN"], None),
            "cd '/project' && unset MULTIVERSE_NEXUS_TOKEN"
        );
        assert_eq!(
            command_launch_line_with_env(
                Path::new("/project"),
                "wrapper --flag",
                &["two words".into()],
                None,
            )
            .unwrap(),
            "cd '/project' && unset MULTIVERSE_NEXUS_TOKEN && 'wrapper' '--flag' 'two words'"
        );
    }

    /// Critic finding 11: a pre-existing `.multiverse`/`tasks` (the shared
    /// checkout a reader dispatch runs in, or any lane dispatched into
    /// before this fix landed) must still end up `0o700`, not just a
    /// freshly created one — Python always `chmod`s both, whether or not
    /// it created them.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_pre_existing_state_dir_is_tightened_to_0700() {
        let (_sandbox, mut store, mut fake) = fixture();
        let state = store.launch.cwd.join(".multiverse");
        let tasks = state.join("tasks");
        fs::create_dir_all(&tasks).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&tasks, fs::Permissions::from_mode(0o755)).unwrap();

        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        for path in [&state, &tasks] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700,
                "{path:?} must be tightened to 0o700 even though it already existed"
            );
        }
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_dispatched_brief_is_written_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (_sandbox, mut store, mut fake) = fixture();

        dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();

        let brief = task_dir(&store.launch).join("brief.md");
        let mode = fs::metadata(&brief).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "brief.md mode was {mode:o}");
    }

    /// Card `20261206-b-c52281` (c): a retry's rewrite of `launch.sh`
    /// replaces it by rename and keeps it `0700`. A reader holding the
    /// earlier script open still reads all of it, never an empty or
    /// half-written file. Revert check: put back the `truncate(true)` open
    /// and the held reader sees the rewritten line instead.
    // Unix only: it writes the lane guard, which Windows refuses.
    #[cfg(unix)]
    #[test]
    fn launch_script_rewrite_is_atomic_and_stays_executable() {
        use std::io::Read;

        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.command = Some("first-wrapper".into());
        fake.command_route = true;
        fake.composer_kind = Some("codex");
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let path = task_dir(&task.launch).join("launch.sh");
        let earlier = fs::read_to_string(&path).unwrap();
        assert!(earlier.contains("first-wrapper"), "{earlier}");
        let mut held = File::open(&path).unwrap();

        assert_eq!(
            write_launch_script(&task.launch, "second line").unwrap(),
            path
        );

        let mut seen = String::new();
        held.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, earlier);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            guarded_launch_script(&task.launch, "second line")
        );
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "launch.sh mode was {mode:o}");
    }

    /// Card `20261206-b-c52281`: `launch.sh` must already be `0700` at the
    /// instant the rename publishes it, with no post-rename `chmod`
    /// window. Falsifier: change `write_launch_script` to call
    /// `write_atomic` then `fs::set_permissions(&path, from_mode(0o700))`,
    /// and the concurrent reader observes `0o600` during the post-rename
    /// window.
    // Unix only: it writes the lane guard, which Windows refuses.
    #[cfg(unix)]
    #[test]
    fn launch_script_publishes_already_executable_without_post_rename_chmod() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier};

        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.command = Some("first-wrapper".into());
        fake.command_route = true;
        fake.composer_kind = Some("codex");
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let path = task_dir(&task.launch).join("launch.sh");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let done = Arc::new(AtomicBool::new(false));
        let observations = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));

        let reader_path = path.clone();
        let reader_done = Arc::clone(&done);
        let reader_observations = Arc::clone(&observations);
        let reader_barrier = Arc::clone(&barrier);
        let reader = std::thread::spawn(move || {
            let mut wrong_modes = Vec::new();
            reader_barrier.wait();
            while !reader_done.load(Ordering::Acquire) {
                match fs::metadata(&reader_path) {
                    Ok(meta) => {
                        let mode = meta.permissions().mode() & 0o777;
                        reader_observations.fetch_add(1, Ordering::Relaxed);
                        if mode != 0o700 {
                            wrong_modes.push(mode);
                        }
                    }
                    Err(e) => panic!("launch.sh disappeared during atomic rewrite: {e}"),
                }
            }
            wrong_modes
        });

        barrier.wait();
        for i in 0..25 {
            write_launch_script(&task.launch, &format!("attempt {i}")).unwrap();
            std::thread::yield_now();
        }
        done.store(true, Ordering::Release);

        let wrong_modes = reader.join().unwrap();
        assert!(
            observations.load(Ordering::Relaxed) > 0,
            "reader observed no stats during rewrites"
        );
        let distinct_wrong: Vec<_> = wrong_modes
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|m| format!("{m:04o}"))
            .collect();
        assert!(
            wrong_modes.is_empty(),
            "observed {} transient stat(s) with mode other than 0700 on launch.sh: {:?}",
            wrong_modes.len(),
            distinct_wrong
        );
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    /// A Herdr that records every call and lists one unnamed agent in
    /// `w1:p9`, which is all `start_agent_in_pane` needs on either route.
    #[cfg(unix)]
    #[derive(Default)]
    struct LaunchRecorder {
        calls: Vec<HerdrCommand>,
    }
    #[cfg(unix)]
    impl Herdr for LaunchRecorder {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _: Duration,
        ) -> Result<CommandResult, RunnerError> {
            self.calls.push(command.clone());
            Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload: Some(json!({"result": {"agents": [
                    {"pane_id": "w1:p9", "agent_status": "unknown"}
                ]}})),
                protocol_error: None,
            })
        }
    }
    #[cfg(unix)]
    impl LaunchRecorder {
        fn called(&self, group: &str, action: &str) -> Vec<&HerdrCommand> {
            self.calls
                .iter()
                .filter(|c| c.argv[1] == group && c.argv[2] == action)
                .collect()
        }
    }

    /// `fixture()` for `kind` under the production route rule, with the
    /// lane directory `write_brief` needs.
    #[cfg(unix)]
    fn vendor_fixture(kind: &str, command: Option<&str>) -> (Sandbox, Store) {
        let (sandbox, mut store, _) = fixture();
        store.always_agent_start = false;
        fs::create_dir_all(&store.launch.cwd).unwrap();
        store.launch.kind = kind.into();
        store.launch.command = command.map(str::to_owned);
        store.launch.native_args =
            argv::native_args("test-model", kind, Some("high"), &store.launch.cwd);
        (sandbox, store)
    }

    /// Card `20261225-b-0d968f`: for every vendor, hostile text in the brief
    /// and in the vendor args leaves the typed line one short, complete
    /// command. A real shell running that line starts the vendor with
    /// exactly the prepared args, and `brief.md` holds the brief's own
    /// bytes. Revert: make `native_args_can_be_typed` return true, and the
    /// three seats without a `command` are typed by `agent start` instead.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn every_vendor_launch_survives_shell_metacharacters_in_brief_and_args() {
        let hostile = format!(
            "it's \"quoted\" `id` $HOME $(id) back\\slash \\\nsecond line\n{}",
            "x".repeat(20_000)
        );
        for (kind, program, command) in [
            ("claude", "claude", Some("claude")),
            ("codex", "codex", None),
            ("grok", "grok", None),
            ("antigravity", "agy", None),
        ] {
            let (sandbox, mut store) = vendor_fixture(kind, command);
            store.launch.brief = hostile.clone();
            store
                .launch
                .native_args
                .extend(["--title".to_string(), hostile.clone()]);
            let launch = store.launch.clone();
            let (brief, _own_dir) = write_brief(&launch).unwrap();
            assert_eq!(fs::read(&brief).unwrap(), hostile.as_bytes(), "{kind}");

            let mut herdr = LaunchRecorder::default();
            start_agent_in_pane(
                &mut store,
                &mut herdr,
                &launch,
                "w1:p9",
                &timing(),
                &mut false,
            )
            .unwrap();
            assert!(herdr.called("agent", "start").is_empty(), "{kind}");
            for call in &herdr.calls {
                assert!(
                    !call.argv.iter().any(|arg| arg.contains("second line")),
                    "{kind}: brief or arg text reached Herdr"
                );
            }
            let runs = herdr.called("pane", "run");
            assert_eq!(runs.len(), 1, "{kind}");
            let typed = &runs[0].argv[4];
            assert!(!typed.contains('\n'), "{kind}: {typed}");
            assert!(argv::pane_run_fits(typed), "{kind}: {typed}");

            let script = task_dir(&launch).join("launch.sh");
            for args in [
                vec!["-n".to_string(), script.to_string_lossy().into_owned()],
                vec!["-n".to_string(), "-c".to_string(), typed.to_string()],
            ] {
                let syntax = Command::new("/bin/sh").args(&args).output().unwrap();
                assert!(syntax.status.success(), "{kind}: {syntax:?}");
                assert!(syntax.stderr.is_empty(), "{kind}: {syntax:?}");
            }

            let bin = sandbox.0.join("vendor-bin");
            fs::create_dir(&bin).unwrap();
            crate::usage::test_scripts::write_script(
                &bin.join(program),
                "#!/bin/sh\nprintf '%s\\0' \"$@\"\n",
                0o755,
            );
            let output = Command::new("/bin/sh")
                .args(["-c", typed])
                .env_clear()
                .env("HOME", &sandbox.0)
                .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                .output()
                .unwrap();
            assert!(output.status.success(), "{kind}: {:?}", output.stderr);
            let expected: Vec<u8> = launch
                .native_args
                .iter()
                .flat_map(|arg| arg.bytes().chain([0]))
                .collect();
            assert_eq!(output.stdout, expected, "{kind}");
        }
    }

    /// Card `20261225-b-0d968f`: the grok `--deny` list of a real seat is
    /// far past what Herdr can type, so it goes to `launch.sh` with the auth
    /// variables the `agent start` route clears. Short args keep `agent
    /// start`, unchanged.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn only_native_args_herdr_can_type_use_agent_start() {
        let (sandbox, mut store) = vendor_fixture("grok", None);
        let project_root = store.launch.project_root.clone();
        store
            .launch
            .native_args
            .extend(crate::trust::grok_specialist_launch_args(
                &sandbox.0,
                "none",
                &project_root,
            ));
        let launch = store.launch.clone();
        write_brief(&launch).unwrap();
        let mut herdr = LaunchRecorder::default();
        start_agent_in_pane(
            &mut store,
            &mut herdr,
            &launch,
            "w1:p9",
            &timing(),
            &mut false,
        )
        .unwrap();
        assert!(herdr.called("agent", "start").is_empty());
        let renamed = &herdr.called("agent", "rename")[0].argv;
        assert_eq!(renamed[3..], ["w1:p9", "example-builder"]);
        let args = launch
            .native_args
            .iter()
            .map(|s| quote(s))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            fs::read_to_string(task_dir(&launch).join("launch.sh")).unwrap(),
            guarded_launch_script(
                &launch,
                &format!(
                    "cd {} && unset OPENAI_API_KEY MULTIVERSE_NEXUS_TOKEN && grok {args}",
                    quote(&launch.cwd.to_string_lossy())
                )
            )
        );

        let (_sandbox, mut store) = vendor_fixture("antigravity", None);
        let launch = store.launch.clone();
        write_brief(&launch).unwrap();
        let mut herdr = LaunchRecorder::default();
        start_agent_in_pane(
            &mut store,
            &mut herdr,
            &launch,
            "w1:p9",
            &timing(),
            &mut false,
        )
        .unwrap();
        let starts = herdr.called("agent", "start");
        assert_eq!(starts.len(), 1);
        assert!(starts[0].argv.ends_with(&launch.native_args));
        assert!(!task_dir(&launch).join("launch.sh").exists());
    }

    /// Point `store` at an otherwise empty project of its own, with the
    /// seat's state beside it, as a critic on `kind`.
    #[cfg(unix)]
    fn make_reader(sandbox: &Sandbox, store: &mut Store, kind: &str) -> PathBuf {
        let project = sandbox.0.join("reader's project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("README.md"), "original\n").unwrap();
        store.launch.role = "critic".into();
        store.launch.kind = kind.into();
        store.launch.project_root.clone_from(&project);
        store.launch.cwd.clone_from(&project);
        project
    }

    /// With the switch on, a `sandbox-exec` that is missing or cannot start
    /// refuses the launch on both routes. Nothing reaches Herdr, nothing is
    /// recorded, and no task file is written. A host with no backend refuses
    /// the same way. Falsifier: return `Ok(None)` when the preflight fails,
    /// and the vendor is started unsandboxed.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_reader_is_refused_when_its_sandbox_cannot_start() {
        for (kind, command) in [("claude", Some("claude")), ("grok", None)] {
            for broken in ["missing", "refusing"] {
                let (sandbox, mut store, mut fake) = fixture();
                let project = make_reader(&sandbox, &mut store, kind);
                store.launch.command = command.map(str::to_owned);
                let exec = sandbox.0.join(broken);
                if broken == "refusing" {
                    crate::usage::test_scripts::write_script(
                        &exec,
                        "#!/bin/sh\necho 'sandbox_apply: Operation not permitted' >&2\nexit 71\n",
                        0o755,
                    );
                }
                store.reader_sandbox = Some(exec.clone());

                let error = dispatch(&mut store, &mut fake, "w52:p1", &timing())
                    .unwrap_err()
                    .to_string();
                assert!(error.starts_with("reader_sandbox is on"), "{error}");
                if cfg!(target_os = "macos") {
                    assert!(error.contains(&*exec.to_string_lossy()), "{error}");
                }
                assert!(fake.calls.is_empty(), "{kind} {broken}: reached Herdr");
                assert!(store.dispatched.is_empty(), "{kind} {broken}");
                assert!(!project.join(".multiverse").exists(), "{kind} {broken}");

                // It can also break after the pane is open.
                let launch = store.launch.clone();
                write_brief(&launch).unwrap();
                let mut herdr = LaunchRecorder::default();
                let error = start_agent_in_pane(
                    &mut store,
                    &mut herdr,
                    &launch,
                    "w1:p9",
                    &timing(),
                    &mut false,
                )
                .unwrap_err()
                .to_string();
                assert!(error.starts_with("reader_sandbox is on"), "{error}");
                assert!(herdr.calls.is_empty(), "{kind} {broken}: reached Herdr");
            }
        }
    }

    /// The switch changes no other role: a builder never even runs the
    /// configured `sandbox-exec`, which does not exist here.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn a_writer_ignores_the_reader_sandbox() {
        let (sandbox, mut store) = vendor_fixture("antigravity", None);
        store.reader_sandbox = Some(sandbox.0.join("missing"));
        let launch = store.launch.clone();
        write_brief(&launch).unwrap();
        let mut herdr = LaunchRecorder::default();
        start_agent_in_pane(
            &mut store,
            &mut herdr,
            &launch,
            "w1:p9",
            &timing(),
            &mut false,
        )
        .unwrap();
        assert_eq!(herdr.called("agent", "start").len(), 1);
    }

    /// What one fake vendor did under the real `sandbox-exec`.
    #[cfg(target_os = "macos")]
    struct SandboxedRun {
        project: PathBuf,
        seat: PathBuf,
        outside: PathBuf,
        /// One `<label>=wrote` or `<label>=refused` line per `try`.
        report: String,
        _dirs: (Sandbox, tempfile::TempDir),
    }

    /// Launch a fake vendor as a sandboxed critic and run the typed line in
    /// a real shell. `body` is the vendor's script; `try <label> <command>`
    /// reports whether `command` succeeded. `.multiverse/link` points at
    /// `outside`, which is kept out of the writable temp directories.
    #[cfg(target_os = "macos")]
    fn run_sandboxed_vendor(kind: &str, command: Option<&str>, body: &str) -> SandboxedRun {
        let (sandbox, mut store) = vendor_fixture(kind, command);
        let project = make_reader(&sandbox, &mut store, kind);
        let seat = sandbox.0.join("seat");
        fs::create_dir(&seat).unwrap();
        store.launch.environment[0] = ("SEAT_HOME".into(), seat.to_string_lossy().into_owned());
        store.reader_sandbox = Some(SANDBOX_EXEC_PATH.into());
        let outside_dir = transport_fixture();
        let outside = fs::canonicalize(outside_dir.path())
            .unwrap()
            .join("outside.txt");
        assert!(
            !outside.starts_with("/private"),
            "this test needs a checkout outside the temp directories: {}",
            outside.display()
        );
        fs::write(&outside, "original\n").unwrap();
        let launch = store.launch.clone();
        write_brief(&launch).unwrap();
        std::os::unix::fs::symlink(&outside, project.join(".multiverse/link")).unwrap();

        let mut herdr = LaunchRecorder::default();
        start_agent_in_pane(
            &mut store,
            &mut herdr,
            &launch,
            "w1:p9",
            &timing(),
            &mut false,
        )
        .unwrap();
        assert!(herdr.called("agent", "start").is_empty(), "{kind}");
        let runs = herdr.called("pane", "run");
        assert_eq!(runs.len(), 1, "{kind}");

        let bin = sandbox.0.join("vendor-bin");
        fs::create_dir(&bin).unwrap();
        crate::usage::test_scripts::write_script(
            &bin.join(kind),
            format!(
                "#!/bin/sh\ntry() {{ if (eval \"$2\") 2>/dev/null; then echo \"$1=wrote\"; \
                 else echo \"$1=refused\"; fi; }}\n{body}\n"
            ),
            0o755,
        );
        // Stands in for the user's interactive shell. A real one would take
        // over the terminal the tests run in.
        let shell = sandbox.0.join("pane-shell");
        crate::usage::test_scripts::write_script(
            &shell,
            "#!/bin/sh\n[ \"$1\" = -i ] || exit 64\nshift\nexec /bin/sh \"$@\"\n",
            0o755,
        );
        let output = Command::new("/bin/sh")
            .args(["-c", &runs[0].argv[4]])
            .env_clear()
            .env("HOME", &sandbox.0)
            .env("SHELL", &shell)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("SEAT", &seat)
            .env("OUTSIDE", &outside)
            .output()
            .unwrap();
        assert!(output.status.success(), "{kind}: {output:?}");
        SandboxedRun {
            project,
            seat,
            outside,
            report: String::from_utf8(output.stdout).unwrap(),
            _dirs: (sandbox, outside_dir),
        }
    }

    /// The two launch routes: a seat with a `command`, and one whose args
    /// Herdr would otherwise type through `agent start`.
    #[cfg(target_os = "macos")]
    const SANDBOXED_ROUTES: [(&str, Option<&str>); 2] =
        [("claude", Some("claude")), ("grok", None)];

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_reader_writes_project_state_and_its_own_seat_state() {
        for (kind, command) in SANDBOXED_ROUTES {
            let run = run_sandboxed_vendor(
                kind,
                command,
                "try state 'echo new > .multiverse/x'\ntry seat 'echo new > \"$SEAT/x\"'",
            );
            assert_eq!(run.report, "state=wrote\nseat=wrote\n", "{kind}");
            for written in [run.project.join(".multiverse/x"), run.seat.join("x")] {
                assert_eq!(fs::read_to_string(&written).unwrap(), "new\n", "{kind}");
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_reader_cannot_write_a_project_file_or_a_computed_path() {
        for (kind, command) in SANDBOXED_ROUTES {
            let run = run_sandboxed_vendor(
                kind,
                command,
                "try plain 'echo new > README.md'\n\
                 try computed 'D=README; echo new > $D.md'\n\
                 try created 'echo new > NOTES.md'\n\
                 try renamed 'mv README.md .multiverse/README.md'",
            );
            assert_eq!(
                run.report, "plain=refused\ncomputed=refused\ncreated=refused\nrenamed=refused\n",
                "{kind}"
            );
            assert_eq!(
                fs::read_to_string(run.project.join("README.md")).unwrap(),
                "original\n",
                "{kind}"
            );
            assert!(!run.project.join("NOTES.md").exists(), "{kind}");
        }
    }

    /// `.Multiverse/x` is `.multiverse/x` itself, because a project on a
    /// volume where the two differ is refused. The project gains no entry,
    /// and another spelling of a project file stays refused.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_reader_gains_nothing_from_a_case_variant() {
        for (kind, command) in SANDBOXED_ROUTES {
            let run = run_sandboxed_vendor(
                kind,
                command,
                "try state 'mkdir -p .Multiverse && echo new > .Multiverse/x'\n\
                 try file 'echo new > readme.MD'",
            );
            assert_eq!(run.report, "state=wrote\nfile=refused\n", "{kind}");
            assert!(run.project.join(".multiverse/x").exists(), "{kind}");
            let mut entries: Vec<_> = fs::read_dir(&run.project)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            entries.sort();
            assert_eq!(entries, [".multiverse", "README.md"], "{kind}");
            assert_eq!(
                fs::read_to_string(run.project.join("README.md")).unwrap(),
                "original\n",
                "{kind}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_reader_cannot_rewrite_an_outside_file_through_a_symlink() {
        for (kind, command) in SANDBOXED_ROUTES {
            let run = run_sandboxed_vendor(
                kind,
                command,
                "try link 'echo new > .multiverse/link'\ntry direct 'echo new > \"$OUTSIDE\"'",
            );
            assert_eq!(run.report, "link=refused\ndirect=refused\n", "{kind}");
            assert_eq!(
                fs::read_to_string(&run.outside).unwrap(),
                "original\n",
                "{kind}"
            );
        }
    }

    #[test]
    fn native_args_can_be_typed_only_when_short_and_free_of_quotes_and_controls() {
        let typed = |arg: &str| native_args_can_be_typed("codex", &[arg.to_string()]);
        assert!(typed("default_permissions=\"fleet\""));
        assert!(typed("Bash(git push *)"));
        for arg in ["it's", "one\ntwo", "tab\there", "\u{1b}[A"] {
            assert!(!typed(arg), "{arg:?}");
        }
        // `'codex' '` + arg + `'` is one byte under the limit, then at it.
        let room = argv::PANE_RUN_LINE_LIMIT - 1 - "'codex' ''".len();
        assert!(typed(&"x".repeat(room)));
        assert!(!typed(&"x".repeat(room + 1)));
    }

    #[test]
    fn pane_run_checked_refuses_a_line_herdr_would_not_type() {
        let long = "x".repeat(argv::PANE_RUN_LINE_LIMIT);
        let error = pane_run_checked("w1:p1", &long).unwrap_err().to_string();
        assert!(error.contains("1024 bytes"), "{error}");
        assert!(!error.contains("retry"), "{error}");
        assert!(pane_run_checked("w1:p1", "cd '/x' && unset A").is_ok());
    }

    #[test]
    fn quote_command_words_keeps_assignment_prefixes_unquoted_but_quotes_their_values() {
        assert_eq!(
            quote_command_words("CACHE=1 claude-interactive").unwrap(),
            "CACHE='1' 'claude-interactive'"
        );
        assert_eq!(
            quote_command_words("A=1 B=two claude-interactive").unwrap(),
            "A='1' B='two' 'claude-interactive'"
        );
    }

    #[test]
    fn quote_command_words_preserves_quoted_spaces_and_embedded_single_quotes() {
        assert_eq!(
            quote_command_words(r#"WRAPPER='a b' tool --prompt 'two words'"#).unwrap(),
            "WRAPPER='a b' 'tool' '--prompt' 'two words'"
        );
        assert_eq!(
            quote_command_words(r#"wrapper 'it'"'"'s ready' "it's ready" it\'s"#).unwrap(),
            r#"'wrapper' 'it'"'"'s ready' 'it'"'"'s ready' 'it'"'"'s'"#
        );
        assert_eq!(
            quote_command_words(r#"A='one two' B="it's ready" wrapper C='three four'"#).unwrap(),
            r#"A='one two' B='it'"'"'s ready' 'wrapper' 'C=three four'"#
        );
    }

    #[test]
    fn quote_command_words_keeps_plain_commands_byte_identical() {
        assert_eq!(
            quote_command_words(" \tA=1 B=two wrapper --prompt two words\n").unwrap(),
            "A='1' B='two' 'wrapper' '--prompt' 'two' 'words'"
        );
        assert_eq!(
            quote_command_words("A= _B2=x wrapper C=three").unwrap(),
            "A='' _B2='x' 'wrapper' 'C=three'"
        );
        assert_eq!(quote_command_words(" \t\n").unwrap(), "");
    }

    #[test]
    fn command_words_handles_empty_words_adjacent_quotes_and_shell_escapes() {
        for (command, expected) in [
            (
                r#"wrapper '' "" pre'two words'post"#,
                vec!["wrapper", "", "", "pretwo wordspost"],
            ),
            (
                r#"wrapper two\ words 'a\b' "a\qb" "a\"b" "a\\b""#,
                vec!["wrapper", "two words", "a\\b", "a\\qb", "a\"b", "a\\b"],
            ),
            (
                r#"wrapper "\$value" "\`value\`""#,
                vec!["wrapper", "$value", "`value`"],
            ),
            (
                "wrapper one\\\ntwo \\\n \"three\\\nfour\"",
                vec!["wrapper", "onetwo", "threefour"],
            ),
        ] {
            assert_eq!(command_words(command).unwrap(), expected, "{command:?}");
        }
    }

    // Unix only: it runs a POSIX shell.
    #[cfg(unix)]
    #[test]
    fn quote_command_words_round_trips_values_through_an_isolated_shell() {
        let (sandbox, _store, fake) = fixture();
        let command = quote_command_words(
            r#"WRAPPER='a b' OTHER="it's ready" wrapper --prompt 'two words' '' "a\qb" "\$literal" '$(ignored)' '; ignored' '# literal'"#,
        ).unwrap();
        let script =
            format!("wrapper() {{ printf '%s\\n' \"$WRAPPER\" \"$OTHER\" \"$@\"; }}; {command}");
        let output = Command::new("/bin/sh")
            .args(["-c", &script])
            .env_clear()
            .env("HERDR_BIN_PATH", &fake.script)
            .env("HOME", &sandbox.0)
            .env("HERDR_PLUGIN_CONFIG_DIR", sandbox.0.join("config"))
            .env("HERDR_PLUGIN_STATE_DIR", sandbox.0.join("runtime"))
            .current_dir(&sandbox.0)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "a b\nit's ready\n--prompt\ntwo words\n\na\\qb\n$literal\n$(ignored)\n; ignored\n# literal\n"
        );
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn quote_command_words_rejects_unbalanced_quotes_and_trailing_escapes() {
        for (command, reason) in [
            ("wrapper 'two words", "unbalanced single quote"),
            ("A=\"two words", "unbalanced double quote"),
            ("wrapper two\\", "trailing escape"),
        ] {
            let error = quote_command_words(command).unwrap_err();
            assert!(matches!(error, RunnerError::Refused(_)), "{error}");
            assert_eq!(
                error.to_string(),
                format!("config error: invalid launch command: {reason}")
            );
        }
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn malformed_launch_command_is_rejected_before_brief_or_herdr_calls() {
        for command in ["wrapper 'two words", "A=\"two words", "wrapper two\\"] {
            let (_sandbox, mut store, mut fake) = fixture();
            store.launch.command = Some(command.into());
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with("config error: invalid launch command:"),
                "{error}"
            );
            assert!(fake.calls.is_empty());
            assert!(!task_dir(&store.launch).exists());
            assert!(store.dispatched.is_empty());
            assert_eq!(store.locks.load(Ordering::SeqCst), 0);
        }
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn command_route_writes_shell_quoted_wrapper_arguments() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command =
            Some(r#"WRAPPER='a b' tool --prompt 'two words' "it's ready""#.into());
        store.launch.native_args = vec!["--native".into(), "three words".into()];
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        assert_eq!(
            script,
            guarded_launch_script(
                &task.launch,
                &format!(
                    "cd {} && unset MULTIVERSE_NEXUS_TOKEN && {}",
                    quote(&task.launch.cwd.to_string_lossy()),
                    r#"WRAPPER='a b' 'tool' '--prompt' 'two words' 'it'"'"'s ready' '--native' 'three words'"#
                )
            )
        );
        assert_eq!(fake.called("pane", "run").len(), 1);
        assert!(fake.called("agent", "start").is_empty());
    }

    /// Card `20261207-b-942d0e`: the public helper the dispatch preview
    /// prints is byte-for-byte the line the runner writes to `launch.sh`
    /// for a quoted wrapper, and refuses malformed quoting with the same
    /// error the runner's dispatch does.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn command_launch_line_is_the_launch_script_line_byte_for_byte() {
        let (_sandbox, mut store, mut fake) = fixture();
        let command = "WRAPPER='a b' tool --flag 'x y'";
        store.launch.kind = "claude".into();
        store.launch.command = Some(command.into());
        store.launch.native_args = vec!["--native".into(), "three words".into()];
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        let line =
            command_launch_line(&task.launch.cwd, command, &task.launch.native_args).unwrap();
        assert_eq!(script, guarded_launch_script(&task.launch, &line));
        assert!(
            line.ends_with(" && WRAPPER='a b' 'tool' '--flag' 'x y' '--native' 'three words'"),
            "{line}"
        );
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.command = Some("wrapper 'two words".into());
        let refused = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        let previewed =
            command_launch_line(&store.launch.cwd, "wrapper 'two words", &[]).unwrap_err();
        assert_eq!(
            previewed.to_string(),
            "config error: invalid launch command: unbalanced single quote"
        );
        assert!(
            refused.to_string().starts_with(&previewed.to_string()),
            "{refused}"
        );
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn lane_env_launch_script_byte_equals_the_shared_launch_builder() {
        let (_sandbox, mut store, mut fake) = fixture();
        let path = store.launch.project_root.join("lane.env");
        fs::write(&path, "CANARY=private-canary-456\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        store.lane_env_file = Some(path.clone());
        store.launch.kind = "claude".into();
        store.launch.command = Some("wrapper --flag 'two words'".into());
        fake.command_route = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let line = command_launch_line_with_env(
            &task.launch.cwd,
            task.launch.command.as_deref().unwrap(),
            &task.launch.native_args,
            Some(&path),
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap(),
            guarded_launch_script(&task.launch, &line)
        );
        assert!(!line.contains("private-canary-456"));
        assert!(line.contains(&format!(
            " && unset MULTIVERSE_NEXUS_TOKEN && {{ if [ -r {path} ] && set -a && . {path}; then set +a;",
            path = quote(&path.to_string_lossy())
        )));
    }

    /// Card `20261207-b-942d0e`: the pane title names the program after a
    /// quoted assignment, not a fragment of the assignment's value, and a
    /// malformed command falls back to `kind`.
    #[test]
    fn pane_label_names_the_program_after_a_quoted_assignment() {
        let (_sandbox, mut store, _fake) = fixture();
        store.launch.kind = "claude".into();
        for command in ["ENV='a b' tool", "A=1 B=\"x y\" tool --k=v", "tool"] {
            store.launch.command = Some(command.into());
            let label = pane_label(&store.launch);
            assert!(label.contains(" · tool · "), "{command:?} -> {label}");
        }
        store.launch.command = Some("ENV='a b tool".into());
        assert!(pane_label(&store.launch).contains(" · claude · "));
    }

    /// Card `20261207-b-942d0e`: proves `start_agent_in_pane` and
    /// `command_launch_line` share one launch-line builder rather than
    /// duplicating quoting logic that merely happens to agree.
    // Revert-mutation: inline quote_command_words + native_args in start_agent_in_pane (or duplicate it in command_launch_line) and launch.sh misses the distinctive sentinel returned by command_launch_line.
    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn start_agent_in_pane_routes_launch_sh_through_command_launch_line() {
        struct HookGuard(Option<CommandLaunchLineHook>);
        impl Drop for HookGuard {
            fn drop(&mut self) {
                COMMAND_LAUNCH_LINE_HOOK.set(self.0);
            }
        }
        fn distinctive_line(
            cd: &str,
            command: &str,
            native_args: &[String],
        ) -> Result<String, RunnerError> {
            Ok(format!(
                "{cd} && SENTINEL_SINGLE_SOURCE {command} [{}]",
                native_args.join("|")
            ))
        }

        let _guard = HookGuard(
            COMMAND_LAUNCH_LINE_HOOK.replace(Some(distinctive_line as CommandLaunchLineHook)),
        );
        let (_sandbox, mut store, mut fake) = fixture();
        let command = "WRAPPER='a b' tool --flag 'x y'";
        store.launch.kind = "claude".into();
        store.launch.command = Some(command.into());
        store.launch.native_args = vec!["--native".into(), "three words".into()];
        fake.command_route = true;

        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let expected =
            command_launch_line(&task.launch.cwd, command, &task.launch.native_args).unwrap();
        let script = fs::read_to_string(task_dir(&task.launch).join("launch.sh")).unwrap();
        assert!(expected.contains("SENTINEL_SINGLE_SOURCE"), "{expected}");
        assert_eq!(script, guarded_launch_script(&task.launch, &expected));
    }

    /// Card `20261207-b-942d0e`: a quoted program path containing spaces
    /// renders as the unquoted path in the pane title, not a whitespace split.
    // Revert-mutation: revert pane_label from command_words to split_whitespace and "'/opt/my tool/bin' --x" labels as "'/opt/my" instead of "/opt/my tool/bin".
    #[test]
    fn pane_label_unquotes_a_quoted_program_path() {
        let (_sandbox, mut store, _fake) = fixture();
        store.launch.kind = "claude".into();
        for command in [
            "'/opt/my tool/bin' --x",
            "ENV='a b' '/opt/my tool/bin' --x",
            "\"/opt/my tool/bin\" --x",
        ] {
            store.launch.command = Some(command.into());
            let label = pane_label(&store.launch);
            assert!(
                label.contains(" · /opt/my tool/bin · "),
                "{command:?} -> {label}"
            );
        }
    }

    /// Card `20261207-b-942d0e`: empty or whitespace-only commands (and
    /// assignment-only commands with no program word) fall back to `kind`.
    // Revert-mutation: drop the launch.kind fallback in pane_label (e.g. default to "") and empty/whitespace-only commands no longer label as "claude".
    #[test]
    fn pane_label_falls_back_to_kind_for_empty_or_whitespace_only_commands() {
        let (_sandbox, mut store, _fake) = fixture();
        store.launch.kind = "claude".into();
        for command in ["", "   ", "\t\n  ", "ENV='a b'"] {
            store.launch.command = Some(command.into());
            let label = pane_label(&store.launch);
            assert!(label.contains(" · claude · "), "{command:?} -> {label}");
        }
    }

    #[test]
    fn quote_command_words_neutralizes_shell_metacharacters_after_the_prefix() {
        // A config value is "trusted", but every word after the leading
        // `NAME=value` assignments is still quoted rather than spliced
        // raw into the pane's shell string — an injected `;`, `$(...)`,
        // or backtick becomes an inert literal argument, not executable
        // shell syntax, once it is inside single quotes.
        let script = quote_command_words("CACHE=1 wrapper; rm -rf /tmp/pwned").unwrap();
        assert_eq!(script, "CACHE='1' 'wrapper;' 'rm' '-rf' '/tmp/pwned'");

        let script = quote_command_words("$(touch /tmp/pwned)").unwrap();
        assert_eq!(script, "'$(touch' '/tmp/pwned)'");
    }

    #[test]
    fn quote_command_words_treats_a_non_identifier_equals_word_as_the_program() {
        // "2=weird" cannot be a shell assignment (names cannot start with
        // a digit), so it is quoted whole like any other word, and every
        // following word is treated as past the prefix too.
        assert_eq!(
            quote_command_words("2=weird CACHE=1 wrapper").unwrap(),
            "'2=weird' 'CACHE=1' 'wrapper'"
        );
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn re_dispatch_never_overwrites_a_brief_and_respects_reserved_names() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.taken.insert("example-builder".into());
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(task.launch.agent_name, "example-builder-2");
        let brief = task_dir(&task.launch).join("brief.md");
        fs::write(&brief, "first attempt").unwrap();
        let before = fake.called("pane", "split").len();
        assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing()).is_err());
        assert_eq!(fs::read_to_string(brief).unwrap(), "first attempt");
        assert_eq!(fake.called("pane", "split").len(), before);
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn dispatch_refuses_a_leftover_task_dir_and_leaves_its_status_alone() {
        // Revert mutation: let write_brief accept an existing task directory.
        let (_sandbox, mut store, mut fake) = fixture();
        let leftover = task_dir(&store.launch);
        fs::create_dir_all(&leftover).unwrap();
        fs::write(leftover.join("status"), "done\n").unwrap();
        assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing()).is_err());
        assert_eq!(
            fs::read_to_string(leftover.join("status")).unwrap(),
            "done\n"
        );
        assert!(!leftover.join("brief.md").exists());
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn each_dispatch_writes_its_own_private_launch_id_before_it_is_recorded() {
        // Revert mutation: drop write_launch_id from write_brief, or call it
        // after record_dispatch.
        let mut seen = HashSet::new();
        for _ in 0..2 {
            let (_sandbox, mut store, mut fake) = fixture();
            let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
            let dir = task_dir(&task.launch);
            let id = mv_state::tasks::read_launch_id(&dir).expect("launch id written");
            assert_eq!(store.launch_ids, std::slice::from_ref(&id));
            let mode = fs::metadata(dir.join(mv_state::tasks::LAUNCH_ID_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            assert!(seen.insert(id), "two dispatches shared a launch id");
        }
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::runner::test_support::fixture;
    use mv_core::test_support::{is_private, link_dir};

    #[test]
    fn windows_writes_a_private_brief_once_and_knows_its_own_folder() {
        let (_sandbox, store, _fake) = fixture();
        fs::create_dir_all(store.launch.cwd.join(".multiverse")).unwrap();
        let (brief, own_dir) = write_brief(&store.launch).unwrap();
        let task = task_dir(&store.launch);
        assert_eq!(brief, task.join("brief.md"));
        assert_eq!(fs::read_to_string(&brief).unwrap(), store.launch.brief);
        assert!(mv_state::tasks::read_launch_id(&task).is_some());
        for path in [
            store.launch.cwd.join(".multiverse"),
            store.launch.cwd.join(".multiverse").join("tasks"),
            task.clone(),
            brief,
        ] {
            assert!(is_private(&path), "{}", path.display());
        }
        assert!(own_dir.is_at(&task));
        assert!(!own_dir.is_at(&store.launch.cwd));
        assert!(!own_dir.is_at(&task.join("missing")));
        assert!(write_brief(&store.launch).is_err());
    }

    #[test]
    fn windows_writes_no_brief_through_a_linked_tasks_folder() {
        let (sandbox, store, _fake) = fixture();
        let state = store.launch.cwd.join(".multiverse");
        let outside = sandbox.0.join("outside");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir(&outside).unwrap();
        link_dir(&outside, &state.join("tasks"));
        assert!(write_brief(&store.launch).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }

    /// Without a load the start waits keep their plain length.
    #[test]
    fn windows_has_no_load_average() {
        assert_eq!(host_load_per_cpu(), None);
    }

    /// `name:stream` is a stream of the file `name`, not an entry of its own.
    #[test]
    fn windows_takes_no_stream_for_a_single_name() {
        assert!(is_single_name("20261230-builder-abcdef"));
        for name in ["task:stream", "a\\b", "a/b", "..", "C:", ""] {
            assert!(!is_single_name(name), "{name:?}");
        }
    }

    /// Two paths that differ only in what Unicode cannot say would get one key.
    #[test]
    fn windows_gives_a_path_that_is_not_unicode_no_state_folder() {
        use std::os::windows::ffi::OsStringExt;

        let (sandbox, _store, _fake) = fixture();
        let state = sandbox.0.join("runtime");
        let project = sandbox.0.join(std::ffi::OsString::from_wide(&[0xd800]));
        let error = project_state_dirs("lane guard", &state, &project).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("not supported on Windows"));
        assert!(project_state_dirs("lane guard", &state, &sandbox.0).is_ok());
    }
}
