//! Port of Python's `herdr.codex_worktree_permissions` (`herdr.py:141-189`),
//! called from [`crate::runner::dispatch`] alongside
//! [`crate::codex_trust::ensure_codex_trusted`] in the same Codex launch
//! path, once the worktree [`crate::runner::DispatchStore::prepare`]
//! creates actually exists.
//!
//! Every Codex seat launches with `-c default_permissions="fleet"`
//! (`mv_herdr::argv::native_args`), so this module is what defines the
//! `fleet` permission profile that selects: `permissions.fleet.extends =
//! ":workspace"` ([`CODEX_FLEET_PROFILE_EXTENDS`]) plus the
//! `permissions.fleet.filesystem` table [`codex_worktree_permissions`]
//! builds. Codex rejects a `default_permissions` that names an undefined
//! profile. The table is returned for every worktree that exists —
//! writer lane and reader dispatch alike. When the worktree is missing
//! or cannot be canonicalized the table is `None`, and
//! `runner::apply_codex_worktree_permissions` still emits the extends
//! override so the select is never an undefined profile (card
//! `20261122-b-a8b112`).
//!
//! Card `20261122-b-4971ad`, the read boundary: a profile with any `deny`
//! entry makes Codex's Seatbelt policy drop its blanket `file-read*`
//! allow, so a denied path is unreadable to every command Codex runs.
//! Denying the whole code root (the project's parent directory) and
//! re-granting the worktree was tried first and breaks git — its
//! realpath walk needs metadata reads on every ancestor of the worktree
//! (`fatal: Invalid path '<code root>': Operation not permitted`). So the
//! ancestor chain from the project's parent down to the worktree stays
//! readable, and every *other* entry at each level of that chain is
//! denied: sibling projects, the main checkout's own files and
//! `.multiverse` state, and every other lane's worktree. Entries on the
//! way to a granted path (the common `.git`, say) are never denied.
//! Ancestors of `$HOME` are skipped so a walk that starts above `$HOME`
//! never denies other users' homes. `$HOME` itself is covered when the
//! project sits directly in it, so sibling projects and `~/.ssh` are
//! denied; the toolchain directories this module already names
//! (`~/.cargo`, `~/.rustup`, `~/.codex`, plus ancestors of the
//! HOME-relative write grants) and the fleet's own `~/.config` and
//! `~/.local` stay readable. `mv_config::load::resolve_home_dir` is the
//! home primitive: when it returns `None`, the HOME-relative write
//! grants are omitted rather than falling back to `/`.
//!
//! Card `20261122-b-d4012a`: each level is denied with *complement
//! globs* (`complement`) — patterns matching every name except the
//! chain component and the level's kept names — rather than by listing
//! the entries that exist at launch. Codex turns a glob deny into a
//! Seatbelt regex checked when a path is accessed, so an entry created
//! after launch (a later lane's worktree, a new sibling project) is
//! denied too. The glob never matches the chain or a kept name, so it
//! never overrides the worktree's own `write`. A level whose path or kept
//! names fall outside `[A-Za-z0-9._-]` falls back to listing what exists
//! at launch, which leaves later entries readable there.
//!
//! Finding `20261122-b-9b2612`: a writer lane still runs the lane-side
//! `multiverse` commands its brief names — `activity update` and
//! `activity inbox --peek` ([`mv_state::activity::ProjectLog`]) and
//! `scratch open|read|close` (the project lock in
//! `mv_state::log::ProjectLog`) — and those touch the project's own
//! `.multiverse` directory, not the lane's. They append to `routing.log`
//! under `routing.log.lock`, keep its `routing.log.index.fp`
//! fingerprint, rewrite `activity.lastseen`, and read `activity.cursor`. The
//! lock path `chmod`s `.multiverse` itself to `0700` and the sidecars are
//! replaced through a same-directory temp file, so a `write` on each file
//! is not enough (Codex sandbox: `file-write-mode` on `.multiverse`).
//! The state directory is therefore granted `write` itself
//! (`LANE_STATE_ENTRIES` and `.tmp*` temp files stay undenied beneath
//! it), the entry on the way to the worktree (`worktrees`),
//! `activity.cursor`, and `roster.toml` (every config load reads each
//! configured project's roster) are narrowed back to `read`, and every
//! other name there — other tasks, briefs, inputs, evidence, the Nexus
//! seed, PASSDOWN, and anything created later — is `deny`, which also
//! refuses creating, renaming, or unlinking it. The project's `.venv` is
//! `read` too. The lane's own task directory is
//! `<worktree>/.multiverse/tasks/<task>` (`runner::write_brief` writes it
//! under the launch cwd), so the worktree grant already covers its
//! `result.md`/`status`.
//!
//! Home mail uses the hub root supplied by the dispatch from its loaded
//! `mv-config` config, including its pathless-project default. A different
//! hub gets `write` only on its `.multiverse/mail` directory, mail log/lock/index files and `.tmp*`
//! staging files inside `mail/`; `.multiverse` itself stays read-only (no
//! directory-level write there), and all other names under `.multiverse`
//! (such as fleet-control tune scripts, trust helpers, the HEAVY queue,
//! legacy `routing.log`, and future names) as well as non-mail names under
//! `.multiverse/mail` are denied. Ancestors stay read-only. A hub equal to
//! the project adds nothing; resolution failure is reported and adds no hub
//! access. An unconfigured hub is silently omitted; dispatch reports resolution
//! failures through its warning channel.
//!
//! Every role, reader included, also gets `write` on the fleet state
//! directory's `heavy/` subdirectory (`<MULTIVERSE_STATE_DIR>/heavy`) so
//! `multiverse heavy run` can join the FIFO queue. That is a queue write,
//! not a project write. The fleet state directory itself stays `read`;
//! sibling names there (grants, dispatch-queue, gauges) are not granted.
//! `None` for `fleet_state` adds no heavy-queue access.
//!
//! A reader dispatch (`worktree` and `project_root` resolve to the same
//! place) has to write its own `result.md`/`status` under the project's
//! `.multiverse/tasks/<task-id>` and still append to `routing.log`. It
//! gets `write` on `.multiverse` (lock `chmod` and sidecar temp files),
//! that task directory, and the lane-state files; `read` on every other
//! existing child of `.multiverse` and of the project (so
//! `:workspace`'s write on the cwd cannot rewrite PASSDOWN, other
//! tasks, briefs, or the checkout); and the same complement globs at the
//! code root as a writer. Its other levels are unchanged, so a child of
//! the project or `.multiverse` created after launch is writable to it.
//! A `read` on the project root itself loses to `:workspace`
//! write on that same path (`deny` > `write` > `read`); more-specific
//! child `read` is the supported carve-out, and child `write` under
//! `tasks` `read` is what lets the task directory stay writable.
//!
//! Codex's automatic workspace deny includes the worktree's own private
//! gitdir, so the common `.git` entry a main-checkout launch relies on
//! cannot by itself permit a commit from a writer lane. The common dir
//! is `read` (card `20261124-b-8e8bb8`): only `objects`, the lane's
//! private gitdir, its task branch's loose ref/reflog and lock files,
//! and the shared `packed-refs`/`packed-refs.lock` transaction files
//! get `write`. The branch is the worktree's checked-out
//! `refs/heads/multiverse/*` ref (`git symbolic-ref HEAD`), so a
//! `dispatch --into` round whose new task id is not the lane name still
//! gets that lane's ref (card `20261204-b-50ab0a`). A reader, a detached
//! HEAD, or a branch outside `refs/heads/multiverse/` gets no shared ref
//! writes. Other loose refs and the main checkout's HEAD/index/reflog
//! stay readable but cannot be rewritten. Complement globs
//! deny descendants of each granted Git file, preventing a lane
//! from replacing it with a directory of additional branches. Other
//! lanes' gitdirs that exist at launch stay listed as `deny`.
//!
//! Git rebase/ref transactions may lock `packed-refs` even when updating
//! only the lane's branch. These two shared file grants necessarily allow
//! rewriting the packed-ref database; filesystem permissions cannot limit
//! the individual refs inside that file. Fetch must omit a
//! destination refspec (`git fetch --no-tags --refmap= <remote> <branch>`
//! writes the private FETCH_HEAD and shared objects); loose
//! remote-tracking refs and tags remain read-only.
//! `.git/hooks` is always `deny`, even
//! when the directory does not exist yet, so a planted hook cannot run
//! later unsandboxed. For the same reason (card `20261124-b-88f37b`) the
//! common dir's `config`, `config.worktree`, `info`, and `modules`, and
//! the lane gitdir's `config.worktree`, are `read`: otherwise a lane
//! could set `core.hooksPath` or `core.fsmonitor` in the common `config`
//! and have it run unsandboxed in the main checkout.
//!
//! Card `20261124-b-2498b4`: Codex reads any key containing `*`, `?`,
//! `[`, or `]` as a glob. An exact `deny` key with one of them is
//! backslash-escaped (`exact_deny_key`); an exact `read` or `write`
//! cannot be expressed at all (a glob only supports `deny`), so the
//! table is refused with [`UnrepresentablePath`] rather than emitted
//! wrong. Codex's buildx integration also writes activity
//! beneath the user's Docker config, and Go's build/module caches are
//! shared in the user's home, so the lane gets those exact directories
//! in the same narrow override when home resolves. Cargo's shared build
//! cache gets `write` at `$CARGO_HOME/shared-build`, falling back to
//! `$HOME/.cargo/shared-build` for an unset or empty `CARGO_HOME`.
//! Plan time (before the worktree exists) gets `None`. Never combine this
//! profile with `--sandbox`/`sandbox_mode`: Codex refuses both as overrides, and
//! the legacy sandbox cannot deny a read.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The `-c` override that makes the `fleet` profile inherit Codex's
/// `:workspace` built-in (`:root` readable; the workspace roots and temp
/// directories writable), which the filesystem table then narrows.
pub const CODEX_FLEET_PROFILE_EXTENDS: &str = "permissions.fleet.extends=\":workspace\"";

/// Entries directly under the project's `.multiverse` that the lane-side
/// `multiverse` commands write, left undenied beneath that directory's
/// `write` grant (see the module docs).
const LANE_STATE_ENTRIES: &[&str] = &[
    "routing.log",
    "routing.log.lock",
    "routing.log.index",
    "routing.log.index.fp",
    "activity.lastseen",
];

/// Home mail needs the log, lock and atomic index replacements, but not
/// the hub's cursor, roster, tasks or notification state.
const HUB_MAIL_ENTRIES: &[&str] = &[
    "routing.log",
    "routing.log.lock",
    "routing.log.index",
    "routing.log.index.fp",
];

/// Entries directly under the project's `.multiverse` that the lane-side
/// commands only read: `activity inbox --peek` reads the Nexus's cursor
/// but must never advance it, and every `multiverse` call's config load
/// reads the project's `roster.toml` (`mv_config::roster::load_roster`).
const LANE_STATE_READ_ENTRIES: &[&str] = &["activity.cursor", "roster.toml"];

