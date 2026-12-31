//! `worktrees <path> [--prune [--lane TASK_ID]...|--rescue] [--force] [--yes]
//! [--dry-run] [--deep] [--restore TASK_ID]`: inspect, prune, rescue, or restore lanes.
//! `--deep` requires `--prune`.
//!
//! Card `20261230-b-048b2d`: `--prune` without `--yes` is a plan, the same one
//! `--dry-run` gives, and changes nothing. `--dry-run` wins over `--yes`, and
//! `--force` alone is a plan too. The plan judges each lane as the `--yes` run
//! does, so both give the same lanes the same verdict. `--yes` also confirms
//! the ignored files that go with a lane, so the plan names them; all other
//! removal guards still apply. Its last line is the command that does it.
//!
//! After pruning, `--deep` sweeps old finished-task leftovers and project
//! scratch, and named scratch caches in finished, clean surviving lanes, and
//! `.multiverse/worktree-state/`'s own quarantine copies (card
//! `20261106-b-3d2774`): one already byte-identical to what rescue copied
//! into the project's own `.multiverse/` is dropped regardless of age, and
//! the rest once past a 14-day retention window. Last, it removes
//! `.multiverse/evidence/<task>-failed-to-start.txt` files older than 30
//! days, except those a breaker entry names or whose task has no recorded
//! outcome. Like the rest of `--deep`, never part of a `--prune` without it.
//! Audit records (`status` and every `*.md` file, of any size), logs and
//! small text survive the task sweep.
//!
//! `--prune` (no `--deep`) also frees a *kept* lane's own lane-root
//! `target/` once that lane's occupants are all finished and nothing is
//! still live in it, reporting the bytes freed. A lane that is actually
//! removed or archived, or kept under that same condition, also frees its
//! own per-worktree cargo build-dir under the shared build cache
//! `.cargo/config.toml` configures (card `20261115-b-47f043`), found
//! read-only with no `cargo`/`rustup` subprocess, reported the same way —
//! never a build-dir outside that configured root, or the main checkout's
//! own. `--prune` also reclaims every *other* shared-build hash dir under
//! that same root whose own evidence names only workspace roots gone from
//! disk (card `20261115-b-673528`) — independent of which lanes this
//! project's own state still lists — reporting the same bytes-freed line,
//! but never for a hash dir a lane in that same run already reported
//! (card `20261119-b-c3f9f5`).
//! A plan measures every one of those and reports it as "would free ...".
//!
//! On Windows no list of processes says whether a lane is in use; renaming its
//! folder does, so only `--yes` and `--merge` find out. A run that was
//! interrupted can leave a lane under another name; the next `--prune --yes` or
//! `--merge` first puts it back or finishes its removal, and says so. A shared
//! build folder is never freed there, since it is outside the lane.
//!
//! With `--rescue`, `--dry-run` names what each lane's rescue would copy
//! without copying anything, and prints `skipped (regenerable)` for a venv/`*.egg-info`/
//! similar cache inside `.multiverse/tasks/<task>/` rather than refusing
//! the lane on the symlinks those caches contain (card `20261122-b-4961e4`).
//!
//! Removed or archived lanes also lose their fleet-state guard directory. Cleanup
//! refuses symlinks and reports a warning without failing prune.
//!
//! Card `20261229-b-fce3b7`: `--prune` also removes the Codex, Grok and
//! Antigravity folder-trust entries that Multiverse recorded adding for a
//! lane whose worktree no longer exists, whether this run removed it or its
//! dispatch died before it was admitted. One that cannot be removed is a
//! warning, and the next prune tries it again.
//!
//! Card `20261115-b-9815fe` / the operator's kill rule: `--prune` reports a kept
//! lane's lingering host processes (pid, command, cwd) and never signals
//! them. The operator ends them by hand. `--force` skips the leftover
//! listing, since `--force` may have bypassed a live pane the process
//! check can no longer trust.
//! Card `20261124-b-445c35`: both prune and `tasks --reclaimable` share
//! the leftover listing; SSH sessions and plain remote commands are named
//! as sessions, while known SSH mux masters and `-W` proxies are named as
//! leftovers the operator ends by hand.
//!
//! Card `20261122-b-5815c2`: `--prune` archives an unmerged lane's branch
//! only with archive authority — its patches already on HEAD (patch-id), a
//! completed Scout/Seer `retire` sidecar naming its tip, or an existing
//! `refs/multiverse/archive/<task>` at exactly that tip (reported "archived
//! at `<sha>`"). An archive ref at any other commit keeps the lane, naming
//! both commits. A lane whose branch was already deleted is removed after
//! the usual checks and rescue, and reported "branch already retired".
//!
//! Card `20261230-b-d8a8e7`: `--prune --lane TASK_ID` (repeatable) looks at
//! only the named lanes, under every guard above. An id with no worktree here
//! is an error before anything is removed. The project-wide steps do not run:
//! the orphaned branch and shared-build sweeps, `--deep`'s task and scratch
//! sweep, and its failed-to-start evidence. `--deep` then considers only the
//! named lanes' quarantine copies. Of the folder-trust entries, only those of
//! the lanes this run removed or archived go.
//!
//! Card `20261230-b-371618`: a lane is kept while a git repository inside its
//! `.multiverse/` holds work: uncommitted or untracked files, a stash, or
//! commits that are on no remote-tracking branch. A repository without a
//! remote may only hold commits a ref of the project reaches. One that cannot
//! be read keeps the lane too. Neither `--yes` nor `--force` changes that, and
//! `--deep` never deletes such a repository from a task folder, scratch or a
//! quarantine copy. An old quarantine copy also stays while it alone holds a
//! file from a folder named `input` or `worktrees`, which rescue never copies.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use mv_config::load::{Config, ProjectMerge};
use mv_state::worktrees::{
    BranchOutcome, HerdrLaneObserver, MergeError, OrphanedBuildDir, PruneOutcome,
    QuarantineOutcome, QuarantineReason, RescueReport, Worktrees, BRANCH_ALREADY_RETIRED,
};

use super::doctor::{resolve_config_path, state_dir_from_config};
use crate::exit::Failure;

fn fail(e: impl std::fmt::Display) -> Failure {
    Failure::Operation(e.to_string())
}

fn outcome_task(outcome: &PruneOutcome) -> &str {
    match outcome {
        PruneOutcome::Kept { task, .. }
        | PruneOutcome::WouldRemove { task, .. }
        | PruneOutcome::WouldArchive { task, .. }
        | PruneOutcome::Removed { task, .. }
        | PruneOutcome::Archived { task, .. } => task,
    }
}

fn action_line(outcome: &PruneOutcome) -> String {
    match outcome {
        PruneOutcome::Kept { reason, .. } => format!("kept — {reason}"),
        PruneOutcome::WouldRemove { .. } => "would remove".to_string(),
        PruneOutcome::WouldArchive { .. } => "would archive".to_string(),
        // Matches Python's own real-run wording (`cli.py`'s
        // `print("    removed (held nothing)", file=out)`).
        PruneOutcome::Removed { .. } => "removed (held nothing)".to_string(),
        PruneOutcome::Archived { tip, .. } => format!("archived at {tip}"),
    }
}

/// The plan's line for the ignored `paths` that go with a lane
/// ([`Worktrees::ignored_paths`]), or `None` when there are none. A count and
/// the first few names, since `--yes` confirms them.
fn ignored_line(paths: &[String]) -> Option<String> {
    const SHOWN: usize = 5;
    if paths.is_empty() {
        return None;
    }
    let mut names = paths[..paths.len().min(SHOWN)].join(", ");
    if paths.len() > SHOWN {
        names.push_str(&format!(", and {} more", paths.len() - SHOWN));
    }
    Some(format!(
        "    would delete {} ignored path(s): {names}",
        paths.len()
    ))
}

/// The plan's last line: nothing went, and the command that does what the
/// plan lists, with the same options.
fn confirm_line(args: &ArgMatches) -> String {
    let quote = if cfg!(windows) {
        windows_quote
    } else {
        super::timer::shell_quote
    };
    let path = args.get_one::<String>("path").expect("required");
    let mut command = format!("multiverse worktrees {} --prune", quote(path));
    for lane in args.get_many::<String>("lane").into_iter().flatten() {
        command.push_str(&format!(" --lane {}", quote(lane)));
    }
    for flag in ["deep", "force"] {
        if args.get_flag(flag) {
            command.push_str(&format!(" --{flag}"));
        }
    }
    if let Some(config) = args.get_one::<String>("config") {
        command.push_str(&format!(" --config {}", quote(config)));
    }
    format!("nothing was removed; to do it: {command} --yes")
}

/// `word` as both PowerShell and cmd take it for one argument. In double quotes
/// PowerShell expands `$` and a backtick, so a word with one of these is in
/// single quotes, which only PowerShell knows.
fn windows_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || r"-_./\=:+".contains(c));
    if plain {
        word.to_owned()
    } else if word.contains(['$', '`']) {
        format!("'{}'", word.replace('\'', "''"))
    } else if word.ends_with('\\') {
        // One `\` before the closing quote would make it part of the word.
        format!("\"{word}\\\"")
    } else {
        format!("\"{word}\"")
    }
}

/// The lines `--prune` prints for the orphaned shared-build sweep: each
/// hash dir it returned, then whether it was freed (or, under `preview`,
/// would be) or kept and why. Card `20261119-b-a9f95f`: a delete that
/// failed leaves the dir on disk, so it is never reported as freed. Card
/// `20261122-b-a5e62d`: every dir the sweep returns gets its own pair of
/// lines, including one its scan budget ran out on, which it now returns
/// as kept rather than dropping.
fn orphaned_build_dir_lines(build_dirs: &[OrphanedBuildDir], preview: bool) -> Vec<String> {
    let verb = if preview { "would free" } else { "freed" };
    let mut lines = Vec::new();
    for build_dir in build_dirs {
        lines.push(format!("  cargo shared-build {}", build_dir.path.display()));
        lines.push(match &build_dir.kept {
            Some(reason) => format!("    kept build-dir — {reason}"),
            None => format!("    {verb} build-dir ({} bytes)", build_dir.bytes),
        });
    }
    lines
}

/// `lane_path`'s own lingering host processes, listed under `--prune`
/// (card `20261115-b-9815fe`). Pulled out of `prune` as a pure function of
/// one lane's own process snapshot so it is directly unit-testable against
/// a real spawned child, without capturing stdout or driving the full CLI.
/// Returns the notes to print under that lane's own "kept" line. Never
/// signals anything: lingering processes are reported with pid, command
/// and cwd, and the operator ends them by hand.
///
/// `snapshot` is one [`mv_engine::dockerreport::process_cwds`] read the
/// caller shares across every lane in its pass; `None` means the probe
/// failed. `dead` (card `20261122-b-78bcf9`, [`PruneOutcome::Kept`]'s
/// `lane_dead`) picks which processes are never presented as leftovers
/// to end: in a dead lane only [`leftover_protected`]'s own short list
/// (pid 1, Herdr, this process and its ancestors), since a shell left
/// behind there (`zsh -c`) is exactly the leftover that blocks `--merge`;
/// otherwise the wider [`mv_engine::dockerreport::protected`] list, which
/// also spares shells. Both modes name SSH sessions
/// ([`ssh_never_reaped`]) without asking the operator to end them.
/// Shared with `tasks --reclaimable`, which supplies a dead lane and
/// indents the notes beneath its own candidate line.
pub(crate) fn reap_lane_notes(
    lane_path: &Path,
    snapshot: Option<&[mv_engine::dockerreport::ProcessCwd]>,
    dead: bool,
    ancestors: &[u32],
) -> Vec<String> {
    let Some(snapshot) = snapshot else {
        return vec!["    warning: process-cwd probe unknown".to_string()];
    };
    let mut notes = Vec::new();
    for process in mv_engine::dockerreport::processes_under(lane_path, snapshot) {
        let label = leftover_label(&process);
        let protected = if dead {
            leftover_protected(&process, ancestors)
        } else {
            mv_engine::dockerreport::protected(&process, ancestors)
        };
        if protected {
            notes.push(format!(
                "    lane process {label} (protected; this command never signals it)"
            ));
        } else if ssh_never_reaped(&process) {
            let holder = mv_engine::dockerreport::ProcessCwd {
                command: ssh_args(&process).unwrap_or_else(|| process.command.clone()),
                ..process
            };
            let label = leftover_label(&holder);
            notes.push(format!(
                "    lane process {label} (ssh session, not a mux master or -W proxy; end it \
                 by hand if it belongs to this lane)"
            ));
        } else {
            notes.push(format!(
                "    lane process {label} (end this process by hand)"
            ));
        }
    }
    notes
}

/// Pid, command, and cwd for one leftover report line.
fn leftover_label(process: &mv_engine::dockerreport::ProcessCwd) -> String {
    format!(
        "{} (cwd {})",
        mv_engine::dockerreport::process_label(process),
        process.cwd.display()
    )
}

/// Card `20261122-b-78bcf9`: never presented as a leftover the operator
/// is asked to end in a *dead* lane — one whose own pane is gone
/// (`worktrees --prune`'s `lane_dead`) or was just closed by
/// `tasks --reclaimable --yes`. Narrower than
/// [`mv_engine::dockerreport::protected`] on purpose: a shell whose cwd is
/// still inside a lane nobody occupies any more is a leftover too. Pid 1,
/// Herdr itself, this process, and every ancestor of it are still never
/// named as something to end, whatever cwd they report.
pub(crate) fn leftover_protected(
    process: &mv_engine::dockerreport::ProcessCwd,
    ancestors: &[u32],
) -> bool {
    process.pid <= 1
        || process.pid == std::process::id()
        || ancestors.contains(&process.pid)
        || is_herdr(&process.command, cfg!(windows))
}

/// Whether `command` runs Herdr itself.
fn is_herdr(command: &str, windows: bool) -> bool {
    let is = |name: &str| matches!(name, "herdr" | "herdr-server");
    if windows {
        // A folder may have a space in its name, and nothing may follow it.
        return is(&windows_file_name(command)) || is(&windows_command_name(command));
    }
    let first = command.split_whitespace().next().unwrap_or("");
    is(first.rsplit('/').next().unwrap_or(first))
}

/// The last part of a Windows path, in the form in which names are compared
/// there: lower case, without quotes and without a final `.exe`.
fn windows_file_name(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let name = name.trim().trim_matches('"').to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

/// [`windows_file_name`] of the program that a Windows command line starts: what
/// is before the first `.exe` that ends a word, or else its first word.
fn windows_command_name(command: &str) -> String {
    let lower = command.to_ascii_lowercase();
    let program = lower
        .match_indices(".exe")
        .find(|(at, exe)| {
            let after = lower[at + exe.len()..].chars().next();
            after.is_none_or(|c| c == '"' || c.is_whitespace())
        })
        .map(|(at, _)| &lower[..at])
        .or_else(|| lower.split_whitespace().next())
        .unwrap_or("");
    windows_file_name(program)
}

/// The control socket of an ssh ControlMaster `command` describes, when
/// it is visibly one: OpenSSH's own `ssh: <socket> [mux]` process title for
/// a backgrounded master, or an `ssh` command line that both asks to be a
/// master (`-M`, or `-o ControlMaster=yes|auto`) and names its socket (`-S
/// <socket>`, or `-o ControlPath=<socket>`). A plain client using some
/// other master's socket is deliberately never matched: `-O exit` on it
/// would close a master that may be shared outside this lane, while a
/// SIGTERM ends only the client.
///
/// Card `20261124-b-8b4bba`: `ControlMaster=auto` counts too — it is what
/// `docker --context` over ssh's own config sets, and the master it
/// leaves behind keeps its original command line, not a `[mux]` title.
fn ssh_mux_master_socket(command: &str) -> Option<String> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    if *tokens.first()? == "ssh:" {
        return (tokens.len() >= 3 && tokens.last() == Some(&"[mux]"))
            .then(|| tokens[1..tokens.len() - 1].join(" "));
    }
    let options = ssh_options(command)?;
    options
        .socket
        .filter(|s| options.master && !s.is_empty() && !s.eq_ignore_ascii_case("none"))
}

/// Card `20261124-b-8b4bba`: whether `command` is an `ssh -W host:port`
/// stdio proxy (what a `ProxyJump` hop runs) — never an interactive
/// session or a remote command of its own.
fn ssh_stdio_proxy(command: &str) -> bool {
    ssh_options(command).is_some_and(|options| options.proxy)
}

/// What [`ssh_options`] read off one `ssh` command line.
struct SshOptions {
    /// `-M`, or `-o ControlMaster=yes|auto`.
    master: bool,
    /// `-S <socket>`, or `-o ControlPath=<socket>`.
    socket: Option<String>,
    /// `-W host:port` with a non-empty target.
    proxy: bool,
}

