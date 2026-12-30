//! Opening and closing a project's Nexus workspace — the Herdr-facing
//! half of `multiverse start`/`stop`.
//!
//! Argument parsing, project selection, the seed-file contents, and the
//! exit-code contract stay in `mv-cli`; this module only talks to Herdr
//! (through [`crate::runner::Herdr`], the same seam `crate::runner` and
//! `crate::council` already use) and reports what happened without ever
//! raising for an ordinary launch failure — a workspace that opened is a
//! success even when seeding the seat inside it did not land, matching
//! Python's `cli._seed_orchestrator` contract.
//!
//! Ported from Python's `cli.cmd_start`/`cli.cmd_stop` and
//! `cli._seed_orchestrator` (`multiverse/cli.py`). [`FleetState::
//! orchestrator_agent`] and `crate::runner::deliver_prompt_to` (card
//! `20261102-b-a01bbc`) now give `commands::start` what it needs to
//! re-point an already-open workspace's live session — dialog/blocked
//! detection, orchestrator-identity-by-name matching, and a retry-with-
//! probe landing confirmation (card `20261102-b-38b78a`). The Claude deny-list
//! launch script is built by `commands::start` through `crate::trust`.
//! The project-level concurrency
//! lock around check-then-create and the `--dashboard` tab live in
//! `commands::start`, which holds this snapshot's [`FleetState::
//! workspace_id`] for the tab.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use mv_herdr::argv;
use mv_herdr::envelope::AgentState;
use serde_json::Value;

use crate::input_line::{self, Sending, Target};
use crate::runner::naming::{self, NEXUS_LEGACY_SHORT, NEXUS_SHORT};
use crate::runner::{self, Herdr, RunnerError, Timing};

pub mod project_rename;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// A project's Nexus agent name, Python's `naming.agent_name(project,
/// RoleId.ORCHESTRATOR, seat=account.short, short=project.short)` with the
/// current short code (`nexu`) in the role slot. Callers that look up a
/// live pane must also try [`nexus_legacy_agent_name`] — Python wrote
/// `orch` into that slot, and a cutover has to find those panes rather
/// than open a duplicate. Card `20261102-b-a307bc`: previously duplicated
/// as `commands::start::seed_agent_name` and `commands::sweep::
/// tick_agent_name` in `mv-cli`.
pub fn nexus_agent_name(project: &str, seat: &str, short: &str) -> Result<String, RunnerError> {
    naming::agent_name(project, NEXUS_SHORT, None, seat, short)
}

/// Python-era name for the same Nexus (`orch` in the role slot). Identical
/// slug/hash/seat/truncation; only the four-character role code differs.
pub fn nexus_legacy_agent_name(
    project: &str,
    seat: &str,
    short: &str,
) -> Result<String, RunnerError> {
    naming::agent_name(project, NEXUS_LEGACY_SHORT, None, seat, short)
}

/// The live Nexus pane for this project, if one is named with either the
/// current (`nexu`) or Python-era (`orch`) role code and seated in the
/// project's open workspace. Returns the name that actually matched so
/// callers prompt the occupant they found, not the name they wished for.
pub fn find_orchestrator_agent(
    fleet: &FleetState,
    project_name: &str,
    project_root: &Path,
    seat: &str,
    short: &str,
) -> Option<(String, LiveAgent)> {
    let current = nexus_agent_name(project_name, seat, short).ok()?;
    if let Some(live) = fleet.orchestrator_agent(project_name, project_root, &current) {
        return Some((current, live));
    }
    let legacy = nexus_legacy_agent_name(project_name, seat, short).ok()?;
    if legacy == current {
        return None;
    }
    fleet
        .orchestrator_agent(project_name, project_root, &legacy)
        .map(|live| (legacy, live))
}

/// A Nexus target plus the visible result of recovering its missing name.
/// `agent_name` is the pane id when a rename failed or was only previewed.
pub struct NexusTarget {
    pub agent_name: String,
    pub live: LiveAgent,
    pub rename_note: &'static str,
}

/// Find a named Nexus first, then recover an unnamed occupant using the
/// project's claim or Nexus pane label. Every unnamed-agent fallback must be
/// in a workspace labelled for this project and have an agent rooted exactly
/// at its canonical root. A labelled pane with no listed agent is still a
/// valid last-step target, addressed by pane id. Conflicting claim/label
/// candidates are refused before any rename. Returns the candidate count on
/// ambiguity. Dry runs never rename an agent.
#[allow(clippy::too_many_arguments)]
pub fn find_nexus_target(
    herdr: &mut impl Herdr,
    fleet: &FleetState,
    project_name: &str,
    project_root: &Path,
    seat: &str,
    short: &str,
    dry_run: bool,
) -> Result<Option<NexusTarget>, usize> {
    if let Some((agent_name, live)) =
        find_orchestrator_agent(fleet, project_name, project_root, seat, short)
    {
        return Ok(Some(NexusTarget {
            agent_name,
            live,
            rename_note: "",
        }));
    }
    let Some(current) = nexus_agent_name(project_name, seat, short).ok() else {
        return Ok(None);
    };
    let legacy = nexus_legacy_agent_name(project_name, seat, short).ok();
    let Ok(root) = std::fs::canonicalize(project_root) else {
        return Ok(None);
    };
    let claim = mv_state::nexus_claim::read(&root).ok().flatten();
    // Claim first, then labelled panes. Deduplicate a pane witnessed by both.
    let mut candidates = Vec::new();
    for claimed in [true, false] {
        for pane in &fleet.panes {
            let Some(pane_id) = pane.get("pane_id").and_then(Value::as_str) else {
                continue;
            };
            let Some(workspace) = pane.get("workspace_id").and_then(Value::as_str) else {
                continue;
            };
            if !fleet.workspaces.iter().any(|w| {
                w.get("workspace_id").and_then(Value::as_str) == Some(workspace)
                    && w.get("label").and_then(Value::as_str) == Some(project_name)
            }) {
                continue;
            }
            let matches = if claimed {
                claim
                    .as_ref()
                    .is_some_and(|c| c.pane_id == pane_id && c.workspace_id == workspace)
            } else {
                pane.get("label")
                    .and_then(Value::as_str)
                    .is_some_and(|label| {
                        pane_label_carries_nexus(label, &current)
                            || legacy
                                .as_deref()
                                .is_some_and(|name| pane_label_carries_nexus(label, name))
                    })
            };
            if !matches {
                continue;
            }
            for agent in &fleet.agents {
                if agent.get("pane_id").and_then(Value::as_str) != Some(pane_id)
                    || agent
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| !name.is_empty())
                {
                    continue;
                }
                let cwds: Vec<_> = ["cwd", "foreground_cwd"]
                    .into_iter()
                    .filter_map(|key| agent.get(key).and_then(Value::as_str))
                    .collect();
                if cwds.is_empty()
                    || !cwds.iter().all(|cwd| {
                        Path::new(cwd).is_absolute()
                            && std::fs::canonicalize(cwd).is_ok_and(|cwd| cwd == root)
                    })
                {
                    continue;
                }
                if !candidates.iter().any(|(id, _)| *id == pane_id) {
                    candidates.push((pane_id, agent));
                }
            }
        }
    }
    if candidates.len() > 1 {
        return Err(candidates.len());
    }
    if let Some((pane_id, agent)) = candidates.first() {
        let live = LiveAgent {
            pane_id: (*pane_id).to_owned(),
            state: agent
                .get("agent_status")
                .and_then(Value::as_str)
                .and_then(|status| status.parse().ok())
                .unwrap_or(AgentState::Unknown),
            state_change_seq: agent
                .get("state_change_seq")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        };
        return Ok(Some(rename_unnamed_occupant(
            herdr,
            project_name,
            pane_id,
            live,
            &current,
            dry_run,
        )));
    }
    labelled_pane_without_agent(
        herdr,
        fleet,
        project_name,
        project_root,
        &current,
        legacy.as_deref(),
        dry_run,
    )
}