/// The name prefix kept beside the lane-state files: the routing-log
/// sidecars are replaced through a same-directory `NamedTempFile`
/// (`mv_core::atomic`), whose default name starts with `.tmp`.
const LANE_STATE_TEMP_PREFIX: &str = ".tmp";

/// Entries directly under the project root a writer lane reads beside
/// the chain: a project virtualenv its tooling may run from.
const LANE_READ_ENTRIES: &[&str] = &[".venv"];

/// HOME-level directories a HOME-direct project must not deny. Write
/// grants under `$HOME` (buildx, Go and Cargo caches) keep their ancestor
/// directories through the same `kept` filter.
const HOME_TOOLCHAIN_ENTRIES: &[&str] = &[".cargo", ".rustup", ".codex"];

/// HOME-level directories holding the fleet's own config and state
/// (`~/.config`, `~/.local/state`), which every lane-side `multiverse`
/// call reads; a HOME-direct project keeps them too.
const HOME_FLEET_ENTRIES: &[&str] = &[".config", ".local"];

/// Entries under the common gitdir that git reads as configuration for
/// the main checkout, kept `read` even under a writable private gitdir
/// (card `20261124-b-88f37b`): `config` and `config.worktree`
/// (`core.hooksPath`, `core.fsmonitor`, filter/diff/merge drivers,
/// `include.path`), `info` (`attributes` names those drivers), and
/// `modules`, the main checkout's submodule gitdirs with their own
/// `config` and `hooks`. A `read` on a path that does not exist yet still
/// refuses creating it. A lane's commit, branch, log, and status never
/// write these.
const COMMON_GITDIR_READ_ENTRIES: &[&str] = &["config", "config.worktree", "info", "modules"];

/// Entries under the lane's own gitdir that git reads as configuration:
/// `config.worktree` (honoured once `extensions.worktreeConfig` is set).
const LANE_GITDIR_READ_ENTRIES: &[&str] = &["config.worktree"];

/// Characters Codex 0.169.0 reads as glob metacharacters in a
/// filesystem-table key (probed with `codex sandbox` on macOS: `{`, `}`,
/// `!`, `,`, and `^` stay literal, and escaping them fails open).
const CODEX_GLOB_METACHARS: &[char] = &['*', '?', '[', ']'];

/// The fleet table cannot be built because a path it must grant `read`
/// or `write` holds `*`, `?`, `[`, or `]`. Codex reads such
/// a key as a glob, escaped or not, and a glob only supports `deny`, so
/// no key expresses the grant (card `20261124-b-2498b4`). The launch is
/// refused rather than run without the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnrepresentablePath {
    /// The path the grant names.
    pub path: PathBuf,
    /// The access it needed (`read` or `write`).
    pub access: &'static str,
}

impl std::fmt::Display for UnrepresentablePath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot build the Codex fleet permission profile: `{}` access to {} \
             cannot be expressed, because Codex reads `*`, `?`, `[`, and `]` in a \
             filesystem path as a glob, which only supports `deny`; rename the path \
             or dispatch this task to a non-Codex seat",
            self.access,
            self.path.display()
        )
    }
}

impl std::error::Error for UnrepresentablePath {}

/// Why a launch that needs the fleet table gets none. The launch is refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PermissionsError {
    /// A grant that no key can express.
    #[error(transparent)]
    Path(#[from] UnrepresentablePath),
    /// The form in which Codex compares a path in this table on Windows is not
    /// known for sure. A `deny` in another form would protect nothing, and
    /// Codex says nothing about it.
    #[error(
        "the Codex fleet permission profile for {} is not supported on Windows yet; \
         dispatch this task to a non-Codex seat",
        .0.display()
    )]
    Windows(PathBuf),
}

/// Escape `value` for use inside a TOML basic string's quotes. Paths are
/// the only input here, and POSIX allows `"`, `\`, and C0 controls in a
/// filename. Unescaped, a newline or quote would break the inline table
/// and Codex would drop it (fail open). C0/DEL bytes are escaped so a
/// planted sibling still becomes a `deny` entry.
fn toml_basic_string_body(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\u{0008}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{000C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c.is_ascii_control() => {
                out.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out
}

fn has_codex_glob_metachar(path: &str) -> bool {
    path.contains(CODEX_GLOB_METACHARS)
}

/// The `deny` key for the exact path `path`. A path without a
/// [`CODEX_GLOB_METACHARS`] character is used as-is (a lone `\` is then
/// literal to Codex). Otherwise Codex would read it as a glob and match
/// the wrong paths (fail open), so each metacharacter and `\` is escaped
/// with `\`, which Codex 0.169.0 reads back as that exact path and its
/// subtree. Only `deny` accepts such a key.
fn exact_deny_key(path: &str) -> String {
    if !has_codex_glob_metachar(path) {
        return path.to_string();
    }
    let mut out = String::with_capacity(path.len() + 4);
    for ch in path.chars() {
        if ch == '\\' || CODEX_GLOB_METACHARS.contains(&ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// The key for an exact `read` or `write` grant on `path`, or the refusal
/// when Codex cannot express it (see [`UnrepresentablePath`]).
fn exact_grant_key(path: &Path, access: &'static str) -> Result<String, UnrepresentablePath> {
    let key = path.to_string_lossy();
    if has_codex_glob_metachar(&key) {
        return Err(UnrepresentablePath {
            path: path.to_path_buf(),
            access,
        });
    }
    Ok(key.into_owned())
}

fn git_rev_parse(worktree: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .arg("rev-parse")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The worktree's checked-out `refs/heads/multiverse/*` branch, or `None`
/// when HEAD is detached, missing, or names any other ref. Never derived
/// from the dispatch's task id: a `dispatch --into` round keeps the
/// target lane's branch.
fn git_head_branch(worktree: &Path) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(worktree)
        .arg("symbolic-ref")
        .arg("--quiet")
        .arg("HEAD")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout).trim().to_string();
    const PREFIX: &str = "refs/heads/multiverse/";
    (name.starts_with(PREFIX) && name.len() > PREFIX.len()).then_some(name)
}

/// The worktree's common and private gitdirs, or `None` outside a repo.
fn git_dirs(worktree: &Path) -> Option<(PathBuf, PathBuf)> {
    let lane_gitdir = git_rev_parse(worktree, &["--absolute-git-dir"])?;
    let lane_gitdir = Path::new(&lane_gitdir).canonicalize().ok()?;
    let common_dir_raw = git_rev_parse(worktree, &["--git-common-dir"])?;
    let common_dir = Path::new(&common_dir_raw);
    let common_dir = if common_dir.is_absolute() {
        common_dir.canonicalize().ok()?
    } else {
        worktree.join(common_dir).canonicalize().ok()?
    };
    Some((common_dir, lane_gitdir))
}

fn skip_home_ancestor(home: Option<&Path>, level: &Path) -> bool {
    home.is_some_and(|home| home.starts_with(level) && home != level)
}

/// True when `name` uses only `[A-Za-z0-9._-]`, the characters
/// [`complement`] places literally in a glob and in a negated class.
fn glob_safe_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// True when `level` can lead a glob: it holds no glob metacharacter.
fn glob_safe_level(level: &str) -> bool {
    !level.chars().any(|c| "*?[]{}\\".contains(c))
}

/// Deny entries matching every entry directly under `level` except the
/// `keep` names and names starting with a `keep_prefixes` entry, and
/// their subtrees. Codex checks a glob deny when a path is accessed, so
/// this also covers an entry created after launch. It walks a trie of
/// the kept names; at each prefix `p`:
///
/// - `level/p` is denied exactly unless `p` is kept, empty, `.` or `..`
///   (an exact `level/.` normalizes to `level` and would deny the chain);
/// - `level/p[!C/]**` denies, in one pattern, every name continuing `p`
///   with a character outside the next characters `C`, plus its subtree;
/// - a kept `p` with no continuation gets `level/p?**`;
/// - a `keep_prefixes` entry stops the walk.
///
/// The class always excludes `/`: Codex 0.169.0's negated class matches
/// the separator, so `p[!C]**` alone would deny a kept directory's own
/// subtree whenever another kept name extends it. `-` leads the class,
/// since a trailing `-` makes Seatbelt reject the regex. `p[!C]*` paired
/// with `p[!C]*/**` is never emitted: that form runs Seatbelt out of
/// backtracking at about 31 characters along one chain. Callers check
/// [`glob_safe_level`] and [`glob_safe_name`] first.
fn complement(level: &str, keep: &[&str], keep_prefixes: &[&str]) -> Vec<String> {
    let mut denies = Vec::new();
    complement_from(level, "", keep, keep_prefixes, &mut denies);
    denies
}

fn complement_from(
    level: &str,
    prefix: &str,
    keep: &[&str],
    keep_prefixes: &[&str],
    denies: &mut Vec<String>,
) {
    if !prefix.is_empty() && keep_prefixes.contains(&prefix) {
        return;
    }
    let kept = keep.contains(&prefix);
    if !prefix.is_empty() && !kept && prefix != "." && prefix != ".." {
        denies.push(format!("{level}/{prefix}"));
    }
    let next: BTreeSet<char> = keep
        .iter()
        .chain(keep_prefixes)
        .filter_map(|name| name.strip_prefix(prefix)?.chars().next())
        .collect();
    if next.is_empty() {
        denies.push(format!("{level}/{prefix}?**"));
        return;
    }
    let mut class = String::new();
    if next.contains(&'-') {
        class.push('-');
    }
    class.extend(next.iter().filter(|&&c| c != '-'));
    denies.push(format!("{level}/{prefix}[!{class}/]**"));
    for c in next {
        complement_from(level, &format!("{prefix}{c}"), keep, keep_prefixes, denies);
    }
}

/// [`complement`] at `level`, or `None` when `level` or a kept name
/// cannot sit in a glob (the caller then lists what exists).
fn glob_level(level: &Path, keep: &[&OsStr], keep_prefixes: &[&OsStr]) -> Option<Vec<String>> {
    let level = level.to_str().filter(|level| glob_safe_level(level))?;
    Some(complement(
        level.trim_end_matches('/'),
        &glob_names(keep)?,
        &glob_names(keep_prefixes)?,
    ))
}

fn glob_names<'a>(names: &[&'a OsStr]) -> Option<Vec<&'a str>> {
    names
        .iter()
        .map(|name| name.to_str().filter(|name| glob_safe_name(name)))
        .collect()
}

/// The entries under `level` that exist now, except entries on the way
/// to `worktree` or a `kept` path and names starting with a
/// `keep_prefixes` entry: the fallback for a level [`glob_level`] cannot
/// cover, which leaves later entries undenied.
fn level_entries(
    level: &Path,
    worktree: &Path,
    kept: &[PathBuf],
    keep_prefixes: &[&OsStr],
) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(level) else {
        return Vec::new();
    };
    let mut children: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    children.sort();
    children
        .into_iter()
        .filter(|child| {
            !worktree.starts_with(child) && !kept.iter().any(|path| path.starts_with(child))
        })
        .filter(|child| {
            !child
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| {
                    keep_prefixes
                        .iter()
                        .filter_map(|prefix| prefix.to_str())
                        .any(|prefix| name.starts_with(prefix))
                })
        })
        .collect()
}