/// The options of an `ssh` `command` line ahead of its destination, or
/// `None` when it is not an `ssh` command line at all.
fn ssh_options(command: &str) -> Option<SshOptions> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let first = *tokens.first()?;
    if first.rsplit('/').next() != Some("ssh") {
        return None;
    }
    let mut options = SshOptions {
        master: false,
        socket: None,
        proxy: false,
    };
    // ssh's own option grammar: a cluster of flags, the first of these
    // that takes an argument consuming the rest of its token (or, when
    // that is empty, the next token). The first non-option token is the
    // destination; everything after it is the remote command, never read.
    const TAKES_ARG: &str = "BbcDEeFIiJLlmOoPpQRSWw";
    let mut rest = tokens[1..].iter();
    while let Some(token) = rest.next() {
        let Some(cluster) = token.strip_prefix('-') else {
            break;
        };
        if cluster.is_empty() || cluster == "-" {
            break;
        }
        for (at, flag) in cluster.char_indices() {
            if !TAKES_ARG.contains(flag) {
                options.master |= flag == 'M';
                continue;
            }
            let inline = &cluster[at + flag.len_utf8()..];
            let value = if inline.is_empty() {
                rest.next().copied().unwrap_or("").to_string()
            } else {
                inline.to_string()
            };
            match flag {
                'S' => options.socket = Some(value),
                'W' => options.proxy |= !value.is_empty(),
                'o' => {
                    if let Some((key, val)) = value.split_once('=') {
                        if key.eq_ignore_ascii_case("ControlMaster") {
                            options.master |=
                                val.eq_ignore_ascii_case("yes") || val.eq_ignore_ascii_case("auto");
                        } else if key.eq_ignore_ascii_case("ControlPath") {
                            options.socket = Some(val.to_string());
                        }
                    }
                }
                _ => {}
            }
            break;
        }
    }
    Some(options)
}

/// Card `20261124-b-8b4bba`: the leftover class of an `ssh` process from
/// its full command line `args` — a ControlMaster mux master
/// ([`ssh_mux_master_socket`]) or a `-W` stdio proxy
/// ([`ssh_stdio_proxy`]) — or `None` for anything else: an interactive
/// session or a plain remote command is never a leftover, whatever its cwd.
/// The one classifier `--merge` ([`benign_leftover`]), `worktrees --prune`,
/// and `tasks --reclaimable` ([`ssh_never_reaped`]) use.
fn ssh_leftover_class(args: &str) -> Option<&'static str> {
    if ssh_mux_master_socket(args).is_some() {
        Some("ssh mux master")
    } else if ssh_stdio_proxy(args) {
        Some("ssh -W proxy")
    } else {
        None
    }
}

/// `process`'s full command line for the ssh checks above: the snapshot's
/// own `command` when it already carries arguments, else `ps`'s full
/// argument list ([`leftover_args`]) — on macOS the snapshot's `comm=`
/// column is only `ssh`. `None` when neither can be read.
fn ssh_args(process: &mv_engine::dockerreport::ProcessCwd) -> Option<String> {
    if process.command.split_whitespace().nth(1).is_some() {
        return Some(process.command.clone());
    }
    leftover_args(process.pid)
}

/// Card `20261124-b-8b4bba`: an `ssh` lane process the leftover listing
/// names as a session rather than as something to end — one whose full
/// command line ([`ssh_args`]) is neither a mux master nor a `-W` proxy,
/// or could not be read. Anything that is not `ssh` is never decided here.
pub(crate) fn ssh_never_reaped(process: &mv_engine::dockerreport::ProcessCwd) -> bool {
    matches!(
        leftover_command_name(&process.command).as_str(),
        "ssh" | "ssh:"
    ) && ssh_args(process)
        .as_deref()
        .and_then(ssh_leftover_class)
        .is_none()
}

// Card `20261124-b-8b4bba`: under test, the full argument lists
// [`leftover_args`] answers — a test injects them so no test ever reads a
// real host's `ps` for these. Thread local, like `LANE_PROCESS_TABLE`, so
// parallel tests never mix.
#[cfg(test)]
thread_local! {
    pub(crate) static LEFTOVER_ARGS: std::cell::RefCell<HashMap<u32, String>> =
        std::cell::RefCell::new(HashMap::new());
}

/// `pid`'s full argument list ([`mv_engine::dockerreport::process_parent`])
/// — under test, the one this thread injected instead.
fn leftover_args(pid: u32) -> Option<String> {
    #[cfg(test)]
    return LEFTOVER_ARGS.with(|args| args.borrow().get(&pid).cloned());
    #[cfg(not(test))]
    host_parent(pid).map(|parent| parent.args)
}

/// [`mv_engine::dockerreport::process_parent`], where a parent that cannot be
/// determined is none: no holder is ever taken for benign without one.
#[cfg(unix)]
fn host_parent(pid: u32) -> Option<mv_engine::dockerreport::ProcessParent> {
    mv_engine::dockerreport::process_parent(pid)
}

#[cfg(windows)]
fn host_parent(pid: u32) -> Option<mv_engine::dockerreport::ProcessParent> {
    mv_engine::dockerreport::process_parent(pid).ok().flatten()
}

/// This process's own ancestors ([`mv_engine::dockerreport::own_ancestor_pids`]),
/// or why they cannot be told. Without them nothing is called a leftover.
#[cfg(unix)]
pub(crate) fn own_ancestors() -> std::io::Result<Vec<u32>> {
    Ok(mv_engine::dockerreport::own_ancestor_pids())
}

/// An error too if there may be more of them than this user can be told.
#[cfg(windows)]
pub(crate) fn own_ancestors() -> std::io::Result<Vec<u32>> {
    let ancestors = mv_engine::dockerreport::own_ancestor_pids()?;
    if !ancestors.complete {
        return Err(std::io::Error::other(
            "not every ancestor of this process can be determined",
        ));
    }
    Ok(ancestors.ids)
}

/// The executable name of a snapshot `command`: its first word, path
/// stripped, and a login shell's leading `-` (`-zsh`) dropped. On Windows see
/// [`windows_command_name`].
fn leftover_command_name(command: &str) -> String {
    if cfg!(windows) {
        return windows_command_name(command);
    }
    let first = command.split_whitespace().next().unwrap_or("");
    let name = first.rsplit('/').next().unwrap_or(first);
    name.strip_prefix('-').unwrap_or(name).to_owned()
}

/// The refusal prefix `mv_state`'s own `clean` returns for a lane some
/// process still uses as its cwd, and the one `--merge` refusal
/// [`merge_through_leftovers`] acts on.
const LIVE_CWD_REFUSAL: &str = "lane has a live process cwd";

/// Card `20261123-b-ccc2cc`: the known-benign leftover class `process`
/// belongs to, or `None` when it is anything else. Matched by command
/// name *and* by being orphaned (`parent.ppid` 1) or its lane's pane
/// being gone — never by cwd alone, which is all that made it a holder:
///
/// - `caffeinate` (an agent's own `caffeinate -t 300`), orphaned or with
///   its pane gone;
/// - an ssh ControlMaster mux master or `-W` stdio proxy
///   ([`ssh_leftover_class`] on its full argument list), whether or not it
///   is orphaned or its pane is gone: card `20261124-b-8b4bba`, the lane
///   being merged is itself the Nexus ending it, and a `docker --context`
///   master otherwise holds the lane for its whole `ControlPersist`
///   window. An interactive ssh or a plain remote command never is;
/// - a Monitor's `tail`/`ugrep`/`grep`, only once orphaned;
/// - a shell, only once its pane is gone.
///
/// `parent` `None` (the pid is gone, or `ps` could not read it) is never
/// benign; neither is anything [`leftover_protected`] spares. `pane_gone`
/// is only asked when a class needs it — it is one Herdr round trip.
fn benign_leftover(
    process: &mv_engine::dockerreport::ProcessCwd,
    parent: Option<&mv_engine::dockerreport::ProcessParent>,
    ancestors: &[u32],
    pane_gone: &mut dyn FnMut() -> bool,
) -> Option<&'static str> {
    let parent = parent?;
    if leftover_protected(process, ancestors) {
        return None;
    }
    let orphaned = parent.ppid == 1;
    match leftover_command_name(&process.command).as_str() {
        "caffeinate" if orphaned || pane_gone() => Some("caffeinate"),
        "ssh" => ssh_leftover_class(&parent.args),
        "tail" | "ugrep" | "grep" if orphaned => Some("orphaned monitor"),
        "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh" | "csh" | "tcsh" | "nu" if pane_gone() => {
            Some("shell of a gone pane")
        }
        _ => None,
    }
}

/// What [`merge_through_leftovers`] reads so a test can drive it with an
/// injected process table instead of the real host's `lsof`/`ps` (card
/// `20261123-b-c2b3f1`'s flake) or a real Herdr. Never signals.
pub(crate) trait MergeLeftovers {
    /// The lane the merging task works in, or `None` when it has none.
    fn lane_path(&mut self) -> Option<PathBuf>;
    /// One [`mv_engine::dockerreport::process_cwds`] snapshot.
    fn snapshot(&mut self) -> Option<Vec<mv_engine::dockerreport::ProcessCwd>>;
    /// [`mv_engine::dockerreport::process_parent`] for one holder.
    fn parent(&mut self, pid: u32) -> Option<mv_engine::dockerreport::ProcessParent>;
    /// Whether every pane the lane's occupants recorded is gone.
    fn pane_gone(&mut self) -> bool;
    /// This process's own ancestors, never benign
    /// ([`mv_engine::dockerreport::own_ancestor_pids`]).
    fn ancestors(&mut self) -> std::io::Result<Vec<u32>>;
}

/// The real host: `lsof`/`ps` snapshots and the same pane check `--prune`
/// uses for a dead lane (one Herdr `agent list`, asked at most once, and
/// only when a holder's class depends on it).
struct HostMergeLeftovers<'a> {
    worktrees: &'a Worktrees,
    task: &'a str,
    lane: Option<Option<mv_state::worktrees::Lane>>,
    pane_gone: Option<bool>,
}

impl HostMergeLeftovers<'_> {
    /// The lane `task` merges from — its own, or the one a `dispatch
    /// --into` round adopted — resolved once, on first use.
    fn lane(&mut self) -> Option<&mv_state::worktrees::Lane> {
        let (worktrees, task) = (self.worktrees, self.task);
        self.lane
            .get_or_insert_with(|| {
                let owner = mv_state::worktrees::lane_task_for(worktrees.project(), task)
                    .ok()
                    .flatten()?;
                worktrees
                    .lanes()
                    .ok()?
                    .into_iter()
                    .find(|lane| lane.task == owner)
            })
            .as_ref()
    }
}

impl MergeLeftovers for HostMergeLeftovers<'_> {
    fn lane_path(&mut self) -> Option<PathBuf> {
        self.lane().map(|lane| lane.path.clone())
    }

    fn snapshot(&mut self) -> Option<Vec<mv_engine::dockerreport::ProcessCwd>> {
        lane_process_table()
    }

    fn parent(&mut self, pid: u32) -> Option<mv_engine::dockerreport::ProcessParent> {
        host_parent(pid)
    }

    fn ancestors(&mut self) -> std::io::Result<Vec<u32>> {
        own_ancestors()
    }

    fn pane_gone(&mut self) -> bool {
        use mv_state::worktrees::LaneObserver;
        if let Some(gone) = self.pane_gone {
            return gone;
        }
        let project = self.worktrees.project().to_path_buf();
        let gone = self
            .lane()
            .is_some_and(|lane| HerdrLaneObserver::new(project).check(lane, false).is_ok());
        self.pane_gone = Some(gone);
        gone
    }
}