fn pane_label_carries_nexus(label: &str, name: &str) -> bool {
    label == name || label.starts_with(&format!("{name} · "))
}

fn rename_unnamed_occupant(
    herdr: &mut impl Herdr,
    project_name: &str,
    pane_id: &str,
    live: LiveAgent,
    current: &str,
    dry_run: bool,
) -> NexusTarget {
    if dry_run {
        return NexusTarget {
            agent_name: pane_id.to_owned(),
            live,
            rename_note: " (would rename)",
        };
    }
    let renamed = match herdr.call(&argv::agent_rename(pane_id, current), COMMAND_TIMEOUT) {
        Ok(result) if result.ok() => true,
        result => {
            let detail = match result {
                Ok(result) => result.message(),
                Err(error) => error.to_string(),
            };
            eprintln!(
                "{project_name}: could not rename Nexus in {pane_id}: {detail}; using pane id"
            );
            false
        }
    };
    NexusTarget {
        agent_name: if renamed {
            current.to_owned()
        } else {
            pane_id.to_owned()
        },
        live,
        rename_note: if renamed {
            " (renamed)"
        } else {
            " (rename failed)"
        },
    }
}

/// Last step of [`find_nexus_target`]: a pane labelled as this project's
/// Nexus in its own workspace, even when `agent list` has no occupant.
/// Labels come from `pane list --workspace`, matching `start --reseed`'s
/// original labelled-pane lookup. A listed agent in that pane is subject
/// to the unnamed-agent cwd/root rules already applied above, so this
/// step never adopts it. A best-effort `agent rename` still runs so a
/// later prompt can address the occupant; the tick/nudge report carries
/// no rename note. If the rename does not land, the target is the pane id.
fn labelled_pane_without_agent(
    herdr: &mut impl Herdr,
    fleet: &FleetState,
    project_name: &str,
    project_root: &Path,
    current: &str,
    legacy: Option<&str>,
    dry_run: bool,
) -> Result<Option<NexusTarget>, usize> {
    let Some(workspace_id) = fleet.workspace_id(project_name, project_root) else {
        return Ok(None);
    };
    let listed = match herdr.call(&argv::pane_list(Some(&workspace_id)), COMMAND_TIMEOUT) {
        Ok(result) if result.ok() => result,
        _ => return Ok(None),
    };
    let Some(panes) = listed
        .payload
        .as_ref()
        .and_then(|payload| payload.get("result"))
        .and_then(|result| result.get("panes"))
        .and_then(|panes| panes.as_array())
    else {
        return Ok(None);
    };
    let mut found = Vec::new();
    for pane in panes {
        if pane.get("workspace_id").and_then(Value::as_str) != Some(workspace_id.as_str()) {
            continue;
        }
        let Some(label) = pane.get("label").and_then(Value::as_str) else {
            continue;
        };
        if !(pane_label_carries_nexus(label, current)
            || legacy.is_some_and(|name| pane_label_carries_nexus(label, name)))
        {
            continue;
        }
        let Some(pane_id) = pane.get("pane_id").and_then(Value::as_str) else {
            continue;
        };
        if fleet
            .agents
            .iter()
            .any(|agent| agent.get("pane_id").and_then(Value::as_str) == Some(pane_id))
        {
            continue;
        }
        found.push((
            pane_id.to_owned(),
            pane.get("agent_status")
                .and_then(Value::as_str)
                .and_then(|status| status.parse().ok())
                .unwrap_or(AgentState::Idle),
            pane.get("state_change_seq")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ));
    }
    if found.len() > 1 {
        return Err(found.len());
    }
    let Some((pane_id, state, state_change_seq)) = found.pop() else {
        return Ok(None);
    };
    // Same best-effort rename the original labelled-pane lookup made. A
    // successful rename is required for later `agent get` snapshot matching;
    // the report still carries no rename note. Dry runs never rename.
    let renamed = !dry_run
        && herdr
            .call(&argv::agent_rename(&pane_id, current), COMMAND_TIMEOUT)
            .is_ok_and(|result| result.ok());
    Ok(Some(NexusTarget {
        agent_name: if renamed {
            current.to_owned()
        } else {
            pane_id.clone()
        },
        live: LiveAgent {
            pane_id,
            state,
            state_change_seq,
        },
        rename_note: "",
    }))
}

fn pause(start: Instant, budget: Duration, poll: Duration) -> bool {
    let remaining = budget.saturating_sub(start.elapsed());
    if remaining.is_zero() {
        return false;
    }
    thread::sleep(poll.min(remaining));
    true
}

/// Require the label and a pane rooted inside the canonical project path.
/// Workspace listings carry no cwd; pane listings supply the ownership
/// evidence. Ported from Python's `cli._workspace_matches_project`.
fn workspace_matches_project(
    workspace: &Value,
    project_name: &str,
    project_root: &Path,
    panes: &[Value],
) -> bool {
    let Some(workspace_id) = workspace.get("workspace_id").and_then(Value::as_str) else {
        return false;
    };
    if workspace.get("label").and_then(Value::as_str) != Some(project_name) {
        return false;
    }
    panes.iter().any(|pane| {
        if pane.get("workspace_id").and_then(Value::as_str) != Some(workspace_id) {
            return false;
        }
        let Some(cwd) = pane
            .get("foreground_cwd")
            .or_else(|| pane.get("cwd"))
            .and_then(Value::as_str)
        else {
            return false;
        };
        let cwd = Path::new(cwd);
        if !cwd.is_absolute() {
            return false;
        }
        std::fs::canonicalize(cwd)
            .is_ok_and(|cwd| cwd == project_root || cwd.starts_with(project_root))
    })
}

/// Run one listing call (`workspace list`, `pane list`, `agent list`) and
/// hand back its `result` object. `what` names the call in the error
/// message, matching Python's `f"could not list {what}: {message}"`.
fn call_listing(
    herdr: &mut impl Herdr,
    command: argv::HerdrCommand,
    what: &str,
) -> Result<Value, String> {
    let result = herdr
        .call(&command, COMMAND_TIMEOUT)
        .map_err(|error| format!("could not {what}: {error}"))?;
    if !result.ok() {
        return Err(format!("could not {what}: {}", result.message()));
    }
    Ok(result
        .payload
        .and_then(|payload| payload.get("result").cloned())
        .unwrap_or(Value::Null))
}

fn array(value: &Value, key: &str) -> Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// A snapshot of Herdr's open workspaces and panes, fetched once per
/// `start`/`stop` run. Kept opaque (raw JSON never crosses into `mv-cli`,
/// which has no `serde_json`/`mv-herdr` dependency by design — see
/// `commands::start`'s module docs) so every caller reasons about
/// "is this project open," never about the envelope shape underneath it.
pub struct FleetState {
    workspaces: Vec<Value>,
    panes: Vec<Value>,
    agents: Vec<Value>,
}

/// A live agent found by identity in a project's open workspace — enough
/// to type a prompt into its pane and confirm landing with
/// [`crate::runner::deliver_prompt_to`]. Returned by
/// [`FleetState::orchestrator_agent`].
pub struct LiveAgent {
    pub pane_id: String,
    pub state: AgentState,
    pub state_change_seq: u64,
}