/// Deny entries for every entry beside the chain from `project_parent`
/// down to `worktree`, at each level of it, except entries on the way to
/// a `kept` path and names starting with the last component of a
/// `kept_prefixes` path in that path's parent. Each level is a
/// [`complement`], so an entry created after launch is denied too; a
/// level [`glob_level`] cannot cover falls back to [`level_entries`].
/// Ancestors of `home` are not listed (see the module docs); `$HOME`
/// itself is, so a HOME-direct project denies its siblings. Nothing is
/// denied when `worktree` is not under `project_parent`.
fn sibling_denies(
    project_parent: &Path,
    worktree: &Path,
    kept: &[PathBuf],
    kept_prefixes: &[PathBuf],
    home: Option<&Path>,
) -> Vec<String> {
    let Ok(below) = worktree.strip_prefix(project_parent) else {
        return Vec::new();
    };
    let mut denies = Vec::new();
    let mut level = project_parent.to_path_buf();
    for component in below.components() {
        if !skip_home_ancestor(home, &level) {
            let mut keep = vec![component.as_os_str()];
            keep.extend(
                kept.iter()
                    .filter_map(|path| path.strip_prefix(&level).ok()?.components().next())
                    .map(|first| first.as_os_str()),
            );
            let prefixes: Vec<&OsStr> = kept_prefixes
                .iter()
                .filter(|path| path.parent() == Some(level.as_path()))
                .filter_map(|path| path.file_name())
                .collect();
            match glob_level(&level, &keep, &prefixes) {
                Some(globs) => denies.extend(globs),
                None => denies.extend(
                    level_entries(&level, worktree, kept, &prefixes)
                        .iter()
                        .map(|path| exact_deny_key(&path.to_string_lossy())),
                ),
            }
        }
        level.push(component);
    }
    denies
}

/// Other lanes' gitdirs under `<common>/.git/worktrees/*`, plus
/// `.git/hooks`. These remain unreadable as well as unwritable beneath
/// the common dir's `read` entry.
fn gitdir_denies(common_dir: &Path, kept: &[PathBuf]) -> Vec<PathBuf> {
    let mut denies = Vec::new();
    let worktrees = common_dir.join("worktrees");
    if let Ok(entries) = std::fs::read_dir(&worktrees) {
        let mut children: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
        children.sort();
        denies.extend(
            children
                .into_iter()
                .filter(|child| !kept.iter().any(|path| path.starts_with(child))),
        );
    }
    denies.push(common_dir.join("hooks"));
    denies
}

fn unique_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut unique = Vec::new();
    for path in paths {
        if !unique.contains(&path) {
            unique.push(path);
        }
    }
    unique
}

/// A `write` grant names a subtree even when git expects a file. Deny
/// every child of a ref/reflog/lock file so replacing it with a directory
/// cannot authorize nested refs. Unlike an exact key, this prefix is
/// always part of a glob, so escape backslashes and braces too.
fn git_file_descendant_denies(path: &Path) -> Vec<String> {
    let mut level = String::new();
    for ch in path.to_string_lossy().chars() {
        if "\\*?[]{}".contains(ch) {
            level.push('\\');
        }
        level.push(ch);
    }
    complement(&level, &[], &[])
}

/// The fleet profile's filesystem override for a Codex worktree, if it
/// is real.
///
/// Returns `None` when `worktree` does not exist yet — which it does not
/// during planning/dry-run, since the runner has not created the lane at
/// that point — or when canonicalize fails. That `None` is the filesystem
/// table only: `apply_codex_worktree_permissions` still emits
/// [`CODEX_FLEET_PROFILE_EXTENDS`] so `default_permissions="fleet"` stays
/// a defined profile (card `20261122-b-a8b112`). A reader dispatch
/// (`worktree` and `project_root` resolve to the same place) gets `write`
/// on `.multiverse`, `.multiverse/tasks/<task_id>`, and the lane-state
/// files; `read` on the other existing project and `.multiverse`
/// children; and the same sibling denies as a writer.
///
/// `hub_root` comes from the dispatch's loaded configuration. `None` grants
/// no hub access; this function never loads config or discovers a hub itself.
/// `fleet_state` is the fleet's `MULTIVERSE_STATE_DIR`. `None` grants no
/// heavy-queue access. Every role, reader included, gets `write` on
/// `<fleet_state>/heavy` when this is present; the rest of that directory
/// stays unwritable.
///
/// # Errors
///
/// [`UnrepresentablePath`] when a path the table must grant `read` or
/// `write` holds a character Codex reads as a glob, and always
/// [`PermissionsError::Windows`] on Windows. The caller must
/// refuse the launch: without the table the lane would run with no
/// denies at all.
pub fn codex_worktree_permissions(
    worktree: &Path,
    project_root: &Path,
    task_id: &str,
    hub_root: Option<&Path>,
    fleet_state: Option<&Path>,
) -> Result<Option<String>, PermissionsError> {
    if cfg!(windows) {
        return Err(PermissionsError::Windows(worktree.to_path_buf()));
    }
    permissions_table(
        worktree,
        project_root,
        task_id,
        mv_config::load::resolve_home_dir(),
        std::env::var_os("CARGO_HOME").map(PathBuf::from),
        hub_root,
        fleet_state,
    )
    .map_err(PermissionsError::from)
}

