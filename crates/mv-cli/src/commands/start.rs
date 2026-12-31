//! `multiverse start [projects...] [--all] [--reseed] [--dashboard]`: open
//! a Nexus pane per selected project, reusing one already open, with an
//! interactive seat.
//!
//! Ported from Python's `cli.cmd_start`. The Herdr-facing half (workspace
//! create/close, launching the seat, naming it, and landing its seed
//! prompt) lives in `mv_engine::fleet_start`, which this file calls
//! through `mv_engine::runner::{Herdr, ProcessHerdr}` — the same seam
//! `mv-engine`'s own `runner`/`council` modules use, and the reason this
//! crate can now reach Herdr at all without depending on `mv-herdr`
//! directly (architecture.md routes Herdr access through `mv-engine`).
//!
//! `--reseed` on a project whose workspace is already open re-points the
//! live session when the seed is stale, or when an earlier re-point never
//! landed (`nexus_seed::repoint_is_owed`), and skips a current seed with
//! nothing owed. Card
//! `20261102-b-a01bbc`'s `FleetState::orchestrator_agent` finds the named
//! agent's pane by identity, a blocked/dialog state is reported rather
//! than typed into, and a clear one is re-seeded through
//! `mv_engine::runner::deliver_prompt_to`'s own retry-with-probe landing
//! confirmation (card `20261102-b-38b78a`).
//!
//! Claude interactive seats use `mv_engine::trust::claude_orchestrator_launch`
//! for their pane script; summaries retain the bare configured command.
//!
//! The per-project `start.lock` around check-then-create (with a
//! fresh `workspace list`/`pane list` taken under that lock) and the
//! `--dashboard` tab (`cli.cmd_start` / `_ensure_dashboard_tab`) are
//! ported. Deduping `wanted` still guards a single process naming the
//! same project twice in one invocation (task `20261103-fixer-5a1736`).
//!
//! Windows refuses every start before Herdr is asked or a file is written: the
//! line typed into a Nexus pane is POSIX shell, and `mv-engine` starts no agent
//! there yet.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::ArgMatches;
use mv_config::load::{
    Account, Config, DashboardTab, FallbackPolicy as ConfigFallbackPolicy, Project, ReviewPolicy,
};
use mv_config::roles::Role;
use mv_engine::fleet_start::{
    find_orchestrator_agent, nexus_agent_name, nexus_legacy_agent_name, FleetState, LiveAgent,
};
use mv_engine::mv_herdr::argv;
use mv_engine::mv_herdr::envelope::CommandResult;
use mv_engine::nexus_seed::{self, DispatchableRole, SeedContext, SeedRole};
use mv_engine::runner::{Herdr, ProcessHerdr, Timing};
use mv_engine::selector;
use mv_engine::selector::LocalLivenessProbe as _;
use mv_state::activity::HUB_PROJECT_NAME;
use sha2::{Digest, Sha256};

use super::doctor::{project_path, resolve_config_path, state_dir_from_config};
use super::{is_retired_role_key_error, MIGRATE_FIX_LINE};
use crate::exit::{Failure, ERROR, NEEDS_CONFIG};

/// Print a config-load failure for `run`'s own `println`-then-`Reported`
/// pattern (shared with `add`/`check`/`new`/`stop`, but this file owns
/// only this call site — card `20261102-b-4a5e3c`). On the one refusal
/// that names a retired, unmigrated role key, name the fix instead of
/// the generic "run doctor" pointer: an operator on a Python-era config
/// needs `multiverse config migrate`, not a readiness check that cannot
/// get past the same refusal.
fn print_config_load_error(message: &str) {
    println!("config error: {message}");
    if is_retired_role_key_error(message) {
        println!("{MIGRATE_FIX_LINE}");
    } else {
        println!("Run `multiverse doctor` for a full readiness check.");
    }
}

/// Same fix, for [`start_one_by_path`]'s `Result<_, String>` boundary:
/// its caller (`new.rs`) prints the string itself, so the line has to
/// live inside the message rather than beside a `println!`.
fn config_load_error_message(message: String) -> String {
    if is_retired_role_key_error(&message) {
        format!("{message}\n{MIGRATE_FIX_LINE}")
    } else {
        message
    }
}

/// The refusal for launching `name`'s Nexus while its roster names a retired
/// role key, with the migrate line under it, or `None` when not blocked.
pub(crate) fn blocked_launch_refusal(config: &Config, name: &str) -> Option<String> {
    config
        .blocked_project_refusal(name)
        .map(|refusal| format!("{refusal}\n{MIGRATE_FIX_LINE}"))
}

/// Drop blocked projects from `wanted` and print a skip line for each.
/// Returns whether any were dropped.
fn skip_blocked_wanted(config: &Config, wanted: &mut Vec<String>) -> bool {
    let blocked: Vec<String> = wanted
        .iter()
        .filter(|name| config.blocked_projects.contains_key(*name))
        .cloned()
        .collect();
    if blocked.is_empty() {
        return false;
    }
    wanted.retain(|name| !config.blocked_projects.contains_key(name));
    for name in &blocked {
        if let Some(refusal) = blocked_launch_refusal(config, name) {
            println!("  {name:<20} skipped — {refusal}");
        }
    }
    true
}

const HERDR_TIMEOUT: Duration = Duration::from_secs(30);

const UNKNOWN_CWD_HINT: &str = "hint: run `multiverse start` from inside a registered project \
    to start or focus it, or register this directory with `multiverse add .`";

/// `herdr agent focus <target>`: switch Herdr's focus to the live Nexus
/// agent's pane (switching workspace/tab if needed). Built locally because
/// `mv-herdr` is outside this task's write scope; matches `argv::agent_get`'s
/// `--` guard for dash-leading targets.
fn agent_focus_command(target: &str) -> argv::HerdrCommand {
    let mut cmd_argv = vec![argv::herdr_binary(), "agent".into(), "focus".into()];
    if target.starts_with('-') && target != "-" {
        cmd_argv.push("--".into());
    }
    cmd_argv.push(target.into());
    argv::HerdrCommand {
        argv: cmd_argv,
        purpose: format!("focus agent {target}"),
        stdin: None,
        expects_json: false,
        is_herdr: true,
    }
}

/// `herdr workspace focus <workspace_id>`: switch Herdr's focus to an open
/// project workspace when no interactive Nexus agent is configured to focus
/// by agent identity. Built locally because `mv-herdr` is outside this
/// task's write scope.
fn workspace_focus_command(workspace_id: &str) -> argv::HerdrCommand {
    let mut cmd_argv = vec![argv::herdr_binary(), "workspace".into(), "focus".into()];
    if workspace_id.starts_with('-') && workspace_id != "-" {
        cmd_argv.push("--".into());
    }
    cmd_argv.push(workspace_id.into());
    argv::HerdrCommand {
        argv: cmd_argv,
        purpose: format!("focus workspace {workspace_id}"),
        stdin: None,
        expects_json: false,
        is_herdr: true,
    }
}

/// Resolve `cwd` to the registered project that owns it, using longest-prefix
/// canonical-path containment (`super::project_for_path`). When `cwd` is the
/// hub project's home directory (which `mv-config` defaults to
/// `<state dir>/home` when `[projects.multiverse]` omits `path`), this
/// resolves to `"multiverse"`.
fn resolve_cwd_project(config: &Config, cwd: &Path) -> Option<String> {
    let canonical = super::canonical(cwd).ok()?;
    super::project_for_path(config, &canonical).map(|(name, _)| name.to_owned())
}

/// Format today's configured-projects listing plus a one-line hint when bare
/// `multiverse start` is run outside any registered project.
fn format_project_listing(config: &Config, fleet: &FleetState) -> String {
    let mut lines = vec!["Configured projects:".to_string()];
    let mut names: Vec<&String> = config.projects.keys().collect();
    names.sort();
    for name in names {
        let project = &config.projects[name];
        let status = match project_path(project) {
            Some(path) if fleet.is_open(name, path) => "open",
            _ => "not open",
        };
        lines.push(format!("  {name:<20} {status}"));
    }
    lines.push("name the projects to start, or use --all".to_string());
    lines.push(UNKNOWN_CWD_HINT.to_string());
    lines.join("\n")
}

/// Card `20261204-b-ccb42c`: for a bare `multiverse start` that resolved
/// `cwd` to `project`, if its Nexus pane (or workspace, when no interactive
/// seat is configured) is already open, focus/switch to it instead of
/// erroring, listing, or creating a duplicate pane. Returns `None` when the
/// project is not open (or its interactive Nexus session is dead and needs
/// `launch_project`'s refresh/re-point path), so the caller falls through to
/// `launch_project` unchanged.
#[allow(clippy::too_many_arguments)]
fn focus_if_open<H: Herdr>(
    herdr: &mut H,
    config: &Config,
    config_path: &Path,
    project: &Project,
    path: &Path,
    seat_account: Option<&Account>,
    fleet: &FleetState,
    dashboard: bool,
) -> Option<Outcome> {
    let name = &project.name;
    if !fleet.is_open(name, path) {
        return None;
    }
    let workspace_id = fleet.workspace_id(name, path);
    let (seat, short) = naming_parts(project, seat_account);
    let live_nexus =
        seat_account.and_then(|_| find_orchestrator_agent(fleet, name, path, seat, short));
    // Mirror `launch_project`'s `orchestrator_dead` check: if an interactive
    // seat is configured but no live Nexus agent is in the roster, let
    // `launch_project` handle seed refresh / re-point rather than focusing a
    // dead workspace.
    if seat_account.is_some() && live_nexus.is_none() {
        return None;
    }
    let focus_result = match (&live_nexus, workspace_id.as_deref()) {
        (Some((agent_name, live)), _) => {
            match herdr.call(&agent_focus_command(agent_name), HERDR_TIMEOUT) {
                Ok(result) if result.ok() => Ok(format!(
                    "  {name:<20} focused ({agent_name}, pane {})",
                    live.pane_id
                )),
                Ok(result) => Err(format!(
                    "  {name:<20} FAILED — could not focus {agent_name}: {}",
                    result.message()
                )),
                Err(error) => Err(format!(
                    "  {name:<20} FAILED — could not focus {agent_name}: {error}"
                )),
            }
        }
        (None, Some(ws_id)) => match herdr.call(&workspace_focus_command(ws_id), HERDR_TIMEOUT) {
            Ok(result) if result.ok() => Ok(format!("  {name:<20} focused (workspace {ws_id})")),
            Ok(result) => Err(format!(
                "  {name:<20} FAILED — could not focus workspace {ws_id}: {}",
                result.message()
            )),
            Err(error) => Err(format!(
                "  {name:<20} FAILED — could not focus workspace {ws_id}: {error}"
            )),
        },
        (None, None) => return None,
    };
    match focus_result {
        Ok(base_message) => {
            let message = if dashboard {
                if project.name == HUB_PROJECT_NAME {
                    with_home_board(
                        herdr,
                        config,
                        config_path,
                        project,
                        path,
                        workspace_id.as_deref(),
                        true,
                        base_message,
                    )
                } else {
                    maybe_dashboard(
                        herdr,
                        config,
                        config_path,
                        project,
                        path,
                        workspace_id.as_deref(),
                        true,
                        base_message,
                    )
                }
            } else {
                base_message
            };
            Some(Outcome::Idle { message })
        }
        Err(message) => Some(Outcome::Failed { message }),
    }
}

/// `accounts._routing_log_lock_path`: the same `routing.log.lock` every
/// other project-level transaction holds (`accounts._project_lock`). For the
/// hub project, migrates any legacy layout into `.multiverse/mail/` first.
fn project_lock_path(project_root: &Path, is_hub: bool) -> std::io::Result<PathBuf> {
    if is_hub {
        Ok(mv_state::log::migrate_hub_mail(project_root)?
            .join(mv_state::log::ROUTING_LOG_LOCK_FILENAME))
    } else {
        mv_state::log::routing_log_lock_path(project_root, false)
    }
}

/// Sibling of `routing.log.lock`. Serializes concurrent `start <project>`
/// runs without blocking ordinary log writers across workspace create.
pub(crate) fn start_lock_path(project_root: &Path, is_hub: bool) -> std::io::Result<PathBuf> {
    Ok(project_lock_path(project_root, is_hub)?.with_file_name("start.lock"))
}

/// `config.dashboard_for` (`config.py:1623-1627`): `--dashboard` is the
/// operator override; otherwise `[board].dashboard_tab` (bool, or the
/// empty-by-default project list, decided change 3 `20261108-b-81cb2b`)
/// decides per project. For an ordinary project, `true` opens a watching
/// `dashboard` tab; for the `multiverse` hub (card `20261204-b-cf3d98`),
/// `true` opts its `board` tab/pane into `--watch`, while `false` (the
/// default) runs the hub board once without `--watch`.
fn dashboard_for(flag: bool, config: &Config, project_name: &str) -> bool {
    if flag {
        return true;
    }
    match &config.board.dashboard_tab {
        DashboardTab::Enabled(enabled) => *enabled,
        DashboardTab::Projects(names) => names.iter().any(|name| name == project_name),
    }
}

fn posix_quote(value: &str) -> String {
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'/' | b'-' | b'_' | b':'))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn with_extra_lines(mut message: String, lines: Vec<String>) -> String {
    for line in lines {
        message.push('\n');
        message.push_str(&line);
    }
    message
}

/// Pure script-render for the dashboard tab watcher's `pane run` command.
/// Extracted so tests can drive it with a literal invocation directly,
/// instead of mutating `MULTIVERSE_INVOCATION` — a process-global — to
/// steer production code through it.
///
/// Does not pass `--color` / `--no-color`. The board process decides:
/// Auto follows the pane's own `TERM`/`COLORTERM` (Herdr exports a
/// confirmed color terminal), and `NO_COLOR`, `--color always`, or
/// `[board].color = true` still apply. Baking either flag into this
/// script would override those choices.
fn dashboard_tab_script(invocation: &str, config_path: &Path, target: &str) -> String {
    format!(
        "{invocation} --config {} board {target} --watch",
        posix_quote(&config_path.display().to_string())
    )
}

/// Pure script-render for the hub's read-only board. One-shot by default
/// (no `--watch`); passes `--watch` only when explicitly requested via
/// `start --dashboard` or `[board].dashboard_tab`. See [`dashboard_tab_script`].
fn home_board_script(invocation: &str, config_path: &Path, watch: bool) -> String {
    let watch_flag = if watch { " --watch" } else { "" };
    format!(
        "{invocation} --config {} board --all{watch_flag} --read-only",
        posix_quote(&config_path.display().to_string())
    )
}

/// Card `20261124-b-258fad`: Herdr refuses to type a line of 1024 bytes or
/// more, so a board-tab script that long is reported, never sent.
fn overlong_pane_run(script: &str) -> String {
    format!(
        "script is {} bytes; Herdr refuses a typed line of {} bytes or more",
        script.len(),
        argv::PANE_RUN_LINE_LIMIT
    )
}

/// Whether `listed_tabs` (`tab list --workspace <workspace_id>`) has at least
/// one tab labelled `label` that is backed by a live pane in `listed_panes`
/// (`pane list --workspace <workspace_id>`). A tab whose `pane_count` is `0`,
/// or whose `tab_id` appears on no live pane in `listed_panes` (with a
/// non-empty `pane_id`), is stale — its pane is gone and must be reopened
/// rather than reported as already open (card `20261204-b-cf3d98`).
fn has_live_labeled_tab(
    listed_tabs: &CommandResult,
    listed_panes: &CommandResult,
    workspace_id: &str,
    label: &str,
) -> bool {
    let tabs = listed_tabs
        .payload
        .as_ref()
        .and_then(|payload| payload.get("result"))
        .and_then(|result| result.get("tabs"))
        .and_then(|tabs| tabs.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let panes = listed_panes
        .payload
        .as_ref()
        .and_then(|payload| payload.get("result"))
        .and_then(|result| result.get("panes"))
        .and_then(|panes| panes.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    tabs.iter().any(|tab| {
        let label_ok = tab.get("label").and_then(|v| v.as_str()) == Some(label);
        let ws_ok = tab
            .get("workspace_id")
            .and_then(|v| v.as_str())
            .is_none_or(|ws| ws == workspace_id);
        if !label_ok || !ws_ok {
            return false;
        }
        if tab.get("pane_count").and_then(|v| v.as_u64()) == Some(0) {
            return false;
        }
        let tab_id = tab
            .get("tab_id")
            .and_then(|v| v.as_str())
            .filter(|id| !id.is_empty());
        panes.iter().any(|pane| {
            let pane_ok = pane
                .get("pane_id")
                .and_then(|v| v.as_str())
                .is_some_and(|id| !id.is_empty());
            let pane_ws_ok = pane
                .get("workspace_id")
                .and_then(|v| v.as_str())
                .is_none_or(|ws| ws == workspace_id);
            if !pane_ok || !pane_ws_ok {
                return false;
            }
            match tab_id {
                Some(tid) => pane.get("tab_id").and_then(|v| v.as_str()) == Some(tid),
                None => pane.get("label").and_then(|v| v.as_str()) == Some(label),
            }
        })
    })
}

/// Shared create-if-absent tab logic behind both `ensure_dashboard_tab`
/// and the hub's `ensure_home_board_tab`: the same per-workspace lock
/// (covering list/create only, matching Python — the caller's own
/// `pane run` happens after it is released), `tab_list`, live-pane check
/// via `pane_list` when a tab labelled `label` exists (so a stale tab record
/// whose pane is gone is reopened instead of reported as already open), and
/// `tab_create` otherwise. When `rename_pane` is `true`, also renames the
/// new tab's root pane to `label` so both tab and pane share the name.
fn ensure_tab(
    herdr: &mut impl Herdr,
    path: &Path,
    workspace_id: &str,
    label: &str,
    rename_pane: bool,
    env: &[(&str, &str)],
) -> Result<String, Vec<String>> {
    let created = {
        // Hash the workspace id into a fixed-length, filesystem-safe key so
        // the lock file name never has to carry the id's own raw characters.
        let mut hasher = Sha256::new();
        hasher.update(workspace_id.as_bytes());
        let key: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let lock_path = path.join(".multiverse").join(format!("{label}-{key}.lock"));
        let _lock = match mv_core::lock::acquire_default(&lock_path, label) {
            Ok(guard) => guard,
            Err(error) => {
                return Err(vec![format!("      {label} tab unavailable: {error}")]);
            }
        };
        let listed = match herdr.call(&argv::tab_list(Some(workspace_id)), HERDR_TIMEOUT) {
            Ok(result) if result.ok() => result,
            Ok(result) => {
                return Err(vec![format!(
                    "      {label} tab unavailable: {}",
                    result.message()
                )]);
            }
            Err(error) => {
                return Err(vec![format!("      {label} tab unavailable: {error}")]);
            }
        };
        let existing = listed
            .payload
            .as_ref()
            .and_then(|payload| payload.get("result"))
            .and_then(|result| result.get("tabs"))
            .and_then(|tabs| tabs.as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let has_candidate_tab = existing.iter().any(|tab| {
            tab.get("label").and_then(|v| v.as_str()) == Some(label)
                && tab
                    .get("workspace_id")
                    .and_then(|v| v.as_str())
                    .is_none_or(|ws| ws == workspace_id)
                && tab.get("pane_count").and_then(|v| v.as_u64()) != Some(0)
        });
        if has_candidate_tab {
            let panes = match herdr.call(&argv::pane_list(Some(workspace_id)), HERDR_TIMEOUT) {
                Ok(result) if result.ok() => result,
                Ok(result) => {
                    return Err(vec![format!(
                        "      {label} tab unavailable: {}",
                        result.message()
                    )]);
                }
                Err(error) => {
                    return Err(vec![format!("      {label} tab unavailable: {error}")]);
                }
            };
            if has_live_labeled_tab(&listed, &panes, workspace_id, label) {
                return Err(vec![format!("      {label} tab already open")]);
            }
        }
        let create = argv::tab_create(workspace_id, path, label, env, false);
        match herdr.call(&create, HERDR_TIMEOUT) {
            Ok(result) => result,
            Err(error) => {
                return Err(vec![format!("      {label} tab FAILED — {error}")]);
            }
        }
    };
    if !created.ok() {
        return Err(vec![format!(
            "      {label} tab FAILED — {}",
            created.message()
        )]);
    }
    let pane = created
        .payload
        .as_ref()
        .and_then(|payload| payload.get("result"))
        .and_then(|result| result.get("root_pane"))
        .and_then(|pane| pane.get("pane_id"))
        .and_then(|id| id.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            vec![format!(
                "      {label} tab created, but its pane was not returned"
            )]
        })?;
    if rename_pane {
        // Best-effort: name the pane to match the tab (`board`) without
        // blocking the board command if an older Herdr rejects the rename.
        let _ = herdr.call(&argv::pane_rename(&pane, label), HERDR_TIMEOUT);
    }
    Ok(pane)
}

/// `cli._ensure_dashboard_tab` (`cli.py:5331-5377`): create-if-absent one
/// unfocused `dashboard` tab, then `pane run` the board watcher.
fn ensure_dashboard_tab(
    herdr: &mut impl Herdr,
    config_path: &Path,
    project: &Project,
    path: &Path,
    workspace_id: &str,
) -> Vec<String> {
    let pane = match ensure_tab(
        herdr,
        path,
        workspace_id,
        "dashboard",
        false,
        &[(mv_state::nexus_claim::TOKEN_ENV, "")],
    ) {
        Ok(pane) => pane,
        Err(lines) => return lines,
    };
    let target = if project.name == "multiverse" {
        "--all".to_string()
    } else {
        posix_quote(&project.name)
    };
    let script = dashboard_tab_script(&nexus_seed::multiverse_invocation(), config_path, &target);
    if !argv::pane_run_fits(&script) {
        return vec![format!(
            "      dashboard tab created, but watch failed: {}",
            overlong_pane_run(&script)
        )];
    }
    match herdr.call(&argv::pane_run(&pane, &script), HERDR_TIMEOUT) {
        Ok(result) if result.ok() => vec!["      dashboard tab running".to_string()],
        Ok(result) => vec![format!(
            "      dashboard tab created, but watch failed: {}",
            result.message()
        )],
        Err(error) => vec![format!(
            "      dashboard tab created, but watch failed: {error}"
        )],
    }
}

/// Hub board tab (card `20261204-b-cf3d98`): create-if-absent unfocused
/// `board` tab whose root pane is also named `board`, running
/// `board --all --read-only` once by default (no `--watch`), or with
/// `--watch` only when explicitly requested via `start --dashboard` or
/// `[board].dashboard_tab`. Because it runs inside a normal shell pane
/// rather than a standalone plugin pane, quitting `--watch` with `q`
/// returns to the shell instead of closing the pane or tab, and a stale
/// tab record whose pane is gone is detected and reopened.
fn ensure_home_board_tab(
    herdr: &mut impl Herdr,
    config_path: &Path,
    path: &Path,
    workspace_id: &str,
    watch: bool,
) -> Vec<String> {
    let pane = match ensure_tab(
        herdr,
        path,
        workspace_id,
        "board",
        true,
        &[(mv_state::nexus_claim::TOKEN_ENV, "")],
    ) {
        Ok(pane) => pane,
        Err(lines) => return lines,
    };
    let script = home_board_script(&nexus_seed::multiverse_invocation(), config_path, watch);
    if !argv::pane_run_fits(&script) {
        return vec![format!(
            "      board tab created, but board failed: {}",
            overlong_pane_run(&script)
        )];
    }
    match herdr.call(&argv::pane_run(&pane, &script), HERDR_TIMEOUT) {
        Ok(result) if result.ok() => vec!["      board tab running".to_string()],
        Ok(result) => vec![format!(
            "      board tab created, but board failed: {}",
            result.message()
        )],
        Err(error) => vec![format!(
            "      board tab created, but board failed: {error}"
        )],
    }
}

/// The hub's `board` tab/pane is ensured on every `start multiverse` (and on
/// bare `start --dashboard` from the hub home dir), not only when its
/// workspace is freshly created — a user whose board pane is gone gets it
/// back on the next start. Runs one-shot by default and adds `--watch` only
/// when `dashboard_for(dashboard, config, &project.name)` is true.
#[allow(clippy::too_many_arguments)]
fn with_home_board(
    herdr: &mut impl Herdr,
    config: &Config,
    config_path: &Path,
    project: &Project,
    path: &Path,
    workspace_id: Option<&str>,
    dashboard: bool,
    message: String,
) -> String {
    if project.name != HUB_PROJECT_NAME {
        return message;
    }
    let Some(workspace_id) = workspace_id.filter(|id| !id.is_empty()) else {
        return message;
    };
    let watch = dashboard_for(dashboard, config, &project.name);
    with_extra_lines(
        message,
        ensure_home_board_tab(herdr, config_path, path, workspace_id, watch),
    )
}

#[allow(clippy::too_many_arguments)]
fn maybe_dashboard(
    herdr: &mut impl Herdr,
    config: &Config,
    config_path: &Path,
    project: &Project,
    path: &Path,
    workspace_id: Option<&str>,
    dashboard: bool,
    message: String,
) -> String {
    // The hub's board is handled by `with_home_board` / `ensure_home_board_tab`
    // (a `board` tab+pane, one-shot by default, `--watch` only when opted in).
    if project.name == HUB_PROJECT_NAME {
        return message;
    }
    let Some(workspace_id) = workspace_id.filter(|id| !id.is_empty()) else {
        return message;
    };
    if !dashboard_for(dashboard, config, &project.name) {
        return message;
    }
    with_extra_lines(
        message,
        ensure_dashboard_tab(herdr, config_path, project, path, workspace_id),
    )
}

/// Whether every path in `paths` resolves under a system temp directory.
/// Ported from Python's `herdr.projects_are_temporary`.
fn projects_are_temporary<'a>(paths: impl Iterator<Item = &'a Path>) -> bool {
    let resolved: Vec<_> = paths
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .collect();
    if resolved.is_empty() {
        return false;
    }
    let roots: Vec<_> = [
        std::env::temp_dir(),
        Path::new("/tmp").to_path_buf(),
        Path::new("/private/tmp").to_path_buf(),
        Path::new("/var/folders").to_path_buf(),
        Path::new("/private/var/folders").to_path_buf(),
    ]
    .into_iter()
    .filter_map(|path| std::fs::canonicalize(&path).ok().or(Some(path)))
    .collect();
    resolved.iter().all(|path| {
        roots
            .iter()
            .any(|root| path == root || path.starts_with(root))
    })
}

/// Refuse to touch Herdr at all when every configured project is under a
/// temp directory, unless the operator opted in — Python's
/// `herdr.temporary_projects_refusal`.
fn temporary_projects_refusal<'a>(paths: impl Iterator<Item = &'a Path>) -> Option<String> {
    temporary_projects_refusal_with(
        paths,
        std::env::var("MULTIVERSE_ALLOW_TEMP_PROJECTS").as_deref() == Ok("1"),
    )
}