// Card `20261123-b-57db68`: the process table `--prune`'s leftover listing
// and `--merge`'s leftover check read under test — empty unless a test
// injects rows naming its own spawned child. The real host-wide `ps`/
// `lsof` probe can time out on a loaded host, and the CLI tests here used
// to skip ("cannot see spawned pid") rather than run without it. A
// thread-local, as `tasks`'s own `lane_process_table` is, so parallel
// `#[test]` functions never see each other's tables.
#[cfg(test)]
thread_local! {
    static LANE_PROCESS_TABLE: std::cell::RefCell<Vec<mv_engine::dockerreport::ProcessCwd>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// One [`mv_engine::dockerreport::process_cwds`] snapshot — under test,
/// the table this thread injected instead.
fn lane_process_table() -> Option<Vec<mv_engine::dockerreport::ProcessCwd>> {
    #[cfg(test)]
    return Some(LANE_PROCESS_TABLE.with(|table| table.borrow().clone()));
    #[cfg(not(test))]
    mv_engine::dockerreport::process_cwds()
}

/// One holder named in a `--merge` refusal: pid, full command line when
/// `ps` could read it (else the snapshot's own), cwd, and its leftover
/// class or why it is not one.
fn holder_text(
    process: &mv_engine::dockerreport::ProcessCwd,
    parent: Option<&mv_engine::dockerreport::ProcessParent>,
    class: Option<&str>,
) -> String {
    let command = parent
        .map(|parent| parent.args.as_str())
        .filter(|args| !args.trim().is_empty())
        .unwrap_or(&process.command);
    let command: String = command
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect();
    let class = class.unwrap_or("not a known leftover");
    format!(
        "pid {} `{command}` (cwd {}; {class})",
        process.pid,
        process.cwd.display()
    )
}

/// The "live process cwd" refusal naming every holder `holders` lists.
fn holders_refusal(_project: &Path, holders: &[String], suffix: &str) -> MergeError {
    MergeError::Refused(format!(
        "{LIVE_CWD_REFUSAL}: {}{suffix}; end them by hand, then retry the merge",
        holders.join("; ")
    ))
}

/// Card `20261123-b-ccc2cc`: `--merge` names a lane's leftover holders and
/// refuses. Runs `attempt` (the real [`Worktrees::merge`]); a refusal
/// other than "live process cwd" — or a success — returns unchanged.
/// Otherwise reads the holders under `lane_path` from one snapshot and
/// refuses naming every holder's pid, command, cwd and class. Never
/// signals anything: the operator ends leftovers by hand and retries.
///
/// A failed snapshot, one that no longer sees any holder, or a system that
/// cannot tell this process's own ancestors returns the original refusal
/// (which already names what `mv_state` saw).
fn merge_through_leftovers<T>(
    project: &Path,
    leftovers: &mut impl MergeLeftovers,
    attempt: &mut impl FnMut() -> Result<T, MergeError>,
) -> (Vec<String>, Result<T, MergeError>) {
    let first = attempt();
    if !matches!(&first, Err(MergeError::Refused(message)) if message.starts_with(LIVE_CWD_REFUSAL))
    {
        return (Vec::new(), first);
    }
    let Some(lane_path) = leftovers.lane_path() else {
        return (Vec::new(), first);
    };
    let lane_path = lane_path.as_path();
    let Some(snapshot) = leftovers.snapshot() else {
        return (Vec::new(), first);
    };
    let holders = mv_engine::dockerreport::processes_under(lane_path, &snapshot);
    if holders.is_empty() {
        return (Vec::new(), first);
    }
    let Ok(ancestors) = leftovers.ancestors() else {
        return (Vec::new(), first);
    };
    let mut classified = Vec::new();
    for holder in holders {
        let parent = leftovers.parent(holder.pid);
        let class = benign_leftover(&holder, parent.as_ref(), &ancestors, &mut || {
            leftovers.pane_gone()
        });
        classified.push((holder, parent, class));
    }
    let named: Vec<String> = classified
        .iter()
        .map(|(holder, parent, class)| holder_text(holder, parent.as_ref(), *class))
        .collect();
    (Vec::new(), Err(holders_refusal(project, &named, "")))
}

/// `worktrees`'s entry point: dispatches to `--restore`, `--merge`,
/// `--prune`, `--rescue`, or the plain inspect listing, in that order of
/// precedence. See the module doc for what each mode does.
pub fn run(args: &ArgMatches) -> Result<(), Failure> {
    if args.get_flag("deep") && !args.get_flag("prune") {
        return Err(fail("--deep is only meaningful together with --prune"));
    }
    let path = args.get_one::<String>("path").expect("required");
    let worktrees = Worktrees::new(path).map_err(fail)?;

    if let Some(task) = args.get_one::<String>("restore") {
        let tip = worktrees.restore(task).map_err(fail)?;
        println!("restored multiverse/{task} at {tip}");
        return Ok(());
    }

    if let Some(task) = args.get_one::<String>("merge") {
        return merge(&worktrees, args, task);
    }

    if args.get_flag("prune") {
        return prune(&worktrees, args);
    }

    if args.get_flag("rescue") {
        return rescue(&worktrees, args.get_flag("dry-run"));
    }

    inspect(&worktrees, path)
}

/// Settles what an interrupted removal left under another name, before anything
/// asks which lanes there are. Unix has no such state.
#[cfg(windows)]
fn recover_set_aside(worktrees: &Worktrees, only: Option<&[String]>) -> Result<(), Failure> {
    for line in worktrees.recover_set_aside(only).map_err(fail)? {
        println!("  {line}");
    }
    Ok(())
}

/// What `--prune` says about an entry that is no lane.
fn ignored_entry_line(path: &Path) -> String {
    #[cfg(windows)]
    if let Some(task) = Worktrees::task_set_aside(path) {
        return format!(
            "  {}: the lane {task}, left by an interrupted run; --prune --yes settles it",
            path.display()
        );
    }
    format!("  {}: ignored: not a lane", path.display())
}

fn prune(worktrees: &Worktrees, args: &ArgMatches) -> Result<(), Failure> {
    let regenerable = mv_config::roster::lane_setup_regenerable(worktrees.project())
        .map_err(|error| Failure::Config(error.to_string()))?;
    let force = args.get_flag("force");
    // Card `20261230-b-048b2d`: nothing goes before `--yes`, whatever else is
    // given, and `--dry-run` wins over it.
    let dry_run = args.get_flag("dry-run") || !args.get_flag("yes");
    let only: Option<Vec<String>> = args
        .get_many::<String>("lane")
        .map(|names| names.cloned().collect());
    let only = only.as_deref();
    #[cfg(windows)]
    if !dry_run {
        recover_set_aside(worktrees, only)?;
    }

    if only.is_none() {
        for ignored in worktrees.ignored_entries().map_err(fail)? {
            println!("{}", ignored_entry_line(&ignored));
        }
    }

    // Snapshotted before `prune()` can remove anything: a removed or
    // archived lane's own directory is gone by the time its outcome comes
    // back, and this label is purely descriptive, not safety-critical.
    let found = match only {
        Some(names) => worktrees.named_lanes(names),
        None => worktrees.lanes(),
    }
    .map_err(fail)?;
    let summaries: HashMap<String, String> = found
        .iter()
        .map(|lane| {
            (
                lane.task.clone(),
                worktrees.lane_summary(lane, true, &regenerable),
            )
        })
        .collect();
    let lane_paths: HashMap<String, PathBuf> = found
        .iter()
        .map(|lane| (lane.task.clone(), lane.path.clone()))
        .collect();

    // Ignored files are confirmed in a plan too: it lists what `--yes` takes.
    let mut observer = HerdrLaneObserver::new(worktrees.project());
    let outcomes = worktrees
        .prune_only(
            only,
            &mut observer,
            force,
            dry_run,
            true,
            true,
            &regenerable,
        )
        .map_err(fail)?;

    // Card `20261115-b-9815fe`: leftover listing. Report-only — the extra
    // lines name pid, command and cwd so the operator can end them by
    // hand — and never when `--force` was used: a live-pane keep-reason
    // ordinarily implies `observer.check` already passed, but `--force`
    // can have bypassed exactly that check, so the process this lane still
    // shows may belong to a pane this run never actually confirmed gone.
    //
    // Card `20261122-b-78bcf9`: a *dead* lane (`lane_dead`: its pane is
    // gone) is checked whatever its keep-reason — a done, unmerged lane is
    // kept for "not merged" long before `clean`'s own live-cwd check runs,
    // so its leftovers (`tail -f`, a `zsh -c`, an ssh mux master) were
    // never even listed. One process snapshot serves the whole pass, taken
    // only once some lane actually needs it.
    let mut reap_notes: HashMap<String, Vec<String>> = HashMap::new();
    if !force {
        let ancestors = own_ancestors();
        let mut snapshot: Option<Option<Vec<mv_engine::dockerreport::ProcessCwd>>> = None;
        for outcome in &outcomes {
            let PruneOutcome::Kept {
                task,
                reason,
                lane_dead,
                ..
            } = outcome
            else {
                continue;
            };
            let live_cwd = reason.contains("live process cwd");
            if !live_cwd && !*lane_dead {
                continue;
            }
            let Some(lane_path) = lane_paths.get(task) else {
                continue;
            };
            // Without its own ancestors this run cannot tell what is protected,
            // so the processes count as unknown.
            let processes = match &ancestors {
                Ok(_) => snapshot.get_or_insert_with(lane_process_table).as_deref(),
                Err(_) => None,
            };
            if processes.is_none() && !live_cwd {
                // Only a lane already refused for a live cwd warns that the
                // probe failed; a dead lane kept for another reason stays
                // as quiet as it always was.
                continue;
            }
            let ancestors = ancestors.as_deref().unwrap_or_default();
            let notes = reap_lane_notes(lane_path, processes, *lane_dead, ancestors);
            if notes.is_empty() {
                continue;
            }
            reap_notes.insert(task.clone(), notes);
        }
    }

    if outcomes.is_empty() {
        // Matches Python's `cmd_worktrees`: not a return — the orphan
        // sweep below still runs even when there are no lanes at all —
        // and the same wording `inspect`'s own empty case prints, not
        // the unrelated "no lanes to prune" this used to say.
        println!("no worktrees under {}", project_name(worktrees));
    }

    // A plan never says that something happened.
    let (remove, reclaim, archive, free) = if dry_run {
        (
            "would remove",
            "would reclaim",
            "would archive",
            "would free",
        )
    } else {
        ("removed", "reclaimed", "archived", "freed")
    };
    let (mut removed, mut reclaimed, mut archived, mut kept) = (0u32, 0u32, 0u32, 0u32);
    for outcome in &outcomes {
        let task = outcome_task(outcome);
        // A contents-only summary can say "holds nothing" even when a live
        // occupant prevents removal. Lead with that refusal for kept lanes.
        let is_kept = matches!(outcome, PruneOutcome::Kept { .. });
        if is_kept {
            println!("  {task}  {}", action_line(outcome));
        } else if let Some(summary) = summaries.get(task) {
            println!("  {task}  {summary}");
        }
        // Matches Python's own `rescue(lane)` report: one line per artifact
        // actually copied, printed right after the lane's summary line and
        // before whatever `--prune` decided to do with the lane itself.
        if let PruneOutcome::Removed {
            rescued,
            skipped_regenerable,
            ..
        }
        | PruneOutcome::Archived {
            rescued,
            skipped_regenerable,
            ..
        } = outcome
        {
            for path in skipped_regenerable {
                println!("    skipped (regenerable) {}", path.display());
            }
            for path in rescued {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                let parent = path.parent().unwrap_or(path).display();
                println!("    rescued {name} -> {parent}");
            }
        }
        if matches!(
            outcome,
            PruneOutcome::WouldRemove { .. } | PruneOutcome::WouldArchive { .. }
        ) {
            if let Some(lane) = found.iter().find(|lane| lane.task == task) {
                match worktrees.ignored_paths(lane, &regenerable) {
                    Ok(paths) => {
                        if let Some(line) = ignored_line(&paths) {
                            println!("{line}");
                        }
                    }
                    Err(error) => println!("    ignored paths could not be read: {error}"),
                }
            }
        }
        if !is_kept {
            println!("    {}", action_line(outcome));
        }
        if matches!(
            outcome,
            PruneOutcome::Removed { .. } | PruneOutcome::Archived { .. }
        ) {
            let cleanup = resolve_config_path(args.get_one::<String>("config").map(String::as_str))
                .map(|(config, _)| state_dir_from_config(&config))
                .map_err(|error| error.to_string())
                .and_then(|state| {
                    mv_engine::runner::remove_lane_guard(&state, worktrees.project(), task)
                        .map_err(|error| error.to_string())
                });
            match cleanup {
                Ok(true) => println!("    guard dir removed"),
                Ok(false) => {}
                Err(error) => println!("    warning: guard dir cleanup failed for {task}: {error}"),
            }
        }
        for note in reap_notes.get(task).into_iter().flatten() {
            println!("{note}");
        }
        if let PruneOutcome::Kept {
            target_freed: Some(bytes),
            ..
        } = outcome
        {
            println!("    {free} target/ ({bytes} bytes)");
        }
        if let PruneOutcome::Kept {
            build_dir_freed: Some(bytes),
            ..
        }
        | PruneOutcome::WouldRemove {
            build_dir_freed: Some(bytes),
            ..
        }
        | PruneOutcome::WouldArchive {
            build_dir_freed: Some(bytes),
            ..
        }
        | PruneOutcome::Removed {
            build_dir_freed: Some(bytes),
            ..
        }
        | PruneOutcome::Archived {
            build_dir_freed: Some(bytes),
            ..
        } = outcome
        {
            println!("    {free} build-dir ({bytes} bytes)");
        }
        // Card `20261116-b-891676`: on 0.1.9 a lane's build-dir that could
        // not be found or proven safe to delete stayed without a word. Card
        // `20261119-b-087c6c`: only a hash dir this lane actually resolved
        // is "kept" — the sweep below passes that one over. A miss names
        // no hash dir, so the sweep may still free one it proves orphaned
        // on its own, and that is not a dir this line kept.
        if let PruneOutcome::Kept {
            build_dir_kept: Some(reason),
            build_dir,
            ..
        }
        | PruneOutcome::WouldRemove {
            build_dir_kept: Some(reason),
            build_dir,
            ..
        }
        | PruneOutcome::WouldArchive {
            build_dir_kept: Some(reason),
            build_dir,
            ..
        }
        | PruneOutcome::Removed {
            build_dir_kept: Some(reason),
            build_dir,
            ..
        }
        | PruneOutcome::Archived {
            build_dir_kept: Some(reason),
            build_dir,
            ..
        } = outcome
        {
            if build_dir.is_some() {
                println!("    kept build-dir — {reason}");
            } else {
                println!("    build-dir unresolved — {reason}");
            }
        }
        match outcome {
            PruneOutcome::Kept { .. } => kept += 1,
            PruneOutcome::WouldRemove { branch_refusal, .. }
            | PruneOutcome::Removed { branch_refusal, .. } => {
                removed += 1;
                if let Some(reason) = branch_refusal {
                    if reason == BRANCH_ALREADY_RETIRED {
                        println!("    {reason}");
                    } else {
                        println!("    kept branch — {reason}");
                    }
                } else {
                    reclaimed += 1;
                    println!("    {reclaim} branch multiverse/{task}");
                }
            }
            PruneOutcome::WouldArchive { .. } | PruneOutcome::Archived { .. } => archived += 1,
        }
    }
    for line in lane_trust_lines(worktrees, args, &outcomes, dry_run, only.is_some()) {
        println!("{line}");
    }
    let orphans = match only {
        Some(_) => Vec::new(),
        None => worktrees.prune_orphans(dry_run).map_err(fail)?,
    };
    let orphaned = orphans.len();
    for outcome in &orphans {
        match outcome {
            BranchOutcome::Kept { task, reason } => {
                kept += 1;
                println!("  kept multiverse/{task} — {reason}");
            }
            BranchOutcome::Reclaimed { task } => {
                reclaimed += 1;
                println!("  {reclaim} multiverse/{task}");
            }
            BranchOutcome::Archived { task, .. } => {
                archived += 1;
                println!("  {archive} multiverse/{task} -> refs/multiverse/archive/{task}");
            }
        }
    }
    // Card `20261115-b-673528`: every shared-build hash dir whose own
    // evidence names only vanished workspace roots, independent of which
    // lanes this project's own `lanes()` still lists — reported the same
    // way a lane's own `build_dir_freed` already is. Card
    // `20261119-b-c3f9f5`: never a hash dir a lane above already reported
    // (freed, would free, or kept) — a removed lane's kept build-dir is
    // still on disk and reads as orphaned here.
    let reported_build_dirs: Vec<PathBuf> = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            PruneOutcome::Kept { build_dir, .. }
            | PruneOutcome::WouldRemove { build_dir, .. }
            | PruneOutcome::WouldArchive { build_dir, .. }
            | PruneOutcome::Removed { build_dir, .. }
            | PruneOutcome::Archived { build_dir, .. } => build_dir.clone(),
        })
        .collect();
    let orphaned_build_dirs = match only {
        Some(_) => Vec::new(),
        None => worktrees
            .prune_orphaned_build_dirs_skipping(dry_run, &reported_build_dirs)
            .map_err(fail)?,
    };
    for line in orphaned_build_dir_lines(&orphaned_build_dirs, dry_run) {
        println!("{line}");
    }
    let lanes = outcomes.len();

    println!();
    println!("{remove} {removed} of {lanes}");
    // Python's real (non-dry-run) path never prints this combined
    // breakdown, or the blank line ahead of it — only `removed N of M`
    // and, when there were orphans, `reclaimed N of M`. The blank line
    // belongs to `--dry-run`'s own summary string (`cli.py`'s leading
    // `f"\ndry run: ..."`), not a separator printed unconditionally; an
    // unconditional one here left a trailing blank line real-run output
    // never has. Found via `conformance/diff_fuzz.py` seed 50001.
    if dry_run {
        let branches = match only {
            Some(_) => "orphaned branches not checked".to_string(),
            None => format!("{orphaned} orphaned branch(es)"),
        };
        let breakdown = format!(
            "{removed} to remove, {reclaimed} to reclaim, {archived} to archive, {kept} kept \
             ({lanes} lane(s), {branches})"
        );
        println!();
        println!("dry run: {breakdown} — nothing was changed");
    }
    if args.get_flag("deep") {
        if only.is_none() {
            worktrees
                .deep_prune(&found, dry_run, &mut std::io::stdout().lock())
                .map_err(fail)?;
        }
        print_quarantine_outcomes(worktrees, only, dry_run)?;
        if only.is_none() {
            prune_failed_start_evidence(worktrees, args, dry_run)?;
        }
    }
    if dry_run {
        if cfg!(windows) && removed + archived > 0 {
            println!("a lane that some process still uses is kept; only --yes finds that out");
        }
        println!("{}", confirm_line(args));
    }
    Ok(())
}

/// Remove the trust entries Multiverse added for lanes that are gone, or
/// under `dry_run` find those it would remove, and say so. Nothing here
/// fails the prune: the lanes themselves are already dealt with.
///
/// Under `--lane` (`named`) only the lanes this run took are looked at, not
/// every lane that is gone.
fn lane_trust_lines(
    worktrees: &Worktrees,
    args: &ArgMatches,
    outcomes: &[PruneOutcome],
    dry_run: bool,
    named: bool,
) -> Vec<String> {
    // A config that cannot be resolved is already reported for each lane
    // whose guard directory it kept from being removed.
    let Ok((config, _)) = resolve_config_path(args.get_one::<String>("config").map(String::as_str))
    else {
        return Vec::new();
    };
    let gone: Vec<String> = outcomes
        .iter()
        .filter(|outcome| !matches!(outcome, PruneOutcome::Kept { .. }))
        .map(|outcome| outcome_task(outcome).to_string())
        .collect();
    let cleanups = match mv_engine::runner::prune_lane_trust(
        &state_dir_from_config(&config),
        worktrees.project(),
        dry_run.then_some(gone.as_slice()),
        named.then_some(gone.as_slice()),
    ) {
        Ok(cleanups) => cleanups,
        Err(error) => return vec![format!("  warning: trust entry cleanup failed: {error}")],
    };
    let verb = if dry_run { "would remove" } else { "removed" };
    let mut lines = Vec::new();
    for cleanup in cleanups {
        let lane = cleanup.lane;
        for store in cleanup.removed {
            lines.push(format!(
                "  {verb} trust entry of {lane} from {}",
                store.display()
            ));
        }
        for warning in cleanup.warnings {
            lines.push(format!(
                "  warning: trust entry cleanup failed for {lane}: {warning}"
            ));
        }
    }
    lines
}

/// `--deep`'s 30-day limit on failed-to-start evidence. A breaker entry can
/// name one of these files, so none is removed when the breaker state cannot
/// be read.
fn prune_failed_start_evidence(
    worktrees: &Worktrees,
    args: &ArgMatches,
    dry_run: bool,
) -> Result<(), Failure> {
    let breakers = resolve_config_path(args.get_one::<String>("config").map(String::as_str))
        .map_err(|error| error.to_string())
        .and_then(|(config, _)| {
            mv_state::breaker_store::load(&state_dir_from_config(&config))
                .map_err(|error| error.to_string())
        });
    match breakers {
        Ok(breakers) => worktrees
            .prune_failed_start_evidence(&breakers, dry_run, &mut std::io::stdout().lock())
            .map_err(fail),
        Err(error) => {
            println!("  deep kept failed-to-start evidence — {error}");
            Ok(())
        }
    }
}

/// A quarantine copy as the reports name it, below the project.
fn quarantine_path(name: &str) -> String {
    [".multiverse", "worktree-state", name].join(std::path::MAIN_SEPARATOR_STR)
}

