//! Agent-kind and permission-deny policy ported from `herdr.py` (card
//! `20261102-b-e6cef7`): `AGENT_KINDS`, `grok_never_list`,
//! `claude_never_list`, and the rest of that module's policy/validation
//! "friends" this task's brief names in the same breath — the reader-only
//! deny lists and their worktree-deny helpers, the Claude permission-mode
//! and disallowed-tools flags, the specialist deny list, the
//! config-dir-aware settings denies and orchestrator launch wrapper, and
//! the integration-name/state-integration/degraded-kind helpers.
//!
//! Still not ported, because it is a different concern from this file's
//! agent-kind/deny-list policy rather than a "friend" of it:
//! `codex_worktree_permissions`/`ensure_codex_trusted` (already own a
//! home in `crate::codex_trust`), `temporary_projects_refusal`, and
//! `dispatch_pane_label` (both still referenced only in comments —
//! `crate::fleet_start` and `commands::start`). The CLI's
//! `commands::start::nexus_launch_script` calls `claude_orchestrator_launch`
//! for Claude Nexus accounts, applying the settings denies and launch
//! wrapper before starting the interactive seat.

use std::path::Path;

use mv_config::roles::Role;

/// Agent kinds `herdr agent start --kind` accepts (`VERIFICATION.md` A14, E1).
pub const AGENT_KINDS: &[&str] = &[
    "pi",
    "claude",
    "codex",
    "gemini",
    "cursor",
    "devin",
    "agy",
    "cline",
    "omp",
    "mastracode",
    "opencode",
    "copilot",
    "kimi",
    "kiro",
    "droid",
    "amp",
    "grok",
    "hermes",
    "kilo",
    "qodercli",
    "qwen",
    "letta",
    "maki",
    "muse",
];

/// Fleet-wide Grok denies for `home` (the running user's home directory).
/// Verbatim from the Oracle (card `20260913-b-c15598`, amended by
/// `20260913-oracle-e21cb5`) — not re-derived here. A rule quietly dropped
/// from this list is a rule that stops being denied on every grok seat with
/// nothing to notice it.
///
/// `Bash(rm *)` is deliberately NOT here: it cuts on `write_scope`, not
/// role — a grok WRITER runs in its own isolated worktree and needs `rm` to
/// clean it up, while a grok READER runs in the shared project root and
/// still must not ([`GROK_READER_NEVER_LIST`]).
///
/// **THE ACCEPTED COST:** grok under `--always-approve` auto-approves `rm`
/// unless denied, with no Claude-style critical-path stall — so a grok
/// writer can `rm` anything the OS user can, including the main checkout
/// and `$HOME`. The Oracle accepted this explicitly: the hole is already
/// open via `python3` and `/bin/rm`, so denying only the polite `Bash(rm *)`
/// spelling fleet-wide punished writers without closing it.
///
/// [`service_manager_never_list`] follows the Oracle's rules (card
/// `20261220-b-b69dd6`). Every dispatched grok seat carries this list as
/// repeated `--deny` arguments through [`grok_specialist_launch_args`]
/// (card `20261220-b-cad1b8`).
pub fn grok_never_list(home: &Path) -> Vec<String> {
    let mut rules = grok_oracle_never_list(home);
    rules.extend(service_manager_never_list());
    rules
}

fn grok_oracle_never_list(home: &Path) -> Vec<String> {
    vec![
        "Bash(git push)".to_string(),
        "Bash(git stash)".to_string(),
        "Bash(sudo *)".to_string(),
        "Bash(herdr)".to_string(),
        "Bash(herdr *)".to_string(),
        format!("Edit({})", home.join(".grok").join("config.toml").display()),
        format!("Edit({})", home.join(".ssh").join("**").display()),
        format!("Read({})", home.join(".ssh").join("**").display()),
        format!("Edit({})", home.join(".gitconfig").display()),
        "MCPTool(gmail__*)".to_string(),
        "MCPTool(robinhood__*)".to_string(),
        "MCPTool(google_drive__*)".to_string(),
        "MCPTool(google_calendar__*)".to_string(),
        "MCPTool(finance__*)".to_string(),
        "MCPTool(github__*)".to_string(),
    ]
}

/// Fleet-wide Claude denies for `home` (the running user's home directory)
/// and `directives_root` (`crate::directives::directives_root`'s result for
/// the selected fleet state directory). Verbatim from the Oracle (card
/// `20260913-b-d6c719`, amended by `20260913-oracle-9828e5`) — not
/// re-derived here.
///
/// The doubled leading slash on every `Edit` rule (`Edit(/{home}/...)`,
/// where `home` is itself already absolute) is the Oracle's own anchor
/// syntax for an absolute path — not a typo, and not the same convention as
/// grok's plain single-slash absolute paths above; the two harnesses do not
/// share a pattern syntax.
///
/// `Bash(rm *)` is deliberately NOT here, for the same reason as
/// `grok_never_list`'s own note (`CLAUDE_READER_NEVER_LIST` in the Python
/// original, not yet ported here). The three `Edit` path rules are not a
/// complete fence either — `python3`, Node, or `sed`/`cp`/`mv`/`rm` invoked
/// via `bash -c` all still reach these files — closing that needs the Bash
/// sandbox, deliberately unprobed and untried here; do not add a
/// `Bash(python3 -c *)` or `Bash(sed *)` rule, it would not close the hole.
pub fn claude_never_list(home: &Path, directives_root: &Path) -> Vec<String> {
    vec![
        "Bash(git push *)".to_string(),
        "Bash(git stash *)".to_string(),
        "Bash(sudo *)".to_string(),
        "Bash(multiverse dispatch *)".to_string(),
        format!(
            "Edit({})",
            claude_path(&home.join(".claude").join("settings.json"))
        ),
        format!("Edit({})", claude_path(&home.join(".ssh").join("**"))),
        format!("Edit({})", claude_path(&home.join(".gitconfig"))),
        format!("Edit({}/**)", claude_path(directives_root)),
    ]
}

/// An absolute path as a Claude `Edit` or `Read` rule names it, with a second
/// `/` in front.
pub fn claude_path(path: &Path) -> String {
    let text = path.display().to_string();
    if cfg!(windows) {
        format!("/{}", claude_windows_path(&text))
    } else {
        format!("/{text}")
    }
}

/// `C:\a` as `/c/a`, the form Claude gives a Windows path before it compares it
/// with a rule (its documentation, "Configure permissions", on `//path`). That
/// page names no form for a network path, so one keeps its backslashes and
/// [`check_path_rules`] refuses it.
fn claude_windows_path(text: &str) -> String {
    let plain = match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest,
        _ => text,
    };
    if plain.starts_with(r"\\") {
        return plain.to_string();
    }
    let slashed = plain.replace('\\', "/");
    match slashed.as_bytes() {
        [letter, b':', b'/', ..] if letter.is_ascii_alphabetic() => {
            let letter = char::from(letter.to_ascii_lowercase());
            format!("/{letter}{}", &slashed[2..])
        }
        _ => slashed,
    }
}

/// Refuse a launch on Windows whose path rules the vendor may not match: such a
/// deny would be passed and protect nothing. Only Claude's form is known there,
/// so a grok launch, whose rules always name a path, is refused.
pub fn check_path_rules(kind: &str, args: &[String]) -> Result<(), String> {
    match args.iter().find(|arg| !names_a_known_windows_path(arg)) {
        Some(rule) if cfg!(windows) => Err(format!(
            "the permission rule {rule} is not supported on Windows yet: the form in which \
             {kind} compares this path is not known, so the rule could protect nothing"
        )),
        _ => Ok(()),
    }
}

/// Whether `arg` is no path rule, or one with Claude's form of a path on a
/// Windows drive: `//c/...`.
fn names_a_known_windows_path(arg: &str) -> bool {
    let Some(path) = ["Edit(", "Read("]
        .iter()
        .find_map(|tool| arg.strip_prefix(tool))
    else {
        return true;
    };
    !path.contains('\\')
        && matches!(
            path.as_bytes(),
            [b'/', b'/', letter, b'/', ..] if letter.is_ascii_lowercase()
        )
}

/// `launchctl` subcommands that change launchd state (card
/// `20261220-b-b69dd6`). A lane's cleanup once ran `launchctl bootout
/// gui/<uid>/$D` with `$D` empty, which boots out the whole GUI domain
/// and logs the operator out. Lanes never legitimately change a service
/// manager; queries (`print`, `list`, ...) stay allowed.
pub const LAUNCHCTL_STATE_CHANGING: &[&str] = &[
    "bootstrap",
    "bootout",
    "enable",
    "disable",
    "kickstart",
    "kill",
    "remove",
    "load",
    "unload",
    "submit",
    "start",
    "stop",
    "setenv",
    "unsetenv",
    "config",
    "reboot",
    "asuser",
    "bsexec",
    "attach",
    "debug",
    "limit",
    "umask",
];

/// `systemctl` verbs that change systemd state (card `20261220-b-b69dd6`).
pub const SYSTEMCTL_STATE_CHANGING: &[&str] = &[
    "start",
    "stop",
    "restart",
    "reload",
    "try-restart",
    "reload-or-restart",
    "try-reload-or-restart",
    "kill",
    "clean",
    "freeze",
    "thaw",
    "enable",
    "disable",
    "reenable",
    "preset",
    "preset-all",
    "mask",
    "unmask",
    "link",
    "revert",
    "edit",
    "set-property",
    "set-default",
    "set-environment",
    "unset-environment",
    "import-environment",
    "daemon-reload",
    "daemon-reexec",
    "isolate",
    "reset-failed",
    "default",
    "rescue",
    "emergency",
    "halt",
    "poweroff",
    "reboot",
    "soft-reboot",
    "kexec",
    "exit",
    "suspend",
    "hibernate",
];

/// Names a lane can reach `launchctl` by: bare, and its absolute path.
const LAUNCHCTL_NAMES: &[&str] = &["launchctl", "/bin/launchctl"];