impl LiveAgent {
    /// Sitting at an approval or question dialog — never type a prompt
    /// into it, matching Python's dialog/blocked detection before a
    /// re-seed. Exposed as a predicate, not `state` itself, so a caller
    /// (`mv-cli`, which does not depend on `mv-herdr`) can check this
    /// without naming `AgentState`.
    pub fn is_blocked(&self) -> bool {
        self.state == AgentState::Blocked
    }

    /// Mid-turn — never type into it, and never worth re-reading on this
    /// pass. Card `20261102-b-4f86db` (finding 1): `sweep --tick`'s own
    /// `_sweep_tick_orchestrator` reports this case `"skipped (working)"`
    /// before ever reading the pane for a dialog, same reason `is_blocked`
    /// is exposed this way rather than naming `AgentState`.
    pub fn is_working(&self) -> bool {
        self.state == AgentState::Working
    }

    /// Idle or done — Herdr's own "will accept a prompt" reading, before
    /// the pane text itself is checked for a dialog or menu. Neither
    /// [`Self::is_blocked`] nor [`Self::is_working`] on its own tells a
    /// caller the remaining case (`AgentState::Unknown`) apart from this
    /// one, which is why callers that need the full four-way split (the
    /// tick's own `"skipped (unknown)"` case) check this after both.
    pub fn is_ready_for_input(&self) -> bool {
        self.state.is_ready_for_input()
    }
}

impl FleetState {
    /// Fetch `workspace list` and `pane list`, and — when `include_agents`
    /// — `agent list` too. Python's `cmd_start` only calls `agent_list()`
    /// on its first, pre-project-lock listing (`cli.py:5505-5508`); the
    /// second, under-lock relist (`cli.py:5756-5766`) never lists agents
    /// at all. `commands::start`'s second `fetch`, taken under the project
    /// lock, passes `include_agents` anyway — deliberate hardening beyond
    /// Python so the duplicate-Nexus guard checks a roster taken under the
    /// same lock as the listing it guards (see that call site's own
    /// comment). The roster is retained only when `include_agents` was
    /// set, for [`Self::orchestrator_agent`] to search (card
    /// `20261102-b-a01bbc`); a caller that never asked for agents gets an
    /// empty one back, never a stale one from a previous fetch.
    pub fn fetch(herdr: &mut impl Herdr, include_agents: bool) -> Result<Self, String> {
        let workspaces = array(
            &call_listing(herdr, argv::workspace_list(), "list workspaces")?,
            "workspaces",
        );
        let panes = array(
            &call_listing(herdr, argv::pane_list(None), "list panes")?,
            "panes",
        );
        let agents = if include_agents {
            array(
                &call_listing(herdr, argv::agent_list(), "list agents")?,
                "agents",
            )
        } else {
            Vec::new()
        };
        Ok(Self {
            workspaces,
            panes,
            agents,
        })
    }

    /// Whether `project_name`'s workspace is already open, rooted at
    /// `project_root` (not required to be canonical — this canonicalizes
    /// it itself, the same way `commands::stop::select_projects` already
    /// canonicalizes both sides before comparing).
    pub fn is_open(&self, project_name: &str, project_root: &Path) -> bool {
        self.workspace_id(project_name, project_root).is_some()
    }