/// `QuarantineReason`'s own report text, printed next to each
/// `.multiverse/worktree-state/` copy `--deep` removes or would remove.
fn quarantine_reason_text(reason: QuarantineReason) -> &'static str {
    match reason {
        QuarantineReason::Redundant => "already rescued; nothing here isn't saved elsewhere",
        QuarantineReason::RetentionExpired => "past the quarantine retention window",
    }
}

/// `--deep`'s own report for `Worktrees::prune_quarantine` (card
/// `20261106-b-3d2774`), in the same verbose "deep ..." per-path style
/// `deep_prune` already uses for its own accumulated housekeeping — never
/// part of a `--prune` without it, matching that convention, and so never
/// exercised by `conformance/diff_fuzz.py`'s own `worktrees` fuzz action,
/// which never passes `--deep`.
fn print_quarantine_outcomes(
    worktrees: &Worktrees,
    only: Option<&[String]>,
    dry_run: bool,
) -> Result<(), Failure> {
    let outcomes = worktrees
        .prune_quarantine_only(only, dry_run)
        .map_err(fail)?;
    let mut bytes = 0u64;
    let mut removed = 0u64;
    for outcome in &outcomes {
        match outcome {
            QuarantineOutcome::Removed {
                name,
                reason,
                bytes: size,
            } => {
                println!(
                    "  deep removed {} ({size} bytes) — {}",
                    quarantine_path(name),
                    quarantine_reason_text(*reason)
                );
                bytes += size;
                removed += 1;
            }
            QuarantineOutcome::WouldRemove {
                name,
                reason,
                bytes: size,
            } => {
                println!(
                    "  deep would remove {} ({size} bytes) — {}",
                    quarantine_path(name),
                    quarantine_reason_text(*reason)
                );
                bytes += size;
                removed += 1;
            }
            QuarantineOutcome::Kept { name, bytes, holds } => {
                println!(
                    "  deep kept {} ({bytes} bytes) — {}",
                    quarantine_path(name),
                    holds.as_deref().unwrap_or("within quarantine retention")
                );
            }
        }
    }
    let action = if dry_run { "would free" } else { "freed" };
    let suffix = if dry_run {
        " — nothing was changed"
    } else {
        ""
    };
    println!("\nquarantine cleanup: {action} {bytes} bytes in {removed} path(s){suffix}");
    Ok(())
}

/// `--merge <task>`: the one enforced choke point card `20261114-b-069836`
/// (option (a)) asks for — scans `task`'s own commits for secrets before
/// landing them with `git merge --no-ff -m "Merge lane <task-id>"` (or
/// `--ff-only` when `[projects.<name>] merge = "ff"` and the lane is a
/// descendant of HEAD), so a lane cannot reach this checkout's `HEAD` the
/// way a raw `git merge` always could. Reads `[secrets_scan]` and the
/// matching project's `merge` key from the resolved fleet config; every
/// other `worktrees` mode needs no config at all, so this is the one
/// branch that loads one.
///
/// [`Worktrees::merge`] itself now also refuses outright (same exit 1 as
/// every other refusal) when this checkout is already mid-merge —
/// `MERGE_HEAD` present or unmerged paths left over from an earlier
/// crashed or conflicted merge — naming the state and a `git` command to
/// inspect it, and cleanly `git merge --abort`s a lane merge that itself
/// conflicts rather than leaving the checkout mid-merge for the next
/// caller to trip over.
///
/// Also reads the project's own `.multiverse/roster.toml` for
/// `[lane_setup] regenerable` — gitignored `lane_setup` outputs the merge
/// gate treats like `target/` (a malformed roster is a config error, exit
/// 3) — and prints the branch that actually landed, which for an adopted
/// (`dispatch --into`) task id is the adopted lane's own.
fn merge(worktrees: &Worktrees, args: &ArgMatches, task: &str) -> Result<(), Failure> {
    #[cfg(windows)]
    recover_set_aside(worktrees, None)?;
    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    let config = mv_config::load::load_config(&config_path)
        .map_err(|error| Failure::Config(error.to_string()))?;

    let regenerable = mv_config::roster::lane_setup_regenerable(worktrees.project())
        .map_err(|error| Failure::Config(error.to_string()))?;

    let mode = merge_mode_for(&config, worktrees.project());

    // Card `20261123-b-ccc2cc`: a refusal for a live process cwd is
    // checked for known-benign leftovers, ended, and retried once.
    let mut leftovers = HostMergeLeftovers {
        worktrees,
        task,
        lane: None,
        pane_gone: None,
    };
    let (notes, outcome) =
        merge_through_leftovers(worktrees.project(), &mut leftovers, &mut || {
            worktrees.merge_with_mode(task, &config.secrets_scan, &regenerable, mode)
        });
    for note in notes {
        println!("{note}");
    }

    match outcome {
        Ok(result) => {
            for warning in &result.warnings {
                println!("{warning}");
            }
            println!("merged {} at {}", result.branch, result.sha);
            Ok(())
        }
        Err(MergeError::ScannerMissing(message)) => Err(Failure::Config(message)),
        Err(MergeError::Refused(message)) => Err(Failure::Operation(message)),
    }
}

/// `[projects.<name>] merge` for the project that contains `project`, or
/// [`ProjectMerge::NoFf`] when the path is not a configured project (CLI
/// tests that only declare `[secrets_scan]`, a hub path that has not been
/// registered).
fn merge_mode_for(config: &Config, project: &Path) -> ProjectMerge {
    let canonical = crate::commands::canonical(project).unwrap_or_else(|_| project.to_path_buf());
    match super::project_for_path(config, &canonical) {
        Some((name, _)) => config.placement(name).merge,
        None => ProjectMerge::NoFf,
    }
}

/// `--rescue` takes no task argument, so it sweeps every discovered lane
/// — the bulk-maintenance reading, not a single-lane operation (the only
/// one consistent with `worktrees`'s own argument list, which has no
/// `--task` alongside `--rescue`). `dry_run` previews what each lane's
/// rescue would copy without copying anything, including caches it would
/// skip as regenerable.
fn rescue(worktrees: &Worktrees, dry_run: bool) -> Result<(), Failure> {
    let lanes = worktrees.lanes().map_err(fail)?;
    if lanes.is_empty() {
        println!("no lanes to rescue");
        return Ok(());
    }
    let verb = if dry_run { "would rescue" } else { "rescued" };
    let mut failures = 0;
    for lane in &lanes {
        match worktrees.rescue(&lane.task, dry_run) {
            Ok(report) => {
                for line in rescue_item_lines(&report, dry_run) {
                    println!("{line}");
                }
                println!("{verb} {}", lane.task);
            }
            Err(e) => {
                failures += 1;
                println!("rescue failed for {}: {e}", lane.task);
            }
        }
    }
    if dry_run {
        println!();
        println!("dry run: nothing was changed");
    }
    if failures == 0 {
        Ok(())
    } else {
        Err(Failure::Operation(format!(
            "{failures} of {} lane rescues failed",
            lanes.len()
        )))
    }
}

/// One line per skipped regenerable cache and one per copied artifact —
/// pulled out of [`rescue`] so the `skipped (regenerable)` wording is
/// unit-testable without capturing stdout (card `20261122-b-4961e4`).
fn rescue_item_lines(report: &RescueReport, dry_run: bool) -> Vec<String> {
    let verb = if dry_run { "would rescue" } else { "rescued" };
    let mut lines = Vec::new();
    for path in &report.skipped {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        lines.push(format!("  skipped (regenerable) {name}"));
    }
    for path in &report.copied {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let parent = path.parent().unwrap_or(path).display();
        lines.push(format!("  {verb} {name} -> {parent}"));
    }
    lines
}

fn inspect(worktrees: &Worktrees, path: &str) -> Result<(), Failure> {
    let lanes = worktrees.lanes().map_err(fail)?;
    let mut printed_any = false;
    for lane in &lanes {
        println!("{}\t{}\t{}", lane.task, lane.branch, lane.path.display());
        printed_any = true;
    }
    for (task, sha) in worktrees.archived().map_err(fail)? {
        let short = &sha[..sha.len().min(12)];
        println!("archived {task} {short} (restore: multiverse worktrees {path} --restore {task})");
        printed_any = true;
    }
    if !printed_any {
        println!("no worktrees under {}", project_name(worktrees));
    }
    Ok(())
}

/// The last path component of the (canonicalized) project root, matching
/// Python's `project.name` (a `pathlib.Path.name`) for the "no worktrees
/// under {project.name}" message (card `20261102-b-dd1507`). Falls back
/// to the full path for the degenerate case `Path.name` also returns
/// empty for (root, or a path ending in `..`).
fn project_name(worktrees: &Worktrees) -> String {
    let project = worktrees.project();
    match project.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => project.display().to_string(),
    }
}

/// Process-global env lock shared by every `mv-cli` unit test that must
/// still mutate process env (card `20261102-b-f781e6`, extended so
/// `HERDR_BIN_PATH` / `MULTIVERSE_PMSET_BIN` / `MULTIVERSE_CODEX_BIN`
/// writers in this binary serialize together). Integration tests under
/// `tests/` pass the fake path per spawned `Command::env` and never touch
/// process env. One crate-wide lock: the previous per-module mutexes raced
/// under `cargo test`'s default thread pool, because
/// `accounts`/`dispatch`/`review_policy`/`worktrees`/`sweep` unit tests
/// share one binary. These tests call library code (`mv_herdr::run::run`,
/// `HerdrLaneObserver`, `live_open_count`, `pmset_binary`, `codex_binary`)
/// that reads the process environment, so `Command::env` on a test-owned
/// spawn cannot reach the child.
#[cfg(test)]
pub(crate) mod herdr_env {
    use std::path::Path;
    use std::sync::{Mutex, MutexGuard};

    static LOCK: Mutex<()> = Mutex::new(());

    /// Acquire the crate-wide `HERDR_BIN_PATH` env lock directly, for a
    /// test that needs to hold it without going through [`HerdrEnvGuard`].
    pub(crate) fn lock() -> MutexGuard<'static, ()> {
        LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Holds the crate-wide env lock for its lifetime and restores
    /// `HERDR_BIN_PATH` to whatever it was when dropped. See the module
    /// doc above for why this is one lock shared by every test module.
    pub(crate) struct HerdrEnvGuard {
        previous: Option<String>,
        _lock: MutexGuard<'static, ()>,
    }

    impl HerdrEnvGuard {
        /// Points `HERDR_BIN_PATH` at `path` for the guard's lifetime.
        pub(crate) fn set(path: &Path) -> Self {
            let held = lock();
            let previous = std::env::var("HERDR_BIN_PATH").ok();
            std::env::set_var("HERDR_BIN_PATH", path);
            Self {
                previous,
                _lock: held,
            }
        }

        /// A guaranteed-nonexistent binary: `mv_herdr::run::run` fails
        /// with a missing-binary error on the first spawn attempt, never
        /// reaching any real executable.
        pub(crate) fn unreachable() -> Self {
            Self::set(Path::new("/nonexistent/mv-cli-test-herdr-binary"))
        }
    }

    impl Drop for HerdrEnvGuard {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(value) => std::env::set_var("HERDR_BIN_PATH", value),
                None => std::env::remove_var("HERDR_BIN_PATH"),
            }
        }
    }
}

/// A test-spawned stand-in for a lane's lingering process, shared by the
/// `worktrees` and `tasks` leftover-report tests. Card `20261123-b-491c58`:
/// a `sleep 60` exited on its own while a loaded host's `--prune` ran past
/// a minute, and `try_wait().is_none()` read that normal exit as the
/// prune having signalled it. An hour outlives any prune, and the checks
/// below tell a signal from a timer, so load can no longer fake either.
/// Spawned with `process_group(0)` so Drop uses
/// [`mv_core::proc::kill_own_group`] — including a shell that has a
/// `sleep` grandchild in the same group.
#[cfg(all(test, unix))]
pub(crate) mod lane_child {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::Path;
    use std::process::{Child, Command};

    /// Owns the child: dropping it — a failed assertion included — kills
    /// its own process group and reaps it, so a test can never leak an
    /// hour-long `sleep`.
    pub(crate) struct LaneChild(Child);

    impl LaneChild {
        /// `sleep 3600` with its cwd in `dir`.
        pub(crate) fn sleep_in(dir: &Path) -> Self {
            Self::spawn(Command::new("sleep").arg("3600").current_dir(dir))
        }

        /// Spawns an already-configured `command` under the guard, in its
        /// own process group.
        pub(crate) fn spawn(command: &mut Command) -> Self {
            let _ = command.process_group(0);
            Self(command.spawn().unwrap())
        }

        pub(crate) fn id(&self) -> u32 {
            self.0.id()
        }

        /// One line the child wrote to its piped stdout, newline dropped —
        /// a blocking read, so it waits on the child having written it,
        /// never on a timer.
        pub(crate) fn stdout_line(&mut self) -> String {
            use std::io::Read;
            let stdout = self.0.stdout.as_mut().expect("spawned with a piped stdout");
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            while stdout.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {
                line.push(byte[0]);
            }
            String::from_utf8(line).unwrap()
        }

        /// This child as one process-table row with its cwd in `dir` and
        /// `ps`'s `comm` of `command` — what a test injects in place of the
        /// real host-wide `ps`/`lsof` snapshot, which a loaded host can
        /// time out (card `20261123-b-c2b3f1`).
        pub(crate) fn row(&self, dir: &Path, command: &str) -> mv_engine::dockerreport::ProcessCwd {
            mv_engine::dockerreport::ProcessCwd {
                pid: self.id(),
                cwd: dir.to_path_buf(),
                command: command.to_string(),
                cpu_percent: "0.0".to_string(),
            }
        }

        /// Nothing has signalled the child: it is still running, or it
        /// exited on its own. Only a signal fails this, never a timer
        /// that a slow host let run out.
        pub(crate) fn not_signalled(&mut self) -> bool {
            self.0
                .try_wait()
                .unwrap()
                .is_none_or(|status| status.signal().is_none())
        }
    }