fn temporary_projects_refusal_with<'a>(
    paths: impl Iterator<Item = &'a Path>,
    allow_temp: bool,
) -> Option<String> {
    if allow_temp {
        return None;
    }
    if !projects_are_temporary(paths) {
        return None;
    }
    Some(
        "refusing to create workspaces or start agents: every configured project path is \
         under a temporary directory. Set MULTIVERSE_ALLOW_TEMP_PROJECTS=1 only for an \
         intentional test run."
            .to_string(),
    )
}

/// Seat short and project short for [`nexus_agent_name`]: Python's
/// `agent_name(..., seat=account.short, short=project.short)`. An
/// absent interactive seat is the empty string, matching a call with
/// `seat=""`.
fn naming_parts<'a>(project: &'a Project, seat: Option<&'a Account>) -> (&'a str, &'a str) {
    (
        seat.map(|account| account.short.as_str()).unwrap_or(""),
        project.short.as_deref().unwrap_or(""),
    )
}

/// The Nexus pane's sidebar title — Python's `orchestrator.pane_label`
/// (`orchestrator.py:91-117`), the same `agent · command · model · seat ·
/// role task_id` builder [`mv_engine::runner::pane_label`] uses for a
/// dispatched lane, with the project name standing in for a lane's task id
/// (a Nexus is not a Card). Best-effort, like Python's own: an unresolved
/// model reads as empty rather than refusing — this only decorates a title,
/// never gates the launch.
fn orchestrator_pane_label(
    config: &Config,
    project: &Project,
    account: &Account,
    agent_name: &str,
    launch_command: &str,
) -> String {
    let model = nexus_model(config, account);
    format!(
        "{agent_name} · {launch_command} · {model} · {} · {} {}",
        account.name,
        Role::Nexus.config_key(),
        project.name
    )
}

/// The Nexus seat's model: the account's own `model`, else
/// `roles.nexus.models.<kind>`, else empty — the order dispatch's
/// `model_for_account` uses, without its refusal.
fn nexus_model(config: &Config, account: &Account) -> String {
    account.model.clone().unwrap_or_else(|| {
        config
            .roles
            .get(&Role::Nexus)
            .and_then(|settings| settings.models.get(&account.kind).cloned())
            .unwrap_or_default()
    })
}

/// Python `DISPATCHABLE_ROLES` (`roles.py:170-179`): every role except
/// Nexus (the seed's own reader) and Council (its own subcommand).
fn seed_role(role: Role) -> Option<SeedRole> {
    match role {
        Role::Nexus | Role::Council => None,
        Role::Scout => Some(SeedRole::Scout),
        Role::Builder => Some(SeedRole::Builder),
        Role::Archivist => Some(SeedRole::Archivist),
        Role::Critic => Some(SeedRole::Critic),
        Role::Seer => Some(SeedRole::Seer),
        Role::Artisan => Some(SeedRole::Artisan),
        Role::Watcher => Some(SeedRole::Watcher),
    }
}

/// `load::default_on_exhausted` is private in `mv-config`; this copy
/// matches that table so a missing `[roles.X]` still walks with the
/// same policy a real dispatch would.
fn default_on_exhausted(role: Role) -> ConfigFallbackPolicy {
    match role {
        Role::Nexus => ConfigFallbackPolicy::Warn,
        Role::Seer | Role::Critic => ConfigFallbackPolicy::Queue,
        Role::Council => ConfigFallbackPolicy::Shrink,
        Role::Builder | Role::Artisan => ConfigFallbackPolicy::DegradeOnce,
        Role::Scout | Role::Archivist | Role::Watcher => ConfigFallbackPolicy::Degrade,
    }
}

fn to_selector_policy(policy: ConfigFallbackPolicy) -> selector::FallbackPolicy {
    match policy {
        ConfigFallbackPolicy::Degrade => selector::FallbackPolicy::Degrade,
        ConfigFallbackPolicy::DegradeOnce => selector::FallbackPolicy::DegradeOnce,
        ConfigFallbackPolicy::Queue => selector::FallbackPolicy::Queue,
        ConfigFallbackPolicy::Warn => selector::FallbackPolicy::Warn,
        ConfigFallbackPolicy::Shrink => selector::FallbackPolicy::Degrade,
    }
}

/// Seed-time seat: config fields only. Live breaker/quota/cap/lend are
/// not consulted — a closed breaker and `lent = true` so the walk reports
/// what dispatch would see on a healthy fleet, not this moment's gauges.
fn seed_seat(account: &Account) -> selector::Seat {
    selector::Seat {
        name: account.name.clone(),
        vendor: account.vendor.clone(),
        pool: account.pool.clone(),
        kind: account.kind.clone(),
        available: account.available,
        unavailable_reason: account.unavailable_reason.clone(),
        unavailable_until: None,
        lent: true,
        has_model: true,
        roles_allowed: account
            .roles_allowed
            .as_ref()
            .map(|roles| roles.iter().map(|r| r.config_key().to_string()).collect()),
        max_brief_chars: account.max_brief_chars.map(|v| v as usize),
        has_command: !account.command.trim().is_empty(),
        cap: None,
        open_count: None,
        quota_primary_percent: None,
        quota_secondary_percent: None,
        local_alive: (account.vendor == "local")
            .then(|| selector::HttpLocalLivenessProbe.probe(&account.name, &account.health_url)),
    }
}

struct ClosedBreaker;

impl selector::BreakerQuery for ClosedBreaker {
    fn status(
        &self,
        _pool: &str,
    ) -> Result<selector::BreakerStatus, mv_state::breaker_store::StoreError> {
        Ok(selector::BreakerStatus::CLOSED)
    }

    fn claim_trial(
        &self,
        _pool: &str,
        _task_id: &str,
        _token: Option<&str>,
    ) -> Result<Option<String>, mv_state::breaker_store::StoreError> {
        Ok(None)
    }
}

/// Python `orchestrator.dispatchable_roles`: walk each configured chain
/// through [`selector::select`], the same selector a real dispatch uses.
fn dispatchable_roles(config: &Config, project: &Project) -> Vec<DispatchableRole> {
    let mut rows = Vec::new();
    let now = Instant::now();
    for role in Role::ALL {
        let Some(seed_role) = seed_role(role) else {
            continue;
        };
        let Some(chain) = project.chains.get(&role) else {
            continue;
        };
        let seats: Vec<selector::Seat> = chain
            .iter()
            .filter_map(|name| config.accounts.get(name).map(seed_seat))
            .collect();
        let on_exhausted = config
            .roles
            .get(&role)
            .map(|settings| settings.on_exhausted)
            .unwrap_or_else(|| default_on_exhausted(role));
        let reviewer_floor =
            (role == Role::Critic).then_some(config.review_policy.min_quota_percent as f64);
        let fleet_floor = (config.dispatch_min_quota_percent > 0)
            .then_some(config.dispatch_min_quota_percent as f64);
        let params = selector::SelectParams {
            role: role.config_key(),
            project: &project.name,
            reviewer_role: Role::Critic.config_key(),
            nexus_role: Role::Nexus.config_key(),
            exclude_vendors: &[],
            task_len_chars: 0,
            floors: selector::QuotaFloors {
                reviewer_min_quota_percent: reviewer_floor,
                fleet_min_quota_percent: fleet_floor,
            },
            policy: to_selector_policy(on_exhausted),
            task_id: "seed",
            trial_token: None,
        };
        let account = match selector::select(&seats, &params, &ClosedBreaker, now) {
            Ok(selection) => Ok(selection.seat.name),
            Err(error) => Err(error.to_string()),
        };
        rows.push(DispatchableRole {
            role: seed_role,
            account,
        });
    }
    rows
}

/// Known `[review_policy].require_cross_vendor_for` labels — the same six
/// `mv_config::load` warns on rather than refuses, matching Python's
/// `KNOWN_RISK_AREAS`. Sorted the way `render_review_policy` joins them
/// in the unknown-area warning.
const KNOWN_RISK_AREAS: &[&str] = &[
    "auth",
    "deletion",
    "migration",
    "release",
    "secrets",
    "security",
];