/// Names a lane can reach `systemctl` by: bare, and both usual absolute paths.
const SYSTEMCTL_NAMES: &[&str] = &["systemctl", "/usr/bin/systemctl", "/bin/systemctl"];

/// Accidental-call protection for dispatched lanes: exact and argument-taking
/// state-changing pairs, plus whole-command denies for absolute binaries and
/// `launchd`. Absolute calls must use the wrapper by name even for queries,
/// because a fixed verb prefix cannot handle options before the verb.
///
/// Bare-name prefix rules still miss option-before-verb and indirect calls;
/// the PATH wrapper handles these only while its PATH entry is preserved.
/// Never attach this to a Nexus, which starts the heavy-suite service.
pub fn service_manager_never_list() -> Vec<String> {
    let launchctl = LAUNCHCTL_NAMES
        .iter()
        .flat_map(|name| LAUNCHCTL_STATE_CHANGING.iter().map(move |sub| (name, sub)));
    let systemctl = SYSTEMCTL_NAMES
        .iter()
        .flat_map(|name| SYSTEMCTL_STATE_CHANGING.iter().map(move |sub| (name, sub)));
    let mut rules: Vec<String> = launchctl
        .chain(systemctl)
        .flat_map(|(name, sub)| {
            [
                format!("Bash({name} {sub})"),
                format!("Bash({name} {sub} *)"),
            ]
        })
        .collect();
    for name in [
        "/bin/launchctl",
        "/usr/bin/systemctl",
        "/bin/systemctl",
        "launchd",
        "/sbin/launchd",
    ] {
        rules.push(format!("Bash({name})"));
        rules.push(format!("Bash({name} *)"));
    }
    rules
}

/// Herdr command groups present in 0.9.0 (`herdr.py:44-50`). `tool` is
/// deliberately absent: `herdr tool run` did NOT ship.
pub const COMMAND_GROUPS: &[&str] = &[
    "agent",
    "pane",
    "workspace",
    "tab",
    "worktree",
    "terminal",
    "notification",
    "integration",
    "session",
    "api",
    "config",
    "channel",
    "plugin",
    "server",
    "machine",
];

/// Integrations `herdr integration install` offers, by their *install*
/// names (`herdr.py:65-71`). Not all spelled the same as the agent kind —
/// see [`integration_name`].
pub const INTEGRATION_NAMES: &[&str] = &[
    "pi",
    "omp",
    "claude",
    "codex",
    "copilot",
    "devin",
    "droid",
    "kimi",
    "opencode",
    "kilo",
    "hermes",
    "qodercli",
    "qwen",
    "letta",
    "cursor",
    "mastracode",
    "antigravity-cli",
    "grok",
];

/// The `herdr integration install` name for an agent `kind`
/// (`herdr.py:73-77, 617-619`). Antigravity is the only kind whose
/// integration installs under a different name: the kind is `agy`, the
/// integration is `antigravity-cli`. Comparing `AGENT_KINDS` against
/// `INTEGRATION_NAMES` naively would wrongly report `agy` as having no
/// integration.
pub fn integration_name(kind: &str) -> &str {
    match kind {
        "agy" | "antigravity" => "antigravity-cli",
        other => other,
    }
}

/// Whether `kind` can report authoritative working/blocked/done state
/// (`herdr.py:622-629`). Spec §12.1: *"Install the integration for every
/// harness you actually dispatch: without it you run degraded."* For the
/// kinds this returns `false` for, degraded is the only mode there is —
/// screen-pattern detection only.
pub fn has_state_integration(kind: &str) -> bool {
    INTEGRATION_NAMES.contains(&integration_name(kind))
}

/// Kinds startable by `agent start` that have no installable integration
/// under any name (`herdr.py:634-636`, `VERIFICATION.md` A14).
pub fn degraded_kinds() -> Vec<&'static str> {
    AGENT_KINDS
        .iter()
        .copied()
        .filter(|kind| !has_state_integration(kind))
        .collect()
}

/// Kinds that do have an integration — the complement of
/// [`degraded_kinds`] (`herdr.py:639`, kept there as a "backwards-compatible
/// alias").
pub fn integration_kinds() -> Vec<&'static str> {
    AGENT_KINDS
        .iter()
        .copied()
        .filter(|kind| has_state_integration(kind))
        .collect()
}

/// Additional rule for a grok READER (`write_scope == "none"`) only — the
/// other half of moving `Bash(rm *)` off [`grok_never_list`] (card
/// `20260913-oracle-e21cb5`, `herdr.py:376-383`). A reader runs in the
/// shared project root rather than an isolated worktree, so unlike a
/// writer it still needs `rm` denied.
///
/// Not narrowed to `Bash(rm -rf *)`: the broader form is the one that also
/// covers `rm file`.
pub const GROK_READER_NEVER_LIST: &[&str] = &["Bash(rm *)"];

/// The extra `--deny` a grok READER additionally carries, naming
/// `project_root` absolutely (`herdr.py:386-400`). Readers run in the
/// shared project root rather than their own worktree, so without this a
/// read-only seat could write into another lane's
/// `.multiverse/worktrees/<task_id>/`. `project_root` must already be
/// absolute — grok matches `~` in a pattern literally, never expanding
/// it, so a `~`-relative project path would silently match nothing.
pub fn grok_reader_worktrees_deny(project_root: &Path) -> String {
    format!(
        "Edit({}/**)",
        project_root.join(".multiverse").join("worktrees").display()
    )
}

/// Grok's deny lever (`grok --help`: `--deny <RULE>`, "Permission deny
/// rule"). Unlike Claude's variadic [`CLAUDE_DISALLOWED_TOOLS_FLAG`], it
/// takes exactly one rule, so it is repeated before every rule.
pub const GROK_DENY_FLAG: &str = "--deny";

/// The deny arguments a dispatched grok seat's launch carries after its
/// native model/effort args (`mv_herdr::argv::native_args`) — the grok
/// counterpart of [`claude_specialist_launch_args`] (card
/// `20261220-b-cad1b8`). Every seat gets [`grok_never_list`] (which already
/// carries [`service_manager_never_list`] and the `herdr` denies); a
/// reader (`write_scope == "none"`) also gets [`GROK_READER_NEVER_LIST`]
/// and [`grok_reader_worktrees_deny`] for `project_root`, the same role
/// cut the claude path makes. Each rule is its own argv element after its
/// own [`GROK_DENY_FLAG`], so both launch routes quote it the same way
/// they quote the claude rules.
pub fn grok_specialist_launch_args(
    home: &Path,
    write_scope: &str,
    project_root: &Path,
) -> Vec<String> {
    let mut rules = grok_never_list(home);
    if write_scope == "none" {
        rules.extend(GROK_READER_NEVER_LIST.iter().map(|s| s.to_string()));
        rules.push(grok_reader_worktrees_deny(project_root));
    }
    rules
        .into_iter()
        .flat_map(|rule| [GROK_DENY_FLAG.to_string(), rule])
        .collect()
}

/// Claude's own name for what grok calls `--always-approve`
/// (`herdr.py:403-410`). Equivalent to `--dangerously-skip-permissions`,
/// but the named mode is documented rather than inferred from the flag's
/// own name — and, like grok's `--always-approve`, deny rules are a hard
/// block even under it.
pub const CLAUDE_PERMISSION_MODE_FLAG: &str = "--permission-mode";

/// The value passed with [`CLAUDE_PERMISSION_MODE_FLAG`] (`herdr.py:413`).
pub const CLAUDE_BYPASS_PERMISSIONS_MODE: &str = "bypassPermissions";

/// Claude's bounding lever (`herdr.py:415-420`). Unlike grok's repeated
/// `--deny`, this flag is variadic — passed once, then every rule as its
/// own argv element. A *bare* tool name (`Edit`, `*`) would remove the
/// tool from context entirely; every rule [`claude_never_list`] returns is
/// scoped, which leaves the tool available and denies only the matching
/// call.
pub const CLAUDE_DISALLOWED_TOOLS_FLAG: &str = "--disallowedTools";

/// Additional rules for a *dispatched specialist* — every claude `Card`
/// (`herdr.py:491-506`), since the Orchestrator never runs as one (see
/// [`claude_never_list`]). Without these, a specialist could drive Herdr
/// directly, or dispatch siblings the orchestrator never scheduled.
/// `Bash(multiverse activity inbox)` is an exact match only, so `inbox
/// --peek` stays allowed.
pub const CLAUDE_SPECIALIST_NEVER_LIST: &[&str] = &[
    "Bash(herdr)",
    "Bash(herdr *)",
    "Bash(multiverse activity inbox)",
];

/// Additional rule for a claude READER (`write_scope == "none"`) only —
/// the other half of moving `Bash(rm *)` off [`claude_never_list`] (card
/// `20260913-oracle-9828e5`, `herdr.py:508-512`).
pub const CLAUDE_READER_NEVER_LIST: &[&str] = &["Bash(rm *)"];

/// The extra rule a claude READER additionally carries, naming
/// `project_root` absolutely (`herdr.py:515-530`). Uses the Oracle's
/// doubled-slash anchor syntax, matching [`claude_never_list`]'s `Edit`
/// rules — a different shape from grok's [`grok_reader_worktrees_deny`],
/// because the two harnesses do not share a pattern syntax.
pub fn claude_reader_worktrees_deny(project_root: &Path) -> String {
    format!(
        "Edit({}/**)",
        claude_path(&project_root.join(".multiverse").join("worktrees"))
    )
}

/// Whether `config_dir` is the default Claude config directory, `home`
/// joined with `.claude` (`herdr.py:533-545`'s `DEFAULT_CLAUDE_CONFIG_DIR`
/// comparison). `home` is threaded through explicitly rather than read
/// from the process environment at const-init time, since this crate's
/// functions take every host fact as an argument.
pub fn claude_config_dir_is_default(config_dir: &Path, home: &Path) -> bool {
    config_dir == home.join(".claude").as_path()
}