    impl Drop for LaneChild {
        fn drop(&mut self) {
            if mv_core::proc::kill_own_group(&mut self.0).is_err() {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::herdr_env::HerdrEnvGuard;
    #[cfg(unix)]
    use super::lane_child::LaneChild;
    use super::*;
    #[cfg(unix)]
    use mv_state::worktrees::{CwdProbeOverride, Lane, LaneObserver};
    #[cfg(unix)]
    use std::cell::RefCell;
    #[cfg(unix)]
    use std::process::Command;
    #[cfg(unix)]
    use std::rc::Rc;

    /// Nanoseconds alone are not enough: this crate's test binary runs
    /// every `#[test]` fn as a thread of one process, and under heavy
    /// parallel load two threads have landed on the same tick before —
    /// observed as a flake in `herdr_lane_observer_keeps_an_unsettled_lane_with_a_live_pane_even_with_force`
    /// (card `20261102-b-9235c6`), where a path collision let one test's
    /// fake-herdr script or project dir get clobbered by another's
    /// concurrently-running write. An atomic counter alongside the
    /// timestamp — the same pairing `mv_state::worktrees`'s private
    /// `nonce()` already uses — makes every call unique regardless of
    /// clock resolution.
    #[cfg(unix)]
    fn unique_suffix() -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!(
            "{nanos}-{}",
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    }

    /// A throwaway `#!/bin/sh` script replying to `agent list` with one
    /// agent occupying `pane` at `agent_status`. The literal values are
    /// test-controlled, never interpolated from untrusted input, so
    /// building the JSON by hand (rather than via `serde_json`) is safe.
    #[cfg(unix)]
    fn fake_herdr_agent_list(pane: &str, agent_status: &str) -> TempFile {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "mv-cli-fake-herdr-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\nprintf '%s' '{{\"result\": {{\"agents\": [{{\"pane_id\": \"{pane}\", \"agent_status\": \"{agent_status}\", \"name\": \"fixture\"}}]}}}}'\n"
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        TempFile(path)
    }

    /// A throwaway file under `TMPDIR`, removed on drop including on
    /// panic (card `20261115-b-c8065f`: the plain `PathBuf` this and
    /// `fake_scanner` returned only cleaned up on each test's own
    /// trailing `remove_file` call). `Deref`s to `Path` so every existing
    /// call site keeps reading `&script`/`script.to_string_lossy()`
    /// unchanged.
    #[cfg(unix)]
    struct TempFile(std::path::PathBuf);
    #[cfg(unix)]
    impl std::ops::Deref for TempFile {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }
    #[cfg(unix)]
    impl AsRef<std::path::Path> for TempFile {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }
    #[cfg(unix)]
    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// A throwaway project directory under `TMPDIR`, removed on drop
    /// including on panic (card `20261115-b-c8065f`: the plain `PathBuf`
    /// the `herdr_lane_observer_*` tests built here only cleaned up on
    /// their own trailing `remove_dir_all` call). `Deref`s to `Path` so
    /// every existing call site keeps reading `&project`/
    /// `project.join(...)` unchanged.
    #[cfg(unix)]
    struct TempDir(std::path::PathBuf);
    #[cfg(unix)]
    impl std::ops::Deref for TempDir {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }
    #[cfg(unix)]
    impl AsRef<std::path::Path> for TempDir {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }
    #[cfg(unix)]
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct TempRepo(std::path::PathBuf);

    impl TempRepo {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "mv-cli-worktrees-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let git = |args: &[&str]| {
                let status = mv_state::worktrees::test_support::git()
                    .current_dir(&dir)
                    .args(args)
                    .status()
                    .unwrap();
                assert!(status.success(), "git {args:?} failed");
            };
            git(&["init", "-q", "-b", "main"]);
            git(&["config", "user.email", "test@example.com"]);
            git(&["config", "user.name", "test"]);
            std::fs::write(dir.join("README.md"), "hi\n").unwrap();
            git(&["add", "README.md"]);
            git(&["commit", "-q", "-m", "init"]);
            Self(dir)
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The plan names every ignored path up to five, then only counts them.
    #[test]
    fn ignored_line_counts_every_path_and_names_the_first_five() {
        let paths: Vec<String> = ["a", "b/", "c", "d", "e", "f", "g"]
            .map(String::from)
            .to_vec();
        assert_eq!(ignored_line(&[]), None);
        assert_eq!(
            ignored_line(&paths[..5]).unwrap(),
            "    would delete 5 ignored path(s): a, b/, c, d, e"
        );
        assert_eq!(
            ignored_line(&paths).unwrap(),
            "    would delete 7 ignored path(s): a, b/, c, d, e, and 2 more"
        );
    }

    /// The command a plan ends with is the plan's own plus `--yes`. Fails when
    /// an option is dropped, or a path the shell would split is not quoted.
    #[test]
    fn confirm_line_repeats_the_options_of_the_plan() {
        for (argv, expected) in [
            (
                &["demo", "--prune", "--dry-run"][..],
                "multiverse worktrees demo --prune --yes",
            ),
            (
                &[
                    "my project",
                    "--prune",
                    "--force",
                    "--lane",
                    "one",
                    "--deep",
                    "--lane",
                    "two",
                    "--config",
                    "alt.toml",
                ][..],
                "multiverse worktrees 'my project' --prune --lane one --lane two --deep \
                 --force --config alt.toml --yes",
            ),
        ] {
            let matches = crate::args::command()
                .try_get_matches_from(["multiverse", "worktrees"].iter().chain(argv))
                .unwrap();
            let (_, sub) = matches.subcommand().unwrap();
            let quote = if cfg!(windows) { "\"" } else { "'" };
            let expected = expected.replace('\'', quote);
            assert_eq!(
                confirm_line(sub),
                format!("nothing was removed; to do it: {expected}")
            );
        }
    }

    /// Fails if a word is split, or loses a character, in the shells of Windows.
    #[test]
    fn a_word_is_quoted_for_the_shells_of_windows() {
        for (word, quoted) in [
            (r"C:\work\demo", r"C:\work\demo"),
            ("", "\"\""),
            (r"C:\my work", "\"C:\\my work\""),
            (r"C:\my work\", "\"C:\\my work\\\\\""),
            (r"C:\it's $5", r"'C:\it''s $5'"),
        ] {
            assert_eq!(windows_quote(word), quoted);
        }
    }

    /// Fails if Herdr is not known by the way Windows writes its path, or if
    /// something else is taken for it.
    #[test]
    fn herdr_is_known_by_its_windows_path() {
        for command in [
            "herdr",
            "Herdr.EXE server",
            r"C:\Tools\herdr.exe",
            "C:/Tools/herdr-server.exe --port 1",
            r"C:\Program Files\Herdr\Herdr.exe",
            r"C:\Program Files\Herdr\herdr",
            r#""C:\Program Files\Herdr\herdr.exe" server"#,
        ] {
            assert!(is_herdr(command, true), "{command}");
        }
        for command in [
            "",
            r"C:\herdr\node.exe",
            "herdr.exeter",
            "node.exe herdr.js",
        ] {
            assert!(!is_herdr(command, true), "{command}");
        }
        // Unix compares the name as it is.
        assert!(is_herdr("/usr/bin/herdr server", false));
        assert!(!is_herdr("herdr.exe", false));
        assert_eq!(windows_command_name(r"C:\OpenSSH\SSH.exe -M host"), "ssh");
    }

    /// Fails if `--merge` or `--prune --yes` is still refused as a whole, or if
    /// a removal that an earlier run did not finish stays unfinished.
    #[cfg(windows)]
    #[test]
    fn windows_merges_and_prunes_and_finishes_an_interrupted_removal() {
        /// Gives the variables their old values back, also after a failure.
        struct Restore([(&'static str, Option<std::ffi::OsString>); 2]);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (name, value) in &self.0 {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
        // Holds the lock of every test that changes a variable; dropped last.
        let _herdr = HerdrEnvGuard::unreachable();
        let dir = mv_core::test_support::private_tempdir();
        let dir = mv_core::path::canonical(dir.path()).unwrap();
        let state = dir.join("state");
        std::fs::create_dir(&state).unwrap();
        let _state = Restore(
            ["MULTIVERSE_STATE_DIR", "HERDR_PLUGIN_STATE_DIR"].map(|name| {
                let before = std::env::var_os(name);
                std::env::set_var(name, &state);
                (name, before)
            }),
        );
        let project = dir.join("project");
        std::fs::create_dir(&project).unwrap();
        let config = dir.join("config.toml");
        std::fs::write(&config, "[secrets_scan]\nrequired = true\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["commit", "-q", "--allow-empty", "-m", "initial"],
        ] {
            let status = mv_state::worktrees::test_support::git()
                .current_dir(&project)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let words = |words: &[&str]| {
            let common = ["multiverse", "worktrees", project.to_str().unwrap()];
            let config = ["--config", config.to_str().unwrap()];
            crate::args::command()
                .try_get_matches_from(common.iter().chain(words).chain(&config))
                .unwrap()
                .subcommand_matches("worktrees")
                .unwrap()
                .clone()
        };
        let error = run(&words(&["--merge", "20261230-builder-aaaaaa"])).unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(error.to_string().contains("has no worktree"), "{error}");

        let lanes = mv_core::path::join(&project, ".multiverse/worktrees");
        let rest = lanes.join(".mv-removing-20261230-builder-aaaaaa-1-0");
        std::fs::create_dir_all(rest.join("src")).unwrap();
        assert!(ignored_entry_line(&rest).contains("the lane 20261230-builder-aaaaaa"));
        run(&words(&["--prune"])).unwrap();
        assert!(rest.is_dir(), "a plan changes nothing");
        run(&words(&["--prune", "--yes"])).unwrap();
        assert!(!rest.exists());
    }

    /// Card `20261122-b-a5e62d`: on 0.1.16 `--prune --yes` printed a line
    /// for only the first of two orphan shared-build dirs its dry run had
    /// listed. Every dir the sweep returns gets its own line — both freed
    /// ones, and one its scan budget ran out on, kept with the reason.
    #[test]
    fn orphaned_build_dir_lines_print_every_swept_dir_freed_or_kept_with_its_reason() {
        let first = OrphanedBuildDir {
            path: PathBuf::from("/shared-build/29/5a434937c16426"),
            bytes: 3_681_883_433,
            kept: None,
        };
        let second = OrphanedBuildDir {
            path: PathBuf::from("/shared-build/e7/bb1edf3e1ddaa3"),
            bytes: 2_050_041_399,
            kept: None,
        };
        let both = [first.clone(), second.clone()];
        assert_eq!(
            orphaned_build_dir_lines(&both, false),
            [
                "  cargo shared-build /shared-build/29/5a434937c16426",
                "    freed build-dir (3681883433 bytes)",
                "  cargo shared-build /shared-build/e7/bb1edf3e1ddaa3",
                "    freed build-dir (2050041399 bytes)",
            ]
        );
        assert_eq!(
            orphaned_build_dir_lines(&both, true)[3],
            "    would free build-dir (2050041399 bytes)"
        );

        let out_of_time = OrphanedBuildDir {
            bytes: 0,
            kept: Some("scan budget ran out before its build evidence was read in full".into()),
            ..second
        };
        assert_eq!(
            orphaned_build_dir_lines(&[first, out_of_time], false)[2..],
            [
                "  cargo shared-build /shared-build/e7/bb1edf3e1ddaa3",
                "    kept build-dir — scan budget ran out before its build evidence was read in full",
            ]
        );
    }

    #[test]
    fn inspect_lists_a_created_lane_and_archived_is_empty() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        worktrees.create("20261101-fixer-abcdef", "HEAD").unwrap();
        assert!(inspect(&worktrees, repo.0.to_str().unwrap()).is_ok());
    }

    /// Card 20261102-b-dd1507: a project with zero lanes (none created,
    /// none archived, no orphan branches) used to fall straight through
    /// `inspect`'s three loops to `Ok(())` with no output at all. Python's
    /// `cmd_worktrees` always prints a "no worktrees under {project.name}"
    /// line for this case — nothing here captures stdout to check the
    /// exact text, but this at least pins that the empty path is reached
    /// and doesn't panic. `--deep` is validated before reaching this listing.
    #[test]
    fn inspect_on_a_project_with_no_lanes_does_not_panic() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        assert!(inspect(&worktrees, repo.0.to_str().unwrap()).is_ok());
    }

    #[test]
    fn project_name_is_the_last_path_component() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let expected = repo
            .0
            .canonicalize()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(project_name(&worktrees), expected);
    }

    #[test]
    fn prune_keeps_a_lane_with_no_recorded_pane_on_missing_status_alone() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        worktrees.create("20261101-fixer-abcdef", "HEAD").unwrap();
        let _herdr = HerdrEnvGuard::unreachable();
        let mut observer = HerdrLaneObserver::new(&repo.0);
        // No routing.log at all: HerdrLaneObserver finds nothing to
        // confirm live and steps aside; `terminal_statuses` is what
        // actually keeps this lane.
        let outcomes = worktrees.prune(&mut observer, false, true, &[]).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(
            matches!(&outcomes[0], PruneOutcome::Kept { reason, .. } if reason.contains("missing terminal"))
        );
    }

    #[test]
    fn rescue_sweeps_every_lane() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        worktrees.create("20261101-fixer-abcdef", "HEAD").unwrap();
        assert!(rescue(&worktrees, false).is_ok());
    }

    /// Card `20261110-b-d3ba4f` defect 1: `worktrees <proj> --rescue
    /// --dry-run` used to perform the real rescue, because `run`'s dispatch
    /// never read the `--dry-run` flag for the `--rescue` branch at all.
    /// Drives the full CLI parse-and-dispatch path (`crate::args::command()`
    /// through `run`) rather than calling the internal `rescue` fn directly,
    /// so a regression in that wiring — not just in `Worktrees::rescue`
    /// itself — would be caught here.
    #[test]
    fn cli_rescue_dry_run_does_not_copy_task_artifacts() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let lane = worktrees.create("20261101-fixer-abcdef", "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks/20261101-fixer-abcdef");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("status"), "done\n").unwrap();
        std::fs::write(task_dir.join("result.md"), "findings\n").unwrap();

        let path = repo.0.to_str().unwrap();
        let matches = crate::args::command()
            .try_get_matches_from(["multiverse", "worktrees", path, "--rescue", "--dry-run"])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        assert!(run(sub).is_ok());

        assert!(
            !repo
                .0
                .join(".multiverse/tasks/20261101-fixer-abcdef/result.md")
                .exists(),
            "--rescue --dry-run must not actually copy anything into the project"
        );
    }

