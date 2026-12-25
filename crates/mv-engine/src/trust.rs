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
            "Edit(/{})",
            home.join(".claude").join("settings.json").display()
        ),
        format!("Edit(/{})", home.join(".ssh").join("**").display()),
        format!("Edit(/{})", home.join(".gitconfig").display()),
        format!("Edit(/{}/**)", directives_root.display()),
    ]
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
        "Edit(/{}/**)",
        project_root.join(".multiverse").join("worktrees").display()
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
        .map(|name| format!("Edit(/{})", config_dir.join(name).display()))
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

/// Read-only commands a dispatched critic or scout runs without a prompt
/// (task `20261225-builder-ee8c65`): those seats sat 18-40 minutes on
/// prompts for reads such as `git grep x | head`. Both vendors check every
/// segment of a pipe on its own, so a pipe made only of these needs no rule
/// of its own.
///
/// Prefix rules cannot see options: `sed -n -i` and `git diff --output=<file>`
/// match too. `docs/configuration.md` lists what each vendor still checks.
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
    "sed -n",
];

/// Claude's allow lever (`claude --help`: `--allowedTools <tools...>`),
/// variadic like [`CLAUDE_DISALLOWED_TOOLS_FLAG`].
pub const CLAUDE_ALLOWED_TOOLS_FLAG: &str = "--allowedTools";

/// Grok's allow lever (`grok --help`: `--allow <RULE>`), one rule per flag
/// like [`GROK_DENY_FLAG`].
pub const GROK_ALLOW_FLAG: &str = "--allow";

/// The [`READ_ONLY_COMMANDS`] allow arguments a dispatched seat's launch
/// carries after its deny arguments. Cut on `role`, not `write_scope`:
/// a council seat is a reader too and gets nothing, like every role but
/// [`Role::Critic`] and [`Role::Scout`]. Both vendors evaluate a matching
/// deny before any allow, whatever the order of the flags.
///
/// - `claude`: `Bash(<command> *)`, which also matches the bare command.
/// - `grok`: `Bash(<command> *)` needs an argument, so the bare command has
///   its own rule. It is written as a glob (`Bash([l]s)`) because Grok
///   documents a plain `Bash(ls)` as a prefix with no word boundary, which
///   would allow `lsof`, and `Bash(git diff)` would allow `git difftool`.
/// - Any other kind gets nothing. Codex has no per-launch command rule, and
///   its `fleet` profile already runs a sandboxed read without asking.
pub fn read_only_allow_launch_args(kind: &str, role: Role) -> Vec<String> {
    if !matches!(role, Role::Critic | Role::Scout) {
        return Vec::new();
    }
    match kind {
        "claude" => std::iter::once(CLAUDE_ALLOWED_TOOLS_FLAG.to_string())
            .chain(
                READ_ONLY_COMMANDS
                    .iter()
                    .map(|command| format!("Bash({command} *)")),
            )
            .collect(),
        "grok" => READ_ONLY_COMMANDS
            .iter()
            .flat_map(|command| {
                let (first, rest) = command.split_at(1);
                [
                    format!("Bash({command} *)"),
                    format!("Bash([{first}]{rest})"),
                ]
            })
            .flat_map(|rule| [GROK_ALLOW_FLAG.to_string(), rule])
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Task `20261225-builder-ee8c65`: the exact rules, spelled out so a
    /// change to [`READ_ONLY_COMMANDS`] or to a vendor's syntax shows here.
    #[test]
    fn critics_and_scouts_get_exactly_the_read_only_allow_rules() {
        let claude = [
            "--allowedTools",
            "Bash(grep *)",
            "Bash(rg *)",
            "Bash(git grep *)",
            "Bash(git show *)",
            "Bash(git diff *)",
            "Bash(git log *)",
            "Bash(git status *)",
            "Bash(git rev-parse *)",
            "Bash(cat *)",
            "Bash(head *)",
            "Bash(tail *)",
            "Bash(wc *)",
            "Bash(ls *)",
            "Bash(sed -n *)",
        ];
        let grok: Vec<&str> = [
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
            "Bash(sed -n *)",
            "Bash([s]ed -n)",
        ]
        .into_iter()
        .flat_map(|rule| ["--allow", rule])
        .collect();
        for role in [Role::Critic, Role::Scout] {
            assert_eq!(read_only_allow_launch_args("claude", role), claude);
            assert_eq!(read_only_allow_launch_args("grok", role), grok);
            for kind in ["codex", "agy", "antigravity", "gemini"] {
                assert!(read_only_allow_launch_args(kind, role).is_empty(), "{kind}");
            }
        }
    }

    /// Falsifier: cut on `write_scope` instead of role and the council,
    /// a reader, gets the allow rules.
    #[test]
    fn no_other_role_gets_a_read_only_allow_rule() {
        for role in Role::ALL {
            if matches!(role, Role::Critic | Role::Scout) {
                continue;
            }
            for kind in ["claude", "grok", "codex"] {
                assert!(
                    read_only_allow_launch_args(kind, role).is_empty(),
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

    #[test]
    fn grok_never_list_matches_the_oracle_verbatim() {
        let home = Path::new("/home/demo");
        assert_eq!(
            grok_oracle_never_list(home),
            vec![
                "Bash(git push)",
                "Bash(git stash)",
                "Bash(sudo *)",
                "Bash(herdr)",
                "Bash(herdr *)",
                "Edit(/home/demo/.grok/config.toml)",
                "Edit(/home/demo/.ssh/**)",
                "Read(/home/demo/.ssh/**)",
                "Edit(/home/demo/.gitconfig)",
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
        assert_eq!(
            grok_reader_worktrees_deny(Path::new("/projects/demo")),
            "Edit(/projects/demo/.multiverse/worktrees/**)"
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
                "Edit(/projects/demo/.multiverse/worktrees/**)",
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