/// `Edit` denies on `config_dir`'s `settings.json` and
/// `settings.local.json` (`herdr.py:548-572`). [`claude_never_list`]'s own
/// `Edit` rule names only the default `~/.claude/settings.json` — a seat
/// running under a different `CLAUDE_CONFIG_DIR` has its real settings
/// files left open, and no existing rule reaches `settings.local.json` at
/// all. `Edit`-only, matching the existing rule's own shape: a live probe
/// (card `20261011-b-ff1f61`) showed Claude Code ignoring
/// `Write`/`MultiEdit` path rules on `--disallowedTools` outright, so
/// `Edit` alone is both what the CLI actually honours and already covers
/// every file-editing tool.
pub fn claude_settings_denies(config_dir: &Path) -> Vec<String> {
    ["settings.json", "settings.local.json"]
        .iter()
        .map(|name| format!("Edit({})", claude_path(&config_dir.join(name))))
        .collect()
}

/// The shell script `cmd_start` runs in an orchestrator's pane, for a
/// claude-kind interactive seat (`herdr.py:575-614`). Gives the
/// Orchestrator the same `--disallowedTools` shape every dispatched
/// claude `Card` gets, plus [`claude_settings_denies`] for its own
/// `config_dir` — unconditionally, since unlike a dispatched Card there is
/// no existing `~/.claude` rule to avoid repeating for the common case.
///
/// [`CLAUDE_SPECIALIST_NEVER_LIST`] is deliberately NOT included: it
/// denies `Bash(herdr)`/`Bash(herdr *)`, which would stop the Orchestrator
/// driving Herdr at all — the thing this seat exists to do. Only the
/// file-write denies are carried over from [`claude_never_list`], never
/// the Bash ones — `Bash(multiverse dispatch *)`, `Bash(sudo *)`, etc.,
/// every one of which an Orchestrator runs each cycle — and no
/// `--permission-mode` is added, so the one change at start is that the
/// seat can no longer rewrite its own permissions or the human's
/// directives.
pub fn claude_orchestrator_launch(
    command: &str,
    config_dir: &Path,
    home: &Path,
    directives_root: &Path,
) -> String {
    let mut rules: Vec<String> = claude_never_list(home, directives_root)
        .into_iter()
        .filter(|rule| rule.starts_with("Edit("))
        .collect();
    rules.extend(claude_settings_denies(config_dir));
    let mut argv = vec![
        command.to_string(),
        CLAUDE_DISALLOWED_TOOLS_FLAG.to_string(),
    ];
    argv.extend(rules);
    mv_herdr::argv::shell_join(&argv)
}

/// The trust/permission arguments a dispatched claude specialist's launch
/// carries after its native model/effort args (`mv_herdr::argv::
/// native_args`) — the Rust port of `dispatch.py`'s `Card.agent_args`
/// claude branch (cards `20260913-b-d6c719`, `20260913-oracle-9828e5`,
/// `20261006-b-19684e`). Every claude seat this builds args for is a
/// dispatched specialist: the Orchestrator's own launch goes through
/// [`claude_orchestrator_launch`] instead, so the specialist rules apply
/// unconditionally rather than being cut on role.
///
/// `config_dir` is the seat's own `CLAUDE_CONFIG_DIR` (not necessarily
/// `home`'s default — an account may use a custom config directory); `write_scope`
/// is the dispatching role's write scope, `"none"` for a reader;
/// `project_root` is needed only for a reader's worktrees deny. Shared by
/// every caller that builds a claude seat's launch — an ordinary dispatch
/// and a council seat alike — so there is exactly one place either could
/// drift from the other (card `20261105-b-50b425`). Every seat also gets
/// [`service_manager_never_list`] (card `20261220-b-b69dd6`).
pub fn claude_specialist_launch_args(
    config_dir: &Path,
    home: &Path,
    directives_root: &Path,
    write_scope: &str,
    project_root: &Path,
) -> Vec<String> {
    let mut rules: Vec<String> = claude_never_list(home, directives_root);
    rules.extend(CLAUDE_SPECIALIST_NEVER_LIST.iter().map(|s| s.to_string()));
    rules.extend(service_manager_never_list());
    if !claude_config_dir_is_default(config_dir, home) {
        rules.extend(claude_settings_denies(config_dir));
    }
    if write_scope == "none" {
        rules.extend(CLAUDE_READER_NEVER_LIST.iter().map(|s| s.to_string()));
        rules.push(claude_reader_worktrees_deny(project_root));
    }
    let mut args = vec![
        CLAUDE_PERMISSION_MODE_FLAG.to_string(),
        CLAUDE_BYPASS_PERMISSIONS_MODE.to_string(),
        CLAUDE_DISALLOWED_TOOLS_FLAG.to_string(),
    ];
    args.extend(rules);
    args
}

/// Absolute paths that go round the lane guard's build host wrappers.
const DIRECT_SSH_PATHS: &[&str] = &["/usr/bin/ssh", "/usr/bin/scp", "/usr/bin/sftp"];

/// Deny arguments for a lane whose project sets `lane_remote = "refuse"`,
/// after its other arguments (card `20261229-b-368b3a`). The caller passes
/// them only then.
///
/// A rule sees the command's text, not where it connects, so this denies the
/// absolute paths for every host. `ssh`, `scp` and `sftp` by name stay
/// allowed: they reach the wrappers, which let other hosts through. Any kind
/// but claude and grok gets nothing. A repeated
/// [`CLAUDE_DISALLOWED_TOOLS_FLAG`] adds to the first.
pub fn direct_ssh_deny_args(kind: &str) -> Vec<String> {
    let rules = DIRECT_SSH_PATHS
        .iter()
        .flat_map(|path| [format!("Bash({path})"), format!("Bash({path} *)")]);
    match kind {
        "claude" => std::iter::once(CLAUDE_DISALLOWED_TOOLS_FLAG.to_string())
            .chain(rules)
            .collect(),
        "grok" => rules
            .flat_map(|rule| [GROK_DENY_FLAG.to_string(), rule])
            .collect(),
        _ => Vec::new(),
    }
}

/// Read-only commands a dispatched Grok critic or scout runs without a
/// prompt (task `20261225-builder-ee8c65`): those seats sat 18-40 minutes on
/// prompts for reads such as `git grep x | head`. Grok checks every segment
/// of a pipe on its own, so a pipe made only of these needs no rule of its
/// own.
///
/// An allow rule cannot see options, so a command belongs here only if every
/// option of it that writes a file or runs a program is in
/// [`READ_ONLY_OPTION_DENIES`]. `sed` is absent because its script can write
/// (`w <file>`), which no rule can recognise.
pub const READ_ONLY_COMMANDS: &[&str] = &[
    "grep",
    "rg",
    "git grep",
    "git show",
    "git diff",
    "git log",
    "git status",
    "git rev-parse",
    "cat",
    "head",
    "tail",
    "wc",
    "ls",
];

/// Denies for the options of [`READ_ONLY_COMMANDS`] that write a file or run
/// a program, plus `tee` (task `20261225-builder-0651d4`). Both vendors
/// apply a matching deny before any allow and in every permission mode.
///
/// - Git accepts no abbreviation of `--output`, but does accept `--op` for
///   `git grep --open-files-in-pager`.
/// - `-o` is matched only right after the subcommand. Git rejects it there
///   and everywhere else, and Grok also matches a deny against the whole
///   pipe, where a later `-o` is usually `| grep -o`.
/// - `-i` is not here: with `sed` gone it only means "ignore case" (or
///   "inode" for `ls`).
pub const READ_ONLY_OPTION_DENIES: &[&str] = &[
    "Bash(tee *)",
    "Bash(git diff *--output*)",
    "Bash(git show *--output*)",
    "Bash(git log *--output*)",
    "Bash(git diff -o*)",
    "Bash(git show -o*)",
    "Bash(git log -o*)",
    "Bash(git grep* -O*)",
    "Bash(git grep* --op*)",
    "Bash(rg *--pre *)",
    "Bash(rg *--pre=*)",
    "Bash(rg *--hostname-bin*)",
];

/// `git grep -O<program>` behind one to three clustered short flags
/// (`-inO<program>`), for Grok. Claude's Bash rules have no `[...]`, so it
/// gets [`CLAUDE_CLUSTERED_PAGER_FLAGS`] instead.
pub const GROK_CLUSTERED_PAGER_DENIES: &[&str] = &[
    "Bash(git grep* -[!- ]O*)",
    "Bash(git grep* -[!- ][!- ]O*)",
    "Bash(git grep* -[!- ][!- ][!- ]O*)",
];

/// Every `git grep` short option that can stand right before `O` in a
/// cluster: the ones that take no value, and the digits of `-<num>`. Claude
/// gets one `Bash(git grep* -*<flag>O*)` deny for each, which covers a
/// cluster of any length (task `20261225-builder-038d97`). The `*` also
/// spans spaces, so a search for `jsonObject` is denied too.
pub const CLAUDE_CLUSTERED_PAGER_FLAGS: &str = "aIrviwEGFPnhHlLzcopWq0123456789";

/// The one top-level project entry a critic or scout may write: it holds
/// the seat's result and status files. Bash rules never see a redirect, but
/// both vendors check its target against `Edit` denies.
const READ_ONLY_WRITABLE_ENTRY: &str = ".multiverse";

/// Globs that together match every top-level name but
/// [`READ_ONLY_WRITABLE_ENTRY`]: each other length, then each position
/// where a name of the same length can differ. `other_than` writes the set
/// of characters that differ from the one given.
///
/// Both vendors ignore case in `Edit` rules, so a case variant such as
/// `.Multiverse` cannot be told apart here: a rule that denies it also
/// denies `.multiverse`, and with it the seat's own result file.
fn read_only_protected_entries(other_than: fn(char) -> String) -> Vec<String> {
    let length = READ_ONLY_WRITABLE_ENTRY.len();
    let shorter = (1..length).map(|count| "?".repeat(count));
    let longer = format!("{}*", "?".repeat(length + 1));
    let differing = READ_ONLY_WRITABLE_ENTRY
        .chars()
        .enumerate()
        .map(|(index, c)| {
            format!(
                "{}{}{}",
                "?".repeat(index),
                other_than(c),
                "?".repeat(length - index - 1)
            )
        });
    shorter
        .chain(std::iter::once(longer))
        .chain(differing)
        .collect()
}