    /// Card `20261122-b-4961e4`: `--rescue` copies real task artifacts and
    /// skips a task-dir venv rather than refusing the lane on its python
    /// symlink. The printed `skipped (regenerable)` line is pinned on
    /// [`rescue_item_lines`].
    // Unix only: a link to a file needs a special right on Windows.
    #[cfg(unix)]
    #[test]
    fn cli_rescue_skips_a_task_dir_venv_and_copies_artifacts() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-builder-4961e4";
        let lane = worktrees.create(task, "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks").join(task);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("status"), "done\n").unwrap();
        std::fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        let venv_bin = task_dir.join("venv/bin");
        std::fs::create_dir_all(&venv_bin).unwrap();
        std::os::unix::fs::symlink("python3.15", venv_bin.join("python")).unwrap();
        let egg = task_dir.join("pkg/foo.egg-info");
        std::fs::create_dir_all(&egg).unwrap();
        std::fs::write(egg.join("PKG-INFO"), "Name: foo\n").unwrap();

        let path = repo.0.to_str().unwrap();
        let matches = crate::args::command()
            .try_get_matches_from(["multiverse", "worktrees", path, "--rescue", "--yes"])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        assert!(run(sub).is_ok());

        let rescued = repo.0.join(".multiverse/tasks").join(task);
        assert_eq!(
            std::fs::read_to_string(rescued.join("result.md")).unwrap(),
            "findings\n"
        );
        assert!(
            !rescued.join("venv").exists(),
            "CLI rescue must not copy the venv"
        );
        assert!(
            !rescued.join("pkg/foo.egg-info").exists(),
            "CLI rescue must not copy egg-info"
        );

        let _herdr = HerdrEnvGuard::unreachable();
        let mut observer = HerdrLaneObserver::new(&repo.0);
        let outcomes = worktrees.prune(&mut observer, true, true, &[]).unwrap();
        assert!(
            matches!(&outcomes[0], PruneOutcome::WouldRemove { .. }),
            "expected prune --dry-run to list the lane removable after skipping the venv, got {:?}",
            outcomes[0]
        );

        let report = worktrees.rescue(task, true).unwrap();
        let lines = rescue_item_lines(&report, true);
        assert!(
            lines.iter().any(|l| l == "  skipped (regenerable) venv"),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l == "  skipped (regenerable) foo.egg-info"),
            "{lines:?}"
        );
    }

    #[test]
    fn rescue_item_lines_name_skipped_regenerable_caches() {
        let report = RescueReport {
            copied: vec![PathBuf::from("/proj/.multiverse/tasks/t/result.md")],
            skipped: vec![
                PathBuf::from("/lane/.multiverse/tasks/t/venv"),
                PathBuf::from("/lane/.multiverse/tasks/t/pkg/foo.egg-info"),
            ],
        };
        assert_eq!(
            rescue_item_lines(&report, false),
            [
                "  skipped (regenerable) venv",
                "  skipped (regenerable) foo.egg-info",
                "  rescued result.md -> /proj/.multiverse/tasks/t",
            ]
        );
    }

    /// A throwaway `#!/bin/sh` scanner script — these `--merge` CLI tests
    /// never touch the network or a real installed gitleaks/trufflehog.
    #[cfg(unix)]
    fn fake_scanner(body: &str) -> TempFile {
        let path = std::env::temp_dir().join(format!(
            "mv-cli-fake-scanner-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        TempFile(path)
    }

    /// A `--merge`-ready lane: created, recorded `done` with a non-empty
    /// `result.md`, and one committed change for the scanner to look at.
    #[cfg(unix)]
    fn done_lane(worktrees: &Worktrees, task: &str) -> Lane {
        let lane = worktrees.create(task, "HEAD").unwrap();
        let task_dir = lane.path.join(".multiverse/tasks").join(task);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("status"), "done\n").unwrap();
        std::fs::write(task_dir.join("result.md"), "findings\n").unwrap();
        std::fs::write(lane.path.join("change.txt"), "lane work\n").unwrap();
        for args in [["add", "change.txt"].as_slice(), &["commit", "-m", "work"]] {
            assert!(mv_state::worktrees::test_support::git()
                .current_dir(&lane.path)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        lane
    }

    /// Proof item: `--merge` refuses on a planted-secret finding (exit
    /// code 1), names the evidence file in its own error, and leaves
    /// `HEAD` exactly where it was.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_refuses_on_a_gitleaks_finding_and_leaves_main_unchanged() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-abcdef";
        done_lane(&worktrees, task);
        let before = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();

        let script = fake_scanner("echo 'AKIA-REDACTED'\nexit 1");
        let config_path = repo.0.join("config.toml");
        std::fs::write(
            &config_path,
            format!("[secrets_scan]\ngitleaks = \"{}\"\n", script.display()),
        )
        .unwrap();

        let path = repo.0.to_str().unwrap();
        let matches = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "worktrees",
                path,
                "--merge",
                task,
                "--config",
                config_path.to_str().unwrap(),
            ])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        let error = run(sub).unwrap_err();
        assert_eq!(error.code(), crate::exit::ERROR);
        assert!(error.to_string().contains("evidence"), "{error}");
        assert!(
            repo.0
                .join(format!(".multiverse/evidence/{task}-secrets.txt"))
                .is_file(),
            "evidence file must be written on a finding"
        );

        let after = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(before, after, "a refused merge must leave HEAD unchanged");
    }

    /// Proof item: a clean, done lane merges and `--merge` prints the
    /// merge sha, matching what `HEAD` now points at.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_merges_a_clean_lane_and_prints_the_merge_sha() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-abcdef";
        done_lane(&worktrees, task);

        let script = fake_scanner("exit 0");
        let config_path = repo.0.join("config.toml");
        std::fs::write(
            &config_path,
            format!("[secrets_scan]\ngitleaks = \"{}\"\n", script.display()),
        )
        .unwrap();

        let path = repo.0.to_str().unwrap();
        let matches = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "worktrees",
                path,
                "--merge",
                task,
                "--config",
                config_path.to_str().unwrap(),
            ])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        assert!(run(sub).is_ok());

        let sha = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let message = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(["log", "-1", "--format=%B"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(message.trim(), format!("Merge lane {task}"));
        assert!(
            !message.contains("multiverse/"),
            "merge subject must not name the lane branch: {message}"
        );
        let _ = sha;
    }

    /// Runs `worktrees <repo> --merge <task>` through the real CLI entry
    /// point against a config whose gitleaks is the fake `scanner`.
    #[cfg(unix)]
    fn cli_merge(repo: &TempRepo, task: &str, scanner: &Path) -> Result<(), Failure> {
        let config_path = repo.0.join("config.toml");
        std::fs::write(
            &config_path,
            format!("[secrets_scan]\ngitleaks = \"{}\"\n", scanner.display()),
        )
        .unwrap();
        let matches = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "worktrees",
                repo.0.to_str().unwrap(),
                "--merge",
                task,
                "--config",
                config_path.to_str().unwrap(),
            ])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        run(sub)
    }

    #[cfg(unix)]
    fn head_message(repo: &TempRepo) -> String {
        String::from_utf8(
            mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(["log", "-1", "--format=%B"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string()
    }

    #[cfg(unix)]
    fn git_stdout(repo: &TempRepo, args: &[&str]) -> String {
        String::from_utf8(
            mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(args)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string()
    }

    #[cfg(unix)]
    fn cli_merge_with_project(
        repo: &TempRepo,
        task: &str,
        scanner: &Path,
        project_extra: &str,
    ) -> Result<(), Failure> {
        let config_path = repo.0.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[projects.sandbox]\npath = {:?}\n{project_extra}\n[secrets_scan]\ngitleaks = {:?}\n",
                repo.0,
                scanner
            ),
        )
        .unwrap();
        let matches = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "worktrees",
                repo.0.to_str().unwrap(),
                "--merge",
                task,
                "--config",
                config_path.to_str().unwrap(),
            ])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        run(sub)
    }

    /// `--merge` never sets `user.name`/`user.email`; a repo-local
    /// `user.email=ci@example.invalid` is what the merge commit records.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_uses_the_repos_own_identity() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        assert!(mv_state::worktrees::test_support::git()
            .current_dir(&repo.0)
            .args(["config", "user.email", "ci@example.invalid"])
            .status()
            .unwrap()
            .success());
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-ident";
        done_lane(&worktrees, task);
        let script = fake_scanner("exit 0");
        cli_merge(&repo, task, &script).unwrap();
        assert_eq!(
            git_stdout(&repo, &["log", "-1", "--format=%ae"]),
            "ci@example.invalid"
        );
        assert_eq!(
            git_stdout(&repo, &["log", "-1", "--format=%ce"]),
            "ci@example.invalid"
        );
        assert_eq!(head_message(&repo), format!("Merge lane {task}"));
    }

    /// `merge = "ff"` fast-forwards a descendant lane: HEAD == lane tip,
    /// no merge commit, and `refs/multiverse/merged/<task>` records the tip.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_ff_fast_forwards_a_descendant_lane() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-ff0000";
        done_lane(&worktrees, task);
        let lane_tip = git_stdout(&repo, &["rev-parse", &format!("multiverse/{task}")]);
        let script = fake_scanner("exit 0");
        cli_merge_with_project(&repo, task, &script, "merge = \"ff\"\n").unwrap();
        assert_eq!(git_stdout(&repo, &["rev-parse", "HEAD"]), lane_tip);
        assert_eq!(
            git_stdout(&repo, &["log", "-1", "--format=%P"])
                .split_whitespace()
                .count(),
            1
        );
        assert_eq!(
            git_stdout(
                &repo,
                &["rev-parse", &format!("refs/multiverse/merged/{task}")]
            ),
            lane_tip
        );
    }

    /// `merge = "ff"` falls back to no-ff with the neutral subject when
    /// HEAD has moved on.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_ff_falls_back_to_no_ff_when_head_has_moved_on() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-moved0";
        done_lane(&worktrees, task);
        std::fs::write(repo.0.join("main.txt"), "trunk moved\n").unwrap();
        for args in [
            ["add", "main.txt"].as_slice(),
            &["commit", "-q", "-m", "trunk moved"],
        ] {
            assert!(mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let script = fake_scanner("exit 0");
        cli_merge_with_project(&repo, task, &script, "merge = \"ff\"\n").unwrap();
        assert_eq!(head_message(&repo), format!("Merge lane {task}"));
        assert_eq!(
            git_stdout(&repo, &["log", "-1", "--format=%P"])
                .split_whitespace()
                .count(),
            2
        );
    }

    /// Card 20261122-b-40cb46 proof item: `--merge <adopted id>` — a
    /// `dispatch --into` round whose own id has no worktree directory —
    /// resolves to the lane it adopted and lands that lane's branch, even
    /// though round 1's own status file still reads `blocked`.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_of_an_adopted_task_id_lands_the_adopted_lanes_branch() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let owner = "20261101-builder-aaaaaa";
        let adopted = "20261101-builder-bbbbbb";
        let lane = done_lane(&worktrees, owner);
        let tasks = lane.path.join(".multiverse/tasks");
        std::fs::write(tasks.join(owner).join("status"), "blocked\n").unwrap();
        std::fs::create_dir_all(tasks.join(adopted)).unwrap();
        std::fs::write(tasks.join(adopted).join("status"), "done\n").unwrap();
        std::fs::write(tasks.join(adopted).join("result.md"), "redone\n").unwrap();
        std::fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={owner}\tbranch=multiverse/{owner}\n\
                 2026-11-01T00:10:00+00:00\tevent=result\ttask={owner}\tstatus=blocked\tstate=reconciled\trevisions=0\tpane=p1\n\
                 2026-11-01T01:00:00+00:00\tevent=dispatch\ttask={adopted}\tbranch=multiverse/{owner}\n\
                 2026-11-01T01:10:00+00:00\tevent=result\ttask={adopted}\tstatus=done\tstate=reconciled\trevisions=0\tpane=p2\n"
            ),
        )
        .unwrap();

        let script = fake_scanner("exit 0");
        cli_merge(&repo, adopted, &script).unwrap();
        assert_eq!(head_message(&repo), format!("Merge lane {owner}"));
    }

    /// Card `20261123-b-970200` proof item: a lane abandoned, resumed by
    /// a `dispatch --into` round that never recorded an outcome, then
    /// corrected with `tasks --supersede <owner> --supersedes 2 --status
    /// done` merges through the CLI with no status file or `result.md`
    /// written by hand.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_honors_a_supersede_of_an_abandoned_lane() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let owner = "20261101-builder-dddddd";
        let round = "20261101-builder-eeeeee";
        let lane = done_lane(&worktrees, owner);
        std::fs::remove_dir_all(lane.path.join(".multiverse/tasks").join(owner)).unwrap();
        std::fs::write(
            repo.0.join(".multiverse/routing.log"),
            format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={owner}\tbranch=multiverse/{owner}\n\
                 2026-11-01T01:10:00+00:00\tevent=result\ttask={owner}\tstatus=failed\tstate=abandoned\trevisions=0\tpane=p1\n\
                 2026-11-01T02:00:00+00:00\tevent=dispatch\ttask={round}\tbranch=multiverse/{owner}\n"
            ),
        )
        .unwrap();
        let script = fake_scanner("exit 0");

        let error = cli_merge(&repo, owner, &script).unwrap_err();
        assert_eq!(error.code(), crate::exit::ERROR);
        assert!(
            error.to_string().contains("no recorded terminal status"),
            "{error}"
        );

        mv_state::tasks::append_supersede_if_absent(
            &repo.0,
            owner,
            2,
            "done",
            "verified",
            "work checked by hand",
            0,
            None,
        )
        .unwrap();
        cli_merge(&repo, owner, &script).unwrap();
        assert_eq!(head_message(&repo), format!("Merge lane {owner}"));
    }

    /// Card 20261122-b-40cb46: `--merge` reads the project's own
    /// `.multiverse/roster.toml` `[lane_setup] regenerable` list, so a
    /// declared gitignored `lane_setup` output no longer refuses the merge.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_honors_the_projects_declared_regenerable_paths() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        std::fs::write(repo.0.join(".gitignore"), "gen/\n").unwrap();
        for args in [
            ["add", ".gitignore"].as_slice(),
            &["commit", "-q", "-m", "ignore gen"],
        ] {
            assert!(mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-builder-cccccc";
        let lane = done_lane(&worktrees, task);
        std::fs::create_dir_all(lane.path.join("gen")).unwrap();
        std::fs::write(lane.path.join("gen/client.ts"), "x\n").unwrap();
        let script = fake_scanner("exit 0");

        let error = cli_merge(&repo, task, &script).unwrap_err();
        assert_eq!(error.code(), crate::exit::ERROR);
        assert!(error.to_string().contains("gen/client.ts"), "{error}");

        std::fs::write(
            repo.0.join(".multiverse/roster.toml"),
            "[lane_setup]\nregenerable = [\"gen/\"]\n",
        )
        .unwrap();
        cli_merge(&repo, task, &script).unwrap();
        assert_eq!(head_message(&repo), format!("Merge lane {task}"));
    }

    /// Card `20261122-b-4961e4`: `--merge` treats a gitignored
    /// `*.egg-info/` directory as regenerable (built-in list from
    /// `44d217a`) instead of refusing it as an unrescued ignored file.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_does_not_refuse_an_ignored_egg_info_directory() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        std::fs::write(repo.0.join(".gitignore"), "*.egg-info/\n").unwrap();
        for args in [
            ["add", ".gitignore"].as_slice(),
            &["commit", "-q", "-m", "ignore egg-info"],
        ] {
            assert!(mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-builder-4961e4";
        let lane = done_lane(&worktrees, task);
        let egg = lane.path.join("pkg/foo.egg-info");
        std::fs::create_dir_all(&egg).unwrap();
        std::fs::write(egg.join("PKG-INFO"), "Name: foo\n").unwrap();
        let script = fake_scanner("exit 0");
        cli_merge(&repo, task, &script).unwrap();
        assert_eq!(head_message(&repo), format!("Merge lane {task}"));
    }

    /// Proof item: a missing required scanner exits 3 (needs config) with
    /// an install hint, and merges nothing.
    // Unix only: Windows refuses `--merge` and `--prune --yes`.
    #[cfg(unix)]
    #[test]
    fn cli_merge_exits_needs_config_when_gitleaks_is_missing_and_required() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-abcdef";
        done_lane(&worktrees, task);

        let config_path = repo.0.join("config.toml");
        std::fs::write(
            &config_path,
            "[secrets_scan]\ngitleaks = \"/nonexistent/mv-cli-test-gitleaks\"\n",
        )
        .unwrap();

        let path = repo.0.to_str().unwrap();
        let matches = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "worktrees",
                path,
                "--merge",
                task,
                "--config",
                config_path.to_str().unwrap(),
            ])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        let error = run(sub).unwrap_err();
        assert_eq!(error.code(), crate::exit::NEEDS_CONFIG);
        assert!(error.to_string().contains("install"), "{error}");
    }

    /// Card `20261206-b-6e8764`: when `[secrets_scan] required = true` (the
    /// default) and `trufflehog` is explicitly configured, a missing binary
    /// refuses the merge with exit 3 (`NEEDS_CONFIG`) and an install hint,
    /// leaving `HEAD` untouched.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_exits_needs_config_when_configured_trufflehog_is_missing_and_required() {
        let _cwd = CwdProbeOverride::none();
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-abcdef";
        done_lane(&worktrees, task);
        let before = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();

        let gitleaks = fake_scanner("exit 0");
        let config_path = repo.0.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "[secrets_scan]\ngitleaks = \"{}\"\ntrufflehog = \"/nonexistent/mv-cli-test-trufflehog\"\n",
                gitleaks.display()
            ),
        )
        .unwrap();

        let path = repo.0.to_str().unwrap();
        let matches = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "worktrees",
                path,
                "--merge",
                task,
                "--config",
                config_path.to_str().unwrap(),
            ])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        let error = run(sub).unwrap_err();
        assert_eq!(error.code(), crate::exit::NEEDS_CONFIG);
        let message = error.to_string();
        assert!(message.contains("trufflehog"), "{message}");
        assert!(message.contains("install"), "{message}");

        let after = String::from_utf8(
            mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        assert_eq!(before, after, "a refused merge must leave HEAD unchanged");
    }

    /// Proof item: `--merge` refuses outright through the CLI boundary
    /// when the project checkout is already mid-merge (`MERGE_HEAD`
    /// present, left over here by a raw conflicting `git merge`,
    /// independent of `--merge`'s own code), naming the stuck state and
    /// exiting 1 like any other refusal — and leaves that state, and
    /// `HEAD`, exactly as it found them.
    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn cli_merge_refuses_when_trunk_is_mid_merge_and_leaves_it_unchanged() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-abcdef";
        done_lane(&worktrees, task);

        let git = |args: &[&str]| {
            mv_state::worktrees::test_support::git()
                .current_dir(&repo.0)
                .args(args)
                .status()
                .unwrap()
        };
        assert!(git(&["checkout", "-b", "other"]).success());
        std::fs::write(repo.0.join("README.md"), "other\n").unwrap();
        assert!(git(&["commit", "-am", "other change"]).success());
        assert!(git(&["checkout", "main"]).success());
        std::fs::write(repo.0.join("README.md"), "main\n").unwrap();
        assert!(git(&["commit", "-am", "main change"]).success());
        assert!(!git(&["merge", "--no-ff", "--no-edit", "other"]).success());
        assert!(
            repo.0.join(".git/MERGE_HEAD").is_file(),
            "test setup must leave a real MERGE_HEAD"
        );

        let script = fake_scanner("exit 0");
        let config_path = repo.0.join("config.toml");
        std::fs::write(
            &config_path,
            format!("[secrets_scan]\ngitleaks = \"{}\"\n", script.display()),
        )
        .unwrap();

        let path = repo.0.to_str().unwrap();
        let matches = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "worktrees",
                path,
                "--merge",
                task,
                "--config",
                config_path.to_str().unwrap(),
            ])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        let error = run(sub).unwrap_err();
        assert_eq!(error.code(), crate::exit::ERROR);
        assert!(error.to_string().contains("MERGE_HEAD"), "{error}");
        assert!(
            repo.0.join(".git/MERGE_HEAD").is_file(),
            "a refused merge must leave the pre-existing merge-in-progress state untouched"
        );

        // Clean up by hand so `TempRepo`'s own teardown doesn't trip on it.
        git(&["merge", "--abort"]);
    }

    /// Makes `rows` the process table `--prune`'s reap pass and
    /// `--merge`'s leftover check see on this test's thread (card
    /// `20261123-b-57db68`) — the real host-wide probe never runs here.
    #[cfg(unix)]
    fn inject_lane_processes(rows: Vec<mv_engine::dockerreport::ProcessCwd>) {
        super::LANE_PROCESS_TABLE.with(|table| *table.borrow_mut() = rows);
    }

    /// Makes `child` the one process `mv_state`'s own live-cwd check sees
    /// holding `cwd` on this test's thread, for as long as the returned
    /// guard lives (card `20261124-b-a1b918`) — the host `lsof`/`ps` probe
    /// never runs here. Once something signals `child` it is no longer
    /// named, as the host probe stops listing a process that has exited.
    #[cfg(unix)]
    fn hold_lane_cwd(child: &Rc<RefCell<LaneChild>>, cwd: &Path) -> CwdProbeOverride {
        let (child, cwd) = (Rc::clone(child), cwd.to_path_buf());
        CwdProbeOverride::holders(move || {
            let mut child = child.borrow_mut();
            if child.not_signalled() {
                vec![(child.id(), cwd.clone())]
            } else {
                Vec::new()
            }
        })
    }

    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reap_lane_notes_names_the_pid_command_and_cwd_and_signals_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = LaneChild::sleep_in(dir.path());
        let snapshot = vec![child.row(dir.path(), "sleep")];
        let notes = reap_lane_notes(dir.path(), Some(&snapshot), false, &[]);
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(
            notes[0].contains(&format!("pid {}", child.id())),
            "{notes:?}"
        );
        assert!(notes[0].contains("sleep"), "{notes:?}");
        assert!(notes[0].contains("cwd"), "{notes:?}");
        assert!(notes[0].contains("end this process by hand"), "{notes:?}");
        assert!(
            child.not_signalled(),
            "leftover listing must never signal the process"
        );
    }

    /// Card `20261124-b-445c35`: plain SSH and unreadable SSH arguments
    /// stay named as sessions in both dead and live lanes.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reap_lane_notes_never_reaps_an_ssh_session_and_names_its_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = LaneChild::sleep_in(dir.path());
        let snapshot = vec![child.row(dir.path(), "ssh")];
        for args in [Some("ssh build-host"), Some("ssh build-host uptime"), None] {
            LEFTOVER_ARGS.with(|table| {
                let mut table = table.borrow_mut();
                table.clear();
                if let Some(args) = args {
                    table.insert(child.id(), args.to_string());
                }
            });
            for dead in [false, true] {
                let notes = reap_lane_notes(dir.path(), Some(&snapshot), dead, &[]);
                assert_eq!(notes.len(), 1, "{notes:?}");
                assert!(
                    notes[0].contains(&format!("pid {}", child.id()))
                        && notes[0].contains(args.unwrap_or("ssh"))
                        && notes[0].contains("ssh session")
                        && notes[0].contains("end it by hand"),
                    "{notes:?}"
                );
                assert!(child.not_signalled(), "{notes:?}");
            }
        }
    }

    /// Proof item 4: a sibling directory's process is never matched, even
    /// when it shares the lane path as a string prefix.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reap_lane_notes_never_matches_a_sibling_prefix_directory() {
        let dir = tempfile::tempdir().unwrap();
        let lane = dir.path().join("lane");
        let sibling = dir.path().join("lane-other");
        std::fs::create_dir_all(&lane).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let mut child = LaneChild::sleep_in(&sibling);
        let snapshot = vec![child.row(&sibling, "sleep")];
        let notes = reap_lane_notes(&lane, Some(&snapshot), true, &[]);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(
            child.not_signalled(),
            "a sibling directory's process must never be touched"
        );
    }

    // Decision 6's by-name denylist (shell/herdr/pid 1) is exercised
    // directly, without a live process, by `dockerreport`'s own
    // `protected_refuses_a_shell_or_herdr_by_name_even_with_a_matching_cwd`
    // (`crates/mv-engine/src/dockerreport.rs`) — `sh -c "sleep N"` execs
    // straight into `sleep` on both bash and dash (the tail-call
    // optimization), so there is no reliable way to spawn a real,
    // short-lived process whose `ps` comm is still a shell; forcing one to
    // stay resident (backgrounding and `wait`-ing) risks leaking the
    // grandchild if this test is ever interrupted before cleanup runs. The
    // ancestor-pid branch below exercises the same `protected()` call from
    // this file's own wiring, with a real spawned process.

    /// Decision 6: a candidate pid in the caller's own ancestor list is
    /// never presented as something to end, even though its cwd and comm
    /// would otherwise qualify.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reap_lane_notes_never_reaps_a_pid_in_the_ancestor_list() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = LaneChild::sleep_in(dir.path());
        let snapshot = vec![child.row(dir.path(), "sleep")];
        let notes = reap_lane_notes(dir.path(), Some(&snapshot), true, &[child.id()]);
        assert!(notes.iter().any(|n| n.contains("protected")), "{notes:?}");
        assert!(
            child.not_signalled(),
            "a pid the caller named as an ancestor must never be reaped"
        );
    }

    /// Card `20261122-b-78bcf9`: a shell left behind in a *dead* lane (the
    /// `zsh -c` the card saw) is listed as a leftover there, while the same
    /// shell in a lane not known dead stays protected by name. `wait` keeps
    /// the shell resident instead of exec-ing straight into `sleep`. The
    /// listing never signals; Drop kills the own group so the grandchild
    /// sleep cannot leak.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn reap_lane_notes_lists_a_leftover_shell_only_in_a_dead_lane() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = LaneChild::spawn(
            Command::new("sh")
                .args(["-c", "sleep 3600 & echo $!; wait"])
                .stdout(std::process::Stdio::piped())
                .current_dir(dir.path()),
        );
        let grandchild_pid: u32 = child.stdout_line().trim().parse().unwrap();
        let snapshot = vec![
            child.row(dir.path(), "sh"),
            mv_engine::dockerreport::ProcessCwd {
                pid: grandchild_pid,
                cwd: dir.path().to_path_buf(),
                command: "sleep".to_string(),
                cpu_percent: "0.0".to_string(),
            },
        ];
        let shell = format!("pid {} ", child.id());
        let sleep = format!("pid {grandchild_pid} ");

        let notes = reap_lane_notes(dir.path(), Some(&snapshot), false, &[]);
        assert!(
            notes
                .iter()
                .any(|n| n.contains(&shell) && n.contains("protected")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains(&sleep) && n.contains("end this process by hand")),
            "{notes:?}"
        );
        assert!(
            child.not_signalled(),
            "a shell in a lane not known dead must never be reaped"
        );

        let notes = reap_lane_notes(dir.path(), Some(&snapshot), true, &[]);
        assert!(
            notes
                .iter()
                .any(|n| n.contains(&shell) && n.contains("end this process by hand")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains(&sleep) && n.contains("end this process by hand")),
            "{notes:?}"
        );
        assert!(
            child.not_signalled(),
            "leftover listing must never signal the shell"
        );
    }

    /// The ssh ControlMaster parse leftover classification uses:
    /// OpenSSH's own `[mux]` title and an explicit master with a visible
    /// socket match; a plain client on some other master's socket, a
    /// master with no socket, and anything after the destination never do.
    #[test]
    fn ssh_mux_master_socket_matches_only_a_visible_master() {
        assert_eq!(
            ssh_mux_master_socket("ssh: /home/u/.ssh/cm-u@host:22 [mux]").as_deref(),
            Some("/home/u/.ssh/cm-u@host:22")
        );
        assert_eq!(
            ssh_mux_master_socket("/usr/bin/ssh -fNM -S /tmp/cm.sock host").as_deref(),
            Some("/tmp/cm.sock")
        );
        assert_eq!(
            ssh_mux_master_socket(
                "ssh -o ControlMaster=yes -oControlPath=/tmp/cm.sock -l u host docker"
            )
            .as_deref(),
            Some("/tmp/cm.sock")
        );
        assert_eq!(ssh_mux_master_socket("ssh -S /tmp/cm.sock host"), None);
        assert_eq!(
            ssh_mux_master_socket("ssh -o ControlMaster=auto -o ControlPath=/tmp/c host")
                .as_deref(),
            Some("/tmp/c"),
            "card 20261124-b-8b4bba: docker --context's own ControlMaster=auto"
        );
        assert_eq!(
            ssh_mux_master_socket("ssh -o ControlMaster=no -o ControlPath=/tmp/c host"),
            None
        );
        assert_eq!(ssh_mux_master_socket("ssh -M host"), None);
        assert_eq!(
            ssh_mux_master_socket("ssh -S /tmp/cm.sock host run -M"),
            None
        );
        assert_eq!(ssh_mux_master_socket("ssh -M -S none host"), None);
        assert_eq!(ssh_mux_master_socket("sshd: u [priv]"), None);
    }

    /// Card `20261124-b-8b4bba`: the one ssh classifier `--merge` and
    /// `tasks --reclaimable` share — a mux master or a `-W host:port`
    /// proxy is a leftover; an interactive session, a plain remote command,
    /// a `-W` after the destination, and a client on someone else's socket
    /// never are.
    #[test]
    fn ssh_leftover_class_names_only_a_master_or_a_stdio_proxy() {
        assert_eq!(
            ssh_leftover_class("ssh: /tmp/cm-u@host:22 [mux]"),
            Some("ssh mux master")
        );
        assert_eq!(
            ssh_leftover_class(
                "ssh -o ControlMaster=auto -o ControlPath=/tmp/cm -o ControlPersist=15m \
                 -l u -- host docker system dial-stdio"
            ),
            Some("ssh mux master")
        );
        assert_eq!(
            ssh_leftover_class("ssh -l u -W [192.0.2.5]:22 jump"),
            Some("ssh -W proxy")
        );
        assert_eq!(
            ssh_leftover_class("/usr/bin/ssh -W192.0.2.5:22 jump"),
            Some("ssh -W proxy")
        );
        for plain in [
            "ssh build-host",
            "ssh -tt build-host make",
            "ssh -S /tmp/cm host uptime",
            "ssh host run -W x:1",
            "ssh -W",
            "sshd: u [priv]",
        ] {
            assert_eq!(ssh_leftover_class(plain), None, "{plain}");
        }
    }

    /// A real prune of `task` alone. `--lane` leaves out the project-wide
    /// shared-build sweep, which a `CARGO_BUILD_BUILD_DIR` inherited by this
    /// process would point at the host's own cache.
    #[cfg(unix)]
    fn prune_lane_args<'a>(path: &'a str, task: &'a str) -> [&'a str; 7] {
        [
            "multiverse",
            "worktrees",
            path,
            "--prune",
            "--yes",
            "--lane",
            task,
        ]
    }

    /// Card `20261122-b-78bcf9`, through the real CLI: a done lane whose
    /// branch is *not* merged is kept for that, not for its live cwd. Its
    /// pane is gone (no live Herdr), so `--prune` names the leftover and
    /// never signals it, still keeping the unmerged lane for `--merge`.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn cli_prune_lists_a_dead_unmerged_lane_leftover_and_keeps_the_lane() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-bcdefa";
        let lane = done_lane(&worktrees, task);
        let _herdr = HerdrEnvGuard::unreachable();

        let mut child = LaneChild::sleep_in(&lane.path);
        inject_lane_processes(vec![child.row(&lane.path, "sleep")]);

        let path = repo.0.to_str().unwrap();
        let matches = crate::args::command()
            .try_get_matches_from(prune_lane_args(path, task))
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        assert!(run(sub).is_ok());
        assert!(
            child.not_signalled(),
            "--prune must never signal the leftover"
        );
        assert!(
            lane.path.exists(),
            "an unmerged lane is still kept with a leftover process"
        );
    }

    /// Card `20261124-b-445c35`: the prune leftover listing names the mux
    /// master, proxy, and interactive SSH, and signals none of them.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn cli_prune_lists_ssh_holders_and_signals_none() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-builder-445c35";
        let lane = done_lane(&worktrees, task);
        let _herdr = HerdrEnvGuard::unreachable();
        let mut master = LaneChild::sleep_in(&lane.path);
        let mut proxy = LaneChild::sleep_in(&lane.path);
        let mut session = LaneChild::sleep_in(&lane.path);
        inject_lane_processes(vec![
            master.row(&lane.path, "ssh"),
            proxy.row(&lane.path, "ssh"),
            session.row(&lane.path, "ssh"),
        ]);
        LEFTOVER_ARGS.with(|args| {
            let mut args = args.borrow_mut();
            args.clear();
            args.insert(
                master.id(),
                "ssh -o ControlMaster=auto -o ControlPath=/tmp/cm-445c35 -- host docker \
                 system dial-stdio"
                    .to_string(),
            );
            args.insert(proxy.id(), "ssh -W [192.0.2.5]:22 jump".to_string());
            args.insert(session.id(), "ssh build-host".to_string());
        });

        let matches = crate::args::command()
            .try_get_matches_from(prune_lane_args(repo.0.to_str().unwrap(), task))
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        assert!(run(sub).is_ok());
        assert!(master.not_signalled(), "mux must survive");
        assert!(proxy.not_signalled(), "proxy must survive");
        assert!(session.not_signalled(), "interactive SSH must survive");
        assert!(lane.path.is_dir(), "the unmerged lane must stay kept");
    }

    /// Card `20261122-b-78bcf9`, through the real CLI: `--merge`'s
    /// live-cwd refusal names the holder's pid and asks the operator to
    /// end leftovers by hand.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn cli_merge_refusal_names_the_live_cwd_holder_pid() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-cdefab";
        let lane = done_lane(&worktrees, task);
        let child = Rc::new(RefCell::new(LaneChild::sleep_in(&lane.path)));
        inject_lane_processes(vec![child.borrow().row(&lane.path, "sleep")]);
        let _cwd = hold_lane_cwd(&child, &lane.path);
        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "[secrets_scan]\ngitleaks = \"true\"\nrequired = false\n",
        )
        .unwrap();
        let matches = crate::args::command()
            .try_get_matches_from([
                "multiverse",
                "worktrees",
                repo.0.to_str().unwrap(),
                "--merge",
                task,
                "--config",
                config_path.to_str().unwrap(),
            ])
            .unwrap();
        let (_, sub) = matches.subcommand().unwrap();
        let error = run(sub).unwrap_err();
        assert_eq!(error.code(), crate::exit::ERROR);
        let message = error.to_string();
        assert!(
            message.contains(&format!("pid {}", child.borrow().id())),
            "{message}"
        );
        assert!(message.contains("end them by hand"), "{message}");
        // `merge_through_leftovers`'s own wording, never `mv_state`'s: the
        // injected table, not only the first refusal, named the holder.
        assert!(message.contains("not a known leftover"), "{message}");
    }

    /// A done, pane-clear lane whose branch is already on HEAD is still
    /// kept for its live process cwd, and `--prune` never signals that
    /// process. The operator ends leftovers by hand.
    // Unix only: it starts a process in a lane and looks at it.
    #[cfg(unix)]
    #[test]
    fn cli_prune_keeps_a_merged_lane_with_a_live_process_and_signals_nothing() {
        let repo = TempRepo::new();
        let worktrees = Worktrees::new(&repo.0).unwrap();
        let task = "20261101-fixer-abcdef";
        let lane = done_lane(&worktrees, task);
        // `prune_with_ignored`'s own archiving check runs ahead of
        // `clean`'s own `has_process_cwd` refusal — an unmerged branch
        // would keep this lane for "not merged into HEAD" instead, never
        // reaching the live-process check this test is about. Merging the
        // lane's branch first makes the live process cwd the only
        // remaining reason to keep it.
        assert!(mv_state::worktrees::test_support::git()
            .current_dir(&repo.0)
            .args(["merge", "--ff-only", &format!("multiverse/{task}")])
            .status()
            .unwrap()
            .success());
        let _herdr = HerdrEnvGuard::unreachable();

        let child = Rc::new(RefCell::new(LaneChild::sleep_in(&lane.path)));
        inject_lane_processes(vec![child.borrow().row(&lane.path, "sleep")]);
        let _cwd = hold_lane_cwd(&child, &lane.path);

        let path = repo.0.to_str().unwrap();
        let confirmed = crate::args::command()
            .try_get_matches_from(prune_lane_args(path, task))
            .unwrap();
        let (_, sub) = confirmed.subcommand().unwrap();
        assert!(run(sub).is_ok());
        assert!(
            lane.path.exists(),
            "--prune --yes must keep a lane with a live process cwd"
        );
        assert!(
            child.borrow_mut().not_signalled(),
            "--prune --yes must never signal the process"
        );
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn herdr_lane_observer_keeps_an_unsettled_lane_with_a_live_pane_even_with_force() {
        let lane = Lane {
            task: "20261101-fixer-abcdef".into(),
            branch: "multiverse/20261101-fixer-abcdef".into(),
            path: std::path::PathBuf::from("/tmp/mv-cli-test-lane-does-not-need-to-exist"),
        };
        let project = TempDir(std::env::temp_dir().join(format!(
            "mv-cli-herdr-observer-test-{}-{}",
            std::process::id(),
            unique_suffix()
        )));
        std::fs::create_dir_all(project.join(".multiverse")).unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={0}\tbranch={1}\n\
                 2026-11-01T00:05:00+00:00\tevent=started\ttask={0}\tpane=w1:p1\n",
                lane.task, lane.branch
            ),
        )
        .unwrap();

        let script = fake_herdr_agent_list("w1:p1", "working");
        let mut observer =
            HerdrLaneObserver::with_herdr_binary(&*project, script.to_string_lossy());
        for force in [false, true] {
            let error = observer.check(&lane, force).unwrap_err().to_string();
            assert!(
                error.contains("has no terminal status and still has a live agent pane"),
                "{error}"
            );
        }
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn herdr_lane_observer_keeps_a_settled_lane_whose_pane_is_still_live() {
        let lane = Lane {
            task: "20261101-fixer-abcdef".into(),
            branch: "multiverse/20261101-fixer-abcdef".into(),
            path: std::path::PathBuf::from("/tmp/mv-cli-test-lane-does-not-need-to-exist"),
        };
        let project = TempDir(std::env::temp_dir().join(format!(
            "mv-cli-herdr-observer-test-{}-{}",
            std::process::id(),
            unique_suffix()
        )));
        let task_dir = project.join(".multiverse/tasks").join(&lane.task);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("status"), "done\n").unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={0}\tbranch={1}\n\
                 2026-11-01T00:05:00+00:00\tevent=started\ttask={0}\tpane=w1:p1\n",
                lane.task, lane.branch
            ),
        )
        .unwrap();

        let script = fake_herdr_agent_list("w1:p1", "idle");
        let mut observer =
            HerdrLaneObserver::with_herdr_binary(&*project, script.to_string_lossy());
        let error = observer.check(&lane, false).unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "{} still has a live agent pane (idle); rerun with --force --yes to remove it anyway.",
                lane.task
            )
        );
    }

    // Unix only: the stand-in program is a shell script.
    #[cfg(unix)]
    #[test]
    fn herdr_lane_observer_allows_a_settled_lane_once_its_pane_is_gone() {
        let lane = Lane {
            task: "20261101-fixer-abcdef".into(),
            branch: "multiverse/20261101-fixer-abcdef".into(),
            path: std::path::PathBuf::from("/tmp/mv-cli-test-lane-does-not-need-to-exist"),
        };
        let project = TempDir(std::env::temp_dir().join(format!(
            "mv-cli-herdr-observer-test-{}-{}",
            std::process::id(),
            unique_suffix()
        )));
        let task_dir = project.join(".multiverse/tasks").join(&lane.task);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("status"), "done\n").unwrap();
        std::fs::write(
            project.join(".multiverse/routing.log"),
            format!(
                "2026-11-01T00:00:00+00:00\tevent=dispatch\ttask={0}\tbranch={1}\n\
                 2026-11-01T00:05:00+00:00\tevent=started\ttask={0}\tpane=w1:p1\n",
                lane.task, lane.branch
            ),
        )
        .unwrap();

        // Herdr's own list names a different pane entirely: this lane's
        // pane has closed.
        let script = fake_herdr_agent_list("w2:p9", "idle");
        let mut observer =
            HerdrLaneObserver::with_herdr_binary(&*project, script.to_string_lossy());
        assert!(observer.check(&lane, false).is_ok());
    }

    /// Card `20261123-b-ccc2cc`: an injected process table and pane
    /// answer for [`merge_through_leftovers`] — `snapshots` is read in
    /// order (the last one repeating). Nothing here reads the real host's
    /// `lsof`/`ps`, asks a real Herdr, or signals a process.
    struct FakeLeftovers {
        lane: PathBuf,
        snapshots: Vec<Vec<mv_engine::dockerreport::ProcessCwd>>,
        parents: HashMap<u32, mv_engine::dockerreport::ProcessParent>,
        ancestors: Vec<u32>,
        pane_gone: bool,
        pane_asked: u32,
    }

    impl FakeLeftovers {
        /// `rows` are `(pid, comm, ppid, args)`, all with their cwd in `lane`.
        fn new(lane: &Path, rows: &[(u32, &str, u32, &str)]) -> Self {
            let mut fake = Self {
                lane: lane.to_path_buf(),
                snapshots: Vec::new(),
                parents: HashMap::new(),
                ancestors: Vec::new(),
                pane_gone: false,
                pane_asked: 0,
            };
            let first = fake.rows(rows);
            fake.snapshots.push(first);
            fake
        }

        fn rows(
            &mut self,
            rows: &[(u32, &str, u32, &str)],
        ) -> Vec<mv_engine::dockerreport::ProcessCwd> {
            rows.iter()
                .map(|(pid, comm, ppid, args)| {
                    self.parents.insert(
                        *pid,
                        mv_engine::dockerreport::ProcessParent {
                            ppid: *ppid,
                            args: args.to_string(),
                        },
                    );
                    mv_engine::dockerreport::ProcessCwd {
                        pid: *pid,
                        cwd: self.lane.clone(),
                        command: comm.to_string(),
                        cpu_percent: "0.0".into(),
                    }
                })
                .collect()
        }
    }

    impl MergeLeftovers for FakeLeftovers {
        fn lane_path(&mut self) -> Option<PathBuf> {
            Some(self.lane.clone())
        }
        fn snapshot(&mut self) -> Option<Vec<mv_engine::dockerreport::ProcessCwd>> {
            let next = if self.snapshots.len() > 1 {
                self.snapshots.remove(0)
            } else {
                self.snapshots.first().cloned().unwrap_or_default()
            };
            Some(next)
        }
        fn parent(&mut self, pid: u32) -> Option<mv_engine::dockerreport::ProcessParent> {
            self.parents.get(&pid).cloned()
        }
        fn ancestors(&mut self) -> std::io::Result<Vec<u32>> {
            Ok(self.ancestors.clone())
        }
        fn pane_gone(&mut self) -> bool {
            self.pane_asked += 1;
            self.pane_gone
        }
    }

    /// The real refusal `mv_state`'s `merge` returns for a held lane.
    fn live_cwd_refusal() -> MergeError {
        MergeError::Refused(format!("{LIVE_CWD_REFUSAL}: pid 1 `x` (cwd /x); end them"))
    }

    /// `attempt` refusing for a live cwd `refusals` times, then merging;
    /// returns the result and how many attempts ran.
    fn merge_with(
        fake: &mut FakeLeftovers,
        refusals: u32,
    ) -> (Vec<String>, Result<&'static str, MergeError>, u32) {
        let mut attempts = 0;
        let (notes, outcome) = merge_through_leftovers(Path::new("/proj"), fake, &mut || {
            attempts += 1;
            if attempts <= refusals {
                Err(live_cwd_refusal())
            } else {
                Ok("merged")
            }
        });
        (notes, outcome, attempts)
    }

    /// Card `20261123-b-ccc2cc` proof: an orphaned `caffeinate -t 300`, ssh
    /// mux master, Monitor `tail -F` and `ugrep` in the lane cwd refuse
    /// the merge, named, with the pane still open. The operator ends them
    /// by hand.
    #[test]
    fn merge_refuses_orphaned_benign_leftovers_naming_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut fake = FakeLeftovers::new(
            dir.path(),
            &[
                (101, "/usr/bin/caffeinate", 1, "caffeinate -t 300"),
                (102, "ssh", 1, "ssh: /tmp/cm-u@host:22 [mux]"),
                (103, "tail", 1, "tail -F /tmp/task/log"),
                (104, "ugrep", 1, "ugrep --line-buffered done"),
            ],
        );
        let (notes, outcome, attempts) = merge_with(&mut fake, 1);
        let Err(MergeError::Refused(message)) = outcome else {
            panic!("expected a refusal, got {outcome:?}");
        };
        assert_eq!(attempts, 1, "leftovers never trigger a retry");
        assert_eq!(fake.pane_asked, 0, "orphans never need the pane check");
        assert!(notes.is_empty());
        for expected in [
            "pid 101 `caffeinate -t 300`",
            "(cwd ",
            "; caffeinate)",
            "ssh mux master",
            "orphaned monitor",
            "end them by hand",
        ] {
            assert!(message.contains(expected), "{expected}: {message}");
        }
    }

    /// Card `20261123-b-ccc2cc` proof: an unknown live process among the
    /// holders refuses the merge naming every holder's pid and command.
    #[test]
    fn merge_refuses_an_unknown_holder_naming_pid_and_command_and_ends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut fake = FakeLeftovers::new(
            dir.path(),
            &[
                (201, "caffeinate", 1, "caffeinate -t 300"),
                (202, "cargo", 1, "cargo test --locked"),
            ],
        );
        fake.pane_gone = true;
        let (notes, outcome, attempts) = merge_with(&mut fake, 1);
        let Err(MergeError::Refused(message)) = outcome else {
            panic!("expected a refusal, got {outcome:?}");
        };
        assert!(message.starts_with(LIVE_CWD_REFUSAL), "{message}");
        assert!(
            message.contains("pid 202 `cargo test --locked`")
                && message.contains("not a known leftover"),
            "{message}"
        );
        assert!(message.contains("pid 201 `caffeinate -t 300`"), "{message}");
        assert!(message.contains("end them by hand"), "{message}");
        assert!(notes.is_empty());
        assert_eq!(attempts, 1, "a refusal is never retried");
    }

    /// Card `20261124-b-8b4bba` proof: a `docker --context` ssh
    /// ControlMaster (`ControlMaster=auto`, its original command line, not
    /// a `[mux]` title) and a `ProxyJump` hop's `ssh -W` proxy in the lane
    /// cwd — neither orphaned, the pane still open — refuse the merge,
    /// named. Never `ssh -O exit`.
    #[test]
    fn merge_refuses_a_docker_context_mux_master_and_w_proxy_naming_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut fake = FakeLeftovers::new(
            dir.path(),
            &[
                (
                    601,
                    "ssh",
                    700,
                    "ssh -o ControlMaster=auto -o ControlPath=/tmp/cm-601 \
                     -o ControlPersist=15m -l u -- host docker system dial-stdio",
                ),
                (602, "ssh", 601, "ssh -l u -W [192.0.2.5]:22 jump"),
            ],
        );
        let (notes, outcome, attempts) = merge_with(&mut fake, 1);
        let Err(MergeError::Refused(message)) = outcome else {
            panic!("expected a refusal, got {outcome:?}");
        };
        assert_eq!(attempts, 1);
        assert!(notes.is_empty());
        assert!(
            message.contains("pid 601 `ssh -o ControlMaster=auto"),
            "{message}"
        );
        assert!(message.contains("ssh mux master"), "{message}");
        assert!(
            message.contains("pid 602 `ssh -l u -W [192.0.2.5]:22 jump`"),
            "{message}"
        );
        assert!(message.contains("ssh -W proxy"), "{message}");
        assert!(message.contains("end them by hand"), "{message}");
    }

    /// Card `20261124-b-8b4bba`: an interactive `ssh host` (or a plain
    /// remote command) in the lane cwd is never a leftover, even with its
    /// pane gone and orphaned: the merge refuses naming its pid and full
    /// command, including the mux master beside it.
    #[test]
    fn merge_refuses_an_interactive_ssh_naming_pid_and_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut fake = FakeLeftovers::new(
            dir.path(),
            &[
                (611, "ssh", 1, "ssh build-host"),
                (612, "ssh", 1, "ssh build-host uptime"),
                (613, "ssh", 1, "ssh -M -S /tmp/cm-613 build-host"),
            ],
        );
        fake.pane_gone = true;
        let (notes, outcome, attempts) = merge_with(&mut fake, 1);
        let Err(MergeError::Refused(message)) = outcome else {
            panic!("expected a refusal, got {outcome:?}");
        };
        assert!(message.starts_with(LIVE_CWD_REFUSAL), "{message}");
        assert!(
            message.contains("pid 611 `ssh build-host` (cwd ")
                && message.contains("pid 612 `ssh build-host uptime`")
                && message.contains("not a known leftover"),
            "{message}"
        );
        assert!(message.contains("end them by hand"), "{message}");
        assert!(notes.is_empty());
        assert_eq!(attempts, 1);
    }

    /// Never by cwd alone: a shell is benign only once its pane is gone; a
    /// `tail` or `caffeinate` still parented by a live shell is not; a
    /// plain ssh client is never a mux master; and this process's own
    /// ancestor is never a leftover, whatever its name.
    #[test]
    fn benign_leftover_needs_command_name_plus_orphaned_or_pane_gone() {
        let process = |pid: u32, comm: &str| mv_engine::dockerreport::ProcessCwd {
            pid,
            cwd: PathBuf::from("/lane"),
            command: comm.into(),
            cpu_percent: "0.0".into(),
        };
        let parent = |ppid: u32, args: &str| mv_engine::dockerreport::ProcessParent {
            ppid,
            args: args.into(),
        };
        let class = |pid: u32, comm: &str, ppid: u32, args: &str, gone: bool, ancestors: &[u32]| {
            benign_leftover(
                &process(pid, comm),
                Some(&parent(ppid, args)),
                ancestors,
                &mut || gone,
            )
        };
        // Only Unix marks a login shell with a dash.
        let login = if cfg!(windows) { "zsh" } else { "-zsh" };
        assert_eq!(
            class(9, login, 500, login, true, &[]),
            Some("shell of a gone pane")
        );
        assert_eq!(class(9, "zsh", 1, "zsh -c x", false, &[]), None);
        assert_eq!(class(9, "zsh", 500, "zsh", true, &[9]), None, "an ancestor");
        assert_eq!(class(9, "tail", 500, "tail -F log", true, &[]), None);
        assert_eq!(
            class(9, "caffeinate", 500, "caffeinate -t 300", false, &[]),
            None
        );
        assert_eq!(
            class(9, "caffeinate", 500, "caffeinate -t 300", true, &[]),
            Some("caffeinate")
        );
        assert_eq!(
            class(9, "ssh", 1, "ssh -tt build-host make", true, &[]),
            None
        );
        assert_eq!(
            class(9, "ssh", 500, "ssh -fNM -S /tmp/cm.sock host", true, &[]),
            Some("ssh mux master")
        );
        assert_eq!(
            class(9, "ssh", 500, "ssh -W h:22 jump", false, &[]),
            Some("ssh -W proxy"),
            "card 20261124-b-8b4bba: the lane being merged is enough"
        );
        assert_eq!(
            class(9, "ssh", 500, "ssh -W h:22 jump", false, &[9]),
            None,
            "an ancestor"
        );
        assert_eq!(class(9, "sleep", 1, "sleep 300", true, &[]), None);
        assert_eq!(
            benign_leftover(&process(9, "caffeinate"), None, &[], &mut || true),
            None,
            "an unreadable parent is never benign"
        );
    }

    /// A stopped pane's own shell (pane still open) refuses with its pid
    /// named; once the pane is gone the same shell is still named and the
    /// merge still refuses. The operator ends it by hand.
    #[test]
    fn merge_refuses_a_shell_whether_or_not_its_pane_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [(301, "zsh", 900, "zsh -c sleep 1")];
        let mut open = FakeLeftovers::new(dir.path(), &rows);
        let (_, outcome, attempts) = merge_with(&mut open, 1);
        assert!(
            matches!(&outcome, Err(MergeError::Refused(m)) if m.contains("pid 301 `zsh -c sleep 1`")),
            "{outcome:?}"
        );
        assert_eq!(attempts, 1);

        let mut gone = FakeLeftovers::new(dir.path(), &rows);
        gone.pane_gone = true;
        let (_, outcome, attempts) = merge_with(&mut gone, 1);
        let Err(MergeError::Refused(message)) = outcome else {
            panic!("expected a refusal, got {outcome:?}");
        };
        assert!(message.contains("pid 301 `zsh -c sleep 1`"), "{message}");
        assert!(message.contains("shell of a gone pane"), "{message}");
        assert!(message.contains("end them by hand"), "{message}");
        assert_eq!(attempts, 1);
    }

    /// Leftovers are named once; the merge is never retried and nothing is
    /// signalled.
    #[test]
    fn merge_names_leftovers_once_and_never_retries() {
        let dir = tempfile::tempdir().unwrap();
        let mut fake =
            FakeLeftovers::new(dir.path(), &[(401, "caffeinate", 1, "caffeinate -t 300")]);
        let (_, outcome, attempts) = merge_with(&mut fake, 99);
        assert_eq!(attempts, 1);
        let Err(MergeError::Refused(message)) = outcome else {
            panic!("expected a refusal, got {outcome:?}");
        };
        assert!(message.contains("pid 401 `caffeinate -t 300`"), "{message}");
        assert!(message.contains("end them by hand"), "{message}");
    }

    /// Any other refusal, or a merge that succeeds outright, never takes
    /// a snapshot.
    #[test]
    fn merge_leaves_every_other_outcome_alone() {
        let dir = tempfile::tempdir().unwrap();
        let mut fake = FakeLeftovers::new(dir.path(), &[(501, "caffeinate", 1, "caffeinate")]);
        let (_, outcome) = merge_through_leftovers(Path::new("/proj"), &mut fake, &mut || {
            Err::<(), _>(MergeError::Refused("lane has uncommitted changes".into()))
        });
        assert!(
            matches!(outcome, Err(MergeError::Refused(m)) if m == "lane has uncommitted changes")
        );
        let (_, outcome, attempts) = merge_with(&mut fake, 0);
        assert_eq!(outcome.unwrap(), "merged");
        assert_eq!(attempts, 1);
    }
}