    /// The Herdr workspace id for `project_name` when [`Self::is_open`]
    /// would be true — what `commands::start` hands `--dashboard` so it
    /// can `tab list`/`tab create` against the already-open workspace
    /// without parsing the listing envelope itself.
    pub fn workspace_id(&self, project_name: &str, project_root: &Path) -> Option<String> {
        let root = std::fs::canonicalize(project_root).ok()?;
        self.workspaces.iter().find_map(|workspace| {
            if workspace_matches_project(workspace, project_name, &root, &self.panes) {
                workspace
                    .get("workspace_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            }
        })
    }

    /// Look up an open Herdr workspace id strictly by its display `label`.
    pub fn workspace_id_by_label(&self, label: &str) -> Option<String> {
        self.workspaces.iter().find_map(|workspace| {
            (workspace.get("label").and_then(Value::as_str) == Some(label))
                .then(|| {
                    workspace
                        .get("workspace_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .flatten()
        })
    }

    /// Whether a captured claim still names a listed pane in its workspace.
    pub fn has_pane(&self, workspace: &str, pane: &str) -> bool {
        self.panes.iter().any(|p| {
            p.get("pane_id").and_then(Value::as_str) == Some(pane)
                && p.get("workspace_id").and_then(Value::as_str) == Some(workspace)
        })
    }

    /// Whether the live roster holds an agent of this exact name. Python's
    /// `cmd_start` refuses to create a workspace when the expected
    /// orchestrator name is already leased (`cli.py` "workspace listing
    /// may be stale"); callers pass both the current and Python-era names.
    pub fn has_named_agent(&self, agent_name: &str) -> bool {
        self.agents
            .iter()
            .any(|agent| agent.get("name").and_then(Value::as_str) == Some(agent_name))
    }

    /// Live named agents from this fetch: `(name, pane_id)`. Empty when the
    /// fetch was taken without `include_agents`, and skips an entry that
    /// has no name or no pane — `agent rename` needs both.
    pub(crate) fn named_agents(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        self.agents.iter().filter_map(|agent| {
            let name = agent.get("name").and_then(Value::as_str)?;
            let pane_id = agent.get("pane_id").and_then(Value::as_str)?;
            (!name.is_empty() && !pane_id.is_empty()).then_some((name, pane_id))
        })
    }

    /// Find `agent_name`'s live entry, if it is both named correctly and
    /// seated in `project_name`/`project_root`'s open workspace — the
    /// orchestrator-identity-by-name match Python's
    /// `_orchestrator_agent_of` makes. Requires a fetch with
    /// `include_agents` set; otherwise the roster is empty and this
    /// always returns `None`.
    pub fn orchestrator_agent(
        &self,
        project_name: &str,
        project_root: &Path,
        agent_name: &str,
    ) -> Option<LiveAgent> {
        let root = std::fs::canonicalize(project_root).ok()?;
        let workspace_id = self
            .workspaces
            .iter()
            .find(|workspace| {
                workspace_matches_project(workspace, project_name, &root, &self.panes)
            })?
            .get("workspace_id")
            .and_then(Value::as_str)?;
        self.agents.iter().find_map(|agent| {
            if agent.get("name").and_then(Value::as_str) != Some(agent_name) {
                return None;
            }
            let pane_id = agent.get("pane_id").and_then(Value::as_str)?;
            let seated = self.panes.iter().any(|pane| {
                pane.get("pane_id").and_then(Value::as_str) == Some(pane_id)
                    && pane.get("workspace_id").and_then(Value::as_str) == Some(workspace_id)
            });
            if !seated {
                return None;
            }
            Some(LiveAgent {
                pane_id: pane_id.to_owned(),
                state: agent
                    .get("agent_status")
                    .and_then(Value::as_str)?
                    .parse()
                    .ok()?,
                state_change_seq: agent.get("state_change_seq").and_then(Value::as_u64)?,
            })
        })
    }
}

/// A freshly created workspace and its ready root pane.
#[derive(Debug)]
pub struct CreatedWorkspace {
    pub workspace_id: String,
    pub pane: String,
}

/// Create a workspace for `label`, rooted at `cwd`, without environment overrides.
pub fn create_workspace(
    herdr: &mut impl Herdr,
    label: &str,
    cwd: &Path,
) -> Result<CreatedWorkspace, String> {
    create_workspace_with_env(herdr, label, cwd, &[])
}

/// Open a workspace with environment overrides applied before its shell starts.
pub fn create_workspace_with_env(
    herdr: &mut impl Herdr,
    label: &str,
    cwd: &Path,
    env: &[(&str, &str)],
) -> Result<CreatedWorkspace, String> {
    let result = herdr
        .call(
            &argv::workspace_create(label, cwd, env, false),
            COMMAND_TIMEOUT,
        )
        .map_err(|error| error.to_string())?;
    if !result.ok() {
        return Err(result.message());
    }
    // `root_pane` is a SIBLING of `workspace` in the envelope, not a field
    // inside it (Python's `cmd_start` comment, measured against a real
    // `workspace create`).
    let body = result
        .payload
        .as_ref()
        .and_then(|payload| payload.get("result"));
    let workspace_id = body
        .and_then(|body| body.get("workspace"))
        .and_then(|workspace| workspace.get("workspace_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let pane = body
        .and_then(|body| body.get("root_pane"))
        .and_then(|pane| pane.get("pane_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    match (workspace_id, pane) {
        (Some(workspace_id), Some(pane)) => Ok(CreatedWorkspace { workspace_id, pane }),
        (Some(workspace_id), None) => Err(format!(
            "workspace create for {workspace_id} returned no root pane"
        )),
        (None, _) => Err("workspace create returned no workspace id".to_string()),
    }
}

/// Rename an existing Herdr workspace's display label.
pub fn rename_workspace(
    herdr: &mut impl Herdr,
    workspace_id: &str,
    new_label: &str,
) -> Result<(), String> {
    let result = herdr
        .call(
            &argv::workspace_rename(workspace_id, new_label),
            COMMAND_TIMEOUT,
        )
        .map_err(|error| error.to_string())?;
    if result.ok() {
        Ok(())
    } else {
        Err(result.message())
    }
}

/// Rename a live Herdr agent. `pane` is the pane id `herdr agent rename`
/// takes as its target.
pub fn rename_agent(herdr: &mut impl Herdr, pane: &str, new_name: &str) -> Result<(), String> {
    let result = herdr
        .call(&argv::agent_rename(pane, new_name), COMMAND_TIMEOUT)
        .map_err(|error| error.to_string())?;
    if result.ok() {
        Ok(())
    } else {
        Err(result.message())
    }
}

/// Close a workspace and everything in it — the rollback path for a
/// failed create, and the real action behind `stop`/`stop --force`.
pub fn close_workspace(herdr: &mut impl Herdr, workspace_id: &str) -> Result<(), String> {
    let result = herdr
        .call(&argv::workspace_close(workspace_id), COMMAND_TIMEOUT)
        .map_err(|error| error.to_string())?;
    if result.ok() {
        Ok(())
    } else {
        Err(result.message())
    }
}

/// Wait for Herdr to report `pane` ready for input, polling `agent list`
/// keyed by **pane id alone** — on the `pane run` launch route the agent
/// has no name yet, unlike an ordinary `agent start` dispatch. Python's
/// `runner.wait_until_ready(pane, harness=...)` with its default
/// `require_ready=True`.
fn wait_pane_ready(herdr: &mut impl Herdr, pane: &str, timing: &Timing) -> Result<(), String> {
    let start = Instant::now();
    loop {
        if let Ok(result) = herdr.call(&argv::agent_list(), COMMAND_TIMEOUT) {
            if result.ok() {
                let ready = result
                    .payload
                    .as_ref()
                    .and_then(|payload| payload["result"]["agents"].as_array())
                    .and_then(|agents| {
                        agents.iter().find(|agent| {
                            agent.get("pane_id").and_then(Value::as_str) == Some(pane)
                        })
                    })
                    .and_then(|agent| agent.get("agent_status"))
                    .and_then(Value::as_str)
                    .and_then(|state| state.parse::<AgentState>().ok())
                    .is_some_and(AgentState::is_ready_for_input);
                if ready {
                    return Ok(());
                }
            }
        }
        if !pause(start, timing.readiness, timing.poll) {
            return Err(format!("pane {pane} did not become ready in time"));
        }
    }
}

/// One agent's `state_change_seq`, Python's `runner.snapshot(name)`
/// narrowed to the single field this module needs.
fn state_change_seq(herdr: &mut impl Herdr, name: &str) -> Option<u64> {
    let result = herdr.call(&argv::agent_get(name), COMMAND_TIMEOUT).ok()?;
    if !result.ok() {
        return None;
    }
    result
        .payload
        .as_ref()?
        .get("result")?
        .get("agent")?
        .get("state_change_seq")?
        .as_u64()
}

/// What launching and seeding the seat produced. Mirrors Python's
/// `_seed_orchestrator`'s `(status fragment, seeded)` contract: a
/// workspace that opened is a success even when seeding did not land, so
/// [`launch_and_seed`] never raises — every failure folds into `note`.
pub struct SeatOutcome {
    pub seeded: bool,
    pub note: String,
}

fn unseeded(note: String) -> SeatOutcome {
    SeatOutcome {
        seeded: false,
        note,
    }
}

/// Run `launch_command` in `pane`, wait for Herdr to notice and ready the
/// session it starts, name it `agent_name`, and hand it `pointer` once a
/// pane read shows no trust/approval dialog in the way and no text in its
/// input box: a person can click into this pane while it starts, to answer
/// that very dialog. Two prompt attempts, each checked anew
/// ([`input_line::send_prompt`]) and confirmed landed by `state_change_seq`
/// moving past its baseline — Python's `_seed_orchestrator` landing check.
/// Vendor-neutral: [`launch_script_and_seed`] takes the seat's `kind`.
pub fn launch_and_seed(
    herdr: &mut impl Herdr,
    pane: &str,
    launch_command: &str,
    agent_name: &str,
    pointer: &str,
    timing: &Timing,
) -> SeatOutcome {
    launch_script_and_seed(
        herdr,
        pane,
        launch_command,
        launch_command,
        "",
        agent_name,
        pointer,
        timing,
    )
}

/// Like [`launch_and_seed`], with a separate pane script so permission flags
/// do not replace the configured command in launch-failure diagnostics.
///
/// `kind` is the seat's config kind (card `20261207-b-c5c711`). For
/// Antigravity, Herdr lists the agent idle before its TUI accepts input, so
/// the seed waits for agy's idle prompt after the rename; the dialog probe
/// is vendor-aware for every kind.
#[allow(clippy::too_many_arguments)]
pub fn launch_script_and_seed(
    herdr: &mut impl Herdr,
    pane: &str,
    launch_command: &str,
    script: &str,
    kind: &str,
    agent_name: &str,
    pointer: &str,
    timing: &Timing,
) -> SeatOutcome {
    // Card 20261124-b-258fad: Herdr refuses to type a line of 1024 bytes
    // or more; say so plainly rather than relaying its retry advice.
    if !argv::pane_run_fits(script) {
        return unseeded(format!(
            "{launch_command} failed to start: launch line is {} bytes; Herdr refuses a \
             typed line of {} bytes or more",
            script.len(),
            argv::PANE_RUN_LINE_LIMIT
        ));
    }
    match herdr.call(&argv::pane_run(pane, script), COMMAND_TIMEOUT) {
        Ok(result) if result.ok() => {}
        Ok(result) => {
            return unseeded(format!(
                "{launch_command} failed to start: {}",
                result.message()
            ))
        }
        Err(error) => return unseeded(format!("{launch_command} failed to start: {error}")),
    }

    if let Err(reason) = wait_pane_ready(herdr, pane, timing) {
        return unseeded(format!("{launch_command} never came up: {reason}"));
    }

    match herdr.call(&argv::agent_rename(pane, agent_name), COMMAND_TIMEOUT) {
        Ok(result) if result.ok() => {}
        Ok(result) => {
            return unseeded(format!(
                "could not name the session ({}), so it was not handed its seed",
                result.message()
            ))
        }
        Err(error) => {
            return unseeded(format!(
                "could not name the session ({error}), so it was not handed its seed"
            ))
        }
    }

    if runner::is_antigravity_kind(kind) {
        match runner::wait_agy_ready_for_seed(herdr, agent_name, pane, timing) {
            Ok(()) => {}
            Err(RunnerError::NeedsAttention { reason, .. }) => {
                return unseeded(format!(
                    "{agent_name} is named but is parked on a {reason}, so it was not handed \
                     its seed"
                ))
            }
            Err(error) => {
                return unseeded(format!(
                    "{agent_name} is named but its prompt never appeared ({error}), so its \
                     seed was not sent"
                ))
            }
        }
    }

    // Taken before the screen is read, so that nothing sits between the look
    // at the input box and the seed.
    let Some(baseline) = state_change_seq(herdr, agent_name) else {
        return unseeded(format!(
            "{agent_name} is named but its state could not be read, so its seed was not sent"
        ));
    };
    for attempt in 0..2 {
        let target = Target {
            name: agent_name,
            pane,
            kind,
        };
        let sending = Sending::FirstBrief;
        let sent = match input_line::send_prompt(herdr, target, pointer, sending, COMMAND_TIMEOUT) {
            Ok(sent) => sent,
            Err(error) if attempt > 0 => {
                let reason = match input_line::before_resend(error) {
                    RunnerError::NeedsAttention { reason, .. } => reason,
                    other => other.to_string(),
                };
                return unseeded(format!(
                    "{agent_name} accepted its seed once but showed no sign of reading it, and \
                     the seed was not tried again ({reason})"
                ));
            }
            Err(error) if input_line::nothing_was_sent(&error) => {
                return unseeded(format!("{agent_name} is named but {}", input_line::TYPING));
            }
            Err(RunnerError::NeedsAttention { reason, .. }) => {
                return unseeded(format!(
                    "{agent_name} is named but is parked on a {reason}, so it was not handed its \
                     seed"
                ));
            }
            Err(_) => {
                return unseeded(format!(
                    "{agent_name} is named but its pane could not be read, so its seed was not sent"
                ));
            }
        };
        match sent.reply {
            Ok(result) if result.ok() => {}
            Ok(result) => {
                return unseeded(format!(
                    "{agent_name} is named but was not handed its seed ({})",
                    result.message()
                ))
            }
            Err(error) => {
                return unseeded(format!(
                    "{agent_name} is named but was not handed its seed ({error})"
                ))
            }
        }
        let start = Instant::now();
        loop {
            if state_change_seq(herdr, agent_name).is_some_and(|seq| seq > baseline) {
                return SeatOutcome {
                    seeded: true,
                    note: String::new(),
                };
            }
            if !pause(start, timing.prompt, timing.poll) {
                break;
            }
        }
    }
    unseeded(format!(
        "{agent_name} accepted its seed twice but showed no sign of reading it"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::RunnerError;
    use mv_herdr::envelope::CommandResult;
    use serde_json::json;
    use std::collections::VecDeque;

    #[test]
    fn nexus_agent_name_uses_python_budget_with_current_short_code() {
        assert_eq!(
            nexus_agent_name("sandbox", "ne", "").unwrap(),
            "sandbox-nexu-ne"
        );
        assert_eq!(
            nexus_legacy_agent_name("sandbox", "ne", "").unwrap(),
            "sandbox-orch-ne"
        );
        assert_eq!(
            nexus_agent_name("My Project", "cl", "").unwrap(),
            "my-project-3d7c-nexu-cl"
        );
        assert_eq!(
            nexus_legacy_agent_name("My Project", "cl", "").unwrap(),
            "my-project-3d7c-orch-cl"
        );
        assert_eq!(nexus_agent_name("demo", "gr", "dm").unwrap(), "dm-nexu-gr");
    }

    fn ok(payload: Value) -> CommandResult {
        CommandResult {
            argv: Vec::new(),
            returncode: 0,
            stdout: String::new(),
            stderr: String::new(),
            payload: Some(payload),
            protocol_error: None,
        }
    }

    fn text(stdout: &str) -> CommandResult {
        CommandResult {
            argv: Vec::new(),
            returncode: 0,
            stdout: stdout.to_string(),
            stderr: String::new(),
            payload: None,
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

    fn instant_timing() -> Timing {
        Timing {
            readiness: Duration::from_millis(50),
            prompt: Duration::from_millis(50),
            poll: Duration::from_millis(1),
        }
    }

    #[test]
    fn fallback_rename_failure_keeps_the_pane_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let fleet = FleetState {
            workspaces: vec![json!({"workspace_id": "w1", "label": "demo"})],
            panes: vec![
                json!({"workspace_id": "w1", "pane_id": "w1:p1", "cwd": root,
                "label": "demo-orch-ns · codex"}),
            ],
            agents: vec![json!({"pane_id": "w1:p1", "cwd": root,
                "agent_status": "idle", "state_change_seq": 7})],
        };
        let mut herdr = Scripted::new(vec![(
            "agent rename w1:p1 demo-nexu-ns",
            CommandResult {
                argv: Vec::new(),
                returncode: 1,
                stdout: String::new(),
                stderr: "rename refused".into(),
                payload: None,
                protocol_error: None,
            },
        )]);
        let target = find_nexus_target(&mut herdr, &fleet, "demo", &root, "ns", "", false)
            .ok()
            .flatten()
            .unwrap();
        assert_eq!(target.agent_name, "w1:p1");
        assert_eq!(target.live.state_change_seq, 7);
        assert_eq!(target.rename_note, " (rename failed)");
        assert_eq!(herdr.calls.len(), 1);
    }

    #[test]
    fn named_nexus_wins_over_claim_and_label_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut fleet = FleetState {
            workspaces: vec![json!({"workspace_id": "w1", "label": "demo"})],
            panes: vec![
                json!({"workspace_id": "w1", "pane_id": "w1:p1", "cwd": root,
                "label": "demo-nexu-ns"}),
            ],
            agents: vec![json!({"pane_id": "w1:p1", "cwd": root,
                "agent_status": "idle", "state_change_seq": 1, "name": "demo-nexu-ns"})],
        };
        mv_state::nexus_claim::Claim::fresh(&root, "w1", "w1:p2", "demo-nexu-ns")
            .unwrap()
            .write()
            .unwrap();
        fleet
            .panes
            .push(json!({"workspace_id": "w1", "pane_id": "w1:p2", "cwd": root}));
        fleet
            .agents
            .push(json!({"pane_id": "w1:p2", "cwd": root, "agent_status": "idle"}));
        let mut herdr = Scripted::new(vec![]);
        let target = find_nexus_target(&mut herdr, &fleet, "demo", &root, "ns", "", false)
            .ok()
            .flatten()
            .unwrap();
        assert_eq!(target.agent_name, "demo-nexu-ns");
        assert_eq!(target.rename_note, "");
        assert!(herdr.calls.is_empty());
    }

    fn labelled_listing(root: &Path, panes: Vec<Value>) -> CommandResult {
        ok(json!({"result": {"panes": panes
            .into_iter()
            .map(|mut pane| {
                let object = pane.as_object_mut().unwrap();
                object.entry("workspace_id").or_insert(json!("w1"));
                object
                    .entry("foreground_cwd")
                    .or_insert_with(|| json!(root));
                pane
            })
            .collect::<Vec<_>>()}}))
    }

    #[test]
    fn labelled_pane_without_an_agent_is_addressed_by_pane_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let fleet = FleetState {
            workspaces: vec![json!({"workspace_id": "w1", "label": "demo"})],
            panes: vec![json!({"workspace_id": "w1", "pane_id": "w1:p1", "cwd": root})],
            agents: vec![],
        };
        let mut herdr = Scripted::new(vec![
            (
                "pane list",
                labelled_listing(
                    &root,
                    vec![json!({"pane_id": "w1:p1", "label": "demo-nexu-ns · codex"})],
                ),
            ),
            ("agent rename", text("")),
        ]);
        let target = find_nexus_target(&mut herdr, &fleet, "demo", &root, "ns", "", false)
            .ok()
            .flatten()
            .unwrap();
        assert_eq!(target.agent_name, "demo-nexu-ns");
        assert_eq!(target.live.pane_id, "w1:p1");
        assert_eq!(target.rename_note, "");
        assert_eq!(
            herdr.calls,
            vec![
                "pane list --workspace w1".to_string(),
                "agent rename w1:p1 demo-nexu-ns".to_string()
            ]
        );
    }

    #[test]
    fn labelled_pane_without_an_agent_dry_run_does_not_rename() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let fleet = FleetState {
            workspaces: vec![json!({"workspace_id": "w1", "label": "demo"})],
            panes: vec![json!({"workspace_id": "w1", "pane_id": "w1:p1", "cwd": root})],
            agents: vec![],
        };
        let mut herdr = Scripted::new(vec![(
            "pane list",
            labelled_listing(
                &root,
                vec![json!({"pane_id": "w1:p1", "label": "demo-orch-ns"})],
            ),
        )]);
        let target = find_nexus_target(&mut herdr, &fleet, "demo", &root, "ns", "", true)
            .ok()
            .flatten()
            .unwrap();
        assert_eq!(target.agent_name, "w1:p1");
        assert_eq!(target.rename_note, "");
        assert_eq!(herdr.calls, vec!["pane list --workspace w1".to_string()]);
    }

    #[test]
    fn two_unoccupied_labelled_panes_are_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let fleet = FleetState {
            workspaces: vec![json!({"workspace_id": "w1", "label": "demo"})],
            panes: vec![
                json!({"workspace_id": "w1", "pane_id": "w1:p1", "cwd": root}),
                json!({"workspace_id": "w1", "pane_id": "w1:p2", "cwd": root}),
            ],
            agents: vec![],
        };
        let mut herdr = Scripted::new(vec![(
            "pane list",
            labelled_listing(
                &root,
                vec![
                    json!({"pane_id": "w1:p1", "label": "demo-nexu-ns · codex"}),
                    json!({"pane_id": "w1:p2", "label": "demo-nexu-ns"}),
                ],
            ),
        )]);
        assert_eq!(
            find_nexus_target(&mut herdr, &fleet, "demo", &root, "ns", "", false).err(),
            Some(2)
        );
        assert_eq!(herdr.calls, vec!["pane list --workspace w1".to_string()]);
    }

    #[test]
    fn last_step_does_not_adopt_a_labelled_pane_that_still_has_an_agent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let other = tempfile::tempdir().unwrap();
        let other_root = other.path().canonicalize().unwrap();
        let fleet = FleetState {
            workspaces: vec![json!({"workspace_id": "w1", "label": "demo"})],
            panes: vec![
                json!({"workspace_id": "w1", "pane_id": "w1:p1", "cwd": root,
                "label": "demo-nexu-ns · codex"}),
            ],
            agents: vec![json!({"pane_id": "w1:p1", "cwd": other_root, "agent_status": "idle"})],
        };
        let mut herdr = Scripted::new(vec![(
            "pane list",
            labelled_listing(
                &root,
                vec![json!({"pane_id": "w1:p1", "label": "demo-nexu-ns · codex"})],
            ),
        )]);
        assert!(
            find_nexus_target(&mut herdr, &fleet, "demo", &root, "ns", "", false)
                .unwrap()
                .is_none()
        );
        assert_eq!(herdr.calls, vec!["pane list --workspace w1".to_string()]);
    }

    // --- workspace_matches_project ---------------------------------------

    #[test]
    fn matches_a_workspace_whose_label_and_a_pane_cwd_agree() {
        let dir = std::env::temp_dir();
        let root = std::fs::canonicalize(&dir).unwrap();
        let workspace = json!({"label": "demo", "workspace_id": "w1"});
        let panes = vec![json!({"workspace_id": "w1", "foreground_cwd": dir.to_string_lossy()})];
        assert!(workspace_matches_project(&workspace, "demo", &root, &panes));
    }

    #[test]
    fn a_mismatched_label_never_matches_even_with_a_rooted_pane() {
        let dir = std::env::temp_dir();
        let root = std::fs::canonicalize(&dir).unwrap();
        let workspace = json!({"label": "other", "workspace_id": "w1"});
        let panes = vec![json!({"workspace_id": "w1", "foreground_cwd": dir.to_string_lossy()})];
        assert!(!workspace_matches_project(
            &workspace, "demo", &root, &panes
        ));
    }

    #[test]
    fn a_pane_outside_the_project_root_never_matches() {
        let root = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let workspace = json!({"label": "demo", "workspace_id": "w1"});
        let panes = vec![json!({"workspace_id": "w1", "foreground_cwd": "/no/such/path-xyz"})];
        assert!(!workspace_matches_project(
            &workspace, "demo", &root, &panes
        ));
    }

    #[test]
    fn a_pane_in_a_different_workspace_is_not_ownership_evidence() {
        let dir = std::env::temp_dir();
        let root = std::fs::canonicalize(&dir).unwrap();
        let workspace = json!({"label": "demo", "workspace_id": "w1"});
        let panes = vec![json!({"workspace_id": "w2", "foreground_cwd": dir.to_string_lossy()})];
        assert!(!workspace_matches_project(
            &workspace, "demo", &root, &panes
        ));
    }

    #[test]
    fn workspace_id_returns_the_matching_open_workspace() {
        let dir = std::env::temp_dir();
        let root = std::fs::canonicalize(&dir).unwrap();
        let state = fleet(
            vec![json!({"label": "demo", "workspace_id": "w1"})],
            vec![json!({"workspace_id": "w1", "foreground_cwd": dir.to_string_lossy()})],
            Vec::new(),
        );
        assert_eq!(state.workspace_id("demo", &root).as_deref(), Some("w1"));
        assert!(state.is_open("demo", &root));
        assert!(state.workspace_id("other", &root).is_none());
    }

    // --- FleetState::orchestrator_agent ----------------------------------

    fn fleet(workspaces: Vec<Value>, panes: Vec<Value>, agents: Vec<Value>) -> FleetState {
        FleetState {
            workspaces,
            panes,
            agents,
        }
    }

    #[test]
    fn finds_the_named_agent_seated_in_the_project_s_open_workspace() {
        let dir = std::env::temp_dir();
        let root = std::fs::canonicalize(&dir).unwrap();
        let state = fleet(
            vec![json!({"label": "demo", "workspace_id": "w1"})],
            vec![
                json!({"workspace_id": "w1", "pane_id": "w1:p1", "foreground_cwd": dir.to_string_lossy()}),
            ],
            vec![
                json!({"name": "demo-nexus", "pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 7}),
            ],
        );
        let found = state
            .orchestrator_agent("demo", &root, "demo-nexus")
            .expect("agent should be found");
        assert_eq!(found.pane_id, "w1:p1");
        assert_eq!(found.state, AgentState::Idle);
        assert_eq!(found.state_change_seq, 7);
    }

    #[test]
    fn a_differently_named_agent_in_the_same_pane_is_not_a_match() {
        let dir = std::env::temp_dir();
        let root = std::fs::canonicalize(&dir).unwrap();
        let state = fleet(
            vec![json!({"label": "demo", "workspace_id": "w1"})],
            vec![
                json!({"workspace_id": "w1", "pane_id": "w1:p1", "foreground_cwd": dir.to_string_lossy()}),
            ],
            vec![
                json!({"name": "some-other-agent", "pane_id": "w1:p1", "agent_status": "idle", "state_change_seq": 7}),
            ],
        );
        assert!(state
            .orchestrator_agent("demo", &root, "demo-nexus")
            .is_none());
    }

    #[test]
    fn a_same_named_agent_seated_in_a_different_project_s_workspace_is_not_a_match() {
        let dir = std::env::temp_dir();
        let root = std::fs::canonicalize(&dir).unwrap();
        let state = fleet(
            vec![
                json!({"label": "demo", "workspace_id": "w1"}),
                json!({"label": "other", "workspace_id": "w2"}),
            ],
            vec![
                json!({"workspace_id": "w1", "pane_id": "w1:p1", "foreground_cwd": dir.to_string_lossy()}),
                json!({"workspace_id": "w2", "pane_id": "w2:p1", "foreground_cwd": "/no/such/path-xyz"}),
            ],
            vec![
                json!({"name": "demo-nexus", "pane_id": "w2:p1", "agent_status": "idle", "state_change_seq": 7}),
            ],
        );
        assert!(state
            .orchestrator_agent("demo", &root, "demo-nexus")
            .is_none());
    }

    #[test]
    fn an_empty_roster_from_a_fetch_without_include_agents_never_matches() {
        let dir = std::env::temp_dir();
        let root = std::fs::canonicalize(&dir).unwrap();
        let state = fleet(
            vec![json!({"label": "demo", "workspace_id": "w1"})],
            vec![
                json!({"workspace_id": "w1", "pane_id": "w1:p1", "foreground_cwd": dir.to_string_lossy()}),
            ],
            Vec::new(),
        );
        assert!(state
            .orchestrator_agent("demo", &root, "demo-nexus")
            .is_none());
    }

    #[test]
    fn find_orchestrator_agent_matches_a_python_era_orch_name() {
        let dir = std::env::temp_dir();
        let root = std::fs::canonicalize(&dir).unwrap();
        let current = nexus_agent_name("sandbox", "cl", "").unwrap();
        let legacy = nexus_legacy_agent_name("sandbox", "cl", "").unwrap();
        assert_eq!(current, "sandbox-nexu-cl");
        assert_eq!(legacy, "sandbox-orch-cl");
        let state = fleet(
            vec![json!({"label": "sandbox", "workspace_id": "w1"})],
            vec![json!({
                "workspace_id": "w1",
                "pane_id": "w1:p1",
                "foreground_cwd": dir.to_string_lossy()
            })],
            vec![json!({
                "name": legacy,
                "pane_id": "w1:p1",
                "agent_status": "idle",
                "state_change_seq": 3
            })],
        );
        let (matched, live) =
            find_orchestrator_agent(&state, "sandbox", &root, "cl", "").expect("legacy pane");
        assert_eq!(matched, legacy);
        assert_eq!(live.pane_id, "w1:p1");
        assert!(state.has_named_agent(&legacy));
        assert!(!state.has_named_agent(&current));
    }

    // --- create_workspace / close_workspace ------------------------------

    #[test]
    fn create_workspace_reads_the_sibling_root_pane() {
        let mut herdr = Scripted::new(vec![(
            "workspace create",
            ok(
                json!({"result": {"workspace": {"workspace_id": "w9"}, "root_pane": {"pane_id": "w9:p1"}}}),
            ),
        )]);
        let created = create_workspace(&mut herdr, "demo", Path::new("/tmp/demo")).unwrap();
        assert_eq!(created.workspace_id, "w9");
        assert_eq!(created.pane, "w9:p1");
    }

    #[test]
    fn create_workspace_without_a_root_pane_is_an_error() {
        let mut herdr = Scripted::new(vec![(
            "workspace create",
            ok(json!({"result": {"workspace": {"workspace_id": "w9"}}})),
        )]);
        let error = create_workspace(&mut herdr, "demo", Path::new("/tmp/demo")).unwrap_err();
        assert!(error.contains("no root pane"));
    }

    #[test]
    fn close_workspace_reports_herdrs_own_failure_message() {
        let mut herdr = Scripted::new(vec![("workspace close", failed("no such workspace"))]);
        let error = close_workspace(&mut herdr, "w9").unwrap_err();
        assert_eq!(error, "no such workspace");
    }

    // --- launch_and_seed ---------------------------------------------------

    #[test]
    fn a_clean_launch_lands_the_seed_on_the_first_prompt() {
        let mut herdr = Scripted::new(vec![
            ("pane run", text("")),
            (
                "agent list",
                ok(json!({"result": {"agents": [{"pane_id": "w1:p1", "agent_status": "idle"}]}})),
            ),
            ("agent rename", text("")),
            (
                "agent get",
                ok(json!({"result": {"agent": {"state_change_seq": 5}}})),
            ),
            ("pane read", text("Ready >")),
            ("agent prompt", ok(json!({"result": {"agent": {}}}))),
            (
                "agent get",
                ok(json!({"result": {"agent": {"state_change_seq": 6}}})),
            ),
        ]);
        let outcome = launch_and_seed(
            &mut herdr,
            "w1:p1",
            "claude",
            "demo-nexus",
            "read the seed",
            &instant_timing(),
        );
        assert!(outcome.seeded);
        assert!(outcome.note.is_empty());
    }

    #[test]
    fn a_trust_dialog_after_rename_is_reported_rather_than_typed_into() {
        let mut herdr = Scripted::new(vec![
            ("pane run", text("")),
            (
                "agent list",
                ok(json!({"result": {"agents": [{"pane_id": "w1:p1", "agent_status": "idle"}]}})),
            ),
            ("agent rename", text("")),
            (
                "agent get",
                ok(json!({"result": {"agent": {"state_change_seq": 5}}})),
            ),
            ("pane read", text("Do you trust this folder?")),
        ]);
        let outcome = launch_and_seed(
            &mut herdr,
            "w1:p1",
            "claude",
            "demo-nexus",
            "read the seed",
            &instant_timing(),
        );
        assert!(!outcome.seeded);
        assert!(outcome.note.contains("trust dialog"));
    }

    #[test]
    fn a_prompt_that_never_lands_is_retried_once_then_reported_unseeded() {
        let mut herdr = Scripted::new(vec![
            ("pane run", text("")),
            (
                "agent list",
                ok(json!({"result": {"agents": [{"pane_id": "w1:p1", "agent_status": "idle"}]}})),
            ),
            ("agent rename", text("")),
            (
                "agent get",
                ok(json!({"result": {"agent": {"state_change_seq": 5}}})),
            ),
            ("pane read", text("Ready >")),
            ("agent prompt", ok(json!({"result": {"agent": {}}}))),
            (
                "agent get",
                ok(json!({"result": {"agent": {"state_change_seq": 5}}})),
            ),
            ("pane read", text("Ready >")),
            ("agent prompt", ok(json!({"result": {"agent": {}}}))),
            (
                "agent get",
                ok(json!({"result": {"agent": {"state_change_seq": 5}}})),
            ),
        ]);
        // A zero prompt budget means each attempt's landing loop checks
        // `state_change_seq` exactly once before giving up — otherwise the
        // poll loop would keep calling `agent get` until the scripted
        // transcript above ran out.
        let timing = Timing {
            prompt: Duration::ZERO,
            ..instant_timing()
        };
        let outcome = launch_and_seed(
            &mut herdr,
            "w1:p1",
            "claude",
            "demo-nexus",
            "read the seed",
            &timing,
        );
        assert!(!outcome.seeded);
        assert!(outcome.note.contains("twice"));
    }

    /// Card `20261229-b-39a0c4`: a person can click into a pane while it is
    /// starting. `Scripted` fails on any call past the read, so no seed and no
    /// key went out.
    #[test]
    fn a_seed_is_not_typed_behind_a_half_typed_line() {
        let baseline = || ok(json!({"result": {"agent": {"state_change_seq": 5}}}));
        let start = || {
            vec![
                ("pane run", text("")),
                (
                    "agent list",
                    ok(
                        json!({"result": {"agents": [{"pane_id": "w1:p1", "agent_status": "idle"}]}}),
                    ),
                ),
                ("agent rename", text("")),
                ("agent get", baseline()),
            ]
        };
        let typed = || ("pane read", text("────\n❯ half a line\n────\n"));
        let timing = Timing {
            prompt: Duration::ZERO,
            ..instant_timing()
        };
        let seed = |herdr: &mut Scripted| {
            let (name, pointer) = ("demo-nexus", "read the seed");
            launch_and_seed(herdr, "w1:p1", "claude", name, pointer, &timing)
        };

        let mut replies = start();
        replies.push(typed());
        let first = seed(&mut Scripted::new(replies));
        assert!(!first.seeded);
        assert!(first.note.contains(input_line::TYPING), "{}", first.note);

        // The first try went out, so its note must not say nothing was sent.
        let mut replies = start();
        replies.extend([
            ("pane read", text("────\n❯ \n────\n")),
            ("agent prompt", ok(json!({"result": {"agent": {}}}))),
            ("agent get", baseline()),
            typed(),
        ]);
        let second = seed(&mut Scripted::new(replies));
        assert!(!second.seeded);
        assert!(second.note.contains("not tried again"), "{}", second.note);
        assert!(!second.note.contains("nothing was sent"), "{}", second.note);
    }

    #[test]
    fn a_launch_command_that_fails_to_start_is_reported_without_waiting() {
        let mut herdr = Scripted::new(vec![("pane run", failed("not a shell"))]);
        let outcome = launch_and_seed(
            &mut herdr,
            "w1:p1",
            "claude",
            "demo-nexus",
            "read the seed",
            &instant_timing(),
        );
        assert!(!outcome.seeded);
        assert!(outcome.note.contains("failed to start"));
    }

    #[test]
    fn a_launch_script_runs_with_the_bare_command_in_failure_diagnostics() {
        let mut herdr = Scripted::new(vec![("pane run", failed("not a shell"))]);
        let script = "claude --disallowedTools 'Edit(//fleet/directives/**)'";
        let outcome = launch_script_and_seed(
            &mut herdr,
            "w1:p1",
            "claude",
            script,
            "claude",
            "demo-nexus",
            "read the seed",
            &instant_timing(),
        );
        assert_eq!(herdr.calls, vec![format!("pane run w1:p1 {script}")]);
        assert!(!outcome.seeded);
        assert_eq!(outcome.note, "claude failed to start: not a shell");
    }

    // --- Card `20261207-b-c5c711`: an Antigravity Nexus is seeded only
    // once its TUI shows the idle prompt, not when Herdr first lists it
    // idle. ---

    const AGY_STARTING: &str = "Starting Antigravity...\n";
    const AGY_IDLE: &str = "Antigravity CLI\n\n  > Auto mode\n";

    /// Herdr lists the pane idle at once, but the screen reads
    /// [`AGY_STARTING`] for the first `starting_reads` reads and
    /// [`AGY_IDLE`] after. A prompt moves `state_change_seq`.
    struct AgyStartup {
        starting_reads: usize,
        reads: usize,
        seq: u64,
        prompts: usize,
        prompts_while_starting: usize,
    }

    impl AgyStartup {
        fn new(starting_reads: usize) -> Self {
            Self {
                starting_reads,
                reads: 0,
                seq: 5,
                prompts: 0,
                prompts_while_starting: 0,
            }
        }

        fn starting(&self) -> bool {
            self.reads <= self.starting_reads
        }
    }

    impl Herdr for AgyStartup {
        fn call(
            &mut self,
            command: &argv::HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let reply = match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("pane", "run") | ("agent", "rename") => text(""),
                ("agent", "list") => ok(
                    json!({"result": {"agents": [{"pane_id": "w1:p1", "agent_status": "idle"}]}}),
                ),
                ("pane", "read") | ("agent", "read") => {
                    self.reads = self.reads.saturating_add(1);
                    text(if self.starting() {
                        AGY_STARTING
                    } else {
                        AGY_IDLE
                    })
                }
                ("agent", "get") => {
                    ok(json!({"result": {"agent": {"state_change_seq": self.seq}}}))
                }
                ("agent", "prompt") => {
                    self.prompts += 1;
                    if self.starting() {
                        self.prompts_while_starting += 1;
                    }
                    self.seq += 1;
                    ok(json!({"result": {"agent": {}}}))
                }
                other => panic!("unexpected call {other:?}"),
            };
            Ok(reply)
        }
    }

    fn seed_agy(herdr: &mut AgyStartup) -> SeatOutcome {
        launch_script_and_seed(
            herdr,
            "w1:p1",
            "antigravity",
            "agy --mode auto --dangerously-skip-permissions --model test-model",
            "antigravity",
            "demo-nexu-ag",
            "read the seed",
            &instant_timing(),
        )
    }

    #[test]
    fn an_agy_seed_waits_for_the_idle_prompt_before_sending() {
        let mut herdr = AgyStartup::new(3);
        let outcome = seed_agy(&mut herdr);
        assert!(outcome.seeded, "{}", outcome.note);
        assert_eq!(herdr.prompts, 1);
        assert_eq!(
            herdr.prompts_while_starting, 0,
            "no seed may be typed into a starting Antigravity screen"
        );
    }

    #[test]
    fn an_agy_seed_is_never_sent_while_the_screen_still_says_starting() {
        let mut herdr = AgyStartup::new(usize::MAX);
        let outcome = seed_agy(&mut herdr);
        assert!(!outcome.seeded);
        assert_eq!(herdr.prompts, 0, "{}", outcome.note);
        assert!(
            outcome.note.contains("prompt never appeared"),
            "{}",
            outcome.note
        );
    }

    #[test]
    fn an_agy_trust_dialog_during_the_ready_wait_is_reported_not_answered() {
        let mut herdr = Scripted::new(vec![
            ("pane run", text("")),
            (
                "agent list",
                ok(json!({"result": {"agents": [{"pane_id": "w1:p1", "agent_status": "idle"}]}})),
            ),
            ("agent rename", text("")),
            (
                "pane read",
                text(
                    "Do you trust the contents of this project?\n\n\
                     > Yes, I trust this folder\n  No, I don't trust this folder\n",
                ),
            ),
        ]);
        let outcome = launch_script_and_seed(
            &mut herdr,
            "w1:p1",
            "antigravity",
            "agy --mode auto",
            "antigravity",
            "demo-nexu-ag",
            "read the seed",
            &instant_timing(),
        );
        assert!(!outcome.seeded);
        assert!(outcome.note.contains("trust dialog"), "{}", outcome.note);
        assert!(!herdr
            .calls
            .iter()
            .any(|call| call.starts_with("agent prompt") || call.starts_with("agent send-keys")));
    }
}