/// `other_than` for Claude, which reads `[!m]` and `[^m]` as a literal `!`
/// or `^` and an `m`, so the set is spelled as ranges from U+0001 to U+FFFF.
/// Claude also ignores case here, so a letter leaves out both its cases.
///
/// U+FFFF is the widest end that works, and it leaves no gap: Claude matches
/// UTF-16 units, so a character above it counts as two, each inside the
/// range. `.multivers\u{10000}` is twelve units long and meets the rule for
/// longer names. Ending a set at U+10FFFF instead ends its range at the
/// first half of that pair and leaves U+E000 to U+FFFF writable (task
/// `20261226-builder-681301`).
fn claude_other_than(c: char) -> String {
    if c == '.' {
        // `/` follows `.` and never appears in a name.
        return "[\u{1}--0-\u{ffff}]".to_string();
    }
    let around = |letter: char| {
        let code = letter as u8;
        (char::from(code - 1), char::from(code + 1))
    };
    let (before_upper, after_upper) = around(c.to_ascii_uppercase());
    let (before_lower, after_lower) = around(c);
    format!("[\u{1}-{before_upper}{after_upper}-{before_lower}{after_lower}-\u{ffff}]")
}

/// `other_than` for Grok.
fn grok_other_than(c: char) -> String {
    format!("[!{c}]")
}

/// Grok's allow lever (`grok --help`: `--allow <RULE>`), one rule per flag
/// like [`GROK_DENY_FLAG`].
pub const GROK_ALLOW_FLAG: &str = "--allow";