fn unknown_risk_areas(policy: &ReviewPolicy) -> Vec<String> {
    let mut unknown: Vec<String> = policy
        .require_cross_vendor_for
        .iter()
        .filter(|area| !KNOWN_RISK_AREAS.contains(&area.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    unknown.dedup();
    unknown
}

/// Python `config.render_review_policy`, copied from the private
/// `format_policy` in `review_policy.rs` (that file is owned by another
/// lane). Seed insertion prefixes each line with `- `, matching
/// `orchestrator.py`'s seed walk.
fn format_policy(policy: &ReviewPolicy) -> String {
    let critic = Role::Critic.display_name();
    let critic_noun = Role::Critic.config_key();
    let nexus_noun = Role::Nexus.config_key();
    let areas = if policy.require_cross_vendor_for.is_empty() {
        "(none)".to_owned()
    } else {
        policy.require_cross_vendor_for.join(", ")
    };
    let mut lines = vec![
        format!(
            "Cross-vendor review required for: {areas}. Everything else may \
             merge on verify-by-running evidence (full node ids, revert \
             mutation, full suite) and is tagged for optional batch review."
        ),
        if policy.rereview == "diff" {
            format!(
                "Re-review after REVISE: {} — only the fix-round diff plus \
                 the original findings, not the whole change again.",
                policy.rereview
            )
        } else {
            format!(
                "Re-review after REVISE: {} — the whole change again, not \
                 just the fix-round diff.",
                policy.rereview
            )
        },
    ];
    if policy.batch_low_risk {
        lines.push(format!(
            "Low-risk batching: on — up to {} merged low-risk lane(s) \
             accumulate for one {critic} over several lanes.",
            policy.batch_max_lanes
        ));
    } else {
        lines.push("Low-risk batching: off — every lane reviews on its own.".to_owned());
    }
    lines.push(format!(
        "After {} REVISE round(s), stop asking for another review and \
         escalate to the {nexus_noun} instead.",
        policy.max_rereviews
    ));
    let unknown = unknown_risk_areas(policy);
    if !unknown.is_empty() {
        lines.push(format!(
            "warning: require_cross_vendor_for names risk area(s) not in \
             the known set ({}): {}. Accepted, not refused — a fleet may \
             invent its own labels — but check the spelling.",
            KNOWN_RISK_AREAS.join(", "),
            unknown.join(", ")
        ));
    }
    if policy.scope == "diff" {
        lines.push(format!(
            "Review scope: diff — a scoped brief built from the lane's \
             diff against its merge base, truncated at {} line(s); read \
             only what it touches.",
            policy.max_diff_lines
        ));
    } else {
        lines.push(
            "Review scope: repo — no diff is built; explore the repository \
             as needed."
                .to_owned(),
        );
    }
    let output_tail = if policy.output == "terse" {
        "verdict plus numbered findings, no prose."
    } else {
        "whatever the finding needs."
    };
    lines.push(format!(
        "{critic} effort: {}. Output: {} — {output_tail}",
        policy.effort, policy.output
    ));
    lines.push(format!(
        "Timeout: {} minute(s) — `multiverse sweep` flags a {critic_noun} \
         still running past this.",
        policy.timeout_minutes
    ));
    lines.push(format!(
        "Minimum quota to dispatch: {}% left on the seat's last-read \
         usage gauge — below that, fall through to the next seat in the \
         chain (an unknown gauge never blocks).",
        policy.min_quota_percent
    ));
    if policy.run_tests {
        lines.push(format!(
            "Run tests: yes — left to the {critic}'s own judgement."
        ));
    } else {
        lines.push(format!(
            "Run tests: no — the {nexus_noun} already ran the mutations and \
             the full suite; read and reason only, do not rerun the suite."
        ));
    }
    if policy.budget_per_window == 0 {
        lines.push(format!("{critic} dispatch budget: unlimited."));
    } else {
        lines.push(format!(
            "{critic} dispatch budget: {} per project per rolling 24h \
             window (0 = unlimited) — `dispatch` refuses past it; \
             `multiverse review-policy` shows used/limit per project.",
            policy.budget_per_window
        ));
    }
    lines.join("\n")
}

fn review_policy_summary(policy: &ReviewPolicy) -> String {
    format_policy(policy)
        .lines()
        .map(|line| format!("- {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Write this project's Nexus seed, including the selector-resolved
/// "what you may dispatch here" table and the `[review_policy]` summary.
///
/// Also returns the handoff resolution ([`nexus_seed::resolve_handoff`])
/// this seed was built from, so the caller can tell the operator which
/// card (or file, or neither) `start` is pointing this project's Nexus
/// at — not just write that decision silently into a file they would
/// otherwise have to go read to find out (card `20261102-b-4a5e3c`).
fn write_project_seed(
    config: &Config,
    config_path: &Path,
    project: &Project,
    path: &Path,
) -> std::io::Result<(Option<PathBuf>, nexus_seed::Handoff)> {
    with_project_seed(config, config_path, project, path, |seed_path, context| {
        let backup = nexus_seed::write_seed(seed_path, context)?;
        Ok((backup, context.handoff.clone()))
    })
}

/// Build the same seed context for freshness checks and writes.
fn with_project_seed<T>(
    config: &Config,
    config_path: &Path,
    project: &Project,
    path: &Path,
    action: impl FnOnce(&Path, &SeedContext<'_>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let state_dir = state_dir_from_config(config_path);
    let directives_root = mv_engine::directives::directives_root(&state_dir);
    let handoff = nexus_seed::resolve_handoff(path);
    let role_prompt = mv_engine::prompts::role_prompt("Nexus")
        .ok()
        .map(|prompt| prompt.body());
    let roles = dispatchable_roles(config, project);
    let review_policy = review_policy_summary(&config.review_policy);
    let context = SeedContext {
        project: &project.name,
        repository: path,
        handoff,
        directives_root: &directives_root,
        roles: &roles,
        review_policy: &review_policy,
        max_concurrent: config.max_concurrent as usize,
        dispatch_min_quota_percent: config.dispatch_min_quota_percent.min(100) as u8,
        lend_interactive_to_workers: config.lend_interactive_to_workers,
        role_prompt: role_prompt.as_deref(),
    };
    let seed_path = nexus_seed::seed_path(path);
    action(&seed_path, &context)
}

/// Decided change 1b (`20261108-b-81cb2b`): the hub's own seed context —
/// every configured project except the hub itself (name and resolved
/// path), the directives root, and `max_concurrent`. Twin of
/// [`with_project_seed`], built for [`nexus_seed::HomeSeedContext`] instead
/// of [`SeedContext`]: the home Nexus owns no repository, so it carries no
/// handoff, dispatchable roles, or review policy.
fn with_home_seed<T>(
    config: &Config,
    config_path: &Path,
    path: &Path,
    action: impl FnOnce(&Path, &nexus_seed::HomeSeedContext<'_>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    let state_dir = state_dir_from_config(config_path);
    let directives_root = mv_engine::directives::directives_root(&state_dir);
    let projects: Vec<(String, PathBuf)> = config
        .projects
        .iter()
        .filter(|(name, _)| name.as_str() != HUB_PROJECT_NAME)
        .filter_map(|(name, project)| {
            project_path(project).map(|resolved| (name.clone(), resolved.to_path_buf()))
        })
        .collect();
    let context = nexus_seed::HomeSeedContext {
        home: path,
        projects: &projects,
        directives_root: &directives_root,
        max_concurrent: config.max_concurrent as usize,
    };
    let seed_path = nexus_seed::seed_path(path);
    action(&seed_path, &context)
}

/// One line naming which card (or file, or neither) [`write_project_seed`]
/// resolved this project's handoff to — the same resolution the seed
/// itself carries, surfaced on the console so `start`'s output answers
/// "which card will the Nexus be pointed at" without reading the seed.
fn handoff_summary(handoff: &nexus_seed::Handoff) -> String {
    match handoff {
        nexus_seed::Handoff::Card { item, title } => {
            format!("handoff: backlog card {item} (\"{title}\")")
        }
        nexus_seed::Handoff::File(path) => format!("handoff: file {}", path.display()),
        nexus_seed::Handoff::None => "handoff: none recorded".to_string(),
    }
}

/// What became of one project in the per-project loop — shared between
/// `run`'s batch and [`start_one_by_path`] (`new`'s final step), so the
/// two call sites cannot drift on what "opened"/"seeded" means.
enum Outcome {
    Opened {
        message: String,
        seeded: bool,
    },
    Idle {
        message: String,
    },
    /// An open project whose seed was looked at, or `--reseed` on a closed
    /// one. Succeeds like `Idle`, whatever `result` says.
    Reseed {
        message: String,
        result: Reseed,
    },
    Failed {
        message: String,
    },
}

/// What `--reseed` did for one project, for [`ReseedCounts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reseed {
    /// The prompt landed.
    Reloaded,
    /// The file is current and no re-point is owed. Nothing was sent.
    Current,
    /// Nothing was typed because of what the pane shows: blocked, unreadable,
    /// on a dialog or menu, or with text in its input line.
    Refused,
    /// No pane to send to, or the send did not land.
    Failed,
    NotOpen,
}

/// Counts for the closing line of a `--reseed` run.
#[derive(Default)]
struct ReseedCounts {
    reloaded: usize,
    current: usize,
    refused: usize,
    failed: usize,
    not_open: usize,
}

impl ReseedCounts {
    fn add(&mut self, result: Reseed) {
        *match result {
            Reseed::Reloaded => &mut self.reloaded,
            Reseed::Current => &mut self.current,
            Reseed::Refused => &mut self.refused,
            Reseed::Failed => &mut self.failed,
            Reseed::NotOpen => &mut self.not_open,
        } += 1;
    }
}

/// The closing line of `run`. `reseed` is `None` without `--reseed`.
fn closing_line(opened: usize, wanted: usize, reseed: Option<&ReseedCounts>) -> String {
    match reseed {
        None => format!("opened {opened} of {wanted}"),
        Some(counts) => format!(
            "reloaded {} of {wanted}; {} already current, {} refused, {} failed, {} not open",
            counts.reloaded, counts.current, counts.refused, counts.failed, counts.not_open
        ),
    }
}

/// Drop the owed re-point once the Nexus has its seed. A mark that cannot be
/// removed costs one extra prompt later, so it is said, not a failure.
fn repoint_done(name: &str, seed: &Path) -> String {
    match nexus_seed::clear_repoint(seed) {
        Ok(()) => String::new(),
        Err(error) => format!(
            "\n  {name:<20} warning: {error}; the next `multiverse start {name} --reseed` will \
             prompt it again"
        ),
    }
}

/// Python `pathlib.Path.home()`: a nonempty `$HOME` is used as-is; an
/// empty `$HOME` is `/`; an unset `$HOME` falls back to the passwd
/// database (`std::env::home_dir`). `None` only when even that fails —
/// the one case Python raises `RuntimeError` and `cmd_start` cannot wrap.
fn resolve_python_home_from(home: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    match home {
        Some(value) if !value.is_empty() => Some(PathBuf::from(value)),
        Some(_) => Some(PathBuf::from("/")),
        None => std::env::home_dir().filter(|path| !path.as_os_str().is_empty()),
    }
}

fn resolve_python_home() -> Option<PathBuf> {
    // Windows has HOME only where somebody set it.
    if cfg!(windows) {
        return mv_config::load::resolve_home_dir();
    }
    resolve_python_home_from(std::env::var_os("HOME").as_deref())
}

/// `env VAR=dir` for a seat with no `command` (card `20261207-b-c5c711`):
/// dispatch hands a seat its login through the pane-split environment, but
/// the Nexus pane is a fresh workspace pane with none, so a command-less
/// seat that is not the fleet default would otherwise run under the wrong
/// login. A configured `command` selects its own login, and Antigravity
/// keeps its login in `~/.gemini`, so neither gets the prefix.
fn seat_env_prefix(account: &Account) -> Option<String> {
    if !account.command.trim().is_empty() || argv::herdr_kind(&account.kind) == "agy" {
        return None;
    }
    let var = account.config_dir_var.trim();
    let dir = account.config_dir.value()?;
    if var.is_empty() || dir.is_empty() {
        return None;
    }
    Some(argv::shell_join(&[
        "env".to_string(),
        format!("{var}={dir}"),
    ]))
}

/// The line `pane run` types into a new Nexus pane. A claude seat is
/// wrapped with its deny rules; a command-less Antigravity seat runs `agy`
/// with dispatch's own launch flags (`--mode auto
/// --dangerously-skip-permissions`, plus `model` and `effort`), since the
/// config kind `antigravity` is not a binary and an unattended Nexus must
/// not park on approval prompts (card `20261207-b-c5c711`). Any other seat
/// runs `command` as configured, after [`seat_env_prefix`].
fn nexus_launch_script(
    account: &Account,
    command: &str,
    model: &str,
    effort: Option<&str>,
    home: Option<&Path>,
    directives_root: &Path,
) -> Result<String, String> {
    if account.command.trim().is_empty() && argv::herdr_kind(&account.kind) == "agy" {
        let mut parts = vec!["agy".to_string()];
        parts.extend(argv::native_args(model, &account.kind, effort, ""));
        return Ok(argv::shell_join(&parts));
    }
    let script = nexus_seat_script(account, command, home, directives_root)?;
    Ok(match seat_env_prefix(account) {
        Some(prefix) => format!("{prefix} {script}"),
        None => script,
    })
}

fn nexus_seat_script(
    account: &Account,
    command: &str,
    home: Option<&Path>,
    directives_root: &Path,
) -> Result<String, String> {
    if account.kind != "claude" {
        return Ok(command.to_string());
    }
    let owned;
    let home = match home {
        Some(path) if !path.as_os_str().is_empty() => path,
        Some(_) => Path::new("/"),
        None => {
            owned = resolve_python_home().ok_or_else(|| {
                "cannot resolve HOME; refusing to launch a Claude Nexus without deny rules"
                    .to_string()
            })?;
            owned.as_path()
        }
    };
    let config_dir = Path::new(account.config_dir.as_raw());
    // On Windows a deny rule for a network path would protect nothing, so such
    // a launch is refused, as a lane's is.
    let rules = [config_dir, home, directives_root]
        .map(|folder| format!("Edit({}/**)", mv_engine::trust::claude_path(folder)));
    mv_engine::trust::check_path_rules("claude", &rules)?;
    Ok(mv_engine::trust::claude_orchestrator_launch(
        command,
        config_dir,
        home,
        directives_root,
    ))
}

/// Decided change 1a (`20261108-b-81cb2b`): create `<state dir>/home` (or
/// wherever `[projects.multiverse].path` was pointed), private, when
/// it does not exist yet — the hub is never cloned, so there is no
/// repository to refuse starting against.
fn create_hub_home(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    mv_core::private::restrict_dir(path)
}

/// Reuse the shared named/claim/label lookup for reseeding and lifecycle
/// prompts, including a labelled pane that has no listed agent.
pub(crate) fn find_reseed_target<H: Herdr>(
    herdr: &mut H,
    fleet: &FleetState,
    project_name: &str,
    project_root: &Path,
    seat: &str,
    short: &str,
) -> Option<(String, LiveAgent)> {
    match mv_engine::fleet_start::find_nexus_target(
        herdr,
        fleet,
        project_name,
        project_root,
        seat,
        short,
        false,
    ) {
        Ok(target) => target.map(|target| (target.agent_name, target.live)),
        Err(count) => {
            eprintln!("{project_name}: skipped (no Nexus: {count} unnamed candidates)");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn launch_project<H: Herdr>(
    herdr: &mut H,
    config: &Config,
    config_path: &Path,
    project: &Project,
    path: &Path,
    seat_account: Option<&Account>,
    fleet: &FleetState,
    reseed: bool,
    dashboard: bool,
    timing: &Timing,
) -> Outcome {
    let name = &project.name;
    let is_hub = name == HUB_PROJECT_NAME;
    if !path.exists() {
        // Decided change 1a (`20261108-b-81cb2b`): the hub has no
        // repository to clone, so a missing `<state dir>/home` is created
        // rather than refused. Every other project keeps the refusal.
        if is_hub {
            if let Err(error) = create_hub_home(path) {
                return Outcome::Failed {
                    message: format!(
                        "  {name:<20} FAILED — cannot create home directory {}: {error}",
                        path.display()
                    ),
                };
            }
        } else {
            return Outcome::Failed {
                message: format!(
                    "  {name:<20} FAILED — path does not exist: {}",
                    path.display()
                ),
            };
        }
    }

    // Claimed sessions are checked under the same lock used for replacement.
    // An unreachable listing leaves the durable claim untouched.
    let existing_claim = match mv_state::nexus_claim::read(path) {
        Ok(claim) => claim,
        Err(error) => {
            return Outcome::Failed {
                message: format!("  {name:<20} FAILED — {error}"),
            }
        }
    };
    let claim_lock = if existing_claim.is_some() {
        match start_lock_path(path, is_hub).and_then(|p| {
            mv_core::lock::acquire_default(&p, "start").map_err(std::io::Error::other)
        }) {
            Ok(lock) => Some(lock),
            Err(error) => {
                return Outcome::Failed {
                    message: format!("  {name:<20} FAILED — {error}"),
                }
            }
        }
    } else {
        None
    };
    let claimed_fleet = if claim_lock.is_some() {
        match FleetState::fetch(herdr, seat_account.is_some()) {
            Ok(fleet) => Some(fleet),
            Err(error) => {
                return Outcome::Failed {
                    message: format!("  {name:<20} FAILED — {error}"),
                }
            }
        }
    } else {
        None
    };
    let fleet = claimed_fleet.as_ref().unwrap_or(fleet);
    let stale_claim = match mv_state::nexus_claim::read(path) {
        Ok(claim) => claim.is_some_and(|c| !fleet.has_pane(&c.workspace_id, &c.pane_id)),
        Err(error) => {
            return Outcome::Failed {
                message: format!("  {name:<20} FAILED — {error}"),
            }
        }
    };

    if fleet.is_open(name, path) && !stale_claim {
        let workspace_id = fleet.workspace_id(name, path);
        let (seat, short) = naming_parts(project, seat_account);
        // Python `cli.cmd_start`: a workspace staying registered in Herdr's
        // listing says nothing about whether the orchestrator *inside* it is
        // still alive — only the agent roster can say that. Checked before
        // the `!reseed` shortcut below, so a dead orchestrator still gets a
        // seed refresh and re-point attempt even without `--reseed`, instead
        // of reading as healthy because the seed on disk happens to be
        // current.
        let orchestrator_dead = seat_account.is_some()
            && find_orchestrator_agent(fleet, name, path, seat, short).is_none();
        if !reseed && !orchestrator_dead {
            let message = with_home_board(
                herdr,
                config,
                config_path,
                project,
                path,
                workspace_id.as_deref(),
                dashboard,
                format!("  {name:<20} already open"),
            );
            return Outcome::Idle {
                message: maybe_dashboard(
                    herdr,
                    config,
                    config_path,
                    project,
                    path,
                    workspace_id.as_deref(),
                    dashboard,
                    message,
                ),
            };
        }
        let was_stale = if is_hub {
            with_home_seed(config, config_path, path, |seed, context| {
                nexus_seed::home_seed_is_stale(seed, context)
            })
        } else {
            with_project_seed(config, config_path, project, path, |seed, context| {
                nexus_seed::seed_is_stale(seed, context)
            })
        };
        let seed = nexus_seed::seed_path(path);
        // An earlier run wrote this file but its prompt never landed. A mark
        // that cannot be read counts as owed: one prompt too many is cheaper
        // than a Nexus left on its old instructions.
        let owed = nexus_seed::repoint_is_owed(&seed).unwrap_or(true);
        let is_current = matches!(was_stale, Ok(Some(false))) && !orchestrator_dead;
        if is_current && !owed {
            let found = find_orchestrator_agent(fleet, name, path, seat, short);
            // Python `cli.cmd_start:5586-5589`: `_label_orchestrator_pane`
            // runs here too, not only on the fresh-open path above — a
            // reseed that never re-points (the file was already current)
            // must still refresh the pane's title.
            if let (Some(account), Some((agent_name, live))) = (seat_account, &found) {
                let launch_command = if account.command.trim().is_empty() {
                    account.kind.as_str()
                } else {
                    account.command.as_str()
                };
                let _ = herdr.call(
                    &argv::pane_rename(
                        &live.pane_id,
                        &orchestrator_pane_label(
                            config,
                            project,
                            account,
                            agent_name,
                            launch_command,
                        ),
                    ),
                    Duration::from_secs(30),
                );
            }
            let message = match found {
                Some((agent_name, live)) if live.is_blocked() => format!(
                    "  {name:<20} file is current, but {agent_name} is blocked \
                     and may never have read it — clear its prompt, then \
                     `multiverse start {name} --reseed`"
                ),
                _ => format!("  {name:<20} already current — not re-pointed"),
            };
            let message = with_home_board(
                herdr,
                config,
                config_path,
                project,
                path,
                workspace_id.as_deref(),
                dashboard,
                message,
            );
            return Outcome::Reseed {
                message: maybe_dashboard(
                    herdr,
                    config,
                    config_path,
                    project,
                    path,
                    workspace_id.as_deref(),
                    dashboard,
                    message,
                ),
                result: Reseed::Current,
            };
        }
        // Owed before the write, so nothing that stops this run in between
        // can leave a current file nobody was told about. A current file is
        // not written again: its mark is there already, and so may be a
        // person's edits.
        let backup = if is_current {
            Ok(None)
        } else {
            nexus_seed::owe_repoint(&seed).and_then(|()| {
                if is_hub {
                    with_home_seed(config, config_path, path, |seed, context| {
                        nexus_seed::write_home_seed(seed, context)
                    })
                } else {
                    write_project_seed(config, config_path, project, path)
                        .map(|(backup, _handoff)| backup)
                }
            })
        };
        let backup = match backup {
            Ok(backup) => backup,
            Err(error) => {
                return Outcome::Failed {
                    message: format!(
                        "  {name:<20} FAILED — cannot preserve or write seed: {error}"
                    ),
                }
            }
        };
        let backup_note = match backup {
            Some(backup) => format!(
                "  {name:<20} backed up edited seed to {}\n",
                backup.display()
            ),
            None => String::new(),
        };
        let file = if is_current {
            format!("{} is current", seed.display())
        } else {
            format!("RESEEDED {}", seed.display())
        };
        let found = find_reseed_target(herdr, fleet, name, path, seat, short);
        // Python `cli.cmd_start:5643-5646`: `_label_orchestrator_pane` runs
        // as soon as the pane is found, before the blocked/dialog/send
        // checks below — a reseed re-labels the pane even when the
        // re-point itself does not land. Skipped only when the pane could
        // not be found at all, same as Python's `found is None` guard.
        if let (Some(account), Some((agent_name, live))) = (seat_account, &found) {
            let launch_command = if account.command.trim().is_empty() {
                account.kind.as_str()
            } else {
                account.command.as_str()
            };
            let _ = herdr.call(
                &argv::pane_rename(
                    &live.pane_id,
                    &orchestrator_pane_label(config, project, account, agent_name, launch_command),
                ),
                Duration::from_secs(30),
            );
        }
        let (reseed_line, result) = match found {
            None => {
                // Without a seat there is no Nexus to owe anything to.
                let note = if seat_account.is_none() {
                    repoint_done(name, &seed)
                } else {
                    String::new()
                };
                (
                    format!(
                        "  {name:<20} {file} — but its root pane could not be \
                         found, so the session was NOT re-pointed; it will read the new file only \
                         when it next starts{note}"
                    ),
                    Reseed::Failed,
                )
            }
            Some((agent_name, live)) if live.is_blocked() => (
                format!(
                    "  {name:<20} {file} — but {agent_name} is blocked and \
                     may never have read it — clear its prompt, then \
                     `multiverse start {name} --reseed`"
                ),
                Reseed::Refused,
            ),
            Some((agent_name, live)) => {
                // Python `cli.cmd_start`: a separate probe read before the
                // send, so an unreadable pane and a pane parked on a dialog
                // or menu each get their own message instead of both
                // collapsing into `deliver_prompt_to`'s generic RPC-failure
                // error — same split `nudge_one`/`plan_nudge`
                // (`commands/activity.rs`) and `tick_outcome`
                // (`commands/sweep.rs`) already make before their own sends.
                let pane_text = match herdr.call(
                    &argv::agent_read(&agent_name, Some("visible"), None),
                    Duration::from_secs(30),
                ) {
                    Ok(result) if result.ok() && !result.stdout.trim().is_empty() => {
                        Some(result.stdout)
                    }
                    _ => None,
                };
                match pane_text {
                    None => (
                        format!(
                            "  {name:<20} {file} — but {agent_name} could not \
                             be read, so the session was NOT re-pointed; clear or inspect it, \
                             then `multiverse start {name} --reseed`"
                        ),
                        Reseed::Refused,
                    ),
                    Some(text) => {
                        let kind = seat_account
                            .map(|account| account.kind.as_str())
                            .unwrap_or("");
                        match mv_engine::runner::dialog_or_menu_reason(&text, kind) {
                            Some(reason) => (
                                format!(
                                    "  {name:<20} {file} — but {agent_name} is \
                                     parked on a {reason}, so the session was NOT re-pointed; \
                                     clear it, then `multiverse start {name} --reseed`"
                                ),
                                Reseed::Refused,
                            ),
                            None => {
                                let pointer = if is_hub {
                                    nexus_seed::home_seed_prompt(&seed, true)
                                } else {
                                    nexus_seed::seed_prompt(name, &seed, true)
                                };
                                match mv_engine::runner::deliver_prompt_to(
                                    herdr,
                                    &agent_name,
                                    &live.pane_id,
                                    &pointer,
                                    kind,
                                    live.state_change_seq,
                                    timing,
                                ) {
                                    Ok(()) => {
                                        let done = if is_current {
                                            "file was already current; re-pointed"
                                        } else {
                                            "reseeded and re-pointed"
                                        };
                                        let note = repoint_done(name, &seed);
                                        (
                                            format!("  {name:<20} {done} ({agent_name}){note}"),
                                            Reseed::Reloaded,
                                        )
                                    }
                                    Err(error) => (
                                        format!(
                                            "  {name:<20} {file} — re-point \
                                             FAILED: {error}. The file is current; the session \
                                             is not. Look at its pane, then \
                                             `multiverse start {name} --reseed`"
                                        ),
                                        if mv_engine::input_line::nothing_was_sent(&error) {
                                            Reseed::Refused
                                        } else {
                                            Reseed::Failed
                                        },
                                    ),
                                }
                            }
                        }
                    }
                }
            }
        };
        let message = with_home_board(
            herdr,
            config,
            config_path,
            project,
            path,
            workspace_id.as_deref(),
            dashboard,
            format!("{backup_note}{reseed_line}"),
        );
        return Outcome::Reseed {
            message: maybe_dashboard(
                herdr,
                config,
                config_path,
                project,
                path,
                workspace_id.as_deref(),
                dashboard,
                message,
            ),
            result,
        };
    }
    if reseed {
        return Outcome::Reseed {
            message: format!("  {name:<20} not open — nothing to reseed"),
            result: Reseed::NotOpen,
        };
    }

    // Card `20261022-b-c62a28` finding 1: two concurrent `start <project>`
    // runs can both pass the snapshot check above. `start.lock` plus a
    // fresh listing taken under it lets the second run see the first's
    // workspace instead of creating a duplicate. Card `20261212-b-8cb203`:
    // this is same-command exclusion, not a log write, so it does not hold
    // `routing.log.lock` across the Herdr round trips below.
    let lock_path = match start_lock_path(path, is_hub) {
        Ok(lock_path) => lock_path,
        Err(error) => {
            return Outcome::Failed {
                message: format!("  {name:<20} FAILED — {error}"),
            };
        }
    };
    let _lock = if claim_lock.is_some() {
        None
    } else {
        Some(match mv_core::lock::acquire_default(&lock_path, "start") {
            Ok(guard) => guard,
            Err(error) => {
                return Outcome::Failed {
                    message: format!("  {name:<20} FAILED — {error}"),
                };
            }
        })
    };
    let live = match FleetState::fetch(herdr, seat_account.is_some()) {
        Ok(state) => state,
        Err(message) => {
            return Outcome::Failed {
                message: format!("  {name:<20} FAILED — {message}"),
            };
        }
    };
    if live.is_open(name, path) && !stale_claim {
        return Outcome::Idle {
            message: format!(
                "  {name:<20} already open — opened by a concurrent `start` while this one waited"
            ),
        };
    }

    let captured_claim = match mv_state::nexus_claim::read(path) {
        Ok(claim) => claim,
        Err(error) => {
            return Outcome::Failed {
                message: format!("  {name:<20} FAILED — {error}"),
            }
        }
    };
    if let Some(claim) = &captured_claim {
        if live.has_pane(&claim.workspace_id, &claim.pane_id) {
            return Outcome::Idle {
                message: format!(
                    "  {name:<20} already open (claimed Nexus pane {})",
                    claim.pane_id
                ),
            };
        }
    }

    // Python `cli.cmd_start`: the expected orchestrator name is a lease.
    // If the workspace listing missed it but the roster still holds it,
    // refuse rather than opening a duplicate Nexus. Checked against `live`
    // (fetched under the start lock just above), not `fleet` (the
    // pre-lock snapshot) — otherwise the lock does nothing for this guard.
    if let Some(account) = seat_account {
        let (seat, short) = naming_parts(project, Some(account));
        let current = nexus_agent_name(name, seat, short).ok();
        let legacy = nexus_legacy_agent_name(name, seat, short).ok();
        let existing = current
            .as_deref()
            .filter(|n| live.has_named_agent(n))
            .or_else(|| {
                legacy
                    .as_deref()
                    .filter(|n| live.has_named_agent(n) && current.as_deref() != Some(*n))
            });
        if let Some(existing) = existing {
            return Outcome::Failed {
                message: format!(
                    "  {name:<20} REFUSED — orchestrator {existing} already exists; \
                     workspace listing may be stale"
                ),
            };
        }
    }

    // Mint the token before shell creation. Fill in the returned Herdr ids
    // before persisting the claim; never type the token into pane scrollback.
    let pending_claim = if let Some(account) = seat_account {
        let (seat, short) = naming_parts(project, Some(account));
        let claim = nexus_agent_name(name, seat, short)
            .map_err(|e| e.to_string())
            .and_then(|agent| {
                mv_state::nexus_claim::Claim::fresh(path, "", "", &agent).map_err(|e| e.to_string())
            });
        match claim {
            Ok(claim) => Some(claim),
            Err(error) => {
                return Outcome::Failed {
                    message: format!("  {name:<20} FAILED — {error}"),
                }
            }
        }
    } else {
        None
    };
    let creation_env = pending_claim
        .as_ref()
        .map(|claim| vec![(mv_state::nexus_claim::TOKEN_ENV, claim.token.as_str())])
        .unwrap_or_default();
    let reusing_workspace = stale_claim && live.is_open(name, path);
    let created_result = if stale_claim {
        if let Some(workspace) = live.workspace_id(name, path) {
            ensure_tab(herdr, path, &workspace, "Nexus", true, &creation_env)
                .map(|pane| mv_engine::fleet_start::CreatedWorkspace {
                    workspace_id: workspace,
                    pane,
                })
                .map_err(|lines| lines.join("\n"))
        } else {
            mv_engine::fleet_start::create_workspace_with_env(herdr, name, path, &creation_env)
        }
    } else {
        mv_engine::fleet_start::create_workspace_with_env(herdr, name, path, &creation_env)
    };
    let created = match created_result {
        Ok(created) => created,
        Err(message) => {
            return Outcome::Failed {
                message: format!("  {name:<20} FAILED — {message}"),
            }
        }
    };

    // Owed until this launch hands the new Nexus its seed, so one that comes
    // up unseeded can still be re-pointed. Without a seat nothing is launched,
    // and the Nexus an older mark was for is gone; a mark that cannot be
    // removed then is no reason to fail the start.
    let seed = nexus_seed::seed_path(path);
    let owed = if seat_account.is_some() {
        nexus_seed::owe_repoint(&seed)
    } else {
        let _ = nexus_seed::clear_repoint(&seed);
        Ok(())
    };
    let seed_write = owed.and_then(|()| {
        if is_hub {
            with_home_seed(config, config_path, path, |seed, context| {
                nexus_seed::write_home_seed(seed, context)
            })
            .map(|_| nexus_seed::Handoff::None)
        } else {
            write_project_seed(config, config_path, project, path).map(|(_, handoff)| handoff)
        }
    });
    let handoff = match seed_write {
        Ok(handoff) => handoff,
        Err(error) => {
            let mut message =
                format!("  {name:<20} FAILED — cannot preserve or write seed: {error}");
            let cleanup = if reusing_workspace {
                herdr
                    .call(&argv::pane_close(&created.pane), HERDR_TIMEOUT)
                    .map_err(|e| e.to_string())
                    .and_then(|r| if r.ok() { Ok(()) } else { Err(r.message()) })
            } else {
                mv_engine::fleet_start::close_workspace(herdr, &created.workspace_id)
            };
            if let Err(cleanup) = cleanup {
                message.push_str(&format!(
                    "\n  {name:<20} STRANDED workspace {} — cleanup failed: {cleanup}",
                    created.workspace_id
                ));
            }
            return Outcome::Failed { message };
        }
    };

    let mut board_fragment = String::new();
    if is_hub {
        let watch = dashboard_for(dashboard, config, name);
        board_fragment = with_extra_lines(
            String::new(),
            ensure_home_board_tab(herdr, config_path, path, &created.workspace_id, watch),
        );
    }

    let mut seat_fragment = String::new();
    let mut seeded = false;
    if let Some(account) = seat_account {
        let launch_command = if account.command.trim().is_empty() {
            account.kind.as_str()
        } else {
            account.command.as_str()
        };
        let home = resolve_python_home();
        let directives_root =
            mv_engine::directives::directives_root(&state_dir_from_config(config_path));
        let model = nexus_model(config, account);
        let effort = config
            .roles
            .get(&Role::Nexus)
            .and_then(|settings| settings.effort.as_deref());
        let script = match nexus_launch_script(
            account,
            launch_command,
            &model,
            effort,
            home.as_deref(),
            &directives_root,
        ) {
            Ok(script) => script,
            Err(error) => {
                return Outcome::Failed {
                    message: format!("  {name:<20} FAILED — {error}"),
                };
            }
        };
        let (seat, short) = naming_parts(project, Some(account));
        let agent_name = match nexus_agent_name(name, seat, short) {
            Ok(name) => name,
            Err(error) => {
                return Outcome::Failed {
                    message: format!("  {name:<20} FAILED — {error}"),
                };
            }
        };
        let mut claim = pending_claim.expect("interactive seat has a pending claim");
        claim.workspace_id.clone_from(&created.workspace_id);
        claim.pane_id.clone_from(&created.pane);
        if let Err(error) = claim.write() {
            return Outcome::Failed {
                message: format!("  {name:<20} FAILED — {error}"),
            };
        }
        // Python `cli.cmd_start:5847`: `_label_orchestrator_pane` runs right
        // before the launch script, so the pane carries its title from the
        // first moment anything is running in it. Best-effort, matching
        // Python's own `try`/`except Exception: return` — a rename failure
        // here must never block the launch that follows.
        let _ = herdr.call(
            &argv::pane_rename(
                &created.pane,
                &orchestrator_pane_label(config, project, account, &agent_name, launch_command),
            ),
            Duration::from_secs(30),
        );
        let pointer = if is_hub {
            nexus_seed::home_seed_prompt(&seed, false)
        } else {
            nexus_seed::seed_prompt(name, &seed, false)
        };
        let result = mv_engine::fleet_start::launch_script_and_seed(
            herdr,
            &created.pane,
            launch_command,
            &script,
            &account.kind,
            &agent_name,
            &pointer,
            timing,
        );
        if result.seeded {
            let note = repoint_done(name, &seed);
            seat_fragment = format!("  {launch_command}  {agent_name}{note}");
            seeded = true;
        } else {
            seat_fragment = format!("  {launch_command}  (unseeded: {})", result.note);
        }
    }

    Outcome::Opened {
        message: maybe_dashboard(
            herdr,
            config,
            config_path,
            project,
            path,
            Some(&created.workspace_id),
            dashboard,
            format!(
                "  {name:<20} {}  pane {}  {}{seat_fragment}\n  {name:<20} {}{board_fragment}",
                created.workspace_id,
                created.pane,
                path.display(),
                handoff_summary(&handoff)
            ),
        ),
        seeded,
    }
}

/// Decided change (`20261108-b-d51eab`, Lane A): `run`'s batch summary,
/// pulled out as a pure function of counts so its wording — split into a
/// plural-safe project paragraph and a separate home paragraph, neither
/// naming the seed filename — is unit-testable without driving a Herdr.
/// `None` when there is nothing to report (no interactive seat and no
/// pane opened this batch).
fn batch_summary(
    seat_configured: bool,
    opened: usize,
    project_opened: usize,
    project_seeded: usize,
    hub_seeded: usize,
) -> Option<String> {
    if !seat_configured {
        return Some(
            "No account is marked `interactive = true`, so nothing was started in those panes.\n\
             Mark the seat you talk to and `start` will bring it up with each project."
                .to_string(),
        );
    }
    if opened == 0 {
        return None;
    }
    let orch = mv_config::roles::Role::Nexus.display_name();
    let seeded = project_seeded + hub_seeded;
    let mut parts = Vec::new();
    if project_seeded > 0 {
        parts.push(format!(
            "{project_seeded} of {project_opened} pane(s) were handed each project's own \
             {orch}: its repository, the roles it may dispatch, and the rule that no \
             other repository exists. Each project's {orch} is the one you talk to for \
             it; it dispatches its own specialists, and nothing else was started or spent."
        ));
    }
    if hub_seeded > 0 {
        parts.push(format!(
            "The home {orch} was handed its own seed: it has no repository of its own, \
             checks on every configured project, and routes work to each project's own \
             {orch}. Nothing else was started and nothing was spent."
        ));
    }
    if seeded < opened {
        parts.push(format!(
            "{} pane(s) were opened but never told they are the\n{orch} — the reason is \
             printed under each one above. Until a session reads its seed\nit does not know \
             this project, and it will not dispatch anything.",
            opened - seeded
        ));
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// `multiverse start [projects...] [--all] [--reseed] [--dashboard]`: open
/// each requested project's workspace (or every configured one) and, when
/// an interactive seat exists, seed its Nexus pane. With no projects named
/// and no `--all`, resolves the registered project for `cwd` (including the
/// `multiverse` hub when `cwd` is its home directory): focuses its open
/// Nexus pane if already running, or starts it as `multiverse start <project>`
/// otherwise; when `cwd` matches no registered project, prints each
/// configured project's open/not-open status plus a one-line hint. `--all`
/// skips a project whose `[projects.<name>].autostart` is `false`, printing
/// one line naming it; naming that project explicitly (`start <name>`) still
/// starts it.
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    super::refuse_on_windows("start")?;
    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    if !config_path.is_file() {
        println!(
            "config error: no config file found at {}\nRun `multiverse doctor` for a full readiness check.",
            config_path.display()
        );
        return Err(Failure::Reported(NEEDS_CONFIG));
    }
    let config = mv_config::load::load_config(&config_path).map_err(|error| {
        print_config_load_error(&error.to_string());
        Failure::Reported(NEEDS_CONFIG)
    })?;

    if config.projects.is_empty() {
        println!("No projects configured.");
        return Err(Failure::Reported(NEEDS_CONFIG));
    }

    let all_projects: Vec<&Project> = config.projects.values().collect();
    let configured_paths: Vec<&Path> = all_projects
        .iter()
        .filter_map(|p| project_path(p))
        .collect();
    if let Some(refusal) = temporary_projects_refusal(configured_paths.into_iter()) {
        println!("{refusal}");
        return Err(Failure::Reported(ERROR));
    }

    let all = args.get_flag("all");
    let reseed = args.get_flag("reseed");
    let dashboard = args.get_flag("dashboard");
    let requested: Vec<String> = args
        .get_many::<String>("projects")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();

    if all && !requested.is_empty() {
        eprintln!("cannot combine --all with named projects");
        return Err(Failure::Reported(ERROR));
    }
    if reseed && requested.is_empty() && !all {
        eprintln!("start --reseed requires project names or --all");
        return Err(Failure::Reported(ERROR));
    }

    let mut herdr = ProcessHerdr;

    let bare_cwd_project = if requested.is_empty() && !all {
        let cwd = std::env::current_dir().ok();
        match cwd
            .as_deref()
            .and_then(|dir| resolve_cwd_project(&config, dir))
        {
            Some(project_name) => Some(project_name),
            None => {
                let fleet = FleetState::fetch(&mut herdr, false).map_err(|message| {
                    eprintln!("{message}");
                    Failure::Reported(ERROR)
                })?;
                println!("{}", format_project_listing(&config, &fleet));
                return Err(Failure::Reported(ERROR));
            }
        }
    } else {
        None
    };

    let (mut wanted, focus_existing): (Vec<String>, bool) =
        if let Some(project_name) = bare_cwd_project {
            (vec![project_name], true)
        } else if all {
            let mut names: Vec<String> = config.projects.keys().cloned().collect();
            names.sort();
            // A project with `autostart = false` is skipped only here — naming
            // it on the command line still starts it, same as any other
            // project (the `else` branch below never consults this field).
            let names = names
                .into_iter()
                .filter(|name| {
                    let keep = config.projects[name].autostart;
                    if !keep {
                        println!("  {name:<20} skipped — autostart = false");
                    }
                    keep
                })
                .collect();
            (names, false)
        } else {
            // Dedupe, preserving the first occurrence's position: `fleet` below is
            // a single snapshot taken once, before the per-project loop, and
            // never updated as the loop opens workspaces. A name repeated in
            // `requested` (a typo, a shell glob expanding to a repeat) would
            // otherwise see that same stale "not open" snapshot twice and open
            // two competing workspaces for one project.
            let mut seen = std::collections::HashSet::new();
            let names = requested
                .into_iter()
                .filter(|name| seen.insert(name.clone()))
                .collect();
            (names, false)
        };
    let unknown: Vec<&String> = wanted
        .iter()
        .filter(|name| !config.projects.contains_key(*name))
        .collect();
    if !unknown.is_empty() {
        if let Some(err) = super::renamed_projects_error(&config, &unknown) {
            return Err(err);
        }
        let mut configured: Vec<&str> = all_projects.iter().map(|p| p.name.as_str()).collect();
        configured.sort_unstable();
        let names: Vec<&str> = unknown.iter().map(|name| name.as_str()).collect();
        eprintln!(
            "no such project: {}; configured: {} (see `multiverse projects`)",
            names.join(", "),
            configured.join(", ")
        );
        // Decided change 4 (`20261108-b-81cb2b`): naming the hub when it is
        // not yet configured gets its own fix line — `short` is the only
        // required field; `path` defaults to `<state dir>/home`.
        if unknown.iter().any(|name| name.as_str() == HUB_PROJECT_NAME) {
            eprintln!(
                "add [projects.{HUB_PROJECT_NAME}] with a short (e.g. short = \"mv\") to \
                 config.toml; path is optional."
            );
        }
        return Err(Failure::Reported(NEEDS_CONFIG));
    }

    // Finding A17 follow-up: a retired roster key blocks only that
    // project; skip its Nexus here for both named projects and `--all`.
    let skipped_blocked = skip_blocked_wanted(&config, &mut wanted);
    if wanted.is_empty() && skipped_blocked {
        return Ok(());
    }

    // Card `20261207-b-be6aa4`: each project's Nexus seat is its `seat`
    // pin, else the interactive account ([`Config::nexus_account`]).
    let any_nexus = wanted
        .iter()
        .any(|name| config.nexus_account(name).is_some());

    // `FleetState::fetch`'s `include_agents` matches Python's transcript,
    // which fetches the live roster whenever an interactive seat is
    // configured — the same roster `launch_project`'s `--reseed` path
    // now searches via `FleetState::orchestrator_agent` to find an
    // already-open project's live Nexus pane by identity. A pinned
    // project's seat counts as a Nexus seat for this.
    let fleet = FleetState::fetch(&mut herdr, any_nexus).map_err(|message| {
        eprintln!("{message}");
        Failure::Reported(ERROR)
    })?;

    if focus_existing && !wanted.is_empty() {
        let name = &wanted[0];
        let project = &config.projects[name];
        if let Some(path) = project_path(project) {
            if let Some(outcome) = focus_if_open(
                &mut herdr,
                &config,
                &config_path,
                project,
                path,
                config.nexus_account(name),
                &fleet,
                dashboard,
            ) {
                return match outcome {
                    Outcome::Idle { message }
                    | Outcome::Opened { message, .. }
                    | Outcome::Reseed { message, .. } => {
                        println!("{message}");
                        Ok(())
                    }
                    Outcome::Failed { message } => {
                        println!("{message}");
                        Err(Failure::Reported(ERROR))
                    }
                };
            }
        }
    }

    let timing = Timing::default();
    let mut opened = 0usize;
    let mut failed = 0usize;
    let mut project_opened = 0usize;
    let mut project_seeded = 0usize;
    let mut hub_seeded = 0usize;
    let mut reseeds = ReseedCounts::default();

    for name in &wanted {
        let project = &config.projects[name];
        let is_hub = name == HUB_PROJECT_NAME;
        let Some(path) = project_path(project) else {
            println!("  {name:<20} FAILED — path is not configured");
            failed += 1;
            reseeds.add(Reseed::Failed);
            continue;
        };
        match launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            path,
            config.nexus_account(name),
            &fleet,
            reseed,
            dashboard,
            &timing,
        ) {
            Outcome::Opened {
                message,
                seeded: was_seeded,
            } => {
                println!("{message}");
                opened += 1;
                if is_hub {
                    if was_seeded {
                        hub_seeded += 1;
                    }
                } else {
                    project_opened += 1;
                    if was_seeded {
                        project_seeded += 1;
                    }
                }
            }
            Outcome::Idle { message } => println!("{message}"),
            Outcome::Reseed { message, result } => {
                println!("{message}");
                reseeds.add(result);
            }
            Outcome::Failed { message } => {
                println!("{message}");
                failed += 1;
                reseeds.add(Reseed::Failed);
            }
        }
    }

    println!(
        "\n{}",
        closing_line(opened, wanted.len(), reseed.then_some(&reseeds))
    );
    if let Some(summary) = batch_summary(
        any_nexus,
        opened,
        project_opened,
        project_seeded,
        hub_seeded,
    ) {
        println!("{summary}");
    }

    if failed > 0 {
        Err(Failure::Reported(ERROR))
    } else {
        Ok(())
    }
}

/// [`run`]'s refusal, for the callers that start one project in-process.
fn refuse_start_on_windows() -> Result<(), String> {
    super::refuse_on_windows("starting a Nexus").map_err(|refusal| refusal.to_string())
}

/// Why [`start_one_by_path`] started nothing.
pub(crate) enum StartOneError {
    /// [`blocked_launch_refusal`]'s text; Herdr was never called.
    Blocked(String),
    Failed(String),
}

impl From<String> for StartOneError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// `new`'s final step: start the one project it just created/registered.
/// Shares [`launch_project`] with `run`'s batch loop rather than
/// re-deriving what "started" means.
///
/// Uses `config_path` when supplied (so `multiverse --config X new ... --yes`
/// starts from the same resolved config file `new` just registered into);
/// falls back to [`resolve_config_path`]`(None)` when `None`. A blocked
/// project is refused before any Herdr call, and on Windows before the start
/// itself is: its roster needs the same correction there.
pub(crate) fn start_one_by_path(
    name: &str,
    path: &Path,
    reseed: bool,
    config_path: Option<&Path>,
) -> Result<String, StartOneError> {
    let config_path = match config_path {
        Some(path) => path.to_path_buf(),
        None => {
            let (resolved, _source) =
                resolve_config_path(None).map_err(|error| error.to_string())?;
            resolved
        }
    };
    if !config_path.is_file() {
        return Err(format!("no config file found at {}", config_path.display()).into());
    }
    let config = mv_config::load::load_config(&config_path)
        .map_err(|error| config_load_error_message(error.to_string()))?;
    let Some(project) = config.projects.get(name) else {
        return Err(format!("{name} is not a configured project").into());
    };
    if let Some(refusal) = blocked_launch_refusal(&config, name) {
        return Err(StartOneError::Blocked(refusal));
    }
    refuse_start_on_windows()?;
    let seat_account = config.nexus_account(name);

    let mut herdr = ProcessHerdr;
    let fleet = FleetState::fetch(&mut herdr, seat_account.is_some())?;

    match launch_project(
        &mut herdr,
        &config,
        &config_path,
        project,
        path,
        seat_account,
        &fleet,
        reseed,
        false,
        &Timing::default(),
    ) {
        Outcome::Failed { message } => Err(message.into()),
        Outcome::Opened { message, .. }
        | Outcome::Idle { message }
        | Outcome::Reseed { message, .. } => Ok(message),
    }
}

/// Card `20261130-b-f39dae` slice 4: start one already-loaded project's
/// Nexus on `seat` rather than the interactive account — `sweep --tick`'s
/// quota resume onto a backup seat (or back onto the interactive one).
/// The same [`launch_project`] every `start` uses, so the seed's resume
/// hook renders a pending PASSDOWN exactly as `up` would; the same
/// all-temporary-projects refusal as `run`. Never a reseed: a resume only
/// ever opens a closed workspace. A blocked project is refused before any
/// Herdr call here. `Err` carries that refusal or the launch's own message.
pub(crate) fn start_on_seat<H: Herdr>(
    herdr: &mut H,
    config: &Config,
    project: &Project,
    path: &Path,
    seat: &Account,
) -> Result<String, String> {
    if let Some(refusal) = blocked_launch_refusal(config, &project.name) {
        return Err(refusal);
    }
    refuse_start_on_windows()?;
    let configured_paths = config.projects.values().filter_map(|p| project_path(p));
    if let Some(refusal) = temporary_projects_refusal(configured_paths) {
        return Err(refusal);
    }
    let fleet = FleetState::fetch(herdr, true)?;
    match launch_project(
        herdr,
        config,
        &config.source_path,
        project,
        path,
        Some(seat),
        &fleet,
        false,
        false,
        &Timing::default(),
    ) {
        Outcome::Failed { message } => Err(message),
        Outcome::Opened { message, .. }
        | Outcome::Idle { message }
        | Outcome::Reseed { message, .. } => Ok(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    use crate::commands::{drive, load_config_str};
    use mv_engine::runner::RunnerError;
    use serde_json::json;

    use crate::commands::worktrees::herdr_env::HerdrEnvGuard;

    /// Card `20261114-b-74029b`: `with_project_seed`/`with_home_seed`
    /// (this file's own `write_project_seed` and `launch_project`'s
    /// reseed/stale-orchestrator branches) reach `state_dir_from_config`
    /// at this file's lines ~743/~779, the same failure mode
    /// `commands::sweep`/`commands::dispatch`/`commands::council`/
    /// `commands::review_policy`/`commands::seat`/`commands::tasks` each
    /// close with a guard of this same name — this module had none.
    struct StateDirEnvGuard {
        _herdr: HerdrEnvGuard,
        _dir: tempfile::TempDir,
        previous_state_dir: Option<std::ffi::OsString>,
        previous_plugin_state_dir: Option<std::ffi::OsString>,
        previous_config: Option<std::ffi::OsString>,
    }

    impl StateDirEnvGuard {
        fn new() -> Self {
            let herdr = HerdrEnvGuard::unreachable();
            let dir = mv_core::test_support::private_tempdir();
            let previous_state_dir = std::env::var_os("MULTIVERSE_STATE_DIR");
            let previous_plugin_state_dir = std::env::var_os("HERDR_PLUGIN_STATE_DIR");
            let previous_config = std::env::var_os("MULTIVERSE_CONFIG");
            std::env::set_var("MULTIVERSE_STATE_DIR", dir.path());
            std::env::set_var("HERDR_PLUGIN_STATE_DIR", dir.path());
            std::env::remove_var("MULTIVERSE_CONFIG");
            Self {
                _herdr: herdr,
                _dir: dir,
                previous_state_dir,
                previous_plugin_state_dir,
                previous_config,
            }
        }
    }

    impl Drop for StateDirEnvGuard {
        fn drop(&mut self) {
            match self.previous_state_dir.take() {
                Some(value) => std::env::set_var("MULTIVERSE_STATE_DIR", value),
                None => std::env::remove_var("MULTIVERSE_STATE_DIR"),
            }
            match self.previous_plugin_state_dir.take() {
                Some(value) => std::env::set_var("HERDR_PLUGIN_STATE_DIR", value),
                None => std::env::remove_var("HERDR_PLUGIN_STATE_DIR"),
            }
            match self.previous_config.take() {
                Some(value) => std::env::set_var("MULTIVERSE_CONFIG", value),
                None => std::env::remove_var("MULTIVERSE_CONFIG"),
            }
        }
    }

    #[test]
    fn a_project_under_the_temp_root_is_temporary() {
        // `tempfile::tempdir()` removes this on drop, including on panic
        // (card `20261115-b-c8065f`: the plain `create_dir_all` this
        // replaced only cleaned up past the assertion below).
        let dir = mv_core::test_support::private_tempdir();
        assert!(projects_are_temporary(std::iter::once(dir.path())));
    }

    #[test]
    fn an_ordinary_project_path_is_not_temporary() {
        assert!(!projects_are_temporary(std::iter::once(Path::new("/"))));
    }

    #[test]
    fn no_projects_is_not_temporary() {
        assert!(!projects_are_temporary(std::iter::empty()));
    }

    #[test]
    fn temp_refusal_is_skipped_when_the_operator_opts_in() {
        let refusal =
            temporary_projects_refusal_with(std::iter::once(std::env::temp_dir().as_path()), true);
        assert!(refusal.is_none());
    }

    #[test]
    fn naming_parts_feed_python_agent_name() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        let config = load_config_str(
            &format!(
                "[accounts.nexus-seat]\n\
                 kind = \"claude\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
                 config_dir = '{}'\n\
                 interactive = true\n\
                 command = \"claude-interactive\"\n\
                 [projects.sandbox]\npath = '{}'\n",
                dir.path().display(),
                sandbox.display()
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        let project = &config.projects["sandbox"];
        let seat = config.accounts.values().find(|a| a.interactive);
        let (seat_short, project_short) = naming_parts(project, seat);
        assert_eq!(seat_short, "ne");
        assert_eq!(project_short, "");
        assert_eq!(
            nexus_agent_name(&project.name, seat_short, project_short).unwrap(),
            "sandbox-nexu-ne"
        );
        assert_eq!(
            nexus_legacy_agent_name(&project.name, seat_short, project_short).unwrap(),
            "sandbox-orch-ne"
        );
    }

    /// Python `cli.py:5842-5846` + `Path.home()`: a claude-kind interactive
    /// seat is always wrapped. Empty `HOME` resolves to `/`; unset `HOME`
    /// falls back to the passwd database. Neither path launches the bare
    /// command (the previous unit test explicitly accepted that hole).
    // Unix only: an empty HOME means `/`.
    #[cfg(unix)]
    #[test]
    fn nexus_launch_script_never_launches_claude_bare_when_home_is_missing_or_empty() {
        let (_dir, config) = chained_fixture(true);
        let directives = Path::new("/fleet/directives");
        let claude = &config.accounts["nexus-seat"];
        let config_dir = Path::new(claude.config_dir.as_raw());

        let empty = nexus_launch_script(
            claude,
            "claude-interactive",
            "",
            None,
            Some(Path::new("")),
            directives,
        )
        .unwrap();
        assert_ne!(
            empty, "claude-interactive",
            "an empty HOME must not skip the deny wrapper"
        );
        assert_eq!(
            empty,
            mv_engine::trust::claude_orchestrator_launch(
                "claude-interactive",
                config_dir,
                Path::new("/"),
                directives,
            )
        );

        let unset =
            nexus_launch_script(claude, "claude-interactive", "", None, None, directives).unwrap();
        assert_ne!(
            unset, "claude-interactive",
            "an unset HOME must not skip the deny wrapper"
        );
        assert!(
            unset.contains("--disallowedTools"),
            "unset HOME must still carry Edit denies, got {unset:?}"
        );
    }

    #[test]
    fn nexus_launch_script_keeps_other_kinds_bare() {
        let (_dir, config) = chained_fixture(true);
        let directives = Path::new("/fleet/directives");
        let home = Path::new("/home/demo");
        assert_eq!(
            nexus_launch_script(
                &config.accounts["worker"],
                "codex --flag",
                "",
                None,
                Some(home),
                directives
            )
            .unwrap(),
            "codex --flag"
        );
    }

    /// A config with one command-less seat of `kind`, plus a Nexus role
    /// model for it.
    fn commandless_seat(kind: &str, var: &str) -> (tempfile::TempDir, Config) {
        let dir = mv_core::test_support::private_tempdir();
        let home = dir.path().join("seat home");
        std::fs::create_dir_all(&home).unwrap();
        let toml = format!(
            "[accounts.seat]
\
             kind = \"{kind}\"
\
             config_dir_var = \"{var}\"
\
             config_dir = '{}'
\
             pool = \"{kind}\"
\
             [roles.nexus]
\
             write_scope = \"none\"
\
             effort = \"high\"
\
             [roles.nexus.models]
\
             {kind} = \"test-model\"
",
            home.display()
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        (dir, config)
    }

    /// Card `20261207-b-c5c711`: a command-less Antigravity seat runs the
    /// `agy` binary with dispatch's launch flags, never the config kind
    /// word, and never an `env` login prefix.
    #[test]
    fn nexus_launch_script_runs_agy_with_its_launch_flags_for_a_commandless_seat() {
        let (_dir, config) = commandless_seat("antigravity", "ANTIGRAVITY_HOME");
        let seat = &config.accounts["seat"];
        let model = nexus_model(&config, seat);
        let effort = config.roles[&Role::Nexus].effort.as_deref();
        let script = nexus_launch_script(
            seat,
            "antigravity",
            &model,
            effort,
            Some(Path::new("/home/demo")),
            Path::new("/fleet/directives"),
        )
        .unwrap();
        assert!(
            script.starts_with("agy --mode auto --dangerously-skip-permissions --model test-model"),
            "{script:?}"
        );
        assert_eq!(
            script,
            "agy --mode auto --dangerously-skip-permissions --model test-model --effort high"
        );
        assert!(argv::pane_run_fits(&script));
        assert!(!script.contains("ANTIGRAVITY_HOME"), "{script:?}");
    }

    /// A configured `command` is still run as written on an Antigravity
    /// seat — the operator's wrapper wins over the built-in flags.
    #[test]
    fn nexus_launch_script_keeps_a_configured_agy_command() {
        let (_dir, mut config) = commandless_seat("antigravity", "ANTIGRAVITY_HOME");
        let seat = config.accounts.get_mut("seat").unwrap();
        seat.command = "agy-wrapper --review".into();
        let script = nexus_launch_script(
            seat,
            "agy-wrapper --review",
            "test-model",
            None,
            Some(Path::new("/home/demo")),
            Path::new("/fleet/directives"),
        )
        .unwrap();
        assert_eq!(script, "agy-wrapper --review");
    }

    /// Card `20261207-b-c5c711`: a command-less non-agy seat carries its
    /// login on the launch line, since the Nexus pane has no spawn env.
    #[test]
    fn nexus_launch_script_prefixes_a_commandless_seat_with_its_login_env() {
        let (dir, config) = commandless_seat("codex", "CODEX_HOME");
        let seat = &config.accounts["seat"];
        let home = dir.path().join("seat home");
        let script = nexus_launch_script(
            seat,
            "codex",
            "test-model",
            None,
            Some(Path::new("/home/demo")),
            Path::new("/fleet/directives"),
        )
        .unwrap();
        assert_eq!(script, format!("env 'CODEX_HOME={}' codex", home.display()));

        let (dir, config) = commandless_seat("claude", "CLAUDE_CONFIG_DIR");
        let seat = &config.accounts["seat"];
        let home = dir.path().join("seat home");
        let directives = Path::new(concat!(drive!(), "/fleet/directives"));
        let user_home = Path::new(concat!(drive!(), "/home/demo"));
        let script = nexus_launch_script(
            seat,
            "claude",
            "test-model",
            None,
            Some(user_home),
            directives,
        )
        .unwrap();
        assert_eq!(
            script,
            format!(
                "env 'CLAUDE_CONFIG_DIR={}' {}",
                home.display(),
                mv_engine::trust::claude_orchestrator_launch(
                    "claude", &home, user_home, directives,
                )
            )
        );
    }

    /// Claude names no form for a network folder in a rule, so the denies for
    /// it could protect nothing.
    #[test]
    fn a_claude_seat_is_refused_on_windows_when_a_deny_could_not_match() {
        let (_dir, config) = commandless_seat("claude", "CLAUDE_CONFIG_DIR");
        let script = nexus_launch_script(
            &config.accounts["seat"],
            "claude",
            "test-model",
            None,
            Some(Path::new(concat!(drive!(), "/home/demo"))),
            Path::new(r"\\server\share\directives"),
        );
        assert_eq!(script.is_err(), cfg!(windows), "{script:?}");
    }

    #[test]
    fn resolve_python_home_matches_pathlib() {
        use std::ffi::OsStr;
        assert_eq!(
            resolve_python_home_from(Some(OsStr::new("/home/demo"))),
            Some(PathBuf::from("/home/demo"))
        );
        assert_eq!(
            resolve_python_home_from(Some(OsStr::new(""))),
            Some(PathBuf::from("/"))
        );
    }

    #[test]
    fn review_policy_summary_matches_python_prose_with_critic_display_name() {
        let policy = ReviewPolicy::default();
        let summary = review_policy_summary(&policy);
        assert!(summary.starts_with(
            "- Cross-vendor review required for: security, auth, migration, deletion, secrets, release."
        ));
        assert!(summary.contains(
            "- Re-review after REVISE: diff — only the fix-round diff plus the original findings, not the whole change again."
        ));
        assert!(summary.contains(
            "- Low-risk batching: on — up to 6 merged low-risk lane(s) accumulate for one Critic over several lanes."
        ));
        assert!(summary.contains(
            "- After 2 REVISE round(s), stop asking for another review and escalate to the nexus instead."
        ));
        assert!(summary.contains(
            "- Review scope: diff — a scoped brief built from the lane's diff against its merge base, truncated at 1500 line(s); read only what it touches."
        ));
        assert!(summary.contains(
            "- Critic effort: medium. Output: terse — verdict plus numbered findings, no prose."
        ));
        assert!(summary.contains(
            "- Timeout: 30 minute(s) — `multiverse sweep` flags a critic still running past this."
        ));
        assert!(summary.contains("- Minimum quota to dispatch: 20%"));
        assert!(summary.contains("- Run tests: no — the nexus already ran the mutations"));
        assert!(summary.contains("- Critic dispatch budget: 3 per project per rolling 24h window"));
        assert!(!summary.contains("Reviewer"));
        assert!(!summary.contains("reviewer"));
        assert!(!summary.contains("orchestrator"));
        assert!(!summary.contains("Orchestrator"));
    }

    fn chained_fixture(worker_available: bool) -> (tempfile::TempDir, Config) {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let claude_home = dir.path().join("claude-home");
        let worker_home = dir.path().join("worker-home");
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::create_dir_all(&claude_home).unwrap();
        std::fs::create_dir_all(&worker_home).unwrap();
        let available = if worker_available {
            ""
        } else {
            "available = false\nunavailable_reason = \"quota exhausted\"\n"
        };
        let toml = format!(
            "[accounts.nexus-seat]\n\
             kind = \"claude\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = '{}'\n\
             interactive = true\n\
             command = \"claude-interactive\"\n\
             [accounts.worker]\n\
             kind = \"codex\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = '{}'\n\
             command = \"codex\"\n\
             {available}\
             [projects.sandbox]\n\
             path = '{}'\n\
             [projects.sandbox.chains]\n\
             scout = [\"worker\"]\n\
             builder = [\"worker\"]\n\
             critic = [\"worker\"]\n\
             nexus = [\"nexus-seat\"]\n\
             council = [\"worker\"]\n",
            claude_home.display(),
            worker_home.display(),
            sandbox.display()
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();
        (dir, config)
    }

    #[test]
    fn dispatchable_roles_lists_selector_resolved_seats_and_omits_nexus_and_council() {
        let (_dir, config) = chained_fixture(true);
        let project = &config.projects["sandbox"];
        let rows = dispatchable_roles(&config, project);
        let by_role: Vec<(SeedRole, Result<&str, &str>)> = rows
            .iter()
            .map(|row| {
                (
                    row.role,
                    row.account
                        .as_ref()
                        .map(|name| name.as_str())
                        .map_err(|reason| reason.as_str()),
                )
            })
            .collect();
        assert_eq!(
            by_role,
            vec![
                (SeedRole::Scout, Ok("worker")),
                (SeedRole::Builder, Ok("worker")),
                (SeedRole::Critic, Ok("worker")),
            ]
        );
    }

    #[test]
    fn dispatchable_roles_records_the_selector_exhaustion_reason() {
        let (_dir, config) = chained_fixture(false);
        let project = &config.projects["sandbox"];
        let rows = dispatchable_roles(&config, project);
        assert_eq!(rows.len(), 3);
        for row in &rows {
            let reason = row.account.as_ref().expect_err("chain is exhausted");
            assert!(
                reason.contains("worker") && reason.contains("quota exhausted"),
                "{reason}"
            );
        }
    }

    #[test]
    fn seed_render_includes_the_dispatch_table_and_review_policy_bullets() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        std::fs::create_dir_all(sandbox.join(".multiverse")).unwrap();
        let (_hold, config) = chained_fixture(true);
        let project = &config.projects["sandbox"];
        let roles = dispatchable_roles(&config, project);
        let review_policy = review_policy_summary(&config.review_policy);
        let directives = dir.path().join("directives");
        let context = SeedContext {
            project: &project.name,
            repository: &sandbox,
            handoff: nexus_seed::Handoff::None,
            directives_root: &directives,
            roles: &roles,
            review_policy: &review_policy,
            max_concurrent: config.max_concurrent as usize,
            dispatch_min_quota_percent: config.dispatch_min_quota_percent.min(100) as u8,
            lend_interactive_to_workers: config.lend_interactive_to_workers,
            role_prompt: None,
        };
        let rendered = nexus_seed::render_seed(&context);
        assert!(rendered.contains("| Scout | worker |"), "{rendered}");
        assert!(rendered.contains("| Builder | worker |"), "{rendered}");
        assert!(rendered.contains("| Critic | worker |"), "{rendered}");
        assert!(rendered.contains("--role scout"), "{rendered}");
        assert!(!rendered.contains("| Nexus |"), "{rendered}");
        assert!(!rendered.contains("| Council |"), "{rendered}");
        assert!(
            rendered.contains("- Cross-vendor review required for:"),
            "{rendered}"
        );
        assert!(rendered.contains("- Critic effort: medium."), "{rendered}");
    }

    #[test]
    fn handoff_summary_names_the_card_file_or_absence() {
        let card = nexus_seed::Handoff::Card {
            item: "20261101-b-5fd767".into(),
            title: "Handoff 2026-11-01".into(),
        };
        assert_eq!(
            handoff_summary(&card),
            "handoff: backlog card 20261101-b-5fd767 (\"Handoff 2026-11-01\")"
        );
        let file = nexus_seed::Handoff::File(PathBuf::from(".multiverse/handoff.md"));
        assert_eq!(
            handoff_summary(&file),
            "handoff: file .multiverse/handoff.md"
        );
        assert_eq!(
            handoff_summary(&nexus_seed::Handoff::None),
            "handoff: none recorded"
        );
    }

    #[test]
    fn batch_summary_project_only_run_names_the_repository_isolation_rule() {
        let summary = batch_summary(true, 2, 2, 2, 0).unwrap();
        assert!(summary.contains("each project's own Nexus"), "{summary}");
        assert!(!summary.contains("**Nexus**"), "{summary}");
        assert!(summary.contains("no other repository exists"), "{summary}");
        assert!(!summary.contains("home Nexus"), "{summary}");
        assert!(
            !summary.to_lowercase().contains("orchestrator"),
            "{summary}"
        );
    }

    #[test]
    fn batch_summary_hub_only_run_uses_home_wording_and_claims_no_repository() {
        let summary = batch_summary(true, 1, 0, 0, 1).unwrap();
        assert!(summary.contains("home Nexus"), "{summary}");
        assert!(!summary.contains("**Nexus**"), "{summary}");
        assert!(summary.contains("no repository of its own"), "{summary}");
        assert!(!summary.contains("no other repository exists"), "{summary}");
        assert!(
            !summary.to_lowercase().contains("orchestrator"),
            "{summary}"
        );
    }

    #[test]
    fn batch_summary_mixed_hub_and_project_batch_prints_both_paragraphs() {
        let summary = batch_summary(true, 3, 2, 2, 1).unwrap();
        assert!(summary.contains("each project's own Nexus"), "{summary}");
        assert!(!summary.contains("**Nexus**"), "{summary}");
        assert!(summary.contains("no other repository exists"), "{summary}");
        assert!(summary.contains("home Nexus"), "{summary}");
        assert!(summary.contains("no repository of its own"), "{summary}");
        assert!(
            !summary.to_lowercase().contains("orchestrator"),
            "{summary}"
        );
    }

    #[test]
    fn batch_summary_reports_unseeded_panes_regardless_of_hub_or_project() {
        let summary = batch_summary(true, 2, 2, 1, 0).unwrap();
        assert!(
            summary.contains("1 pane(s) were opened but never told"),
            "{summary}"
        );
        assert!(!summary.contains("**Nexus**"), "{summary}");
    }

    #[test]
    fn batch_summary_without_an_interactive_seat_never_mentions_a_seeded_pane() {
        let summary = batch_summary(false, 0, 0, 0, 0).unwrap();
        assert!(summary.contains("No account is marked"), "{summary}");
    }

    #[test]
    fn batch_summary_is_none_when_nothing_opened() {
        assert_eq!(batch_summary(true, 0, 0, 0, 0), None);
    }

    #[test]
    fn config_load_error_message_appends_the_migrate_fix_only_for_retired_role_keys() {
        let retired = "roles.fixer: \"fixer\" is a retired role key; run the config migrator \
             (`multiverse config migrate`) to rewrite it before loading this file"
            .to_string();
        let fixed = config_load_error_message(retired.clone());
        assert!(fixed.starts_with(&retired));
        assert!(fixed.contains(MIGRATE_FIX_LINE));

        let unrelated = "malformed TOML: oops".to_string();
        assert_eq!(config_load_error_message(unrelated.clone()), unrelated);
    }

    fn ok(payload: serde_json::Value) -> CommandResult {
        CommandResult {
            argv: Vec::new(),
            returncode: 0,
            stdout: String::new(),
            stderr: String::new(),
            payload: Some(payload),
            protocol_error: None,
        }
    }

    fn failed(message: &str) -> CommandResult {
        CommandResult {
            argv: Vec::new(),
            returncode: 1,
            stdout: String::new(),
            stderr: message.to_string(),
            payload: None,
            protocol_error: None,
        }
    }

    struct Scripted {
        replies: VecDeque<(&'static str, CommandResult)>,
        calls: Vec<String>,
    }

    impl Scripted {
        fn new(replies: Vec<(&'static str, CommandResult)>) -> Self {
            Self {
                replies: replies.into_iter().collect(),
                calls: Vec::new(),
            }
        }
    }

    impl Herdr for Scripted {
        fn call(
            &mut self,
            command: &argv::HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let action = command.argv[1..].join(" ");
            self.calls.push(action.clone());
            let (expected, reply) = self
                .replies
                .pop_front()
                .unwrap_or_else(|| panic!("unexpected call: {action}"));
            assert!(
                action.starts_with(expected),
                "expected a call starting with {expected:?}, got {action:?}"
            );
            Ok(reply)
        }
    }

    fn sandbox_fixture(name: &str) -> (tempfile::TempDir, PathBuf, Config, PathBuf) {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join(name);
        std::fs::create_dir_all(sandbox.join(".multiverse")).unwrap();
        let toml = format!("[projects.sandbox]\npath = '{}'\n", sandbox.display());
        let config_path = sandbox.join("config.toml");
        let config = load_config_str(&toml, &config_path).unwrap();
        (dir, sandbox, config, config_path)
    }

    fn empty_fleet() -> FleetState {
        let mut herdr = Scripted::new(vec![
            ("workspace list", ok(json!({"result": {"workspaces": []}}))),
            ("pane list", ok(json!({"result": {"panes": []}}))),
        ]);
        FleetState::fetch(&mut herdr, false).unwrap()
    }

    fn open_fleet(project: &str, path: &Path) -> FleetState {
        let cwd = path.to_string_lossy().into_owned();
        let mut herdr = Scripted::new(vec![
            (
                "workspace list",
                ok(json!({"result": {"workspaces": [{"label": project, "workspace_id": "w1"}]}})),
            ),
            (
                "pane list",
                ok(json!({"result": {"panes": [{"workspace_id": "w1", "foreground_cwd": cwd}]}})),
            ),
        ]);
        FleetState::fetch(&mut herdr, false).unwrap()
    }

    fn outcome_message(outcome: Outcome) -> String {
        match outcome {
            Outcome::Opened { message, .. }
            | Outcome::Idle { message }
            | Outcome::Reseed { message, .. }
            | Outcome::Failed { message } => message,
        }
    }

    #[test]
    fn dashboard_for_is_true_when_the_flag_is_set_or_the_project_is_listed() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        std::fs::create_dir_all(&sandbox).unwrap();
        let config = load_config_str(
            &format!("[projects.sandbox]\npath = '{}'\n", sandbox.display()),
            Path::new("config.toml"),
        )
        .unwrap();
        assert!(dashboard_for(true, &config, "sandbox"));
        assert!(!dashboard_for(false, &config, "sandbox"));
        // Decided change 3 (`20261108-b-81cb2b`): the default
        // `[board].dashboard_tab` project list is now empty, not
        // `["multiverse"]` — `launch_project` never calls this for the hub
        // anyway (its board is the live plugin dashboard pane opened
        // directly), but the function's own default no longer names it
        // either.
        assert!(!dashboard_for(false, &config, "multiverse"));

        let enabled = load_config_str(
            &format!(
                "[board]\ndashboard_tab = true\n[projects.sandbox]\npath = '{}'\n",
                sandbox.display()
            ),
            Path::new("config.toml"),
        )
        .unwrap();
        assert!(dashboard_for(false, &enabled, "sandbox"));
    }

    #[test]
    fn a_re_list_under_the_start_lock_reports_a_concurrent_start() {
        let _state = StateDirEnvGuard::new();
        let (_dir, sandbox, config, config_path) = sandbox_fixture("sandbox");
        let project = &config.projects["sandbox"];
        let cwd = sandbox.to_string_lossy().into_owned();
        let mut herdr = Scripted::new(vec![
            (
                "workspace list",
                ok(json!({"result": {"workspaces": [{"label": "sandbox", "workspace_id": "w1"}]}})),
            ),
            (
                "pane list",
                ok(json!({"result": {"panes": [{"workspace_id": "w1", "foreground_cwd": cwd}]}})),
            ),
        ]);
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            None,
            &empty_fleet(),
            false,
            true,
            &Timing::default(),
        ));
        assert!(
            message.contains("already open — opened by a concurrent `start` while this one waited"),
            "{message}"
        );
        assert!(!message.contains("dashboard"));
        assert_eq!(
            herdr.calls,
            vec!["workspace list".to_string(), "pane list".to_string()]
        );
    }

    #[test]
    fn an_ordinary_projects_fresh_create_issues_no_pane_split() {
        // Decided change 1c (`20261108-b-81cb2b`), revised by
        // `20261204-b-56afa4`: only the hub's workspace gets the live
        // dashboard pane; an ordinary project's own fresh create must
        // never call `pane split` (and never opens a `board` tab either).
        let _state = StateDirEnvGuard::new();
        let (_dir, sandbox, config, config_path) = sandbox_fixture("sandbox");
        let project = &config.projects["sandbox"];
        let mut herdr = Scripted::new(vec![
            ("workspace list", ok(json!({"result": {"workspaces": []}}))),
            ("pane list", ok(json!({"result": {"panes": []}}))),
            (
                "workspace create",
                ok(
                    json!({"result": {"workspace": {"workspace_id": "w1"}, "root_pane": {"pane_id": "w1:p1"}}}),
                ),
            ),
        ]);
        let outcome = launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            None,
            &empty_fleet(),
            false,
            false,
            &Timing::default(),
        );
        assert!(matches!(outcome, Outcome::Opened { .. }));
        assert!(
            herdr
                .calls
                .iter()
                .all(|call| !call.starts_with("pane split")),
            "{:?}",
            herdr.calls
        );
    }

    #[test]
    fn ensure_dashboard_tab_reports_already_open_when_the_label_has_a_live_pane() {
        let (_dir, sandbox, config, config_path) = sandbox_fixture("sandbox");
        let project = &config.projects["sandbox"];
        let mut herdr = Scripted::new(vec![
            (
                "tab list",
                ok(
                    json!({"result": {"tabs": [{"tab_id": "w1:t2", "workspace_id": "w1", "label": "dashboard", "pane_count": 1}]}}),
                ),
            ),
            (
                "pane list",
                ok(
                    json!({"result": {"panes": [{"pane_id": "w1:p2", "tab_id": "w1:t2", "workspace_id": "w1"}]}}),
                ),
            ),
        ]);
        let lines = ensure_dashboard_tab(&mut herdr, &config_path, project, &sandbox, "w1");
        assert_eq!(lines, vec!["      dashboard tab already open".to_string()]);
        assert_eq!(
            herdr.calls,
            vec![
                "tab list --workspace w1".to_string(),
                "pane list --workspace w1".to_string(),
            ]
        );
    }

    #[test]
    fn ensure_dashboard_tab_reopens_when_stale_tab_has_no_live_pane() {
        let (_dir, sandbox, config, config_path) = sandbox_fixture("sandbox");
        let project = &config.projects["sandbox"];
        let mut herdr = Scripted::new(vec![
            (
                "tab list",
                ok(
                    json!({"result": {"tabs": [{"tab_id": "w1:t2", "workspace_id": "w1", "label": "dashboard", "pane_count": 1}]}}),
                ),
            ),
            (
                "pane list",
                ok(
                    json!({"result": {"panes": [{"pane_id": "w1:p1", "tab_id": "w1:t1", "workspace_id": "w1"}]}}),
                ),
            ),
            (
                "tab create",
                ok(json!({"result": {"root_pane": {"pane_id": "w1:p3"}}})),
            ),
            ("pane run", ok(json!({"result": {}}))),
        ]);
        let lines = ensure_dashboard_tab(&mut herdr, &config_path, project, &sandbox, "w1");
        assert_eq!(lines, vec!["      dashboard tab running".to_string()]);
        assert_eq!(herdr.calls.len(), 4);
        assert!(herdr.calls[2].starts_with("tab create --workspace w1"));
        assert!(herdr.calls[3].contains("board sandbox --watch"));
    }

    #[test]
    fn ensure_dashboard_tab_runs_the_board_watcher_after_create() {
        let (_dir, sandbox, config, config_path) = sandbox_fixture("sandbox");
        let project = &config.projects["sandbox"];
        let mut herdr = Scripted::new(vec![
            ("tab list", ok(json!({"result": {"tabs": []}}))),
            (
                "tab create",
                ok(json!({"result": {"root_pane": {"pane_id": "w1:p2"}}})),
            ),
            ("pane run", ok(json!({"result": {}}))),
        ]);
        let lines = ensure_dashboard_tab(&mut herdr, &config_path, project, &sandbox, "w1");
        assert_eq!(lines, vec!["      dashboard tab running".to_string()]);
        assert_eq!(herdr.calls.len(), 3);
        assert!(herdr.calls[0].starts_with("tab list --workspace w1"));
        assert!(herdr.calls[1].starts_with("tab create --workspace w1"));
        assert!(
            herdr.calls[2].starts_with("pane run w1:p2 "),
            "{}",
            herdr.calls[2]
        );
        assert!(herdr.calls[2].contains("board sandbox --watch"));
    }

    #[test]
    fn ensure_dashboard_tab_reports_failed_when_create_is_refused() {
        let (_dir, sandbox, config, config_path) = sandbox_fixture("sandbox");
        let project = &config.projects["sandbox"];
        let mut herdr = Scripted::new(vec![
            ("tab list", ok(json!({"result": {"tabs": []}}))),
            ("tab create", failed("tab create refused")),
        ]);
        let lines = ensure_dashboard_tab(&mut herdr, &config_path, project, &sandbox, "w1");
        assert_eq!(
            lines,
            vec!["      dashboard tab FAILED — tab create refused".to_string()]
        );
    }

    #[test]
    fn home_board_script_defaults_to_one_shot_and_adds_watch_only_when_asked() {
        let config_path = Path::new("/sandbox/config.toml");
        let one_shot = home_board_script("multiverse", config_path, false);
        assert!(one_shot.contains("board --all --read-only"), "{one_shot}");
        assert!(!one_shot.contains("--watch"), "{one_shot}");

        let watched = home_board_script("multiverse", config_path, true);
        assert!(
            watched.contains("board --all --watch --read-only"),
            "{watched}"
        );
    }

    #[test]
    fn board_tab_scripts_do_not_force_color_on_or_off() {
        // Colour is decided inside `board` (Auto follows the pane's
        // TERM/COLORTERM; NO_COLOR and `[board].color` still apply), not
        // by the pane-run argv, so this script never fights the operator.
        let config_path = Path::new("/sandbox/config.toml");
        let dashboard = dashboard_tab_script("multiverse", config_path, "--all");
        let home_once = home_board_script("multiverse", config_path, false);
        let home_watch = home_board_script("multiverse", config_path, true);
        for script in [&dashboard, &home_once, &home_watch] {
            assert!(!script.contains("--color"), "{script}");
            assert!(!script.contains("--no-color"), "{script}");
        }
    }

    #[test]
    fn ensure_home_board_tab_reports_already_open_when_live_pane_exists() {
        let (_dir, sandbox, _config, config_path) = sandbox_fixture("sandbox");
        let mut herdr = Scripted::new(vec![
            (
                "tab list",
                ok(
                    json!({"result": {"tabs": [{"tab_id": "w1:t2", "workspace_id": "w1", "label": "board", "pane_count": 1}]}}),
                ),
            ),
            (
                "pane list",
                ok(
                    json!({"result": {"panes": [{"pane_id": "w1:p2", "tab_id": "w1:t2", "workspace_id": "w1", "label": "board"}]}}),
                ),
            ),
        ]);
        let lines = ensure_home_board_tab(&mut herdr, &config_path, &sandbox, "w1", false);
        assert_eq!(lines, vec!["      board tab already open".to_string()]);
        assert_eq!(
            herdr.calls,
            vec![
                "tab list --workspace w1".to_string(),
                "pane list --workspace w1".to_string(),
            ]
        );
        assert!(herdr
            .calls
            .iter()
            .all(|call| !call.starts_with("tab create") && !call.starts_with("plugin pane open")));
    }

    #[test]
    fn ensure_home_board_tab_reopens_when_stale_board_tab_has_no_live_pane() {
        let (_dir, sandbox, _config, config_path) = sandbox_fixture("sandbox");
        let mut herdr = Scripted::new(vec![
            (
                "tab list",
                ok(
                    json!({"result": {"tabs": [{"tab_id": "w1:t2", "workspace_id": "w1", "label": "board", "pane_count": 1}]}}),
                ),
            ),
            (
                "pane list",
                ok(
                    json!({"result": {"panes": [{"pane_id": "w1:p1", "tab_id": "w1:t1", "workspace_id": "w1"}]}}),
                ),
            ),
            (
                "tab create",
                ok(json!({"result": {"root_pane": {"pane_id": "w1:p3"}}})),
            ),
            ("pane rename", ok(json!({"result": {}}))),
            ("pane run", ok(json!({"result": {}}))),
        ]);
        let lines = ensure_home_board_tab(&mut herdr, &config_path, &sandbox, "w1", true);
        assert_eq!(lines, vec!["      board tab running".to_string()]);
        assert_eq!(herdr.calls.len(), 5);
        assert_eq!(herdr.calls[0], "tab list --workspace w1");
        assert_eq!(herdr.calls[1], "pane list --workspace w1");
        assert!(
            herdr.calls[2].starts_with("tab create --workspace w1")
                && herdr.calls[2].contains("--label board"),
            "{}",
            herdr.calls[2]
        );
        assert_eq!(herdr.calls[3], "pane rename w1:p3 board");
        assert!(
            herdr.calls[4].contains("board --all --watch --read-only"),
            "{}",
            herdr.calls[4]
        );
    }

    #[test]
    fn ensure_home_board_tab_reopens_when_stale_board_tab_reports_zero_panes() {
        let (_dir, sandbox, _config, config_path) = sandbox_fixture("sandbox");
        let mut herdr = Scripted::new(vec![
            (
                "tab list",
                ok(
                    json!({"result": {"tabs": [{"tab_id": "w1:t2", "workspace_id": "w1", "label": "board", "pane_count": 0}]}}),
                ),
            ),
            (
                "tab create",
                ok(json!({"result": {"root_pane": {"pane_id": "w1:p3"}}})),
            ),
            ("pane rename", ok(json!({"result": {}}))),
            ("pane run", ok(json!({"result": {}}))),
        ]);
        let lines = ensure_home_board_tab(&mut herdr, &config_path, &sandbox, "w1", false);
        assert_eq!(lines, vec!["      board tab running".to_string()]);
        assert!(herdr.calls[1].contains("--label board"));
        assert_eq!(herdr.calls[2], "pane rename w1:p3 board");
        assert!(herdr.calls[3].contains("board --all --read-only"));
        assert!(!herdr.calls[3].contains("--watch"));
    }

    #[test]
    fn ensure_home_board_tab_names_tab_and_pane_board_and_runs_once_by_default() {
        let (_dir, sandbox, _config, config_path) = sandbox_fixture("sandbox");
        let mut herdr = Scripted::new(vec![
            ("tab list", ok(json!({"result": {"tabs": []}}))),
            (
                "tab create",
                ok(json!({"result": {"root_pane": {"pane_id": "w1:p2"}}})),
            ),
            ("pane rename", ok(json!({"result": {}}))),
            ("pane run", ok(json!({"result": {}}))),
        ]);
        let lines = ensure_home_board_tab(&mut herdr, &config_path, &sandbox, "w1", false);
        assert_eq!(lines, vec!["      board tab running".to_string()]);
        assert_eq!(herdr.calls.len(), 4);
        assert!(herdr.calls[0].starts_with("tab list --workspace w1"));
        assert!(herdr.calls[1].starts_with("tab create --workspace w1"));
        assert!(
            herdr.calls[1].contains("--label board"),
            "{}",
            herdr.calls[1]
        );
        assert_eq!(herdr.calls[2], "pane rename w1:p2 board");
        assert!(
            herdr.calls[3].starts_with("pane run w1:p2 "),
            "{}",
            herdr.calls[3]
        );
        assert!(herdr.calls[3].contains("board --all --read-only"));
        assert!(!herdr.calls[3].contains("--watch"));
        assert!(herdr
            .calls
            .iter()
            .all(|call| !call.starts_with("plugin pane open")));
    }

    #[test]
    fn ensure_home_board_tab_reports_failed_when_create_is_refused() {
        let (_dir, sandbox, _config, config_path) = sandbox_fixture("sandbox");
        let mut herdr = Scripted::new(vec![
            ("tab list", ok(json!({"result": {"tabs": []}}))),
            ("tab create", failed("tab create refused")),
        ]);
        let lines = ensure_home_board_tab(&mut herdr, &config_path, &sandbox, "w1", false);
        assert_eq!(
            lines,
            vec!["      board tab FAILED — tab create refused".to_string()]
        );
    }

    fn hub_fixture_with(extra_toml: &str) -> (tempfile::TempDir, PathBuf, Config, PathBuf) {
        let dir = mv_core::test_support::private_tempdir();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".multiverse")).unwrap();
        let toml = format!(
            "{extra_toml}[projects.{HUB_PROJECT_NAME}]\npath = '{}'\n",
            home.display()
        );
        let config_path = home.join("config.toml");
        let config = load_config_str(&toml, &config_path).unwrap();
        (dir, home, config, config_path)
    }

    fn hub_fixture() -> (tempfile::TempDir, PathBuf, Config, PathBuf) {
        hub_fixture_with("")
    }

    #[test]
    fn hub_fresh_start_opens_one_shot_board_tab_and_watch_only_via_flag_or_config() {
        let _state = StateDirEnvGuard::new();
        // Default: one-shot (no --watch).
        {
            let (_dir, home, config, config_path) = hub_fixture();
            let project = &config.projects[HUB_PROJECT_NAME];
            let mut herdr = Scripted::new(vec![
                ("workspace list", ok(json!({"result": {"workspaces": []}}))),
                ("pane list", ok(json!({"result": {"panes": []}}))),
                (
                    "workspace create",
                    ok(
                        json!({"result": {"workspace": {"workspace_id": "w1"}, "root_pane": {"pane_id": "w1:p1"}}}),
                    ),
                ),
                ("tab list", ok(json!({"result": {"tabs": []}}))),
                (
                    "tab create",
                    ok(json!({"result": {"root_pane": {"pane_id": "w1:p2"}}})),
                ),
                ("pane rename", ok(json!({"result": {}}))),
                ("pane run", ok(json!({"result": {}}))),
            ]);
            let message = outcome_message(launch_project(
                &mut herdr,
                &config,
                &config_path,
                project,
                &home,
                None,
                &empty_fleet(),
                false,
                false,
                &Timing::default(),
            ));
            assert!(message.contains("board tab running"), "{message}");
            let run_call = herdr
                .calls
                .iter()
                .find(|c| c.starts_with("pane run w1:p2 "))
                .expect("pane run for board tab");
            assert!(run_call.contains("board --all --read-only"), "{run_call}");
            assert!(!run_call.contains("--watch"), "{run_call}");
            assert!(herdr.calls.iter().any(|c| c == "pane rename w1:p2 board"));
            assert!(herdr
                .calls
                .iter()
                .all(|c| !c.starts_with("plugin pane open")));
        }

        // Explicit --dashboard flag adds --watch.
        {
            let (_dir, home, config, config_path) = hub_fixture();
            let project = &config.projects[HUB_PROJECT_NAME];
            let mut herdr = Scripted::new(vec![
                ("workspace list", ok(json!({"result": {"workspaces": []}}))),
                ("pane list", ok(json!({"result": {"panes": []}}))),
                (
                    "workspace create",
                    ok(
                        json!({"result": {"workspace": {"workspace_id": "w1"}, "root_pane": {"pane_id": "w1:p1"}}}),
                    ),
                ),
                ("tab list", ok(json!({"result": {"tabs": []}}))),
                (
                    "tab create",
                    ok(json!({"result": {"root_pane": {"pane_id": "w1:p2"}}})),
                ),
                ("pane rename", ok(json!({"result": {}}))),
                ("pane run", ok(json!({"result": {}}))),
            ]);
            let message = outcome_message(launch_project(
                &mut herdr,
                &config,
                &config_path,
                project,
                &home,
                None,
                &empty_fleet(),
                false,
                true,
                &Timing::default(),
            ));
            assert!(message.contains("board tab running"), "{message}");
            let run_call = herdr
                .calls
                .iter()
                .find(|c| c.starts_with("pane run w1:p2 "))
                .expect("pane run for board tab");
            assert!(
                run_call.contains("board --all --watch --read-only"),
                "{run_call}"
            );
        }

        // Config `[board].dashboard_tab = ["multiverse"]` (and `true`) adds --watch.
        for cfg in [
            "[board]\ndashboard_tab = [\"multiverse\"]\n",
            "[board]\ndashboard_tab = true\n",
        ] {
            let (_dir, home, config, config_path) = hub_fixture_with(cfg);
            let project = &config.projects[HUB_PROJECT_NAME];
            let fleet = open_fleet(HUB_PROJECT_NAME, &home);
            let mut herdr = Scripted::new(vec![
                ("tab list", ok(json!({"result": {"tabs": []}}))),
                (
                    "tab create",
                    ok(json!({"result": {"root_pane": {"pane_id": "w1:p2"}}})),
                ),
                ("pane rename", ok(json!({"result": {}}))),
                ("pane run", ok(json!({"result": {}}))),
            ]);
            let message = outcome_message(launch_project(
                &mut herdr,
                &config,
                &config_path,
                project,
                &home,
                None,
                &fleet,
                false,
                false,
                &Timing::default(),
            ));
            assert!(message.contains("board tab running"), "{message}");
            let run_call = herdr
                .calls
                .iter()
                .find(|c| c.starts_with("pane run w1:p2 "))
                .expect("pane run for board tab");
            assert!(
                run_call.contains("board --all --watch --read-only"),
                "{cfg}: {run_call}"
            );
        }
    }

    #[test]
    fn a_second_hub_start_with_a_live_board_tab_issues_no_open() {
        let _state = StateDirEnvGuard::new();
        let (_dir, home, config, config_path) = hub_fixture();
        let project = &config.projects[HUB_PROJECT_NAME];
        let fleet = open_fleet(HUB_PROJECT_NAME, &home);
        let mut herdr = Scripted::new(vec![
            (
                "tab list",
                ok(json!({"result": {"tabs": [{
                    "workspace_id": "w1",
                    "tab_id": "w1:t2",
                    "label": "board",
                    "pane_count": 1,
                }]}})),
            ),
            (
                "pane list",
                ok(json!({"result": {"panes": [{
                    "workspace_id": "w1",
                    "tab_id": "w1:t2",
                    "pane_id": "w1:p9",
                    "label": "board",
                }]}})),
            ),
        ]);
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &home,
            None,
            &fleet,
            false,
            false,
            &Timing::default(),
        ));
        assert!(message.contains("already open"), "{message}");
        assert!(message.contains("board tab already open"), "{message}");
        assert!(
            herdr.calls.iter().all(|call| {
                !call.starts_with("plugin pane open") && !call.starts_with("tab create")
            }),
            "{:?}",
            herdr.calls
        );
    }

    #[test]
    fn focus_if_open_on_hub_with_dashboard_flag_reopens_stale_board_tab_with_watch() {
        let _state = StateDirEnvGuard::new();
        let (_dir, home, config, config_path) = hub_fixture();
        let project = &config.projects[HUB_PROJECT_NAME];
        let fleet = open_fleet(HUB_PROJECT_NAME, &home);
        let mut herdr = Scripted::new(vec![
            ("workspace focus w1", readable("")),
            (
                "tab list",
                ok(
                    json!({"result": {"tabs": [{"tab_id": "w1:t2", "workspace_id": "w1", "label": "board", "pane_count": 1}]}}),
                ),
            ),
            (
                "pane list",
                ok(
                    json!({"result": {"panes": [{"pane_id": "w1:p1", "tab_id": "w1:t1", "workspace_id": "w1"}]}}),
                ),
            ),
            (
                "tab create",
                ok(json!({"result": {"root_pane": {"pane_id": "w1:p3"}}})),
            ),
            ("pane rename", ok(json!({"result": {}}))),
            ("pane run", ok(json!({"result": {}}))),
        ]);
        let outcome = focus_if_open(
            &mut herdr,
            &config,
            &config_path,
            project,
            &home,
            None,
            &fleet,
            true,
        )
        .expect("open hub must be focused");
        let message = outcome_message(outcome);
        assert!(message.contains("focused (workspace w1)"), "{message}");
        assert!(message.contains("board tab running"), "{message}");
        assert!(herdr.calls.iter().any(|c| c == "pane rename w1:p3 board"));
        assert!(herdr
            .calls
            .iter()
            .any(|c| c.contains("board --all --watch --read-only")));
    }

    /// Card `board-invocation.md`: both board panes must start with the
    /// plugin's own invocation (already shell-quoted by `plugin-action.sh`),
    /// not a bare `multiverse` a plugin user may not have on `PATH`. Drives
    /// the pure script helpers directly with a literal invocation rather
    /// than mutating the process-global `MULTIVERSE_INVOCATION` env var,
    /// which previously raced every other test rendering a script through
    /// `nexus_seed::multiverse_invocation()` on another thread.
    #[test]
    fn board_panes_start_with_the_plugin_invocation_when_set() {
        let config_path = Path::new("/sandbox/config.toml");
        let dashboard_script =
            dashboard_tab_script("'/opt/x/bin/multiverse'", config_path, "--all");
        assert!(
            dashboard_script.starts_with("'/opt/x/bin/multiverse' --config"),
            "{dashboard_script}"
        );

        let board_script = home_board_script("'/opt/x/bin/multiverse'", config_path, false);
        assert!(
            board_script.starts_with("'/opt/x/bin/multiverse' --config"),
            "{board_script}"
        );
    }

    #[test]
    fn duplicate_nexus_guard_reads_the_listing_taken_under_the_project_lock() {
        // Critic finding critic-safety.md#8: the lease check must answer
        // from `live` (fetched under the start lock, with agents) — not
        // from `fleet`, the pre-lock snapshot `run()` took before the lock
        // was acquired and before a concurrent `start` could have landed
        // the very agent this guard exists to catch.
        let _state = StateDirEnvGuard::new();
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let claude_home = dir.path().join("claude-home");
        std::fs::create_dir_all(sandbox.join(".multiverse")).unwrap();
        std::fs::create_dir_all(&claude_home).unwrap();
        let config_path = sandbox.join("config.toml");
        let config = load_config_str(
            &format!(
                "[accounts.nexus-seat]\n\
                 kind = \"claude\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
                 config_dir = '{}'\n\
                 interactive = true\n\
                 command = \"claude-interactive\"\n\
                 [projects.sandbox]\npath = '{}'\n",
                claude_home.display(),
                sandbox.display()
            ),
            &config_path,
        )
        .unwrap();
        let project = &config.projects["sandbox"];
        let seat = config.accounts.values().find(|a| a.interactive);

        // Pre-lock snapshot: nothing open, no agents known yet — this is
        // what `run()` fetched before the concurrent `start` created the
        // duplicate agent and before this call acquired the lock.
        let stale_fleet = empty_fleet();

        // Under the lock: still no open workspace by label (the case this
        // guard exists for — "workspace listing may be stale"), but the
        // roster now carries the expected Nexus name.
        let mut herdr = Scripted::new(vec![
            ("workspace list", ok(json!({"result": {"workspaces": []}}))),
            ("pane list", ok(json!({"result": {"panes": []}}))),
            (
                "agent list",
                ok(json!({"result": {"agents": [{"name": "sandbox-nexu-ne"}]}})),
            ),
        ]);

        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            seat,
            &stale_fleet,
            false,
            false,
            &Timing::default(),
        ));
        assert!(
            message.contains("REFUSED — orchestrator sandbox-nexu-ne already exists"),
            "{message}"
        );
        assert_eq!(
            herdr.calls,
            vec![
                "workspace list".to_string(),
                "pane list".to_string(),
                "agent list".to_string(),
            ]
        );
    }

    #[test]
    fn already_open_without_dashboard_does_not_call_herdr() {
        let _state = StateDirEnvGuard::new();
        let (_dir, sandbox, config, config_path) = sandbox_fixture("sandbox");
        let project = &config.projects["sandbox"];
        let fleet = open_fleet("sandbox", &sandbox);
        let mut herdr = Scripted::new(vec![]);
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            None,
            &fleet,
            false,
            false,
            &Timing::default(),
        ));
        assert!(message.contains("already open"), "{message}");
        assert!(!message.contains("dashboard"));
        assert!(herdr.calls.is_empty());
    }

    #[test]
    fn already_open_with_dashboard_appends_the_tab_status() {
        let _state = StateDirEnvGuard::new();
        let (_dir, sandbox, config, config_path) = sandbox_fixture("sandbox");
        let project = &config.projects["sandbox"];
        let fleet = open_fleet("sandbox", &sandbox);
        let mut herdr = Scripted::new(vec![
            (
                "tab list",
                ok(
                    json!({"result": {"tabs": [{"tab_id": "w1:t2", "workspace_id": "w1", "label": "dashboard", "pane_count": 1}]}}),
                ),
            ),
            (
                "pane list",
                ok(
                    json!({"result": {"panes": [{"pane_id": "w1:p2", "tab_id": "w1:t2", "workspace_id": "w1"}]}}),
                ),
            ),
        ]);
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            None,
            &fleet,
            false,
            true,
            &Timing::default(),
        ));
        assert!(message.contains("already open"), "{message}");
        assert!(message.contains("dashboard tab already open"), "{message}");
    }

    #[test]
    fn current_reseed_preserves_the_seed_and_does_not_repoint() {
        let _state = StateDirEnvGuard::new();
        for status in ["idle", "blocked"] {
            let (dir, config) = chained_fixture(true);
            let sandbox = dir.path().join("sandbox");
            let config_path = sandbox.join("config.toml");
            let project = &config.projects["sandbox"];
            let seat = &config.accounts["nexus-seat"];
            write_project_seed(&config, &config_path, project, &sandbox).unwrap();
            let seed = sandbox.join(".multiverse/nexus.md");
            // The digest still matches today's config: preserve human edits
            // rather than rewriting or backing them up on a current reseed.
            let original = format!("{}\nHuman note.\n", std::fs::read_to_string(&seed).unwrap());
            std::fs::write(&seed, &original).unwrap();
            let modified = std::fs::metadata(&seed).unwrap().modified().unwrap();
            let mut listings = Scripted::new(vec![
                (
                    "workspace list",
                    ok(
                        json!({"result": {"workspaces": [{"label": "sandbox", "workspace_id": "w1"}]}}),
                    ),
                ),
                (
                    "pane list",
                    ok(
                        json!({"result": {"panes": [{"workspace_id": "w1", "pane_id": "w1:p1", "foreground_cwd": sandbox}]}}),
                    ),
                ),
                (
                    "agent list",
                    ok(
                        json!({"result": {"agents": [{"name": "sandbox-nexu-ne", "pane_id": "w1:p1", "agent_status": status, "state_change_seq": 1}]}}),
                    ),
                ),
            ]);
            let fleet = FleetState::fetch(&mut listings, true).unwrap();
            // Card `20261106-b-d1d7c4`: Python's `_label_orchestrator_pane`
            // still runs here even though the seed is current and nothing
            // is re-pointed — the pane title must not go stale just because
            // there was nothing to resend.
            let mut herdr = Scripted::new(vec![("pane rename", ok(json!({"result": {}})))]);
            let message = outcome_message(launch_project(
                &mut herdr,
                &config,
                &config_path,
                project,
                &sandbox,
                Some(seat),
                &fleet,
                true,
                false,
                &Timing::default(),
            ));
            let expected = if status == "blocked" {
                "file is current, but sandbox-nexu-ne is blocked and may never have read it"
            } else {
                "already current — not re-pointed"
            };
            assert!(message.contains(expected), "{message}");
            assert_eq!(std::fs::read_to_string(&seed).unwrap(), original);
            assert_eq!(
                std::fs::metadata(&seed).unwrap().modified().unwrap(),
                modified
            );
            let non_lock_entries: Vec<_> = std::fs::read_dir(seed.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| !name.to_string_lossy().ends_with(".lock"))
                .collect();
            assert_eq!(non_lock_entries, vec![std::ffi::OsString::from("nexus.md")]);
            assert_eq!(
                herdr.calls,
                vec!["pane rename w1:p1 sandbox-nexu-ne · claude-interactive ·  · nexus-seat · nexus sandbox"]
            );
        }
    }

    #[test]
    fn already_open_without_reseed_still_refreshes_when_no_orchestrator_agent_is_found() {
        // Card `20261105-b-126914`: a workspace staying registered in
        // Herdr's listing says nothing about whether the Nexus *inside* it
        // is still alive. Without this guard, `launch_project` took the
        // `already open` shortcut unconditionally and never rewrote the
        // seed or attempted a re-point, even though no live Nexus agent
        // could be found for this project.
        let _state = StateDirEnvGuard::new();
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let claude_home = dir.path().join("claude-home");
        std::fs::create_dir_all(sandbox.join(".multiverse")).unwrap();
        std::fs::create_dir_all(&claude_home).unwrap();
        let config_path = sandbox.join("config.toml");
        let config = load_config_str(
            &format!(
                "[accounts.nexus-seat]\n\
                 kind = \"claude\"\n\
                 config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
                 config_dir = '{}'\n\
                 interactive = true\n\
                 command = \"claude-interactive\"\n\
                 [projects.sandbox]\npath = '{}'\n",
                claude_home.display(),
                sandbox.display()
            ),
            &config_path,
        )
        .unwrap();
        let project = &config.projects["sandbox"];
        let seat = config.accounts.values().find(|account| account.interactive);
        // Even a current file must not hide a missing Nexus session.
        write_project_seed(&config, &config_path, project, &sandbox).unwrap();
        // `open_fleet` fetches no agents, matching a workspace whose Nexus
        // pane is no longer in the roster. The reseed-target fallback then
        // lists panes; this listing has no Nexus label, so the root pane
        // is still missing.
        let fleet = open_fleet("sandbox", &sandbox);
        let mut herdr = Scripted::new(vec![(
            "pane list",
            ok(
                json!({"result": {"panes": [{"workspace_id": "w1", "pane_id": "w1:p1", "foreground_cwd": sandbox}]}}),
            ),
        )]);
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            seat,
            &fleet,
            false,
            false,
            &Timing::default(),
        ));
        assert!(!message.contains("already open"), "{message}");
        assert!(
            message.contains("RESEEDED") && message.contains("its root pane could not be found"),
            "{message}"
        );
    }

    /// A `CommandResult` carrying pane/agent-read text rather than a JSON
    /// payload — what `agent_read`/`pane_read` (`command`, not
    /// `json_command`) actually return.
    fn readable(stdout: &str) -> CommandResult {
        CommandResult {
            argv: Vec::new(),
            returncode: 0,
            stdout: stdout.to_string(),
            stderr: String::new(),
            payload: None,
            protocol_error: None,
        }
    }

    /// A fleet with one live Nexus orchestrator agent, already open in
    /// workspace `w1` and rooted at `sandbox` — what `reseed_line`'s four
    /// branches (card `20261106-b-d77644`) each start from once the seed is
    /// found stale (or missing) and the orchestrator is not dead.
    fn stale_agent_fleet(sandbox: &Path, pane: &str, status: &str, seq: u64) -> FleetState {
        let mut listings = Scripted::new(vec![
            (
                "workspace list",
                ok(json!({"result": {"workspaces": [{"label": "sandbox", "workspace_id": "w1"}]}})),
            ),
            (
                "pane list",
                ok(
                    json!({"result": {"panes": [{"workspace_id": "w1", "pane_id": pane, "foreground_cwd": sandbox}]}}),
                ),
            ),
            (
                "agent list",
                ok(
                    json!({"result": {"agents": [{"name": "sandbox-nexu-ne", "pane_id": pane, "agent_status": status, "state_change_seq": seq}]}}),
                ),
            ),
        ]);
        FleetState::fetch(&mut listings, true).unwrap()
    }

    /// Python `cli.cmd_start`'s `status == "blocked"` branch (`cli.py:5648-
    /// 5657`) ported as `reseed_line`'s own blocked arm — distinct from the
    /// "already current" blocked message `current_reseed_preserves_the_seed_
    /// and_does_not_repoint` above covers, since this one fires after a
    /// stale (or missing) seed has already been rewritten.
    #[test]
    fn stale_reseed_reports_a_blocked_pane_without_reading_or_sending() {
        let _state = StateDirEnvGuard::new();
        let (dir, config) = chained_fixture(true);
        let sandbox = dir.path().join("sandbox");
        let config_path = sandbox.join("config.toml");
        let project = &config.projects["sandbox"];
        let seat = &config.accounts["nexus-seat"];
        let fleet = stale_agent_fleet(&sandbox, "w1:p1", "blocked", 1);
        let mut herdr = Scripted::new(vec![("pane rename", ok(json!({"result": {}})))]);
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &fleet,
            true,
            false,
            &Timing::default(),
        ));
        assert!(
            message.contains("RESEEDED")
                && message.contains("sandbox-nexu-ne is blocked and may never have read it")
                && message.contains("clear its prompt, then `multiverse start sandbox --reseed`"),
            "{message}"
        );
        // Card `20261106-b-d1d7c4`: the pane still gets re-labeled even
        // though a blocked pane can never be re-pointed.
        assert_eq!(herdr.calls.len(), 1, "{:?}", herdr.calls);
    }

    /// Python's broad `except Exception: probe = None` / `not probe.ok`
    /// branch (`cli.py:5665-5680`): any failed pane read — before a dialog
    /// is even checked — is reported as unreadable, not typed into.
    #[test]
    fn stale_reseed_reports_an_unreadable_pane_before_sending() {
        let _state = StateDirEnvGuard::new();
        let (dir, config) = chained_fixture(true);
        let sandbox = dir.path().join("sandbox");
        let config_path = sandbox.join("config.toml");
        let project = &config.projects["sandbox"];
        let seat = &config.accounts["nexus-seat"];
        let fleet = stale_agent_fleet(&sandbox, "w1:p1", "idle", 1);
        let mut herdr = Scripted::new(vec![
            ("pane rename", ok(json!({"result": {}}))),
            ("agent read", failed("pane gone")),
        ]);
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &fleet,
            true,
            false,
            &Timing::default(),
        ));
        assert!(
            message.contains("RESEEDED")
                && message.contains(
                    "sandbox-nexu-ne could not be read, so the session was NOT re-pointed"
                )
                && message
                    .contains("clear or inspect it, then `multiverse start sandbox --reseed`"),
            "{message}"
        );
        assert_eq!(herdr.calls.len(), 2, "{:?}", herdr.calls);
    }

    /// Python's `dialog_or_menu_reason(probe_text, ...)` branch
    /// (`cli.py:5682-5701`): a pane parked on a trust/approval dialog is
    /// reported, never typed into, and reads differently from an unreadable
    /// pane even though both precede any send.
    #[test]
    fn stale_reseed_reports_a_parked_dialog_before_sending() {
        let _state = StateDirEnvGuard::new();
        let (dir, config) = chained_fixture(true);
        let sandbox = dir.path().join("sandbox");
        let config_path = sandbox.join("config.toml");
        let project = &config.projects["sandbox"];
        let seat = &config.accounts["nexus-seat"];
        let fleet = stale_agent_fleet(&sandbox, "w1:p1", "idle", 1);
        let mut herdr = Scripted::new(vec![
            ("pane rename", ok(json!({"result": {}}))),
            ("agent read", readable("Do you trust this folder?")),
        ]);
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &fleet,
            true,
            false,
            &Timing::default(),
        ));
        assert!(
            message.contains("RESEEDED")
                && message.contains("sandbox-nexu-ne is parked on a dialog (trust dialog)")
                && message.contains("clear it, then `multiverse start sandbox --reseed`"),
            "{message}"
        );
        assert_eq!(herdr.calls.len(), 2, "{:?}", herdr.calls);
    }

    /// Python's `if not sent.ok` branch (`cli.py:5704-5709`): once the pane
    /// is confirmed readable and clear of a dialog, a failed send still gets
    /// its own message — one `deliver_prompt_to` cannot confuse with either
    /// of the two probe-stage messages above.
    #[test]
    fn stale_reseed_reports_rpc_failure_distinct_from_unreadable_or_dialog() {
        let _state = StateDirEnvGuard::new();
        let (dir, config) = chained_fixture(true);
        let sandbox = dir.path().join("sandbox");
        let config_path = sandbox.join("config.toml");
        let project = &config.projects["sandbox"];
        let seat = &config.accounts["nexus-seat"];
        let fleet = stale_agent_fleet(&sandbox, "w1:p1", "idle", 1);
        // Matches the probed agent/pane but keeps `state_change_seq` at the
        // baseline, so `confirm_submitted` (now shared with `deliver_prompt`)
        // reads it as "not landed yet" and lets the outer retry run its
        // course — a mismatched name/pane here would instead read as "could
        // not confirm submission at all" and short-circuit before either
        // retry, masking the RPC failure this test exists to isolate.
        let not_landed = ok(json!({"result": {"agent": {
            "name": "sandbox-nexu-ne",
            "pane_id": "w1:p1",
            "agent_status": "idle",
            "state_change_seq": 1
        }}}));
        let mut herdr = Scripted::new(vec![
            ("pane rename", ok(json!({"result": {}}))),
            ("agent read", readable("working on it\n❯ \n")),
            ("pane read", readable("working on it\n❯ \n")),
            ("agent prompt", failed("herdr refused the prompt")),
            ("agent get", not_landed.clone()),
            ("pane read", readable("working on it\n❯ \n")),
            ("agent prompt", failed("herdr refused the prompt")),
            ("agent get", not_landed),
        ]);
        let timing = Timing {
            readiness: Duration::ZERO,
            prompt: Duration::ZERO,
            poll: Duration::ZERO,
        };
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &fleet,
            true,
            false,
            &timing,
        ));
        assert!(
            message.contains("RESEEDED")
                && message.contains("re-point FAILED: herdr refused the prompt")
                && message.contains("The file is current; the session is not."),
            "{message}"
        );
        assert!(!message.contains("could not be read"), "{message}");
        assert!(!message.contains("parked on a"), "{message}");
    }

    /// The non-failure arm: once probed clear, a landed send still reports
    /// success exactly as before this card's split introduced the extra
    /// probe read.
    #[test]
    fn stale_reseed_reports_success_when_the_prompt_lands() {
        let _state = StateDirEnvGuard::new();
        let (dir, config) = chained_fixture(true);
        let sandbox = dir.path().join("sandbox");
        let config_path = sandbox.join("config.toml");
        let project = &config.projects["sandbox"];
        let seat = &config.accounts["nexus-seat"];
        let fleet = stale_agent_fleet(&sandbox, "w1:p1", "idle", 1);
        let mut herdr = Scripted::new(vec![
            ("pane rename", ok(json!({"result": {}}))),
            ("agent read", readable("ready\n❯ \n")),
            ("pane read", readable("ready\n❯ \n")),
            ("agent prompt", ok(json!({"result": {}}))),
            (
                "agent get",
                ok(json!({"result": {"agent": {
                    "name": "sandbox-nexu-ne",
                    "pane_id": "w1:p1",
                    "agent_status": "idle",
                    "state_change_seq": 2
                }}})),
            ),
            ("pane read", readable("ready\n❯ \n")),
        ]);
        let timing = Timing {
            readiness: Duration::ZERO,
            prompt: Duration::ZERO,
            poll: Duration::ZERO,
        };
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &fleet,
            true,
            false,
            &timing,
        ));
        assert!(
            message.contains("reseeded and re-pointed (sandbox-nexu-ne)"),
            "{message}"
        );
    }

    /// Card `20261108-b-e3ca35`: a first seed blocked on a folder-trust
    /// dialog never `agent rename`s, so the roster has no Nexus identity.
    /// The root pane is still live and already labelled with that name.
    /// `--reseed` must find it and send the seed prompt once.
    fn labelled_nexus_pane_fleet(sandbox: &Path, pane: &str) -> FleetState {
        let mut listings = Scripted::new(vec![
            (
                "workspace list",
                ok(json!({"result": {"workspaces": [{"label": "sandbox", "workspace_id": "w1"}]}})),
            ),
            (
                "pane list",
                ok(json!({"result": {"panes": [{
                    "workspace_id": "w1", "pane_id": pane, "foreground_cwd": sandbox,
                    "label": "sandbox-nexu-ne · claude-interactive"
                }]}})),
            ),
            (
                "agent list",
                ok(json!({"result": {"agents": [{
                    "pane_id": pane, "cwd": sandbox, "agent_status": "idle", "state_change_seq": 0
                }]}})),
            ),
        ]);
        FleetState::fetch(&mut listings, true).unwrap()
    }

    #[test]
    fn reseed_repoints_a_live_pane_labelled_as_the_nexus_with_no_named_agent() {
        let _state = StateDirEnvGuard::new();
        let (dir, config) = chained_fixture(true);
        let sandbox = dir.path().join("sandbox");
        let config_path = sandbox.join("config.toml");
        let project = &config.projects["sandbox"];
        let seat = &config.accounts["nexus-seat"];
        let fleet = labelled_nexus_pane_fleet(&sandbox, "w1:p1");
        let mut herdr = Scripted::new(vec![
            ("agent rename", readable("")),
            ("pane rename", ok(json!({"result": {}}))),
            ("agent read", readable("ready\n❯ \n")),
            ("pane read", readable("ready\n❯ \n")),
            ("agent prompt", ok(json!({"result": {}}))),
            (
                "agent get",
                ok(json!({"result": {"agent": {
                    "name": "sandbox-nexu-ne",
                    "pane_id": "w1:p1",
                    "agent_status": "idle",
                    "state_change_seq": 1
                }}})),
            ),
            ("pane read", readable("ready\n❯ \n")),
        ]);
        let timing = Timing {
            readiness: Duration::ZERO,
            prompt: Duration::ZERO,
            poll: Duration::ZERO,
        };
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &fleet,
            true,
            false,
            &timing,
        ));
        assert!(
            message.contains("reseeded and re-pointed (sandbox-nexu-ne)"),
            "{message}"
        );
        assert_eq!(
            herdr
                .calls
                .iter()
                .filter(|call| call.starts_with("agent prompt"))
                .count(),
            1,
            "{:?}",
            herdr.calls
        );
    }

    #[test]
    fn reseed_refuses_a_labelled_nexus_pane_parked_on_a_trust_dialog_without_sending() {
        let _state = StateDirEnvGuard::new();
        let (dir, config) = chained_fixture(true);
        let sandbox = dir.path().join("sandbox");
        let config_path = sandbox.join("config.toml");
        let project = &config.projects["sandbox"];
        let seat = &config.accounts["nexus-seat"];
        let fleet = labelled_nexus_pane_fleet(&sandbox, "w1:p1");
        let mut herdr = Scripted::new(vec![
            ("agent rename", readable("")),
            ("pane rename", ok(json!({"result": {}}))),
            ("agent read", readable("Do you trust this folder?")),
        ]);
        let message = outcome_message(launch_project(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &fleet,
            true,
            false,
            &Timing::default(),
        ));
        assert!(
            message.contains("RESEEDED")
                && message.contains("sandbox-nexu-ne is parked on a dialog (trust dialog)")
                && message.contains("clear it, then `multiverse start sandbox --reseed`"),
            "{message}"
        );
        assert!(
            herdr
                .calls
                .iter()
                .all(|call| !call.starts_with("agent prompt")),
            "{:?}",
            herdr.calls
        );
    }

    /// One open project (or the hub) with a Claude Nexus seat, for the owed
    /// re-point tests.
    struct ReseedRig {
        _dir: tempfile::TempDir,
        root: PathBuf,
        config: Config,
        config_path: PathBuf,
        name: &'static str,
        agent: String,
    }

    impl ReseedRig {
        fn new(name: &'static str) -> Self {
            let dir = mv_core::test_support::private_tempdir();
            let base = crate::commands::canonical(dir.path()).unwrap();
            let root = base.join("root");
            let seat_home = base.join("claude-home");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&seat_home).unwrap();
            let config_path = base.join("config.toml");
            let config = load_config_str(
                &format!(
                    "[accounts.nexus-seat]\n\
                     kind = \"claude\"\n\
                     config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
                     config_dir = '{}'\n\
                     interactive = true\n\
                     command = \"claude-interactive\"\n\
                     [projects.{name}]\npath = '{}'\n",
                    seat_home.display(),
                    root.display()
                ),
                &config_path,
            )
            .unwrap();
            let (seat, short) =
                naming_parts(&config.projects[name], Some(&config.accounts["nexus-seat"]));
            let agent = nexus_agent_name(name, seat, short).unwrap();
            Self {
                _dir: dir,
                root,
                config,
                config_path,
                name,
                agent,
            }
        }

        fn seed(&self) -> PathBuf {
            nexus_seed::seed_path(&self.root)
        }

        fn owed(&self) -> bool {
            nexus_seed::repoint_is_owed(&self.seed()).unwrap()
        }

        fn fleet(&self, status: &str, seq: u64) -> FleetState {
            let root = &self.root;
            let mut listings = Scripted::new(vec![
                (
                    "workspace list",
                    ok(
                        json!({"result": {"workspaces": [{"label": self.name, "workspace_id": "w1"}]}}),
                    ),
                ),
                (
                    "pane list",
                    ok(
                        json!({"result": {"panes": [{"workspace_id": "w1", "pane_id": "w1:p1", "foreground_cwd": root}]}}),
                    ),
                ),
                (
                    "agent list",
                    ok(
                        json!({"result": {"agents": [{"name": self.agent, "pane_id": "w1:p1", "agent_status": status, "state_change_seq": seq}]}}),
                    ),
                ),
            ]);
            FleetState::fetch(&mut listings, true).unwrap()
        }

        fn agent_at(&self, seq: u64) -> CommandResult {
            ok(json!({"result": {"agent": {
                "name": self.agent,
                "pane_id": "w1:p1",
                "agent_status": "idle",
                "state_change_seq": seq
            }}}))
        }

        fn launch(&self, herdr: &mut Scripted, fleet: &FleetState) -> Outcome {
            launch_project(
                herdr,
                &self.config,
                &self.config_path,
                &self.config.projects[self.name],
                &self.root,
                Some(&self.config.accounts["nexus-seat"]),
                fleet,
                true,
                false,
                &NO_WAIT,
            )
        }

        /// Run `--reseed` once against exactly `replies` (the hub looks at its
        /// board tab after them) and count the prompts it sent.
        fn reseed(
            &self,
            fleet: &FleetState,
            mut replies: Vec<(&'static str, CommandResult)>,
        ) -> (String, Reseed, usize) {
            if self.name == HUB_PROJECT_NAME {
                replies.push((
                    "tab list",
                    ok(json!({"result": {"tabs": [{
                        "workspace_id": "w1", "tab_id": "w1:t2", "label": "board", "pane_count": 1
                    }]}})),
                ));
                replies.push((
                    "pane list",
                    ok(json!({"result": {"panes": [{
                        "workspace_id": "w1", "tab_id": "w1:t2", "pane_id": "w1:p9",
                        "label": "board"
                    }]}})),
                ));
            }
            let mut herdr = Scripted::new(replies);
            let Outcome::Reseed { message, result } = self.launch(&mut herdr, fleet) else {
                panic!("an open project must end as Outcome::Reseed");
            };
            assert!(herdr.replies.is_empty(), "{message}: {:?}", herdr.calls);
            let prompts = herdr
                .calls
                .iter()
                .filter(|call| call.starts_with("agent prompt"))
                .count();
            (message, result, prompts)
        }

        fn landing(&self) -> Vec<(&'static str, CommandResult)> {
            vec![
                ("pane rename", ok(json!({"result": {}}))),
                ("agent read", readable("ready\n❯ \n")),
                ("pane read", readable("ready\n❯ \n")),
                ("agent prompt", ok(json!({"result": {}}))),
                ("agent get", self.agent_at(2)),
                ("pane read", readable("ready\n❯ \n")),
            ]
        }

        /// Everything that keeps a prompt from landing: what the pane is like,
        /// Herdr's replies, how the run ends, and words of its message.
        fn obstacle(
            &self,
            kind: &str,
        ) -> (
            FleetState,
            Vec<(&'static str, CommandResult)>,
            Reseed,
            &'static str,
        ) {
            const DRAFT: &str = "────\n❯ half a line\n────\n";
            let rename = ("pane rename", ok(json!({"result": {}})));
            let idle = self.fleet("idle", 1);
            match kind {
                "blocked" => (
                    self.fleet("blocked", 1),
                    vec![rename],
                    Reseed::Refused,
                    "is blocked and may never have read it",
                ),
                "unreadable" => (
                    idle,
                    vec![rename, ("agent read", failed("pane gone"))],
                    Reseed::Refused,
                    "could not be read, so the session was NOT re-pointed",
                ),
                "dialog" => (
                    idle,
                    vec![
                        rename,
                        ("agent read", readable("Do you trust this folder?")),
                    ],
                    Reseed::Refused,
                    "is parked on a dialog (trust dialog)",
                ),
                "half-typed line" => (
                    idle,
                    vec![
                        rename,
                        ("agent read", readable(DRAFT)),
                        ("pane read", readable(DRAFT)),
                    ],
                    Reseed::Refused,
                    "re-point FAILED: ",
                ),
                "failed send" => (
                    idle,
                    vec![
                        rename,
                        ("agent read", readable("ready\n❯ \n")),
                        ("pane read", readable("ready\n❯ \n")),
                        ("agent prompt", failed("herdr refused the prompt")),
                        ("agent get", self.agent_at(1)),
                        ("pane read", readable("ready\n❯ \n")),
                        ("agent prompt", failed("herdr refused the prompt")),
                        ("agent get", self.agent_at(1)),
                    ],
                    Reseed::Failed,
                    "re-point FAILED: herdr refused the prompt",
                ),
                "missing pane" => (
                    open_fleet(self.name, &self.root),
                    vec![(
                        "pane list",
                        ok(
                            json!({"result": {"panes": [{"workspace_id": "w1", "pane_id": "w1:p1", "foreground_cwd": self.root}]}}),
                        ),
                    )],
                    Reseed::Failed,
                    "its root pane could not be found",
                ),
                other => panic!("no such obstacle: {other}"),
            }
        }
    }

    const NO_WAIT: Timing = Timing {
        readiness: Duration::ZERO,
        prompt: Duration::ZERO,
        poll: Duration::ZERO,
    };

    /// The hub follows the same rule, so every case runs for both.
    /// Fails without:
    /// - `owe_repoint` before the write, or the `&& !owed` that keeps an owed
    ///   run off the "already current" way out: the retry sends nothing;
    /// - the checks before the send, on the second refused run, whose file is
    ///   current already;
    /// - `repoint_done` after a landed prompt: the last run prompts again;
    /// - `if is_current { Ok(None) }`: the retry moves a person's edits away.
    #[test]
    fn a_refused_repoint_stays_owed_and_lands_exactly_once() {
        let _state = StateDirEnvGuard::new();
        for name in ["sandbox", HUB_PROJECT_NAME] {
            for kind in [
                "blocked",
                "unreadable",
                "dialog",
                "half-typed line",
                "failed send",
                "missing pane",
            ] {
                let rig = ReseedRig::new(name);
                for file in ["stale", "current"] {
                    let (fleet, replies, expected, words) = rig.obstacle(kind);
                    let (message, result, prompts) = rig.reseed(&fleet, replies);
                    let case = format!("{name}, {kind}, {file} file: {message}");
                    assert!(message.contains(words), "{case}");
                    assert_eq!(result, expected, "{case}");
                    assert_eq!(prompts, if kind == "failed send" { 2 } else { 0 }, "{case}");
                    assert!(rig.owed(), "{case}");
                }
                let edited = format!(
                    "{}\nHuman note.\n",
                    std::fs::read_to_string(rig.seed()).unwrap()
                );
                std::fs::write(rig.seed(), &edited).unwrap();

                let (message, result, prompts) = rig.reseed(&rig.fleet("idle", 1), rig.landing());
                let case = format!("{name}, {kind}, retry: {message}");
                assert!(message.contains("already current; re-pointed ("), "{case}");
                assert_eq!((result, prompts), (Reseed::Reloaded, 1), "{case}");
                assert!(!rig.owed(), "{case}");
                assert_eq!(
                    std::fs::read_to_string(rig.seed()).unwrap(),
                    edited,
                    "{case}"
                );

                let (message, result, prompts) = rig.reseed(
                    &rig.fleet("idle", 2),
                    vec![("pane rename", ok(json!({"result": {}})))],
                );
                let case = format!("{name}, {kind}, third run: {message}");
                assert!(
                    message.contains("already current — not re-pointed"),
                    "{case}"
                );
                assert_eq!((result, prompts), (Reseed::Current, 0), "{case}");
                assert!(!rig.owed(), "{case}");
            }
        }
    }

    /// Fails without `repoint_done` after a landed prompt.
    #[test]
    fn a_stale_reseed_that_lands_leaves_nothing_owed() {
        let _state = StateDirEnvGuard::new();
        for name in ["sandbox", HUB_PROJECT_NAME] {
            let rig = ReseedRig::new(name);
            let (message, result, prompts) = rig.reseed(&rig.fleet("idle", 1), rig.landing());
            assert!(message.contains("reseeded and re-pointed ("), "{message}");
            assert_eq!((result, prompts), (Reseed::Reloaded, 1), "{message}");
            assert!(!rig.owed(), "{message}");
        }
    }

    /// The scripted Herdr panics on the first call after the write, which is
    /// where a killed `start` would stop. Fails when the mark is only written
    /// once a refusal is known.
    #[test]
    fn a_crash_after_the_seed_write_leaves_the_repoint_owed() {
        let _state = StateDirEnvGuard::new();
        let rig = ReseedRig::new("sandbox");
        let fleet = rig.fleet("idle", 1);
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rig.launch(&mut Scripted::new(vec![]), &fleet);
        }));
        assert!(crashed.is_err());
        assert!(rig.seed().is_file());
        assert!(rig.owed());
        let (message, result, prompts) = rig.reseed(&fleet, rig.landing());
        assert_eq!((result, prompts), (Reseed::Reloaded, 1), "{message}");
    }

    /// Fails when `owe_repoint` comes after the seed write (first half), or
    /// when its error does not stop that write (second half).
    #[test]
    fn the_repoint_is_owed_before_the_seed_is_written() {
        let _state = StateDirEnvGuard::new();
        let rig = ReseedRig::new("sandbox");
        // A folder in the seed's place makes the write itself fail.
        std::fs::create_dir_all(rig.seed()).unwrap();
        let outcome = rig.launch(&mut Scripted::new(vec![]), &rig.fleet("idle", 1));
        assert!(matches!(outcome, Outcome::Failed { .. }));
        assert!(rig.owed());

        let rig = ReseedRig::new("sandbox");
        std::fs::create_dir_all(rig.root.join(".multiverse/nexus.md.repoint")).unwrap();
        let outcome = rig.launch(&mut Scripted::new(vec![]), &rig.fleet("idle", 1));
        assert!(matches!(outcome, Outcome::Failed { .. }));
        let message = outcome_message(outcome);
        assert!(
            message.contains("cannot record the owed re-point"),
            "{message}"
        );
        assert!(!rig.seed().exists());
    }

    /// Fails without `repoint_done` after a seeded launch (first case),
    /// without `owe_repoint` before the launch (second), or without
    /// `clear_repoint` when no seat is configured (third).
    // Unix only: it launches a Nexus.
    #[cfg(unix)]
    #[test]
    fn a_fresh_start_owes_a_repoint_only_when_its_nexus_came_up_unseeded() {
        let _state = StateDirEnvGuard::new();
        let created = || {
            (
                "workspace create",
                ok(
                    json!({"result": {"workspace": {"workspace_id": "w1"}, "root_pane": {"pane_id": "w1:p1"}}}),
                ),
            )
        };
        let agent_at = |seq: u64| {
            ok(json!({"result": {"agent": {
                "name": "sandbox-nexu-ne", "pane_id": "w1:p1",
                "agent_status": "idle", "state_change_seq": seq
            }}}))
        };
        for (case, marked, seated, launches) in [
            ("seeded", true, true, true),
            ("unseeded", false, true, false),
            ("no seat", true, false, false),
        ] {
            let dir = mv_core::test_support::private_tempdir();
            let base = crate::commands::canonical(dir.path()).unwrap();
            let sandbox = base.join("sandbox");
            let seat_home = base.join("codex-home");
            std::fs::create_dir_all(&sandbox).unwrap();
            std::fs::create_dir_all(&seat_home).unwrap();
            let config_path = base.join("config.toml");
            let config = load_config_str(
                &format!(
                    "[accounts.nexus-seat]\n\
                     kind = \"codex\"\n\
                     config_dir_var = \"CODEX_HOME\"\n\
                     config_dir = '{}'\n\
                     interactive = true\n\
                     command = \"codex\"\n\
                     [projects.sandbox]\npath = '{}'\n",
                    seat_home.display(),
                    sandbox.display()
                ),
                &config_path,
            )
            .unwrap();
            let seed = nexus_seed::seed_path(&sandbox);
            if marked {
                nexus_seed::owe_repoint(&seed).unwrap();
            }
            let mut replies = vec![
                ("workspace list", ok(json!({"result": {"workspaces": []}}))),
                ("pane list", ok(json!({"result": {"panes": []}}))),
            ];
            if seated {
                replies.push(("agent list", ok(json!({"result": {"agents": []}}))));
            }
            replies.push(created());
            if seated {
                replies.push(("pane rename", ok(json!({"result": {}}))));
            }
            if launches {
                replies.extend([
                    ("pane run", ok(json!({"result": {}}))),
                    (
                        "agent list",
                        ok(
                            json!({"result": {"agents": [{"pane_id": "w1:p1", "agent_status": "idle"}]}}),
                        ),
                    ),
                    ("agent rename", ok(json!({"result": {}}))),
                    ("agent get", agent_at(1)),
                    ("pane read", readable("ready\n")),
                    ("agent prompt", ok(json!({"result": {}}))),
                    ("agent get", agent_at(2)),
                ]);
            } else if seated {
                replies.push(("pane run", failed("no such pane")));
            }
            let mut herdr = Scripted::new(replies);
            let outcome = launch_project(
                &mut herdr,
                &config,
                &config_path,
                &config.projects["sandbox"],
                &sandbox,
                seated.then(|| &config.accounts["nexus-seat"]),
                &empty_fleet(),
                false,
                false,
                &NO_WAIT,
            );
            assert!(herdr.replies.is_empty(), "{case}: {:?}", herdr.calls);
            let Outcome::Opened { message, seeded } = outcome else {
                panic!("{case}: a fresh start must open a workspace");
            };
            assert_eq!(seeded, launches, "{case}: {message}");
            assert!(seed.is_file(), "{case}: {message}");
            assert_eq!(
                nexus_seed::repoint_is_owed(&seed).unwrap(),
                case == "unseeded",
                "{case}: {message}"
            );
        }
    }

    /// Fails when an outcome is counted under another name, or when a run
    /// without `--reseed` gets the new line.
    #[test]
    fn the_closing_line_counts_what_reseed_did() {
        for (result, expected) in [
            (
                Reseed::Reloaded,
                "reloaded 1 of 1; 0 already current, 0 refused, 0 failed, 0 not open",
            ),
            (
                Reseed::Current,
                "reloaded 0 of 1; 1 already current, 0 refused, 0 failed, 0 not open",
            ),
            (
                Reseed::Refused,
                "reloaded 0 of 1; 0 already current, 1 refused, 0 failed, 0 not open",
            ),
            (
                Reseed::Failed,
                "reloaded 0 of 1; 0 already current, 0 refused, 1 failed, 0 not open",
            ),
            (
                Reseed::NotOpen,
                "reloaded 0 of 1; 0 already current, 0 refused, 0 failed, 1 not open",
            ),
        ] {
            let mut counts = ReseedCounts::default();
            counts.add(result);
            assert_eq!(closing_line(0, 1, Some(&counts)), expected);
        }
        assert_eq!(closing_line(2, 3, None), "opened 2 of 3");
    }

    #[test]
    fn resolve_cwd_project_matches_registered_project_subdirectories_and_hub_home() {
        let dir = mv_core::test_support::private_tempdir();
        let sandbox = dir.path().join("sandbox");
        let sub = sandbox.join("src").join("nested");
        let hub = dir.path().join("hub-home");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&hub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let toml = format!(
            "[projects.sandbox]\npath = '{}'\n\
             [projects.{HUB_PROJECT_NAME}]\nshort = \"mv\"\npath = '{}'\n",
            sandbox.display(),
            hub.display(),
        );
        let config = load_config_str(&toml, Path::new("config.toml")).unwrap();

        assert_eq!(
            resolve_cwd_project(&config, &sandbox).as_deref(),
            Some("sandbox")
        );
        assert_eq!(
            resolve_cwd_project(&config, &sub).as_deref(),
            Some("sandbox")
        );
        assert_eq!(
            resolve_cwd_project(&config, &hub).as_deref(),
            Some(HUB_PROJECT_NAME)
        );
        assert_eq!(resolve_cwd_project(&config, &outside), None);
    }

    #[test]
    fn focus_if_open_focuses_live_nexus_agent_without_creating_a_pane() {
        let _state = StateDirEnvGuard::new();
        let (dir, config) = chained_fixture(true);
        let sandbox = dir.path().join("sandbox");
        let config_path = sandbox.join("config.toml");
        let project = &config.projects["sandbox"];
        let seat = &config.accounts["nexus-seat"];
        let fleet = stale_agent_fleet(&sandbox, "w1:p1", "idle", 1);
        let mut herdr = Scripted::new(vec![("agent focus sandbox-nexu-ne", readable(""))]);
        let outcome = focus_if_open(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &fleet,
            false,
        )
        .expect("open Nexus must be focused");
        assert!(matches!(outcome, Outcome::Idle { .. }));
        let message = outcome_message(outcome);
        assert!(
            message.contains("focused (sandbox-nexu-ne, pane w1:p1)"),
            "{message}"
        );
        assert_eq!(herdr.calls, vec!["agent focus sandbox-nexu-ne".to_string()]);
    }

    #[test]
    fn focus_if_open_focuses_workspace_when_no_interactive_seat_is_configured() {
        let _state = StateDirEnvGuard::new();
        let (_dir, sandbox, config, config_path) = sandbox_fixture("sandbox");
        let project = &config.projects["sandbox"];
        let fleet = open_fleet("sandbox", &sandbox);
        let mut herdr = Scripted::new(vec![("workspace focus w1", readable(""))]);
        let outcome = focus_if_open(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            None,
            &fleet,
            false,
        )
        .expect("open workspace must be focused");
        assert!(matches!(outcome, Outcome::Idle { .. }));
        let message = outcome_message(outcome);
        assert!(message.contains("focused (workspace w1)"), "{message}");
        assert_eq!(herdr.calls, vec!["workspace focus w1".to_string()]);
    }

    #[test]
    fn focus_if_open_returns_none_when_closed_or_orchestrator_is_dead() {
        let _state = StateDirEnvGuard::new();
        let (dir, config) = chained_fixture(true);
        let sandbox = dir.path().join("sandbox");
        let config_path = sandbox.join("config.toml");
        let project = &config.projects["sandbox"];
        let seat = &config.accounts["nexus-seat"];

        let mut herdr = Scripted::new(vec![]);
        assert!(focus_if_open(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &empty_fleet(),
            false,
        )
        .is_none());

        // Workspace is open, but no live Nexus agent is in the roster.
        let open_without_agent = open_fleet("sandbox", &sandbox);
        assert!(focus_if_open(
            &mut herdr,
            &config,
            &config_path,
            project,
            &sandbox,
            Some(seat),
            &open_without_agent,
            false,
        )
        .is_none());
        assert!(herdr.calls.is_empty());
    }

    #[test]
    fn format_project_listing_preserves_listing_and_adds_one_line_hint() {
        let (_dir, sandbox, config, _config_path) = sandbox_fixture("sandbox");
        let listing = format_project_listing(&config, &open_fleet("sandbox", &sandbox));
        let lines: Vec<&str> = listing.lines().collect();
        assert_eq!(lines[0], "Configured projects:");
        assert!(lines[1].contains("sandbox") && lines[1].contains("open"));
        assert_eq!(lines[2], "name the projects to start, or use --all");
        assert_eq!(lines[3], UNKNOWN_CWD_HINT);
        assert_eq!(lines.len(), 4);
    }
}