fn permissions_table(
    worktree: &Path,
    project_root: &Path,
    task_id: &str,
    home: Option<PathBuf>,
    cargo_home: Option<PathBuf>,
    hub_root: Option<&Path>,
    fleet_state: Option<&Path>,
) -> Result<Option<String>, UnrepresentablePath> {
    if !worktree.exists() {
        return Ok(None);
    }
    let Ok(resolved_worktree) = worktree.canonicalize() else {
        return Ok(None);
    };
    let resolved_root = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());

    let home = home.map(|h| h.canonicalize().unwrap_or(h));
    // Match `mv_state::worktrees::cargo_cache_home`: an empty override
    // falls back to HOME, and an unresolved HOME never becomes `/`.
    let cargo_home = cargo_home
        .filter(|path| !path.as_os_str().is_empty())
        .or_else(|| home.as_ref().map(|home| home.join(".cargo")));

    let mut granted: Vec<PathBuf> = Vec::new();
    let mut read_only: Vec<PathBuf> = Vec::new();
    let mut kept: Vec<PathBuf> = Vec::new();
    let mut kept_prefixes: Vec<PathBuf> = Vec::new();
    let mut git_file_denies = Vec::new();
    let is_reader = resolved_worktree == resolved_root;
    let state_dir = resolved_root.join(".multiverse");
    let hub_root = hub_root.and_then(|root| root.canonicalize().ok());
    let hub_state = hub_root.as_ref().map(|root| root.join(".multiverse"));
    let hub_mail = hub_state
        .as_ref()
        .map(|state| state.join(mv_state::log::HUB_MAIL_SUBDIR));

    if is_reader {
        // `:workspace` already writes the cwd (the project). A `read` on
        // that same path loses (`deny` > `write` > `read`), so the
        // project root is not listed. `.multiverse` stays `write` so
        // routing-log sidecars (`NamedTempFile` in that directory) and
        // the lock `chmod` keep working; other existing children of
        // `.multiverse` and of the project are `read` so PASSDOWN,
        // other tasks, briefs, and the checkout cannot be rewritten.
        // Child `write` under that `read` is what keeps the task
        // directory writable.
        granted.push(state_dir.clone());
        if !task_id.is_empty() {
            granted.push(state_dir.join("tasks").join(task_id));
        }
        granted.extend(LANE_STATE_ENTRIES.iter().map(|name| state_dir.join(name)));
        read_only.extend(
            LANE_STATE_READ_ENTRIES
                .iter()
                .map(|name| state_dir.join(name)),
        );
    } else {
        granted.push(resolved_worktree.clone());
        if let Some(on_chain) = resolved_worktree
            .strip_prefix(&state_dir)
            .ok()
            .and_then(|below| below.components().next())
        {
            granted.push(state_dir.clone());
            read_only.push(state_dir.join(on_chain));
            read_only.extend(
                LANE_STATE_READ_ENTRIES
                    .iter()
                    .map(|name| state_dir.join(name)),
            );
            kept.extend(LANE_STATE_ENTRIES.iter().map(|name| state_dir.join(name)));
            kept_prefixes.push(state_dir.join(LANE_STATE_TEMP_PREFIX));
        }
        if resolved_worktree.starts_with(&resolved_root) {
            read_only.extend(
                LANE_READ_ENTRIES
                    .iter()
                    .map(|name| resolved_root.join(name)),
            );
        }
    }

    if let Some(hub_mail) = &hub_mail {
        // Directory mode changes and same-directory temporary files need
        // write on `mail/`. A distinct hub's `.multiverse` stays read-only;
        // the project's own state branch retains its existing lane grants.
        granted.push(hub_mail.clone());
        granted.extend(HUB_MAIL_ENTRIES.iter().map(|name| hub_mail.join(name)));
        kept_prefixes.push(hub_mail.join(LANE_STATE_TEMP_PREFIX));
        for ancestor in hub_mail.ancestors().skip(1) {
            if !resolved_worktree.starts_with(ancestor) {
                read_only.push(ancestor.to_path_buf());
            }
        }
    }

    let mut common_gitdir = None;
    if let Some((common_dir, lane_gitdir)) = git_dirs(worktree) {
        common_gitdir = Some(common_dir.clone());
        read_only.push(common_dir.clone());
        if !is_reader && lane_gitdir != common_dir {
            // Keep the common dir read-only, including future loose refs
            // and gitdirs; grant only the objects and transaction files.
            granted.push(lane_gitdir.clone());
            granted.push(common_dir.join("objects"));
            if let Some(head_ref) = git_head_branch(worktree) {
                // Rebase's ref transaction also locks the shared packed
                // refs. Do not grant their parent or any other branch.
                for name in ["packed-refs", "packed-refs.lock"] {
                    let file = common_dir.join(name);
                    git_file_denies.extend(git_file_descendant_denies(&file));
                    granted.push(file);
                }
                for prefix in ["", "logs/"] {
                    for suffix in ["", ".lock"] {
                        let file = common_dir.join(format!("{prefix}{head_ref}{suffix}"));
                        git_file_denies.extend(git_file_descendant_denies(&file));
                        granted.push(file);
                    }
                }
            }
        }
        // Card `20261124-b-88f37b`: what git reads as configuration stays
        // `read`, so a lane cannot plant `core.hooksPath`/`core.fsmonitor`
        // or a filter driver that runs unsandboxed in the main checkout.
        read_only.extend(
            COMMON_GITDIR_READ_ENTRIES
                .iter()
                .map(|name| common_dir.join(name)),
        );
        read_only.extend(
            LANE_GITDIR_READ_ENTRIES
                .iter()
                .map(|name| lane_gitdir.join(name)),
        );
    }

    if let Some(home) = &home {
        granted.push(home.join(".docker").join("buildx"));
        granted.push(home.join("Library").join("Caches").join("go-build"));
        granted.push(home.join("go").join("pkg").join("mod"));
        kept.extend(
            HOME_TOOLCHAIN_ENTRIES
                .iter()
                .chain(HOME_FLEET_ENTRIES)
                .map(|name| home.join(name)),
        );
        if let Some(codex_home) = std::env::var_os("CODEX_HOME") {
            if !codex_home.is_empty() {
                kept.push(PathBuf::from(codex_home));
            }
        }
    }

    if let Some(cargo_home) = cargo_home {
        let cargo_home = cargo_home.canonicalize().unwrap_or(cargo_home);
        granted.push(cargo_home.join("shared-build"));
    }

    if let Some(fleet_state) = fleet_state.filter(|path| !path.as_os_str().is_empty()) {
        let fleet_state = fleet_state
            .canonicalize()
            .unwrap_or_else(|_| fleet_state.to_path_buf());
        granted.push(fleet_state.join("heavy"));
        read_only.push(fleet_state);
    }

    let granted = unique_paths(granted);
    let mut read_only = unique_paths(
        read_only
            .into_iter()
            .filter(|path| !granted.contains(path))
            .collect(),
    );
    if is_reader {
        for dir in [&resolved_worktree, &state_dir] {
            if let Ok(entries) = std::fs::read_dir(dir) {
                let mut children: Vec<PathBuf> =
                    entries.filter_map(Result::ok).map(|e| e.path()).collect();
                children.sort();
                for child in children {
                    if granted.contains(&child) || read_only.contains(&child) {
                        continue;
                    }
                    read_only.push(child);
                }
            }
        }
    }

    kept.extend(granted.iter().chain(&read_only).cloned());
    let mut denies = resolved_root
        .parent()
        .map(|parent| {
            sibling_denies(
                parent,
                &resolved_worktree,
                &kept,
                &kept_prefixes,
                home.as_deref(),
            )
        })
        .unwrap_or_default();
    if let (Some(hub_state), Some(hub_mail)) = (&hub_state, &hub_mail) {
        // Keep the hub branch through any existing sibling denies, and
        // narrow that branch too. Outside the project's ancestor chain,
        // only the hub root needs new sibling denies.
        let base = resolved_root
            .parent()
            .filter(|parent| hub_mail.starts_with(parent))
            .unwrap_or_else(|| hub_root.as_deref().expect("hub state has a root"));
        if hub_root.as_deref() != Some(resolved_root.as_path()) {
            denies.extend(sibling_denies(
                base,
                hub_mail,
                &kept,
                &kept_prefixes,
                home.as_deref(),
            ));
        }
        // Escape each glob's literal directory, including braces. Never
        // fall back to enumerating hub entries: future names under both
        // `.multiverse` (fleet-control scripts, HEAVY queue, etc.) and
        // `.multiverse/mail` must be denied too, even when the hub path
        // needs escaping.
        for (dir, prefixes, access) in [
            (hub_state, &[][..], "read"),
            (hub_mail, &[LANE_STATE_TEMP_PREFIX][..], "write"),
        ] {
            // The project's own state branch already preserves its lane
            // files and .tmp* prefix; only add the mail complement here.
            if dir == hub_state && hub_root.as_deref() == Some(resolved_root.as_path()) {
                continue;
            }
            let keep: Vec<&OsStr> = kept
                .iter()
                .filter_map(|path| path.strip_prefix(dir).ok()?.components().next())
                .map(|component| component.as_os_str())
                .collect();
            let mut level = String::new();
            for ch in dir.to_string_lossy().chars() {
                if "\\*?[]{}".contains(ch) {
                    level.push('\\');
                }
                level.push(ch);
            }
            let keep = glob_names(&keep).ok_or_else(|| UnrepresentablePath {
                path: dir.clone(),
                access,
            })?;
            denies.extend(complement(&level, &keep, prefixes));
        }
    }
    if let Some(common_dir) = &common_gitdir {
        denies.extend(
            gitdir_denies(common_dir, &kept)
                .iter()
                .map(|path| exact_deny_key(&path.to_string_lossy())),
        );
    }
    denies.extend(git_file_denies);
    // The lane and hub walks can share ancestor levels. TOML keys must
    // remain unique even when both walks produce the same deny glob.
    let mut seen_denies = BTreeSet::new();
    denies.retain(|key| seen_denies.insert(key.clone()));

    let mut entries = Vec::new();
    for path in &granted {
        entries.push((exact_grant_key(path, "write")?, "write"));
    }
    for path in &read_only {
        entries.push((exact_grant_key(path, "read")?, "read"));
    }
    entries.extend(denies.into_iter().map(|key| (key, "deny")));
    let entries = entries
        .iter()
        .map(|(key, access)| format!("\"{}\"=\"{access}\"", toml_basic_string_body(key)))
        .collect::<Vec<_>>()
        .join(", ");
    Ok(Some(format!("permissions.fleet.filesystem={{{entries}}}")))
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn a_lane_gets_no_table_that_could_protect_nothing() {
        let project = mv_core::test_support::private_tempdir();
        let error = codex_worktree_permissions(project.path(), project.path(), "own", None, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("not supported on Windows yet"), "{error}");
    }
}