/// The read-only rules a dispatched seat's launch carries after its other
/// deny arguments. Cut on `role`, not `write_scope`: a council seat is a
/// reader too and gets nothing, like every role but [`Role::Critic`] and
/// [`Role::Scout`].
///
/// - `claude`: denies only. Claude's built-in read-only list already runs
///   these reads unprompted and checks their options, while an allow rule
///   skips that check, so `Bash(git diff *)` would let `--output` through.
///   A repeated [`CLAUDE_DISALLOWED_TOOLS_FLAG`] adds to the first.
/// - `grok`: allows, then denies. `Bash(<command> *)` needs an argument, so
///   the bare command has its own rule. It is written as a glob
///   (`Bash([l]s)`) because Grok documents a plain `Bash(ls)` as a prefix
///   with no word boundary, which would allow `lsof`, and `Bash(git diff)`
///   would allow `git difftool`.
/// - Any other kind gets nothing. Codex has no per-launch command rule, and
///   its `fleet` profile runs a sandboxed read without asking and blocks
///   writes to the checkout.
pub fn read_only_launch_args(kind: &str, role: Role, project_root: &Path) -> Vec<String> {
    if !matches!(role, Role::Critic | Role::Scout) {
        return Vec::new();
    }
    let options = READ_ONLY_OPTION_DENIES.iter().map(|rule| rule.to_string());
    match kind {
        "claude" => {
            let project = claude_path(project_root);
            std::iter::once(CLAUDE_DISALLOWED_TOOLS_FLAG.to_string())
                .chain(options)
                .chain(
                    CLAUDE_CLUSTERED_PAGER_FLAGS
                        .chars()
                        .map(|flag| format!("Bash(git grep* -*{flag}O*)")),
                )
                .chain(
                    read_only_protected_entries(claude_other_than)
                        .into_iter()
                        .map(|entry| format!("Edit({project}/{entry})")),
                )
                .collect()
        }
        "grok" => {
            let project = project_root.display();
            let allows = READ_ONLY_COMMANDS.iter().flat_map(|command| {
                let (first, rest) = command.split_at(1);
                [
                    format!("Bash({command} *)"),
                    format!("Bash([{first}]{rest})"),
                ]
            });
            let clustered = GROK_CLUSTERED_PAGER_DENIES
                .iter()
                .map(|rule| rule.to_string());
            // Unlike Claude's, a Grok rule for a directory does not reach
            // the files below it.
            let entries = read_only_protected_entries(grok_other_than)
                .into_iter()
                .flat_map(|entry| {
                    [
                        format!("Edit({project}/{entry})"),
                        format!("Edit({project}/{entry}/**)"),
                    ]
                });
            allows
                .map(|rule| (GROK_ALLOW_FLAG, rule))
                .chain(
                    options
                        .chain(clustered)
                        .chain(entries)
                        .map(|rule| (GROK_DENY_FLAG, rule)),
                )
                .flat_map(|(flag, rule)| [flag.to_string(), rule])
                .collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ_ONLY_ROLES: [Role; 2] = [Role::Critic, Role::Scout];

    /// The values following each `flag` up to the next `--` argument.
    fn rules_after(args: &[String], flag: &str) -> Vec<String> {
        let mut taking = false;
        let mut rules = Vec::new();
        for arg in args {
            if arg.starts_with("--") {
                taking = arg == flag;
            } else if taking {
                rules.push(arg.clone());
            }
        }
        rules
    }

    fn read_only_denies(kind: &str, role: Role) -> Vec<String> {
        let flag = if kind == "claude" {
            CLAUDE_DISALLOWED_TOOLS_FLAG
        } else {
            GROK_DENY_FLAG
        };
        rules_after(
            &read_only_launch_args(kind, role, Path::new("/projects/demo")),
            flag,
        )
    }

    /// `*`, `?`, `[...]` and `[!...]`, the glob forms the read-only rules use.
    /// This models the rule grammar, not a vendor-runtime integration test.
    /// `T` is what the vendor counts as one character.
    fn glob_units<T: Copy + PartialOrd + From<u8>>(pattern: &[T], text: &[T]) -> bool {
        fn in_set<T: Copy + PartialOrd + From<u8>>(set: &[T], c: T) -> bool {
            let mut i = 0;
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == T::from(b'-') {
                    if (set[i]..=set[i + 2]).contains(&c) {
                        return true;
                    }
                    i += 3;
                } else {
                    if set[i] == c {
                        return true;
                    }
                    i += 1;
                }
            }
            false
        }
        let Some((&first, rest)) = pattern.split_first() else {
            return text.is_empty();
        };
        if first == T::from(b'*') {
            return (0..=text.len()).any(|skip| glob_units(rest, &text[skip..]));
        }
        let Some((&c, tail)) = text.split_first() else {
            return false;
        };
        if first != T::from(b'[') {
            return (first == T::from(b'?') || first == c) && glob_units(rest, tail);
        }
        let end = rest
            .iter()
            .position(|&c| c == T::from(b']'))
            .expect("closed set");
        let (set, negated) = match rest[..end].split_first() {
            Some((&mark, set)) if mark == T::from(b'!') => (set, true),
            _ => (&rest[..end], false),
        };
        in_set(set, c) != negated && glob_units(&rest[end + 1..], tail)
    }

    fn glob(pattern: &str, text: &str) -> bool {
        let pattern: Vec<char> = pattern.chars().collect();
        let text: Vec<char> = text.chars().collect();
        glob_units(&pattern, &text)
    }

    /// Claude matches UTF-16 units, so a character above U+FFFF is two.
    fn claude_glob(pattern: &str, text: &str) -> bool {
        let pattern: Vec<u16> = pattern.encode_utf16().collect();
        let text: Vec<u16> = text.encode_utf16().collect();
        glob_units(&pattern, &text)
    }

    fn bash_rule_matches(rules: &[String], command: &str) -> bool {
        rules
            .iter()
            .filter_map(|rule| rule.strip_prefix("Bash(")?.strip_suffix(')'))
            .any(|body| glob(body, command))
    }

    /// Both vendors match a deny against each segment of a pipe, and Grok
    /// also against the whole command.
    fn bash_denied(rules: &[String], command: &str) -> bool {
        bash_rule_matches(rules, command)
            || command
                .split(" | ")
                .any(|segment| bash_rule_matches(rules, segment))
    }

    /// Whether an `Edit` deny covers `path`, which is also how both vendors
    /// check a redirect target. Claude's rule for a directory covers what is
    /// below it; Grok's needs a trailing `**`. Both ignore case. Grok's rules
    /// hold no capitals, so folding the name alone models that.
    fn edit_denied(kind: &str, rules: &[String], path: &str) -> bool {
        let path: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        rules
            .iter()
            .filter_map(|rule| rule.strip_prefix("Edit(")?.strip_suffix(')'))
            .any(|body| {
                let mut parts: Vec<&str> = body.trim_start_matches('/').split('/').collect();
                let below = parts.last() == Some(&"**");
                if below {
                    parts.pop();
                }
                let reaches = if below {
                    path.len() > parts.len()
                } else if kind == "claude" {
                    path.len() >= parts.len()
                } else {
                    path.len() == parts.len()
                };
                reaches
                    && parts.iter().zip(&path).all(|(part, name)| {
                        if kind == "claude" {
                            claude_glob(part, name) || claude_glob(part, &name.to_uppercase())
                        } else {
                            glob(part, &name.to_lowercase())
                        }
                    })
            })
    }

    /// Fails if a path or the bare form is dropped, if grok gets claude's
    /// one-flag shape, if `ssh` by name is denied (it must reach the
    /// wrapper), or if another vendor gets a rule.
    #[test]
    fn direct_ssh_denies_cover_the_absolute_paths_only() {
        let expected = [
            "Bash(/usr/bin/ssh)",
            "Bash(/usr/bin/ssh *)",
            "Bash(/usr/bin/scp)",
            "Bash(/usr/bin/scp *)",
            "Bash(/usr/bin/sftp)",
            "Bash(/usr/bin/sftp *)",
        ];
        let claude = direct_ssh_deny_args("claude");
        assert_eq!(claude[0], "--disallowedTools");
        assert_eq!(claude[1..], expected);
        let grok = direct_ssh_deny_args("grok");
        assert_eq!(grok.len(), 2 * expected.len());
        for (pair, rule) in grok.chunks(2).zip(expected) {
            assert_eq!(pair, ["--deny", rule]);
        }
        for kind in ["codex", "agy"] {
            assert!(direct_ssh_deny_args(kind).is_empty(), "{kind}");
        }
        assert!(bash_denied(&claude[1..], "/usr/bin/ssh build-alias ls"));
        assert!(!bash_denied(&claude[1..], "ssh build-alias ls"));
    }

    /// Task `20261225-builder-0651d4`: the exact rules, spelled out so a
    /// change to a list or to a vendor's syntax shows here.
    #[test]
    fn critics_and_scouts_get_exactly_the_read_only_rules() {
        let options = [
            "Bash(tee *)",
            "Bash(git diff *--output*)",
            "Bash(git show *--output*)",
            "Bash(git log *--output*)",
            "Bash(git diff -o*)",
            "Bash(git show -o*)",
            "Bash(git log -o*)",
            "Bash(git grep* -O*)",
            "Bash(git grep* --op*)",
            "Bash(rg *--pre *)",
            "Bash(rg *--pre=*)",
            "Bash(rg *--hostname-bin*)",
        ];
        let mut claude = vec!["--disallowedTools"];
        claude.extend(options);
        claude.extend([
            "Bash(git grep* -*aO*)",
            "Bash(git grep* -*IO*)",
            "Bash(git grep* -*rO*)",
            "Bash(git grep* -*vO*)",
            "Bash(git grep* -*iO*)",
            "Bash(git grep* -*wO*)",
            "Bash(git grep* -*EO*)",
            "Bash(git grep* -*GO*)",
            "Bash(git grep* -*FO*)",
            "Bash(git grep* -*PO*)",
            "Bash(git grep* -*nO*)",
            "Bash(git grep* -*hO*)",
            "Bash(git grep* -*HO*)",
            "Bash(git grep* -*lO*)",
            "Bash(git grep* -*LO*)",
            "Bash(git grep* -*zO*)",
            "Bash(git grep* -*cO*)",
            "Bash(git grep* -*oO*)",
            "Bash(git grep* -*pO*)",
            "Bash(git grep* -*WO*)",
            "Bash(git grep* -*qO*)",
            "Bash(git grep* -*0O*)",
            "Bash(git grep* -*1O*)",
            "Bash(git grep* -*2O*)",
            "Bash(git grep* -*3O*)",
            "Bash(git grep* -*4O*)",
            "Bash(git grep* -*5O*)",
            "Bash(git grep* -*6O*)",
            "Bash(git grep* -*7O*)",
            "Bash(git grep* -*8O*)",
            "Bash(git grep* -*9O*)",
            "Edit(//projects/demo/?)",
            "Edit(//projects/demo/??)",
            "Edit(//projects/demo/???)",
            "Edit(//projects/demo/????)",
            "Edit(//projects/demo/?????)",
            "Edit(//projects/demo/??????)",
            "Edit(//projects/demo/???????)",
            "Edit(//projects/demo/????????)",
            "Edit(//projects/demo/?????????)",
            "Edit(//projects/demo/??????????)",
            "Edit(//projects/demo/????????????*)",
            "Edit(//projects/demo/[\u{1}--0-\u{ffff}]??????????)",
            "Edit(//projects/demo/?[\u{1}-LN-ln-\u{ffff}]?????????)",
            "Edit(//projects/demo/??[\u{1}-TV-tv-\u{ffff}]????????)",
            "Edit(//projects/demo/???[\u{1}-KM-km-\u{ffff}]???????)",
            "Edit(//projects/demo/????[\u{1}-SU-su-\u{ffff}]??????)",
            "Edit(//projects/demo/?????[\u{1}-HJ-hj-\u{ffff}]?????)",
            "Edit(//projects/demo/??????[\u{1}-UW-uw-\u{ffff}]????)",
            "Edit(//projects/demo/???????[\u{1}-DF-df-\u{ffff}]???)",
            "Edit(//projects/demo/????????[\u{1}-QS-qs-\u{ffff}]??)",
            "Edit(//projects/demo/?????????[\u{1}-RT-rt-\u{ffff}]?)",
            "Edit(//projects/demo/??????????[\u{1}-DF-df-\u{ffff}])",
        ]);
        let grok_allows = [
            "Bash(grep *)",
            "Bash([g]rep)",
            "Bash(rg *)",
            "Bash([r]g)",
            "Bash(git grep *)",
            "Bash([g]it grep)",
            "Bash(git show *)",
            "Bash([g]it show)",
            "Bash(git diff *)",
            "Bash([g]it diff)",
            "Bash(git log *)",
            "Bash([g]it log)",
            "Bash(git status *)",
            "Bash([g]it status)",
            "Bash(git rev-parse *)",
            "Bash([g]it rev-parse)",
            "Bash(cat *)",
            "Bash([c]at)",
            "Bash(head *)",
            "Bash([h]ead)",
            "Bash(tail *)",
            "Bash([t]ail)",
            "Bash(wc *)",
            "Bash([w]c)",
            "Bash(ls *)",
            "Bash([l]s)",
        ];
        let grok_denies = options.into_iter().chain([
            "Bash(git grep* -[!- ]O*)",
            "Bash(git grep* -[!- ][!- ]O*)",
            "Bash(git grep* -[!- ][!- ][!- ]O*)",
            "Edit(/projects/demo/?)",
            "Edit(/projects/demo/?/**)",
            "Edit(/projects/demo/??)",
            "Edit(/projects/demo/??/**)",
            "Edit(/projects/demo/???)",
            "Edit(/projects/demo/???/**)",
            "Edit(/projects/demo/????)",
            "Edit(/projects/demo/????/**)",
            "Edit(/projects/demo/?????)",
            "Edit(/projects/demo/?????/**)",
            "Edit(/projects/demo/??????)",
            "Edit(/projects/demo/??????/**)",
            "Edit(/projects/demo/???????)",
            "Edit(/projects/demo/???????/**)",
            "Edit(/projects/demo/????????)",
            "Edit(/projects/demo/????????/**)",
            "Edit(/projects/demo/?????????)",
            "Edit(/projects/demo/?????????/**)",
            "Edit(/projects/demo/??????????)",
            "Edit(/projects/demo/??????????/**)",
            "Edit(/projects/demo/????????????*)",
            "Edit(/projects/demo/????????????*/**)",
            "Edit(/projects/demo/[!.]??????????)",
            "Edit(/projects/demo/[!.]??????????/**)",
            "Edit(/projects/demo/?[!m]?????????)",
            "Edit(/projects/demo/?[!m]?????????/**)",
            "Edit(/projects/demo/??[!u]????????)",
            "Edit(/projects/demo/??[!u]????????/**)",
            "Edit(/projects/demo/???[!l]???????)",
            "Edit(/projects/demo/???[!l]???????/**)",
            "Edit(/projects/demo/????[!t]??????)",
            "Edit(/projects/demo/????[!t]??????/**)",
            "Edit(/projects/demo/?????[!i]?????)",
            "Edit(/projects/demo/?????[!i]?????/**)",
            "Edit(/projects/demo/??????[!v]????)",
            "Edit(/projects/demo/??????[!v]????/**)",
            "Edit(/projects/demo/???????[!e]???)",
            "Edit(/projects/demo/???????[!e]???/**)",
            "Edit(/projects/demo/????????[!r]??)",
            "Edit(/projects/demo/????????[!r]??/**)",
            "Edit(/projects/demo/?????????[!s]?)",
            "Edit(/projects/demo/?????????[!s]?/**)",
            "Edit(/projects/demo/??????????[!e])",
            "Edit(/projects/demo/??????????[!e]/**)",
        ]);
        let grok: Vec<&str> = grok_allows
            .into_iter()
            .flat_map(|rule| ["--allow", rule])
            .chain(grok_denies.flat_map(|rule| ["--deny", rule]))
            .collect();
        let project = Path::new("/projects/demo");
        for role in READ_ONLY_ROLES {
            assert_eq!(read_only_launch_args("claude", role, project), claude);
            assert_eq!(read_only_launch_args("grok", role, project), grok);
            for kind in ["codex", "agy", "antigravity", "gemini"] {
                assert!(
                    read_only_launch_args(kind, role, project).is_empty(),
                    "{kind}"
                );
            }
        }
    }

    /// Falsifier: drop any rule from [`READ_ONLY_OPTION_DENIES`].
    #[test]
    fn read_only_rules_deny_every_writing_option() {
        for role in READ_ONLY_ROLES {
            for kind in ["claude", "grok"] {
                let denies = read_only_denies(kind, role);
                for command in [
                    "git diff --output=out",
                    "git diff HEAD~1 --output out",
                    "git show --output=out",
                    "git log -p --output out",
                    "git diff -o out",
                    "git show -oout",
                    "git log -o out",
                    "git grep -Ovim x",
                    "git grep -n -Ovim x",
                    "git grep --open-files-in-pager=vim x",
                    "git grep -n --op=vim x",
                    "git grep -nOvim x",
                    "git grep -inOvim x",
                    "git grep -3Ovim x",
                    "git grep -n -inwOvim x",
                    "rg --pre ./run x",
                    "rg -n --pre=./run x",
                    "rg --hostname-bin=./run x",
                    "git diff | tee out",
                    "cat f | tee -a out | wc -l",
                ] {
                    assert!(bash_denied(&denies, command), "{kind} {role:?}: {command}");
                }
            }
            // Claude's rules take a cluster of any length, ending in any
            // flag that `-O` can follow.
            let claude = read_only_denies("claude", role);
            for flag in "aIrviwEGFPnhHlLzcopWq0123456789".chars() {
                for command in [
                    format!("git grep -{flag}Ovim x"),
                    format!("git grep -inwl{flag}Ovim x"),
                ] {
                    assert!(bash_denied(&claude, &command), "{role:?}: {command}");
                }
            }
        }
    }

    /// A redirect into the project is denied by its target on both vendors,
    /// while the seat's own result files and `/dev/null` stay writable.
    /// Falsifier: write Claude's set for `m` as `[\u{1}-ln-\u{ffff}]` and
    /// `.multiverse` is denied, since that set holds `M`. Start a set at a
    /// space and `.mult\tverse` is missed. End one at `\u{10ffff}` and
    /// `.multivers\u{e000}` is missed.
    #[test]
    fn read_only_rules_deny_a_redirect_to_any_project_file() {
        for role in READ_ONLY_ROLES {
            for kind in ["claude", "grok"] {
                let denies = read_only_denies(kind, role);
                for path in [
                    "/projects/demo/README.md",
                    "/projects/demo/crates/mv-cli/src/main.rs",
                    "/projects/demo/_scratch",
                    "/projects/demo/0",
                    "/projects/demo/.gitignore",
                    "/projects/demo/.github/workflows/ci.yml",
                    "/projects/demo/.markdownlint.json",
                    "/projects/demo/.m",
                    "/projects/demo/.mu",
                    "/projects/demo/.mu-other",
                    "/projects/demo/.mu-secret/key",
                    "/projects/demo/.multivers",
                    "/projects/demo/.multiversa",
                    "/projects/demo/.multiverse-old/result.md",
                    "/projects/demo/-scratch",
                    "/projects/demo/+plus",
                    "/projects/demo/ space",
                    "/projects/demo/..dots",
                    "/projects/demo/multiverse.",
                    "/projects/demo/elevenchars",
                    "/projects/demo/.mult\tverse",
                    "/projects/demo/.mult\tverse/x",
                    "/projects/demo/.multi\tverse",
                    "/projects/demo/\u{1}multiverse",
                    "/projects/demo/.multivers\u{1f}",
                    "/projects/demo/.multivers\u{7f}",
                    "/projects/demo/.multivers\u{e000}",
                    "/projects/demo/.multivers\u{ffff}",
                    "/projects/demo/.multivers\u{10000}",
                    "/projects/demo/.multivers\u{10000}/x",
                    "/projects/demo/.multivers\u{10ffff}",
                    "/projects/demo/.multiver\u{10000}",
                    "/projects/demo/.multiver\u{10ffff}",
                    "/projects/demo/\u{10000}multiverse",
                    "/projects/demo/\u{e9}t\u{e9}",
                ] {
                    assert!(edit_denied(kind, &denies, path), "{kind} {role:?}: {path}");
                }
                for path in [
                    "/dev/null",
                    "/projects/demo/.multiverse",
                    "/projects/demo/.multiverse/tasks/t/result.md",
                    "/projects/demo/.multiverse/tasks/t/status",
                    "/projects/other/README.md",
                ] {
                    assert!(!edit_denied(kind, &denies, path), "{kind} {role:?}: {path}");
                }
            }
        }
    }

    /// A known gap, not a goal: both vendors ignore case in `Edit` rules, so
    /// on a case-sensitive disk these separate directories stay writable. A
    /// rule that denied them would also deny `.multiverse/`.
    #[test]
    fn read_only_rules_cannot_deny_a_case_variant_of_the_writable_entry() {
        for role in READ_ONLY_ROLES {
            for kind in ["claude", "grok"] {
                let denies = read_only_denies(kind, role);
                for path in [
                    "/projects/demo/.Multiverse/x",
                    "/projects/demo/.MULTIVERSE/x",
                    "/projects/demo/.multiversE/x",
                    "/projects/demo/.multiverse/x",
                ] {
                    assert!(!edit_denied(kind, &denies, path), "{kind} {role:?}: {path}");
                }
            }
        }
    }

    /// Reads match no deny on either vendor, and on Grok every segment of
    /// the pipe matches an allow. Claude must carry no allow rule at all.
    #[test]
    fn read_only_rules_leave_reads_allowed_and_never_allow_a_writer() {
        let project = Path::new("/projects/demo");
        for role in READ_ONLY_ROLES {
            let claude = read_only_launch_args("claude", role, project);
            assert!(!claude.iter().any(|arg| arg.starts_with("--allow")));
            let allows = rules_after(
                &read_only_launch_args("grok", role, project),
                GROK_ALLOW_FLAG,
            );
            let allowed = |command: &str| {
                command
                    .split(" | ")
                    .all(|segment| bash_rule_matches(&allows, segment))
            };
            for command in [
                "git grep -n -i needle | head -20",
                "git grep -in Option -- crates",
                "git grep -c TODO",
                "git log --oneline -5 | grep -o fix",
                "git diff HEAD~1 --stat | tail -1",
                "git diff | grep -io foo",
                "git show HEAD:README.md | cat",
                "git status",
                "git rev-parse HEAD",
                "rg -n -i -o pretty crates | wc -l",
                "rg --pretty x",
                "grep -rin needle docs",
                "ls -i",
            ] {
                assert!(allowed(command), "{role:?}: {command}");
                for kind in ["claude", "grok"] {
                    assert!(
                        !bash_denied(&read_only_denies(kind, role), command),
                        "{kind} {role:?}: {command}"
                    );
                }
            }
            for command in [
                "sed -n 1,5p f",
                "sed -n -i p f",
                "sed -n 'w out' f",
                "cat f | tee out",
                "git log | sort -o out",
                "git difftool",
                "lsof",
            ] {
                assert!(!allowed(command), "{role:?}: {command}");
            }
        }
    }

    /// Falsifier: cut on `write_scope` instead of role and the council,
    /// a reader, gets the rules.
    #[test]
    fn no_other_role_gets_a_read_only_rule() {
        for role in Role::ALL {
            if READ_ONLY_ROLES.contains(&role) {
                continue;
            }
            for kind in ["claude", "grok", "codex"] {
                assert!(
                    read_only_launch_args(kind, role, Path::new("/projects/demo")).is_empty(),
                    "{kind} {role:?}"
                );
            }
        }
    }

    #[test]
    fn agent_kinds_matches_the_verified_set() {
        assert_eq!(AGENT_KINDS.len(), 24);
        for kind in [
            "pi",
            "claude",
            "codex",
            "gemini",
            "cursor",
            "devin",
            "agy",
            "cline",
            "omp",
            "mastracode",
            "opencode",
            "copilot",
            "kimi",
            "kiro",
            "droid",
            "amp",
            "grok",
            "hermes",
            "kilo",
            "qodercli",
            "qwen",
            "letta",
            "maki",
            "muse",
        ] {
            assert!(AGENT_KINDS.contains(&kind), "missing kind {kind}");
        }
    }

    /// Fails if a Windows path in a Claude rule keeps a form that Claude does
    /// not compare with, or if a network path is taken for a known form.
    #[test]
    fn a_claude_rule_names_a_windows_path_as_claude_compares_it() {
        for (path, form) in [
            (r"C:\Users\sample\.ssh\**", "/c/Users/sample/.ssh/**"),
            (r"\\?\D:\work", "/d/work"),
            ("C:/Users/sample", "/c/Users/sample"),
            (r"\\host\share\x", r"\\host\share\x"),
            (r"\\?\UNC\host\share", r"\\?\UNC\host\share"),
        ] {
            assert_eq!(claude_windows_path(path), form);
        }
    }

    /// Fails if a rule in an unknown form counts as known, so that a launch on
    /// Windows would carry a deny that protects nothing.
    #[test]
    fn a_path_rule_in_an_unknown_windows_form_is_told_apart() {
        for known in [
            "--deny",
            "Bash(rm *)",
            "MCPTool(gmail__*)",
            "Edit(//c/Users/sample/.ssh/**)",
        ] {
            assert!(names_a_known_windows_path(known), "{known}");
        }
        for unknown in [
            r"Edit(C:\Users\sample\.ssh\**)",
            "Edit(C:/Users/sample/.gitconfig)",
            r"Read(/\\host\share\**)",
            r"Edit(//c/Users\sample)",
            "Edit(//home/demo/.ssh/**)",
            "Edit(/home/demo/.ssh/**)",
        ] {
            assert!(!names_a_known_windows_path(unknown), "{unknown}");
        }
    }

    /// Fails if a grok launch passes on Windows, if a claude launch with the
    /// known form does not, or if Unix refuses either.
    #[test]
    fn only_windows_refuses_a_path_rule_in_an_unknown_form() {
        let project = std::env::temp_dir().join("project");
        let home = std::env::temp_dir().join("home");
        let claude = claude_specialist_launch_args(
            &home.join("other-config"),
            &home,
            &home.join("directives"),
            "none",
            &project,
        );
        assert_eq!(check_path_rules("claude", &claude), Ok(()));
        let grok = grok_specialist_launch_args(&home, "none", &project);
        let refused = check_path_rules("grok", &grok);
        if cfg!(windows) {
            let error = refused.unwrap_err();
            assert!(error.contains("not supported on Windows yet"), "{error}");
        } else {
            assert_eq!(refused, Ok(()));
        }
    }

    /// `Edit(<path>)` or `Read(<path>)` with the parts joined as the system does.
    fn path_rule(tool: &str, root: &str, parts: &[&str]) -> String {
        let mut path = std::path::PathBuf::from(root);
        path.extend(parts);
        format!("{tool}({})", path.display())
    }

    #[test]
    fn grok_never_list_matches_the_oracle_verbatim() {
        let home = Path::new("/home/demo");
        let config = path_rule("Edit", "/home/demo", &[".grok", "config.toml"]);
        let edit_ssh = path_rule("Edit", "/home/demo", &[".ssh", "**"]);
        let read_ssh = path_rule("Read", "/home/demo", &[".ssh", "**"]);
        let gitconfig = path_rule("Edit", "/home/demo", &[".gitconfig"]);
        assert_eq!(
            grok_oracle_never_list(home),
            vec![
                "Bash(git push)",
                "Bash(git stash)",
                "Bash(sudo *)",
                "Bash(herdr)",
                "Bash(herdr *)",
                config.as_str(),
                &edit_ssh,
                &read_ssh,
                &gitconfig,
                "MCPTool(gmail__*)",
                "MCPTool(robinhood__*)",
                "MCPTool(google_drive__*)",
                "MCPTool(google_calendar__*)",
                "MCPTool(finance__*)",
                "MCPTool(github__*)",
            ]
        );
    }

    #[test]
    fn grok_never_list_is_the_oracle_list_then_the_service_manager_denies() {
        let home = Path::new("/home/demo");
        let mut expected = grok_oracle_never_list(home);
        expected.extend(service_manager_never_list());
        assert_eq!(grok_never_list(home), expected);
    }

    /// Card `20261220-b-b69dd6`: the incident's own spellings, bare and
    /// absolute, are denied for every dispatched claude and grok lane.
    /// Falsifier: drop the `extend(service_manager_never_list())` from
    /// either list and the matching assertion fails.
    #[test]
    fn service_manager_denies_reach_claude_specialists_and_grok() {
        let home = Path::new("/home/demo");
        let claude = claude_specialist_launch_args(
            &home.join(".claude"),
            home,
            Path::new("/home/demo/directives"),
            "task",
            Path::new("/projects/demo"),
        );
        let grok = grok_never_list(home);
        for rule in [
            "Bash(launchctl bootout *)",
            "Bash(launchctl bootstrap *)",
            "Bash(launchctl remove *)",
            "Bash(launchctl unload *)",
            "Bash(launchctl load *)",
            "Bash(launchctl submit *)",
            "Bash(launchctl kill *)",
            "Bash(launchctl kickstart *)",
            "Bash(launchctl enable *)",
            "Bash(launchctl disable *)",
            "Bash(launchctl reboot *)",
            "Bash(/bin/launchctl bootout *)",
            "Bash(/bin/launchctl remove *)",
            "Bash(systemctl stop *)",
            "Bash(systemctl start *)",
            "Bash(systemctl restart *)",
            "Bash(systemctl enable *)",
            "Bash(systemctl disable *)",
            "Bash(systemctl mask *)",
            "Bash(systemctl unmask *)",
            "Bash(systemctl edit *)",
            "Bash(systemctl set-environment *)",
            "Bash(systemctl daemon-reload *)",
            "Bash(systemctl kill *)",
            "Bash(/usr/bin/systemctl stop *)",
            "Bash(/bin/systemctl stop *)",
            "Bash(launchd)",
            "Bash(/sbin/launchd *)",
        ] {
            assert!(claude.iter().any(|r| r == rule), "claude lacks {rule}");
            assert!(grok.iter().any(|r| r == rule), "grok lacks {rule}");
        }
    }

    /// Match the exact and trailing argument-wildcard forms generated here.
    /// This models the rule grammar, not a vendor-runtime integration test.
    fn service_rule_matches(rule: &str, command: &str) -> bool {
        let Some(body) = rule
            .strip_prefix("Bash(")
            .and_then(|body| body.strip_suffix(')'))
        else {
            return false;
        };
        if let Some(prefix) = body.strip_suffix(" *") {
            command
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' '))
        } else {
            body == command
        }
    }

    #[test]
    fn service_manager_rules_match_exact_and_absolute_option_before_verb_calls() {
        let home = Path::new("/home/demo");
        let claude = claude_specialist_launch_args(
            &home.join(".claude"),
            home,
            Path::new("/home/demo/directives"),
            "task",
            Path::new("/projects/demo"),
        );
        let grok = grok_never_list(home);
        for rules in [&claude, &grok] {
            let denied =
                |command: &str| rules.iter().any(|rule| service_rule_matches(rule, command));
            for (names, verbs) in [
                (LAUNCHCTL_NAMES, LAUNCHCTL_STATE_CHANGING),
                (SYSTEMCTL_NAMES, SYSTEMCTL_STATE_CHANGING),
            ] {
                for name in names {
                    for verb in verbs {
                        assert!(denied(&format!("{name} {verb}")), "exact {name} {verb}");
                        assert!(
                            denied(&format!("{name} {verb} example")),
                            "arguments {name} {verb}"
                        );
                    }
                }
            }
            for command in [
                "/usr/bin/systemctl --user stop x",
                "/bin/systemctl --user reboot",
                "/bin/launchctl --system reboot",
                "/usr/bin/systemctl",
                "/bin/systemctl",
                "/bin/launchctl",
                "/usr/bin/systemctl --user status x",
            ] {
                assert!(denied(command), "{command}");
            }
            for command in [
                "systemctl status x",
                "systemctl --user status x",
                "launchctl list",
                "systemctl rebooted x",
                "launchctl rebooted",
            ] {
                assert!(!denied(command), "{command}");
            }
        }
    }

    /// Bare read-only queries stay allowed, and the Nexus's own launch never
    /// carries the service-manager denies (it starts the heavy-suite
    /// service with `launchctl kickstart`).
    #[test]
    fn service_manager_denies_spare_queries_and_the_nexus() {
        let rules = service_manager_never_list();
        for query in [
            "print",
            "list",
            "status",
            "show",
            "is-active",
            "cat",
            "help",
        ] {
            assert!(
                !rules.iter().any(|r| r.contains(&format!(" {query} "))),
                "{query}"
            );
        }
        let home = Path::new("/home/demo");
        let launch = claude_orchestrator_launch(
            "claude",
            &home.join(".claude"),
            home,
            Path::new("/home/demo/directives"),
        );
        assert!(!launch.contains("launchctl"), "{launch}");
        assert!(!launch.contains("systemctl"), "{launch}");
        for rule in &rules {
            assert!(rule.starts_with("Bash(") && rule.ends_with(')'), "{rule}");
            assert!(!rule.contains(':'), "{rule}");
        }
    }

    #[test]
    fn grok_never_list_follows_the_given_home_and_never_hardcodes_one() {
        let other = Path::new("/home/other-user");
        for rule in grok_never_list(other) {
            if rule.starts_with("Edit(") || rule.starts_with("Read(") {
                assert!(rule.contains("/home/other-user"), "{rule}");
                assert!(!rule.contains("/home/demo"), "{rule}");
            }
        }
    }

    #[test]
    fn no_grok_rule_contains_a_literal_tilde() {
        // grok matches `~` in a pattern literally, never expanding it.
        for rule in grok_never_list(Path::new("/home/demo")) {
            assert!(!rule.contains('~'), "{rule}");
        }
    }

    #[test]
    fn bash_rm_is_not_fleet_wide_for_grok() {
        // Card `20260913-oracle-e21cb5`: moved to the reader-only list,
        // not ported here (see this module's doc comment).
        assert!(!grok_never_list(Path::new("/home/demo")).contains(&"Bash(rm *)".to_string()));
    }

    #[test]
    fn claude_never_list_matches_the_oracle_verbatim() {
        let home = Path::new("/home/demo");
        let directives_root = Path::new("/home/demo/.config/multiverse/directives");
        assert_eq!(
            claude_never_list(home, directives_root),
            vec![
                "Bash(git push *)",
                "Bash(git stash *)",
                "Bash(sudo *)",
                "Bash(multiverse dispatch *)",
                "Edit(//home/demo/.claude/settings.json)",
                "Edit(//home/demo/.ssh/**)",
                "Edit(//home/demo/.gitconfig)",
                "Edit(//home/demo/.config/multiverse/directives/**)",
            ]
        );
    }

    #[test]
    fn bash_rm_is_not_fleet_wide_for_claude() {
        // Card `20260913-oracle-9828e5`: moved to the reader-only list,
        // not ported here (see this module's doc comment).
        let rules = claude_never_list(Path::new("/home/demo"), Path::new("/home/demo/directives"));
        assert!(!rules.contains(&"Bash(rm *)".to_string()));
    }

    #[test]
    fn no_sed_or_python3_rule_exists_for_claude() {
        // The Oracle's correction: the existing `Edit` path rules already
        // stop `sed -i`/redirects against those exact paths, and a
        // `python3` bypass is uncloseable by any `Bash` rule.
        for rule in claude_never_list(Path::new("/home/demo"), Path::new("/home/demo/directives")) {
            assert!(!rule.contains("sed"), "{rule}");
            assert!(!rule.contains("python3"), "{rule}");
        }
    }

    #[test]
    fn no_claude_rule_is_a_bare_tool_name() {
        // A bare name (`Edit`, `*`) would remove the tool from context
        // entirely; every rule must be scoped.
        for rule in claude_never_list(Path::new("/home/demo"), Path::new("/home/demo/directives")) {
            assert!(rule.contains('(') && rule.ends_with(')'), "{rule}");
        }
    }

    #[test]
    fn no_claude_rule_contains_a_literal_tilde() {
        for rule in claude_never_list(Path::new("/home/demo"), Path::new("/home/demo/directives")) {
            assert!(!rule.contains('~'), "{rule}");
        }
    }

    #[test]
    fn git_add_commit_and_rm_are_not_denied_for_claude() {
        // A Fixer has to commit in its lane — that is the handback path.
        let denied = claude_never_list(Path::new("/home/demo"), Path::new("/home/demo/directives"))
            .join(" ");
        assert!(!denied.contains("git add"));
        assert!(!denied.contains("git commit"));
        assert!(!denied.contains("git rm"));
    }

    #[test]
    fn claude_directives_deny_follows_the_given_directives_root() {
        let home = Path::new("/home/demo");
        let selected = Path::new("/home/demo/fleet/directives");
        assert!(claude_never_list(home, selected)
            .contains(&"Edit(//home/demo/fleet/directives/**)".to_string()));

        let explicit = Path::new("/home/demo/operator-directives");
        assert!(claude_never_list(home, explicit)
            .contains(&"Edit(//home/demo/operator-directives/**)".to_string()));
    }

    #[test]
    fn command_groups_match_the_verified_set_and_omit_tool() {
        assert_eq!(COMMAND_GROUPS.len(), 15);
        assert!(!COMMAND_GROUPS.contains(&"tool"));
        assert!(COMMAND_GROUPS.contains(&"agent"));
        assert!(COMMAND_GROUPS.contains(&"machine"));
    }

    #[test]
    fn integration_name_maps_agy_to_antigravity_cli_and_leaves_others_alone() {
        assert_eq!(integration_name("agy"), "antigravity-cli");
        assert_eq!(integration_name("antigravity"), "antigravity-cli");
        assert_eq!(integration_name("claude"), "claude");
        assert_eq!(integration_name("grok"), "grok");
    }

    #[test]
    fn has_state_integration_follows_the_mapped_name() {
        assert!(has_state_integration("claude"));
        assert!(has_state_integration("agy"));
        assert!(has_state_integration("antigravity"));
        // No `gemini` entry in INTEGRATION_NAMES under any mapped name.
        assert!(!has_state_integration("gemini"));
    }

    #[test]
    fn degraded_and_integration_kinds_partition_agent_kinds_without_overlap() {
        let degraded = degraded_kinds();
        let integrated = integration_kinds();
        assert_eq!(degraded.len() + integrated.len(), AGENT_KINDS.len());
        for kind in &degraded {
            assert!(!has_state_integration(kind));
            assert!(!integrated.contains(kind));
        }
        for kind in &integrated {
            assert!(has_state_integration(kind));
        }
        // `agy` has an integration installed under a different name
        // (`antigravity-cli`), not degraded despite the spelling mismatch.
        assert!(integrated.contains(&"agy"));
    }

    #[test]
    fn grok_reader_never_list_denies_only_rm() {
        assert_eq!(GROK_READER_NEVER_LIST, &["Bash(rm *)"]);
    }

    #[test]
    fn grok_reader_worktrees_deny_names_the_given_project_root_absolutely() {
        let root = Path::new("/projects/demo").join(".multiverse");
        assert_eq!(
            grok_reader_worktrees_deny(Path::new("/projects/demo")),
            format!("Edit({}/**)", root.join("worktrees").display())
        );
    }

    /// Card `20261220-b-cad1b8`: a writer gets exactly the fleet list, each
    /// rule behind its own `--deny`. Falsifier: emit `--deny` once
    /// (claude's variadic shape) or drop the service-manager rules.
    #[test]
    fn grok_writer_launch_args_deny_every_never_list_rule_one_flag_each() {
        let home = Path::new("/home/demo");
        let args = grok_specialist_launch_args(home, "declared", Path::new("/projects/demo"));
        let expected: Vec<String> = grok_never_list(home)
            .into_iter()
            .flat_map(|rule| ["--deny".to_string(), rule])
            .collect();
        assert_eq!(args, expected);
        assert!(args
            .windows(2)
            .any(|w| w == ["--deny", "Bash(launchctl bootout *)"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--deny", "Bash(/bin/launchctl)"]));
        assert!(!args.iter().any(|a| a == "Bash(rm *)"));
        assert!(!args.iter().any(|a| a.contains(".multiverse/worktrees")));
    }

    /// Card `20261220-b-cad1b8`: a reader adds the `rm` and worktrees
    /// denies after the fleet list, matching the claude role cut.
    #[test]
    fn grok_reader_launch_args_add_rm_and_the_worktrees_deny() {
        let home = Path::new("/home/demo");
        let project = Path::new("/projects/demo");
        let args = grok_specialist_launch_args(home, "none", project);
        let writer = grok_specialist_launch_args(home, "declared", project);
        assert_eq!(&args[..writer.len()], writer.as_slice());
        assert_eq!(
            &args[writer.len()..],
            [
                "--deny",
                "Bash(rm *)",
                "--deny",
                &grok_reader_worktrees_deny(project),
            ]
        );
    }

    #[test]
    fn claude_reader_never_list_denies_only_rm() {
        assert_eq!(CLAUDE_READER_NEVER_LIST, &["Bash(rm *)"]);
    }

    #[test]
    fn claude_reader_worktrees_deny_uses_the_doubled_slash_anchor() {
        assert_eq!(
            claude_reader_worktrees_deny(Path::new("/projects/demo")),
            "Edit(//projects/demo/.multiverse/worktrees/**)"
        );
    }

    #[test]
    fn claude_specialist_never_list_blocks_raw_herdr_and_exact_inbox_only() {
        assert!(CLAUDE_SPECIALIST_NEVER_LIST.contains(&"Bash(herdr)"));
        assert!(CLAUDE_SPECIALIST_NEVER_LIST.contains(&"Bash(herdr *)"));
        assert!(CLAUDE_SPECIALIST_NEVER_LIST.contains(&"Bash(multiverse activity inbox)"));
        assert!(!CLAUDE_SPECIALIST_NEVER_LIST.contains(&"Bash(multiverse activity inbox --peek)"));
    }

    #[test]
    fn claude_config_dir_is_default_only_for_home_dot_claude() {
        let home = Path::new("/home/demo");
        assert!(claude_config_dir_is_default(&home.join(".claude"), home));
        assert!(!claude_config_dir_is_default(
            Path::new("/home/demo/PCODE"),
            home
        ));
    }

    #[test]
    fn claude_settings_denies_covers_both_settings_files_under_config_dir() {
        // The doubled leading slash matches `claude_never_list`'s own
        // `Edit(/{absolute_home}/...)` anchor syntax: `config_dir` is
        // already absolute, so `Edit(/{config_dir}/...)` doubles it.
        let denies = claude_settings_denies(Path::new("/home/demo/PCODE"));
        assert_eq!(
            denies,
            vec![
                "Edit(//home/demo/PCODE/settings.json)",
                "Edit(//home/demo/PCODE/settings.local.json)",
            ]
        );
    }

    #[test]
    fn claude_orchestrator_launch_carries_only_edit_rules_plus_settings_denies() {
        let home = Path::new("/home/demo");
        let config_dir = home.join(".claude");
        let directives_root = Path::new("/home/demo/.config/multiverse/directives");
        let launch = claude_orchestrator_launch("claude", &config_dir, home, directives_root);

        assert!(launch.starts_with("claude --disallowedTools "));
        // Every fleet-wide Bash rule is dropped: an Orchestrator runs
        // `multiverse dispatch`, `herdr`, `git push`/`stash`, and `sudo`-free
        // commands every cycle.
        assert!(!launch.contains("Bash("));
        assert!(launch.contains("Edit(//home/demo/.ssh/**)"));
        assert!(launch.contains("Edit(//home/demo/.gitconfig)"));
        assert!(launch.contains(&format!("Edit(/{}/**)", directives_root.display())));
        // Settings denies are config_dir-derived, not re-derived from
        // claude_never_list's own hardcoded `~/.claude/settings.json` rule.
        assert!(launch.contains("Edit(//home/demo/.claude/settings.json)"));
        assert!(launch.contains("Edit(//home/demo/.claude/settings.local.json)"));
    }

    #[test]
    fn claude_specialist_launch_args_writer_on_default_config_dir() {
        let home = Path::new("/home/demo");
        let config_dir = home.join(".claude");
        let directives_root = Path::new("/home/demo/.config/multiverse/directives");
        let project_root = Path::new("/projects/demo");
        let args =
            claude_specialist_launch_args(&config_dir, home, directives_root, "task", project_root);
        assert_eq!(
            &args[..3],
            &[
                CLAUDE_PERMISSION_MODE_FLAG,
                CLAUDE_BYPASS_PERMISSIONS_MODE,
                CLAUDE_DISALLOWED_TOOLS_FLAG
            ]
        );
        // Fleet-wide + specialist rules, but no settings-denies duplicate
        // (default config_dir already covered) and no reader-only rules.
        for rule in claude_never_list(home, directives_root) {
            assert!(args.contains(&rule), "{rule}");
        }
        for rule in CLAUDE_SPECIALIST_NEVER_LIST {
            assert!(args.contains(&rule.to_string()), "{rule}");
        }
        assert!(!args.contains(&"Bash(rm *)".to_string()));
        assert!(!args.iter().any(|a| a.contains(".multiverse/worktrees")));
        assert_eq!(
            args.len(),
            3 + claude_never_list(home, directives_root).len()
                + CLAUDE_SPECIALIST_NEVER_LIST.len()
                + service_manager_never_list().len()
        );
    }

    #[test]
    fn claude_specialist_launch_args_reader_adds_rm_and_worktrees_deny() {
        let home = Path::new("/home/demo");
        let config_dir = home.join(".claude");
        let directives_root = Path::new("/home/demo/directives");
        let project_root = Path::new("/projects/demo");
        let args =
            claude_specialist_launch_args(&config_dir, home, directives_root, "none", project_root);
        assert!(args.contains(&"Bash(rm *)".to_string()));
        assert!(args.contains(&claude_reader_worktrees_deny(project_root)));
    }

    #[test]
    fn claude_specialist_launch_args_non_default_config_dir_adds_settings_denies() {
        let home = Path::new("/home/demo");
        let config_dir = home.join("PCODE");
        let directives_root = Path::new("/home/demo/directives");
        let project_root = Path::new("/projects/demo");
        let args =
            claude_specialist_launch_args(&config_dir, home, directives_root, "task", project_root);
        for rule in claude_settings_denies(&config_dir) {
            assert!(args.contains(&rule), "{rule}");
        }
    }

    #[test]
    fn claude_orchestrator_launch_shell_quotes_a_command_with_spaces() {
        let home = Path::new("/home/demo");
        let launch = claude_orchestrator_launch(
            "claude --model opus",
            &home.join(".claude"),
            home,
            Path::new("/home/demo/directives"),
        );
        assert!(launch.starts_with("'claude --model opus' --disallowedTools"));
    }
}