// Unix only: each of these looks at the table, which Windows refuses to build.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const TASK: &str = "20261122-critic-abcdef";

    fn git(dir: &Path, args: &[&str]) {
        let output = mv_state::worktrees::test_support::git()
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        git(dir, &["init", "-q"]);
        git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ],
        );
    }

    /// Parse the override's value the way Codex's `-c` parser does
    /// (TOML), returning each path's access. Fails on a duplicate key or
    /// a broken escape, either of which Codex would silently turn into a
    /// string and then reject.
    fn parse(permissions: &str) -> Vec<(String, String)> {
        let value = permissions
            .strip_prefix("permissions.fleet.filesystem=")
            .unwrap();
        let document: toml_edit::DocumentMut = format!("v = {value}").parse().unwrap();
        document["v"]
            .as_inline_table()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.to_string(), value.as_str().unwrap().to_string()))
            .collect()
    }

    fn access(entries: &[(String, String)], path: &Path) -> Option<String> {
        let path = path.to_string_lossy();
        entries
            .iter()
            .find(|(key, _)| exact_path(key) == path)
            .map(|(_, access)| access.clone())
    }

    /// The path an exact key names, undoing [`exact_deny_key`]'s escape
    /// the way Codex 0.169.0 does.
    fn exact_path(key: &str) -> String {
        if !has_codex_glob_metachar(key) {
            return key.to_string();
        }
        let mut out = String::new();
        let mut chars = key.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                out.extend(chars.next());
            } else {
                out.push(ch);
            }
        }
        out
    }

    /// Match `path` against a glob the way Codex 0.169.0's Seatbelt
    /// translation does: `**` crosses `/`, `*` and `?` never do, and a
    /// negated class matches `/` unless it lists it.
    fn glob_matches(pattern: &[char], path: &[char]) -> bool {
        match pattern.first() {
            None => path.is_empty(),
            Some('*') if pattern.get(1) == Some(&'*') => {
                (0..=path.len()).any(|i| glob_matches(&pattern[2..], &path[i..]))
            }
            Some('*') => (0..=path.len())
                .take_while(|&i| i == 0 || path[i - 1] != '/')
                .any(|i| glob_matches(&pattern[1..], &path[i..])),
            Some('?') => {
                path.first().is_some_and(|&c| c != '/') && glob_matches(&pattern[1..], &path[1..])
            }
            Some('[') => {
                let close = pattern.iter().position(|&c| c == ']').unwrap();
                let (negated, set) = match pattern[1] {
                    '!' => (true, &pattern[2..close]),
                    _ => (false, &pattern[1..close]),
                };
                path.first().is_some_and(|c| set.contains(c) != negated)
                    && glob_matches(&pattern[close + 1..], &path[1..])
            }
            Some('\\') => path.first() == pattern.get(1) && glob_matches(&pattern[2..], &path[1..]),
            Some(&c) => path.first() == Some(&c) && glob_matches(&pattern[1..], &path[1..]),
        }
    }

    fn is_glob(key: &str) -> bool {
        key.ends_with("**")
    }

    fn glob_matches_path(key: &str, path: &Path) -> bool {
        let pattern: Vec<char> = key.chars().collect();
        let path: Vec<char> = path.to_string_lossy().chars().collect();
        glob_matches(&pattern, &path)
    }

    /// Whether any `deny` — a glob, or an exact entry's subtree — covers
    /// `path`.
    fn denied(entries: &[(String, String)], path: &Path) -> bool {
        entries
            .iter()
            .filter(|(_, access)| access == "deny")
            .any(|(key, _)| {
                if is_glob(key) {
                    glob_matches_path(key, path)
                } else {
                    path.starts_with(exact_path(key))
                }
            })
    }

    /// The access Codex gives `path`: a matching glob `deny` wins outright;
    /// otherwise the most specific exact entry at or above it.
    fn effective(entries: &[(String, String)], path: &Path) -> Option<String> {
        if entries
            .iter()
            .any(|(key, access)| access == "deny" && is_glob(key) && glob_matches_path(key, path))
        {
            return Some("deny".to_string());
        }
        entries
            .iter()
            .filter(|(key, _)| !is_glob(key) && path.starts_with(exact_path(key)))
            .max_by_key(|(key, _)| exact_path(key).len())
            .map(|(_, access)| access.clone())
    }

    fn add_worktrees(project: &Path, worktrees: &Path, names: &[&str]) {
        for name in names {
            git(
                project,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("multiverse/{name}"),
                    worktrees.join(name).to_str().unwrap(),
                ],
            );
        }
    }

    // Revert note: granting write on hub `.multiverse` or dropping mail/ grants breaks these assertions.
    #[test]
    fn hub_mail_is_writable_and_other_hub_entries_stay_denied() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let project = base.join("code/project");
        let lane = project.join(".multiverse/worktrees/task");
        std::fs::create_dir_all(&lane).unwrap();
        // Cover both a hub on an otherwise denied sibling branch and
        // the default-shaped hub outside the project's parent directory.
        for hub in [base.join("code/hub"), base.join("state/home")] {
            let state = hub.join(".multiverse");
            let mail = state.join("mail");
            std::fs::create_dir_all(&mail).unwrap();
            for name in ["notify-state.json", "brief.md", "cap-tune.sh", "heavy.json"] {
                std::fs::write(state.join(name), "").unwrap();
            }
            let permissions =
                permissions_table(&lane, &project, "task", None, None, Some(&hub), None)
                    .unwrap()
                    .unwrap();
            let entries = parse(&permissions);
            for path in std::iter::once(mail.clone()).chain(
                HUB_MAIL_ENTRIES
                    .iter()
                    .chain([".tmp-new-index"].iter())
                    .map(|name| mail.join(name)),
            ) {
                assert_eq!(
                    effective(&entries, &path).as_deref(),
                    Some("write"),
                    "{path:?}"
                );
            }
            // The hub `.multiverse` directory itself must NEVER be writable.
            assert_eq!(access(&entries, &state).as_deref(), Some("read"));
            assert_ne!(
                effective(&entries, &state).as_deref(),
                Some("write"),
                "hub .multiverse must never get dir-level write: {permissions}"
            );
            for name in [
                "cap-tune.sh",
                "trust-helper.sh",
                "heavy.json",
                "heavy-queue.json",
                "heavy.lock",
                "routing.log",
                "routing.log.lock",
                ".tmp-outside-mail",
                "notify-state.json",
                "brief.md",
                "future-secret",
                "activity.lastseen",
                "roster.toml",
                "tasks/another/result.md",
            ] {
                assert!(denied(&entries, &state.join(name)), "{name}: {permissions}");
            }
            for name in ["cap-tune.sh", "heavy-queue.json", "future-secret"] {
                assert!(
                    denied(&entries, &mail.join(name)),
                    "mail/{name}: {permissions}"
                );
            }
            for path in [
                hub.clone(),
                hub.join("README"),
                base.join("state/notify-outbox.jsonl"),
                base.join("state/notify-state.json.lock"),
                base.join("code/unrelated"),
            ] {
                assert_ne!(
                    effective(&entries, &path).as_deref(),
                    Some("write"),
                    "{path:?}"
                );
            }
            assert_eq!(access(&entries, &hub).as_deref(), Some("read"));
            assert!(denied(&entries, &base.join("code/unrelated")));
            assert!(denied(
                &entries,
                &project.join(".multiverse/worktrees/another")
            ));
            assert_eq!(
                effective(&entries, &lane.join("result.md")).as_deref(),
                Some("write")
            );
        }
    }

    // Revert note: filtering out hub == project denies the live mail files to writer and reader dispatches.
    #[test]
    fn hub_equal_to_project_grants_its_live_mail_branch() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().canonicalize().unwrap();
        let state = project.join(".multiverse");
        let lane = state.join("worktrees/task");
        std::fs::create_dir_all(&lane).unwrap();
        std::fs::write(state.join("routing.log"), b"legacy history\n").unwrap();
        std::fs::write(state.join("fleet-control.sh"), b"kept").unwrap();
        let mail = mv_state::log::prepare_hub_mail_dir(&project).unwrap();
        for cwd in [&lane, &project] {
            let entries = parse(
                &permissions_table(cwd, &project, "task", None, None, Some(&project), None)
                    .unwrap()
                    .unwrap(),
            );
            for path in std::iter::once(mail.clone())
                .chain(HUB_MAIL_ENTRIES.iter().map(|name| mail.join(name)))
                .chain(std::iter::once(mail.join(".tmp-new-index")))
            {
                assert_eq!(
                    effective(&entries, &path).as_deref(),
                    Some("write"),
                    "{}",
                    path.display()
                );
            }
            assert!(denied(&entries, &mail.join("future-control-file")));
            assert_ne!(
                effective(&entries, &state.join("fleet-control.sh")).as_deref(),
                Some("write")
            );
            let result = if cwd == &project {
                state.join("tasks/task/result.md")
            } else {
                lane.join("result.md")
            };
            assert_eq!(effective(&entries, &result).as_deref(), Some("write"));
        }
    }

    #[test]
    fn a_reader_dispatch_writes_only_its_task_dir_and_lane_state() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(code_root.join("sibling")).unwrap();
        init_repo(&project);
        std::fs::write(project.join("README"), "main").unwrap();
        let state = project.join(".multiverse");
        let task_dir = state.join("tasks").join(TASK);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::create_dir_all(state.join("tasks").join("other")).unwrap();
        std::fs::write(state.join("PASSDOWN.md"), "").unwrap();
        std::fs::write(state.join("routing.log"), "").unwrap();

        let permissions = codex_worktree_permissions(&project, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);

        // `:workspace` already writes the project cwd; listing it as
        // `read` would lose on the same path. `.multiverse` stays
        // `write` for sidecar temps; PASSDOWN is a more-specific `read`.
        assert_eq!(access(&entries, &project), None, "{permissions}");
        assert_eq!(access(&entries, &state).as_deref(), Some("write"));
        assert_eq!(
            access(&entries, &project.join("README")).as_deref(),
            Some("read")
        );
        assert_eq!(access(&entries, &task_dir).as_deref(), Some("write"));
        assert_eq!(
            access(&entries, &state.join("routing.log")).as_deref(),
            Some("write")
        );
        assert_eq!(
            access(&entries, &state.join("PASSDOWN.md")).as_deref(),
            Some("read"),
            "{permissions}"
        );
        assert_eq!(
            effective(&entries, &code_root.join("sibling")).as_deref(),
            Some("deny"),
            "{permissions}"
        );
        // A reader has no private gitdir to grant; its common gitdir
        // stays read-only, including refs and the main checkout's index.
        assert_eq!(
            access(&entries, &project.join(".git")).as_deref(),
            Some("read")
        );
        for chain in [&code_root, &project, &state, &task_dir] {
            assert!(!denied(&entries, chain), "{chain:?} in {permissions}");
        }
        assert_eq!(access(&entries, &code_root), None, "{permissions}");
    }

    #[test]
    fn returns_none_when_the_worktree_does_not_exist_yet() {
        // The filesystem table is absent; `apply_codex_worktree_permissions`
        // still defines `fleet` via `CODEX_FLEET_PROFILE_EXTENDS` so the
        // `default_permissions="fleet"` select cannot name an undefined
        // profile (card `20261122-b-a8b112`).
        let project = tempfile::tempdir().unwrap();
        init_repo(project.path());
        let not_yet = project.path().join("not-created-yet");
        assert_eq!(
            codex_worktree_permissions(&not_yet, project.path(), TASK, None, None),
            Ok(None)
        );
    }

    #[test]
    fn builds_the_full_override_for_a_real_writer_worktree() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(code_root.join("sibling")).unwrap();
        init_repo(&project);
        std::fs::write(project.join("README"), "main").unwrap();
        let state = project.join(".multiverse");
        for dir in ["tasks/other", "briefs", "inputs", "evidence"] {
            std::fs::create_dir_all(state.join(dir)).unwrap();
        }
        for file in [
            "routing.log",
            "routing.log.lock",
            "activity.cursor",
            "PASSDOWN.md",
        ] {
            std::fs::write(state.join(file), "").unwrap();
        }
        let worktrees = state.join("worktrees");
        add_worktrees(&project, &worktrees, &["lane", "other"]);
        let lane = worktrees.join("lane");

        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);

        let common_gitdir = project.join(".git");
        let lane_gitdir = common_gitdir
            .join("worktrees")
            .join("lane")
            .canonicalize()
            .unwrap();
        // The project's `.multiverse` itself is writable, so the lane-side
        // `multiverse` commands can lock and append to `routing.log`.
        for written in [&lane, &lane_gitdir, &state] {
            assert_eq!(
                access(&entries, written).as_deref(),
                Some("write"),
                "{written:?} in {permissions}"
            );
        }
        assert_eq!(access(&entries, &common_gitdir).as_deref(), Some("read"));
        assert!(
            permissions.contains(".docker/buildx\"=\"write\""),
            "{permissions}"
        );
        assert!(
            permissions.contains("Library/Caches/go-build\"=\"write\""),
            "{permissions}"
        );
        assert!(
            permissions.contains("go/pkg/mod\"=\"write\""),
            "{permissions}"
        );
        // Everything beside the chain is denied, at every level of it:
        // a sibling project, the main checkout's own files and state
        // (other tasks, briefs, inputs, evidence, PASSDOWN), and another
        // lane.
        for denied in [
            code_root.join("sibling"),
            project.join("README"),
            state.join("tasks"),
            state.join("briefs"),
            state.join("inputs"),
            state.join("evidence"),
            state.join("PASSDOWN.md"),
            worktrees.join("other"),
        ] {
            assert_eq!(
                effective(&entries, &denied).as_deref(),
                Some("deny"),
                "{denied:?} in {permissions}"
            );
        }
        // The chain itself stays readable — git's realpath walk needs it.
        for chain in [&code_root, &project] {
            assert_eq!(access(&entries, chain), None, "{chain:?} in {permissions}");
        }
        // The routing log and its lock inherit the state directory's
        // `write` rather than being denied beside the chain.
        for routing in ["routing.log", "routing.log.lock"] {
            assert_eq!(
                access(&entries, &state.join(routing)),
                None,
                "{routing} in {permissions}"
            );
            assert_eq!(
                effective(&entries, &state.join(routing)).as_deref(),
                Some("write"),
                "{routing} in {permissions}"
            );
        }
        // Under that `write`, the way to the worktree and the Nexus's
        // inbox cursor are narrowed back to read-only.
        for read in [&worktrees, &state.join("activity.cursor")] {
            assert_eq!(
                access(&entries, read).as_deref(),
                Some("read"),
                "{read:?} in {permissions}"
            );
        }
    }

    #[test]
    fn other_lane_gitdirs_and_hooks_are_denied() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse").join("worktrees");
        add_worktrees(&project, &worktrees, &["lane", "other"]);
        let lane = worktrees.join("lane");

        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);

        let common_gitdir = project.join(".git");
        let own = common_gitdir.join("worktrees").join("lane");
        let other = common_gitdir.join("worktrees").join("other");
        assert_eq!(
            access(&entries, &own).as_deref(),
            Some("write"),
            "{permissions}"
        );
        assert_eq!(
            access(&entries, &other).as_deref(),
            Some("deny"),
            "{permissions}"
        );
        assert_eq!(
            access(&entries, &common_gitdir.join("hooks")).as_deref(),
            Some("deny"),
            "{permissions}"
        );
        assert_eq!(
            access(&entries, &common_gitdir).as_deref(),
            Some("read"),
            "{permissions}"
        );
    }

    #[test]
    fn home_relative_grants_are_omitted_when_home_does_not_resolve() {
        let code = tempfile::tempdir().unwrap();
        let project = code.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);

        let permissions = permissions_table(&project, &project, TASK, None, None, None, None)
            .unwrap()
            .unwrap();
        assert!(!permissions.contains(".docker/buildx"), "{permissions}");
        assert!(
            !permissions.contains("Library/Caches/go-build"),
            "{permissions}"
        );
        assert!(!permissions.contains("go/pkg/mod"), "{permissions}");
        assert!(!permissions.contains("/.docker/"), "{permissions}");
        assert!(!permissions.contains("shared-build"), "{permissions}");
    }

    #[test]
    fn cargo_shared_build_is_writable_without_granting_the_cargo_home() {
        let code = tempfile::tempdir().unwrap();
        let home = code.path().canonicalize().unwrap();
        let project = home.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse/worktrees");
        add_worktrees(&project, &worktrees, &[TASK]);
        let lane = worktrees.join(TASK);
        let custom = home.join("custom-cargo");

        for (resolved_home, cargo_home, expected) in [
            (Some(home.clone()), None, home.join(".cargo")),
            (
                Some(home.clone()),
                Some(PathBuf::new()),
                home.join(".cargo"),
            ),
            (Some(home.clone()), Some(custom.clone()), custom.clone()),
            (None, Some(custom.clone()), custom.clone()),
        ] {
            let permissions =
                permissions_table(&lane, &project, TASK, resolved_home, cargo_home, None, None)
                    .unwrap()
                    .unwrap();
            let entries = parse(&permissions);
            let shared = expected.join("shared-build");
            assert_eq!(access(&entries, &shared).as_deref(), Some("write"));
            assert_eq!(
                effective(&entries, &shared.join("new-workspace/debug/deps/new.o")).as_deref(),
                Some("write"),
                "{permissions}"
            );
            for protected in [
                &expected,
                &expected.join("config.toml"),
                &expected.join("registry"),
            ] {
                assert_ne!(effective(&entries, protected).as_deref(), Some("write"));
            }
        }
    }

    #[test]
    fn a_home_direct_project_denies_home_siblings_except_toolchain() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let project = home.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        for name in [
            "other-project",
            ".cargo",
            ".rustup",
            ".codex",
            ".docker/buildx",
        ] {
            std::fs::create_dir_all(home.join(name)).unwrap();
        }

        let permissions = permissions_table(
            &project,
            &project,
            TASK,
            Some(home.clone()),
            None,
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let entries = parse(&permissions);

        // `.ssh` created after launch is denied all the same.
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        for denied in ["other-project", ".ssh", ".ssh/id_ed25519"] {
            assert_eq!(
                effective(&entries, &home.join(denied)).as_deref(),
                Some("deny"),
                "{denied} in {permissions}"
            );
        }
        for kept in [
            ".cargo",
            ".rustup",
            ".codex",
            ".docker",
            ".config/multiverse/config.toml",
            ".local/state/multiverse",
            "go/pkg/mod",
            "Library/Caches/go-build",
        ] {
            assert!(
                !denied(&entries, &home.join(kept)),
                "{kept} in {permissions}"
            );
        }
        assert!(
            permissions.contains(".docker/buildx\"=\"write\""),
            "{permissions}"
        );
    }

    #[test]
    fn home_ancestors_are_not_listed() {
        let users = tempfile::tempdir().unwrap();
        let users = users.path().canonicalize().unwrap();
        let me = users.join("me");
        let otheruser = users.join("otheruser");
        let project = me.join("proj");
        let lane = project.join("lane");
        std::fs::create_dir_all(&lane).unwrap();
        std::fs::create_dir_all(&otheruser).unwrap();
        std::fs::create_dir_all(me.join(".ssh")).unwrap();
        std::fs::create_dir_all(project.join("src")).unwrap();

        let denies: Vec<(String, String)> =
            sibling_denies(&users, &lane, std::slice::from_ref(&lane), &[], Some(&me))
                .into_iter()
                .map(|deny| (deny, "deny".to_string()))
                .collect();

        assert!(
            !denied(&denies, &otheruser),
            "an ancestor of $HOME must not be listed: {denies:?}"
        );
        assert!(denied(&denies, &me.join(".ssh")), "{denies:?}");
        assert!(denied(&denies, &project.join("src")), "{denies:?}");
        assert!(!denied(&denies, &lane.join("file")), "{denies:?}");
    }

    #[test]
    fn sibling_names_with_c0_controls_are_escaped_and_denied() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        // A space keeps the project name out of a glob, so the code root
        // falls back to listing its entries, planted sibling included.
        let project = code_root.join("proj 1");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let planted = code_root.join("sib\nling");
        std::fs::create_dir(&planted).unwrap();

        let permissions = codex_worktree_permissions(&project, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        assert!(permissions.contains("sib\\nling"), "{permissions}");
        let entries = parse(&permissions);
        assert_eq!(
            access(&entries, &planted).as_deref(),
            Some("deny"),
            "{permissions}"
        );
    }

    #[test]
    fn a_worktree_outside_any_repo_still_defines_the_profile() {
        // `default_permissions="fleet"` rides on every Codex launch, and
        // Codex refuses an undefined profile — so no gitdir is no reason
        // to drop the table.
        let code = tempfile::tempdir().unwrap();
        let project = code.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        let permissions = codex_worktree_permissions(&project, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);
        let project = project.canonicalize().unwrap();
        assert_eq!(access(&entries, &project), None, "{permissions}");
        assert_eq!(
            access(&entries, &project.join(".multiverse")).as_deref(),
            Some("write")
        );
    }

    #[test]
    fn a_non_worktree_project_root_still_resolves_the_common_dir() {
        // No `git worktree add` here: the worktree *is* a plain repo, so
        // `--git-common-dir` is relative (`.git`) rather than absolute —
        // exercising the relative-resolution branch `codex_worktree_
        // permissions` falls back to.
        let project = tempfile::tempdir().unwrap();
        init_repo(project.path());
        let other = tempfile::tempdir().unwrap();
        init_repo(other.path());

        let permissions =
            codex_worktree_permissions(project.path(), other.path(), TASK, None, None)
                .unwrap()
                .unwrap();
        let gitdir = project.path().canonicalize().unwrap().join(".git");
        assert!(
            permissions.contains(&format!("\"{}\"=\"read\"", gitdir.display())),
            "{permissions}"
        );
        assert_eq!(
            parse(&permissions)
                .iter()
                .find(|(key, _)| *key == gitdir.join("hooks").to_string_lossy())
                .map(|(_, access)| access.as_str()),
            Some("deny"),
            "{permissions}"
        );
    }

    #[test]
    fn complement_walks_a_trie_of_the_kept_names() {
        assert_eq!(
            complement("/L", &["ab", "a-c"], &[]),
            [
                "/L/[!a/]**",
                "/L/a",
                "/L/a[!-b/]**",
                "/L/a-",
                "/L/a-[!c/]**",
                "/L/a-c?**",
                "/L/ab?**",
            ]
        );
        // A keep prefix stops the walk; `.` and `..` are never emitted
        // as exact entries (they normalize to the level or its parent).
        assert_eq!(
            complement("/L", &[".git"], &[".tmp"]),
            [
                "/L/[!./]**",
                "/L/.[!gt/]**",
                "/L/.g",
                "/L/.g[!i/]**",
                "/L/.gi",
                "/L/.gi[!t/]**",
                "/L/.git?**",
                "/L/.t",
                "/L/.t[!m/]**",
                "/L/.tm",
                "/L/.tm[!p/]**",
            ]
        );
        let dots = complement("/L", &["..x"], &[]);
        assert!(
            !dots.iter().any(|deny| deny == "/L/." || deny == "/L/.."),
            "{dots:?}"
        );
        // A kept directory that another kept name extends keeps its own
        // subtree: the class lists `/`.
        let denies: Vec<(String, String)> = complement("/L", &["go", "gopher"], &[])
            .into_iter()
            .map(|deny| (deny, "deny".to_string()))
            .collect();
        for kept in ["/L/go", "/L/go/pkg/mod", "/L/gopher", "/L/gopher/x"] {
            assert!(!denied(&denies, Path::new(kept)), "{kept} in {denies:?}");
        }
        for other in ["/L/g", "/L/gox", "/L/gophers", "/L/gop/x", "/L/x/y"] {
            assert!(denied(&denies, Path::new(other)), "{other} in {denies:?}");
        }
    }

    #[test]
    fn a_writer_table_denies_nothing_the_lane_needs() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let state = project.join(".multiverse");
        let worktrees = state.join("worktrees");
        add_worktrees(&project, &worktrees, &["lane", "other"]);
        let lane = worktrees.join("lane");

        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);

        let common_gitdir = project.join(".git");
        let lane_gitdir = common_gitdir.join("worktrees").join("lane");
        for needed in [
            code_root.clone(),
            project.clone(),
            state.clone(),
            worktrees.clone(),
            lane.clone(),
            lane.join("src/main.rs"),
            lane.join(".multiverse/tasks").join(TASK).join("result.md"),
            common_gitdir.clone(),
            common_gitdir.join("HEAD"),
            common_gitdir.join("objects/ab/cdef"),
            common_gitdir.join("worktrees"),
            lane_gitdir.clone(),
            lane_gitdir.join("index"),
            project.join(".venv"),
            project.join(".venv/bin/python"),
            state.join("roster.toml"),
            state.join("routing.log"),
            state.join("routing.log.lock"),
            state.join("routing.log.index"),
            state.join("routing.log.index.fp"),
            state.join("activity.lastseen"),
            state.join("activity.cursor"),
            state.join(".tmpAbc123"),
        ] {
            assert!(!denied(&entries, &needed), "{needed:?} in {permissions}");
        }
        for (path, expected) in [
            (project.join(".venv"), "read"),
            (state.join("roster.toml"), "read"),
            (common_gitdir.join("worktrees"), "read"),
            (lane_gitdir.clone(), "write"),
            (lane_gitdir.join("index"), "write"),
            (common_gitdir.join("HEAD"), "read"),
        ] {
            assert_eq!(
                effective(&entries, &path).as_deref(),
                Some(expected),
                "{path:?} in {permissions}"
            );
        }
    }

    /// Card `20261122-b-d4012a`: an entry created after the lane launched
    /// is denied by the table the lane already holds.
    #[test]
    fn entries_created_after_launch_are_denied() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let state = project.join(".multiverse");
        let worktrees = state.join("worktrees");
        add_worktrees(&project, &worktrees, &["lane"]);
        let lane = worktrees.join("lane");

        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);

        add_worktrees(&project, &worktrees, &["later", "lanex", "lan"]);
        std::fs::write(project.join("newfile"), "").unwrap();
        std::fs::write(state.join("newfile"), "").unwrap();
        std::fs::create_dir_all(code_root.join("newproj")).unwrap();

        for later in [
            worktrees.join("later"),
            worktrees.join("later/Cargo.toml"),
            worktrees.join("lanex"),
            worktrees.join("lan"),
            project.join("newfile"),
            state.join("newfile"),
            code_root.join("newproj"),
        ] {
            assert_eq!(
                effective(&entries, &later).as_deref(),
                Some("deny"),
                "{later:?} in {permissions}"
            );
        }
        // A later lane's gitdir: `<common>/worktrees` is `read` and no
        // `write` re-grant reaches it.
        let later_gitdir = project.join(".git/worktrees/later");
        for path in [later_gitdir.clone(), later_gitdir.join("HEAD")] {
            assert_eq!(
                effective(&entries, &path).as_deref(),
                Some("read"),
                "{path:?} in {permissions}"
            );
        }
    }

    #[test]
    fn a_level_a_glob_cannot_name_falls_back_to_listing_its_entries() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        // `{` keeps the level out of a complement glob but is literal to
        // Codex, so the grants beneath it stay expressible.
        let project = code_root.join("proj{1}");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(code_root.join("sibling")).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse").join("worktrees");
        add_worktrees(&project, &worktrees, &["lane", "other"]);
        let lane = worktrees.join("lane");

        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);

        // Sibling denies at a `{` level are listed exactly. The only
        // remaining globs are descendant denies under the checked-out
        // branch ref and shared packed-ref transaction files.
        assert!(
            entries
                .iter()
                .filter(|(key, _)| is_glob(key))
                .all(|(key, _)| key.contains("/refs/heads/multiverse/")
                    || key.contains("/logs/refs/heads/multiverse/")
                    || key.ends_with("/packed-refs/?**")
                    || key.ends_with("/packed-refs.lock/?**")),
            "{permissions}"
        );
        for listed in [code_root.join("sibling"), worktrees.join("other")] {
            assert_eq!(
                access(&entries, &listed).as_deref(),
                Some("deny"),
                "{listed:?} in {permissions}"
            );
        }
        assert_eq!(access(&entries, &project), None, "{permissions}");
    }

    #[test]
    fn a_long_task_id_keeps_the_table_bounded() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse").join("worktrees");
        let id = format!("20261124-builder-{}", "a".repeat(64 - 17));
        assert_eq!(id.len(), 64);
        add_worktrees(&project, &worktrees, &[&id]);
        let lane = worktrees.join(&id);

        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);
        let under_worktrees = format!("{}/", worktrees.display());
        let lane_level = entries
            .iter()
            .filter(|(key, access)| access == "deny" && key.starts_with(&under_worktrees))
            .count();
        assert!(
            lane_level <= 2 * id.len() + 1,
            "{lane_level}: {permissions}"
        );
        assert!(entries.len() < 500, "{}: {permissions}", entries.len());
        assert!(!denied(&entries, &lane.join("src")), "{permissions}");

        let reader = parse(
            &codex_worktree_permissions(&project, &project, TASK, None, None)
                .unwrap()
                .unwrap(),
        );
        let under_code_root = format!("{}/", code_root.display());
        assert!(
            reader.iter().any(|(key, access)| access == "deny"
                && is_glob(key)
                && key.starts_with(&under_code_root)
                && !key.starts_with(&format!("{}/", project.display()))),
            "{reader:?}"
        );
    }

    /// Card `20261124-b-88f37b`: no `write` reaches what git reads as
    /// configuration, while what a lane's commit/branch/fetch writes
    /// stays writable.
    #[test]
    fn no_write_grant_covers_git_config_files() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse").join("worktrees");
        add_worktrees(&project, &worktrees, &["lane"]);
        let lane = worktrees.join("lane");
        let common = project.join(".git");
        let lane_gitdir = common.join("worktrees").join("lane");

        let writer = codex_worktree_permissions(&lane, &project, "lane", None, None)
            .unwrap()
            .unwrap();
        let reader = codex_worktree_permissions(&project, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        for permissions in [&writer, &reader] {
            let entries = parse(permissions);
            for config in [
                common.join("config"),
                common.join("config.worktree"),
                common.join("info/attributes"),
                common.join("info/exclude"),
                common.join("modules/sub/config"),
                common.join("modules/sub/hooks/pre-commit"),
            ] {
                assert_eq!(
                    effective(&entries, &config).as_deref(),
                    Some("read"),
                    "{config:?} in {permissions}"
                );
            }
            assert_eq!(
                effective(&entries, &common.join("hooks/pre-commit")).as_deref(),
                Some("deny"),
                "{permissions}"
            );
            for protected in [common.join("HEAD"), common.join("ORIG_HEAD")] {
                assert_eq!(
                    effective(&entries, &protected).as_deref(),
                    Some("read"),
                    "{protected:?} in {permissions}"
                );
            }
        }
        let entries = parse(&writer);
        for written in [
            common.join("objects/ab/cdef"),
            common.join("packed-refs"),
            common.join("packed-refs.lock"),
            common.join("refs/heads/multiverse/lane"),
            common.join("logs/refs/heads/multiverse/lane"),
        ] {
            assert_eq!(effective(&entries, &written).as_deref(), Some("write"));
        }
        assert_eq!(
            effective(&entries, &lane_gitdir.join("config.worktree")).as_deref(),
            Some("read"),
            "{writer}"
        );
        for written in ["index", "HEAD", "ORIG_HEAD", "logs/HEAD", "COMMIT_EDITMSG"] {
            assert_eq!(
                effective(&entries, &lane_gitdir.join(written)).as_deref(),
                Some("write"),
                "{written} in {writer}"
            );
        }
    }

    /// Card `20261124-b-8e8bb8`: existing and future refs outside the
    /// task's branch stay readable but cannot be rewritten or locked.
    #[test]
    fn only_the_tasks_branch_and_reflog_are_writable() {
        let code = tempfile::tempdir().unwrap();
        let project = code.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse/worktrees");
        add_worktrees(&project, &worktrees, &[TASK, "other"]);
        let lane = worktrees.join(TASK);
        let common = project.canonicalize().unwrap().join(".git");
        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);

        for prefix in ["refs/heads", "logs/refs/heads"] {
            let own = common.join(prefix).join("multiverse").join(TASK);
            for writable in [own.clone(), own.with_extension("lock")] {
                assert_eq!(effective(&entries, &writable).as_deref(), Some("write"));
            }
            for name in ["main", "multiverse/other", "multiverse/later"] {
                let other = common.join(prefix).join(name);
                for protected in [other.clone(), other.with_extension("lock")] {
                    assert_eq!(
                        effective(&entries, &protected).as_deref(),
                        Some("read"),
                        "{protected:?} in {permissions}"
                    );
                }
            }
        }
        for name in [
            "refs/tags/v1",
            "refs/tags/v1.lock",
            "refs/remotes/origin/main",
            "refs/remotes/origin/main.lock",
            "HEAD",
            "HEAD.lock",
            "ORIG_HEAD",
            "index",
            "logs/HEAD",
            "worktrees/later/HEAD",
            "refs/replace/new",
            "refs/new-namespace/new",
        ] {
            let protected = common.join(name);
            assert_eq!(
                effective(&entries, &protected).as_deref(),
                Some("read"),
                "{protected:?} in {permissions}"
            );
        }
        for name in ["objects/ab/cdef", "objects/pack/tmp_pack_test"] {
            let path = common.join(name);
            assert_eq!(effective(&entries, &path).as_deref(), Some("write"));
        }
        // The profile is fixed before these refs are created.
        git(&project, &["branch", "multiverse/later"]);
        assert_eq!(
            effective(&entries, &common.join("refs/heads/multiverse/later")).as_deref(),
            Some("read")
        );
        assert!(entries
            .iter()
            .filter(|(_, access)| access != "deny")
            .all(|(key, _)| !has_codex_glob_metachar(key)));
    }

    #[test]
    fn rebase_packed_ref_files_are_writable_only_in_a_fleet_writer_lane() {
        let code = tempfile::tempdir().unwrap();
        let project = code.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse/worktrees");
        add_worktrees(&project, &worktrees, &[TASK, "other"]);
        let lane = worktrees.join(TASK);
        git(&project, &["pack-refs", "--all"]);
        let common = project.canonicalize().unwrap().join(".git");
        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);
        for name in ["packed-refs", "packed-refs.lock"] {
            let file = common.join(name);
            assert_eq!(effective(&entries, &file).as_deref(), Some("write"));
            assert!(denied(&entries, &file.join("child")), "{permissions}");
        }
        for name in [
            "refs/heads/multiverse/other.lock",
            "refs/heads/main.lock",
            "config",
            "HEAD",
            "index",
        ] {
            assert_eq!(
                effective(&entries, &common.join(name)).as_deref(),
                Some("read")
            );
        }
        let own_ref = common.join(format!("refs/heads/multiverse/{TASK}.lock"));
        assert_eq!(effective(&entries, &own_ref).as_deref(), Some("write"));
        let private = common.join("worktrees").join(TASK);
        for name in [
            "ORIG_HEAD",
            "ORIG_HEAD.lock",
            "rebase-merge/head-name",
            "REBASE_HEAD",
        ] {
            assert_eq!(
                effective(&entries, &private.join(name)).as_deref(),
                Some("write")
            );
        }
        for cwd in [&project, &lane] {
            if cwd == &lane {
                git(&lane, &["checkout", "--detach", "-q"]);
            }
            let entries = parse(
                &codex_worktree_permissions(cwd, &project, TASK, None, None)
                    .unwrap()
                    .unwrap(),
            );
            for name in ["packed-refs", "packed-refs.lock"] {
                assert_eq!(
                    effective(&entries, &common.join(name)).as_deref(),
                    Some("read")
                );
            }
        }
        git(&lane, &["checkout", "-q", "-b", "ordinary-branch"]);
        let entries = parse(
            &codex_worktree_permissions(&lane, &project, TASK, None, None)
                .unwrap()
                .unwrap(),
        );
        assert_eq!(
            effective(&entries, &common.join("packed-refs.lock")).as_deref(),
            Some("read")
        );
    }

    /// Card `20261204-b-50ab0a`: a `dispatch --into` round's new task id
    /// is not the target lane's worktree name or branch. The profile
    /// grants that lane's private gitdir, its HEAD, and its checked-out
    /// `refs/heads/multiverse/<lane>` ref, and still denies a sibling
    /// lane's gitdir and refs. Deriving the writable ref from
    /// `refs/heads/multiverse/{task_id}` instead of `git symbolic-ref
    /// HEAD` fails this test.
    #[test]
    fn into_round_grants_the_target_lanes_gitdir_and_branch() {
        let code = tempfile::tempdir().unwrap();
        let project = code.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse/worktrees");
        let owner = "20261102-builder-owner01";
        add_worktrees(&project, &worktrees, &[owner, "other"]);
        let lane = worktrees.join(owner);
        assert_ne!(owner, TASK);

        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);
        let common = project.canonicalize().unwrap().join(".git");
        let own_gitdir = common.join("worktrees").join(owner);
        let other_gitdir = common.join("worktrees").join("other");

        assert_eq!(
            effective(&entries, &own_gitdir).as_deref(),
            Some("write"),
            "{permissions}"
        );
        assert_eq!(
            effective(&entries, &own_gitdir.join("HEAD")).as_deref(),
            Some("write"),
            "{permissions}"
        );
        assert_eq!(
            access(&entries, &other_gitdir).as_deref(),
            Some("deny"),
            "{permissions}"
        );

        for prefix in ["refs/heads", "logs/refs/heads"] {
            let own = common.join(prefix).join("multiverse").join(owner);
            for writable in [own.clone(), own.with_extension("lock")] {
                assert_eq!(
                    effective(&entries, &writable).as_deref(),
                    Some("write"),
                    "{writable:?} in {permissions}"
                );
            }
            for name in ["other", TASK] {
                let other = common.join(prefix).join("multiverse").join(name);
                assert_eq!(
                    effective(&entries, &other).as_deref(),
                    Some("read"),
                    "{other:?} in {permissions}"
                );
            }
        }
    }

    #[test]
    fn ref_file_grants_do_not_authorize_nested_branches() {
        let code = tempfile::tempdir().unwrap();
        // Exercise escaping in the glob prefix, not a launch-time list.
        let project = code.path().join(r"proj{1}\dir");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse/worktrees");
        add_worktrees(&project, &worktrees, &[TASK]);
        let permissions =
            codex_worktree_permissions(&worktrees.join(TASK), &project, TASK, None, None)
                .unwrap()
                .unwrap();
        let entries = parse(&permissions);
        for prefix in ["refs/heads", "logs/refs/heads"] {
            let own = project
                .canonicalize()
                .unwrap()
                .join(".git")
                .join(prefix)
                .join("multiverse")
                .join(TASK);
            assert_eq!(effective(&entries, &own).as_deref(), Some("write"));
            for path in [own.join("child"), own.with_extension("lock").join("child")] {
                assert!(denied(&entries, &path), "{path:?} in {permissions}");
            }
        }
    }

    #[test]
    fn a_reader_or_wrong_branch_gets_no_shared_ref_writes() {
        let code = tempfile::tempdir().unwrap();
        let project = code.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse/worktrees");
        add_worktrees(&project, &worktrees, &["other"]);
        for cwd in [&project, &worktrees.join("other")] {
            let permissions = codex_worktree_permissions(cwd, &project, TASK, None, None)
                .unwrap()
                .unwrap();
            let entries = parse(&permissions);
            for prefix in ["refs/heads", "logs/refs/heads"] {
                let own = project
                    .canonicalize()
                    .unwrap()
                    .join(".git")
                    .join(prefix)
                    .join("multiverse")
                    .join(TASK);
                assert_eq!(
                    effective(&entries, &own).as_deref(),
                    Some("read"),
                    "{permissions}"
                );
            }
        }
    }

    /// Card `20261124-b-2498b4`: Codex reads `*?[]` in a key as a glob, so
    /// every exact `deny` key carrying one is backslash-escaped.
    #[test]
    fn exact_deny_keys_with_glob_metacharacters_are_escaped() {
        assert_eq!(exact_deny_key("/a/x[1]"), r"/a/x\[1\]");
        assert_eq!(exact_deny_key("/a/b*?"), r"/a/b\*\?");
        assert_eq!(exact_deny_key(r"/a/h\[3]"), r"/a/h\\\[3\]");
        // No metacharacter: a lone `\` and `{}` are literal to Codex, and
        // escaping them would name another path.
        assert_eq!(exact_deny_key(r"/a/b\c"), r"/a/b\c");
        assert_eq!(exact_deny_key("/a/e{1}"), "/a/e{1}");

        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        // `{` sends the code root to the listing fallback.
        let project = code_root.join("proj{1}");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        for sibling in ["x[1]", "a*", r"h\[3]", "x1"] {
            std::fs::create_dir_all(code_root.join(sibling)).unwrap();
        }
        let worktrees = project.join(".multiverse").join("worktrees");
        add_worktrees(&project, &worktrees, &["lane"]);
        // `[` is not allowed in a branch name, only in the worktree path
        // git names the gitdir after.
        git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "multiverse/o2",
                worktrees.join("o[2]").to_str().unwrap(),
            ],
        );
        let lane = worktrees.join("lane");

        let permissions = codex_worktree_permissions(&lane, &project, TASK, None, None)
            .unwrap()
            .unwrap();
        let entries = parse(&permissions);
        // Git sanitizes the gitdir name (`o-2]`); a `]` is still a glob
        // metacharacter to Codex.
        let other_gitdir = std::fs::read_dir(project.join(".git/worktrees"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| !path.ends_with("lane"))
            .unwrap();
        for denied in [
            code_root.join("x[1]"),
            code_root.join("a*"),
            code_root.join(r"h\[3]"),
            other_gitdir.clone(),
        ] {
            let key = exact_deny_key(&denied.to_string_lossy());
            assert_ne!(key, denied.to_string_lossy(), "{denied:?}");
            assert_eq!(
                entries
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, access)| access.as_str()),
                Some("deny"),
                "{key} in {permissions}"
            );
            assert!(
                !entries.iter().any(|(k, _)| *k == denied.to_string_lossy()),
                "raw glob key for {denied:?} in {permissions}"
            );
        }
        assert_eq!(
            effective(&entries, &code_root.join("x[1]/f")).as_deref(),
            Some("deny"),
            "{permissions}"
        );
    }

    fn refused_grant(worktree: &Path, project: &Path, task_id: &str) -> UnrepresentablePath {
        match codex_worktree_permissions(worktree, project, task_id, None, None) {
            Err(PermissionsError::Path(refused)) => refused,
            other => panic!("not a refused grant: {other:?}"),
        }
    }

    /// Card `20261124-b-2498b4`: a `read` or `write` on a path Codex would
    /// read as a glob cannot be expressed, so the table is refused rather
    /// than emitted wrong or dropped (which would launch with no denies).
    #[test]
    fn a_grant_codex_cannot_express_refuses_the_table() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj[1]");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse").join("worktrees");
        add_worktrees(&project, &worktrees, &["lane"]);
        let lane = worktrees.join("lane");

        let refused = refused_grant(&lane, &project, TASK);
        assert_eq!(refused.access, "write");
        assert_eq!(refused.path, lane);
        assert!(
            refused.to_string().contains(&lane.display().to_string()),
            "{refused}"
        );

        // A reader whose project holds such a child cannot `read`-protect it.
        let reader = code_root.join("reader");
        std::fs::create_dir_all(reader.join("x[1]")).unwrap();
        init_repo(&reader);
        let refused = refused_grant(&reader, &reader, TASK);
        assert_eq!(refused.access, "read");
        assert_eq!(refused.path, reader.join("x[1]"));

        // A legal Git ref can still contain `]`, which Codex treats as
        // a glob. The new task-ref grant must fail closed too.
        let project = code_root.join("plain");
        std::fs::create_dir_all(&project).unwrap();
        init_repo(&project);
        let worktrees = project.join(".multiverse/worktrees");
        git(
            &project,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "multiverse/lane]",
                worktrees.join("lane").to_str().unwrap(),
            ],
        );
        let refused = refused_grant(&worktrees.join("lane"), &project, "lane]");
        assert_eq!(refused.access, "write");
        assert_eq!(
            refused.path,
            project.join(".git/refs/heads/multiverse/lane]")
        );
    }

    #[test]
    fn escapes_quotes_backslashes_and_c0_controls_in_a_path() {
        assert_eq!(toml_basic_string_body(r#"a"b\c"#), r#"a\"b\\c"#);
        assert_eq!(toml_basic_string_body("a\nb\t"), r#"a\nb\t"#);
        assert_eq!(toml_basic_string_body("\u{0001}"), r#"\u0001"#);
    }

    #[test]
    fn a_read_only_role_codex_lane_grants_write_on_fleet_heavy_and_excludes_the_project_tree() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(code_root.join("sibling")).unwrap();
        init_repo(&project);
        std::fs::write(project.join("README"), "main").unwrap();
        let state = project.join(".multiverse");
        let task_dir = state.join("tasks").join(TASK);
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::create_dir_all(state.join("tasks").join("other")).unwrap();
        std::fs::write(state.join("PASSDOWN.md"), "").unwrap();
        std::fs::write(state.join("routing.log"), "").unwrap();
        let fleet = tempfile::tempdir().unwrap();
        let fleet_state = fleet.path().canonicalize().unwrap();
        std::fs::write(fleet_state.join("grant-state.json"), "").unwrap();
        let heavy = fleet_state.join("heavy");

        let permissions = permissions_table(
            &project,
            &project,
            TASK,
            None,
            None,
            None,
            Some(&fleet_state),
        )
        .unwrap()
        .unwrap();
        let entries = parse(&permissions);

        assert_eq!(access(&entries, &heavy).as_deref(), Some("write"));
        assert_eq!(
            effective(&entries, &heavy.join("heavy.lock")).as_deref(),
            Some("write")
        );
        assert_eq!(
            effective(&entries, &heavy.join("tickets/local/ticket.json")).as_deref(),
            Some("write")
        );
        assert_eq!(access(&entries, &fleet_state).as_deref(), Some("read"));
        assert_ne!(
            effective(&entries, &fleet_state.join("grant-state.json")).as_deref(),
            Some("write")
        );
        assert_eq!(access(&entries, &project), None, "{permissions}");
        assert_eq!(
            access(&entries, &project.join("README")).as_deref(),
            Some("read")
        );
        assert_eq!(
            access(&entries, &state.join("PASSDOWN.md")).as_deref(),
            Some("read")
        );
        assert_eq!(
            effective(&entries, &code_root.join("sibling")).as_deref(),
            Some("deny"),
            "{permissions}"
        );
        assert_eq!(access(&entries, &task_dir).as_deref(), Some("write"));
    }

    #[test]
    fn a_writer_codex_lane_grants_write_on_fleet_heavy_and_denies_the_project_tree() {
        let code = tempfile::tempdir().unwrap();
        let code_root = code.path().canonicalize().unwrap();
        let project = code_root.join("proj");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(code_root.join("sibling")).unwrap();
        init_repo(&project);
        std::fs::write(project.join("README"), "main").unwrap();
        let worktrees = project.join(".multiverse").join("worktrees");
        add_worktrees(&project, &worktrees, &["lane"]);
        let lane = worktrees.join("lane");
        let fleet = tempfile::tempdir().unwrap();
        let fleet_state = fleet.path().canonicalize().unwrap();
        std::fs::write(fleet_state.join("grant-state.json"), "").unwrap();
        let heavy = fleet_state.join("heavy");

        let permissions =
            permissions_table(&lane, &project, TASK, None, None, None, Some(&fleet_state))
                .unwrap()
                .unwrap();
        let entries = parse(&permissions);

        assert_eq!(access(&entries, &heavy).as_deref(), Some("write"));
        assert_eq!(
            effective(&entries, &heavy.join("local.slot.lock")).as_deref(),
            Some("write")
        );
        assert_eq!(access(&entries, &fleet_state).as_deref(), Some("read"));
        assert_ne!(
            effective(&entries, &fleet_state.join("grant-state.json")).as_deref(),
            Some("write")
        );
        assert_eq!(access(&entries, &lane).as_deref(), Some("write"));
        assert_eq!(
            effective(&entries, &project.join("README")).as_deref(),
            Some("deny"),
            "{permissions}"
        );
        assert_eq!(
            effective(&entries, &code_root.join("sibling")).as_deref(),
            Some("deny"),
            "{permissions}"
        );
    }
}
