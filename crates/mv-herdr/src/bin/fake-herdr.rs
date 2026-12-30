//! A real `herdr`-shaped executable for the conformance harness: it
//! answers from the captures in `fixtures/herdr/` instead of a live
//! Herdr install.
//!
//! Set MV_FAKE_HERDR_STATE to a disposable JSON path to persist mutations
//! across subprocesses. Without it, only read-only capture queries are allowed.
//! Set MV_FAKE_HERDR_CALLS to a disposable JSONL path to log every argv,
//! including failed calls, and serialize logged transactions across processes.
//! Set MV_FAKE_HERDR_COMMAND_KIND for an arbitrary command-routed wrapper.
//! Bare codex/native Codex arguments are detected, in the script itself or in
//! the `launch.sh` it sources; other routes default to claude.
//!
//! `script queue-text --file <path>` is a test-only hook: it queues pane
//! text that the next `agent start` / `agent rename` will stamp instead of
//! the default `Ready >` prompt, so a live dispatch can drive
//! `limits::classify` against captured `tests/fixtures/rate-limit/` banners
//! without wrapping this binary. The queue is consumed one start/rename at
//! a time; workspace create/close are owned by another lane.

use mv_herdr::shapes::{pre_rename_agent, Shape};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[path = "fake-herdr/runner.rs"]
mod runner;

type FakeResult<T> = Result<T, String>;

/// A settled agent redraws its empty input box below the turn output.
fn composer_screen(message: &str, kind: &str) -> String {
    let marker = if kind == "codex" { "›" } else { "❯" };
    format!("{message}\n{marker} \n")
}

/// Default tab size in columns × rows. Tall enough that two equal
/// down-splits stay at `MIN_PANE_ROWS` (12) and a third overflow is
/// forced — matching `mv_engine::runner::placement`.
const TAB_WIDTH: f64 = 160.0;
const TAB_HEIGHT: f64 = 48.0;

#[derive(Clone, Copy)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Rect {
    fn tab() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: TAB_WIDTH,
            height: TAB_HEIGHT,
        }
    }

    fn to_json(self) -> Value {
        json!({
            "x": self.x,
            "y": self.y,
            "width": self.width,
            "height": self.height,
        })
    }
}

/// Per-tab binary split tree. `right` is side-by-side, `down` is stacked.
/// `ratio` is the first child's share of the containing split.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "kind")]
enum LayoutNode {
    #[serde(rename = "leaf")]
    Leaf { pane_id: String },
    #[serde(rename = "split")]
    Split {
        direction: String,
        ratio: f64,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
}

impl LayoutNode {
    fn contains(&self, pane_id: &str) -> bool {
        match self {
            Self::Leaf { pane_id: id } => id == pane_id,
            Self::Split { first, second, .. } => {
                first.contains(pane_id) || second.contains(pane_id)
            }
        }
    }

    fn replace_leaf(&mut self, pane_id: &str, new_node: LayoutNode) -> bool {
        match self {
            Self::Leaf { pane_id: id } if id == pane_id => {
                *self = new_node;
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                if first.contains(pane_id) {
                    first.replace_leaf(pane_id, new_node)
                } else {
                    second.replace_leaf(pane_id, new_node)
                }
            }
        }
    }

    fn take_leaf(self, pane_id: &str) -> Option<LayoutNode> {
        match self {
            Self::Leaf { pane_id: id } if id == pane_id => None,
            Self::Leaf { .. } => Some(self),
            Self::Split {
                direction,
                ratio,
                first,
                second,
            } => match (first.take_leaf(pane_id), second.take_leaf(pane_id)) {
                (None, Some(right)) => Some(right),
                (Some(left), None) => Some(left),
                (Some(left), Some(right)) => Some(Self::Split {
                    direction,
                    ratio,
                    first: Box::new(left),
                    second: Box::new(right),
                }),
                (None, None) => None,
            },
        }
    }

    fn collect_rects(&self, bounds: Rect, out: &mut Vec<Value>) {
        match self {
            Self::Leaf { pane_id } => out.push(json!({
                "pane_id": pane_id,
                "rect": bounds.to_json(),
            })),
            Self::Split {
                direction,
                ratio,
                first,
                second,
            } => {
                if direction == "right" {
                    let width = bounds.width * ratio;
                    first.collect_rects(Rect { width, ..bounds }, out);
                    second.collect_rects(
                        Rect {
                            x: bounds.x + width,
                            width: bounds.width - width,
                            ..bounds
                        },
                        out,
                    );
                } else {
                    let height = bounds.height * ratio;
                    first.collect_rects(Rect { height, ..bounds }, out);
                    second.collect_rects(
                        Rect {
                            y: bounds.y + height,
                            height: bounds.height - height,
                            ..bounds
                        },
                        out,
                    );
                }
            }
        }
    }

    /// Move the innermost matching divider for `pane_id`. `amount` is a
    /// signed fraction of that split, matching `argv::pane_resize`.
    fn resize(&mut self, pane_id: &str, direction: &str, amount: f64) -> bool {
        let want_horiz = matches!(direction, "left" | "right");
        self.resize_inner(pane_id, direction, amount, want_horiz)
    }

    fn resize_inner(
        &mut self,
        pane_id: &str,
        direction: &str,
        amount: f64,
        want_horiz: bool,
    ) -> bool {
        let Self::Split {
            direction: split_dir,
            ratio,
            first,
            second,
        } = self
        else {
            return false;
        };
        let in_first = first.contains(pane_id);
        if !in_first && !second.contains(pane_id) {
            return false;
        }
        let child = if in_first {
            first.as_mut()
        } else {
            second.as_mut()
        };
        if child.resize_inner(pane_id, direction, amount, want_horiz) {
            return true;
        }
        if (*split_dir == "right") != want_horiz {
            return false;
        }
        let sign = if in_first { 1.0 } else { -1.0 };
        let grow = match direction {
            "down" | "right" => 1.0,
            "up" | "left" => -1.0,
            _ => return false,
        };
        let new_ratio = (*ratio + sign * grow * amount).clamp(0.05, 0.95);
        if (new_ratio - *ratio).abs() < 1e-12 {
            return false;
        }
        *ratio = new_ratio;
        true
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    workspaces: Vec<Value>,
    panes: Vec<Value>,
    agents: Vec<Value>,
    tabs: Vec<Value>,
    next_pane: u64,
    next_workspace: u64,
    sequence: u64,
    text: BTreeMap<String, String>,
    /// One-shot pane banners for the next `agent start` / `agent rename`.
    /// Missing from older state files; empty means the default Ready prompt.
    #[serde(default)]
    pending_text: Vec<String>,
    /// Prompts pasted without their first Enter, keyed by pane id.
    #[serde(default)]
    pending_prompts: BTreeMap<String, String>,
    /// Per-tab split trees for `pane layout` / `pane resize`. Missing from
    /// older state files; synthesized from each tab's pane list on first use.
    #[serde(default)]
    layout_trees: BTreeMap<String, LayoutNode>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            workspaces: Shape::Workspace.records(),
            panes: Shape::Pane.records(),
            agents: Shape::Agent.records(),
            tabs: Shape::Tab.records(),
            next_pane: 100,
            next_workspace: 100,
            sequence: 5000,
            text: BTreeMap::new(),
            pending_text: Vec::new(),
            pending_prompts: BTreeMap::new(),
            layout_trees: BTreeMap::new(),
        }
    }
}

impl State {
    fn records(&self, shape: Shape) -> &[Value] {
        match shape {
            Shape::Workspace => &self.workspaces,
            Shape::Pane => &self.panes,
            Shape::Agent => &self.agents,
            Shape::Tab => &self.tabs,
        }
    }

    fn validate(&self) -> FakeResult<()> {
        for shape in [Shape::Workspace, Shape::Pane, Shape::Agent, Shape::Tab] {
            for record in self.records(shape) {
                shape.validate(record).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    fn pane_index(&self, id: &str) -> FakeResult<usize> {
        self.panes
            .iter()
            .position(|p| p["pane_id"] == id)
            .ok_or_else(|| format!("pane not found: {id}"))
    }

    fn agent_index(&self, name: &str) -> FakeResult<usize> {
        self.agents
            .iter()
            .position(|a| a["name"] == name || a["pane_id"] == name)
            .ok_or_else(|| format!("agent not found: {name}"))
    }

    fn workspace_index(&self, id: &str) -> FakeResult<usize> {
        self.workspaces
            .iter()
            .position(|w| w["workspace_id"] == id)
            .ok_or_else(|| format!("workspace not found: {id}"))
    }

    fn recount(&mut self) {
        for tab in &mut self.tabs {
            tab["pane_count"] = json!(self
                .panes
                .iter()
                .filter(|p| p["tab_id"] == tab["tab_id"])
                .count());
        }
        for workspace in &mut self.workspaces {
            workspace["pane_count"] = json!(self
                .panes
                .iter()
                .filter(|p| p["workspace_id"] == workspace["workspace_id"])
                .count());
            workspace["tab_count"] = json!(self
                .tabs
                .iter()
                .filter(|t| t["workspace_id"] == workspace["workspace_id"])
                .count());
        }
        self.layout_trees
            .retain(|tab_id, _| self.tabs.iter().any(|t| t["tab_id"] == *tab_id));
    }

    fn ensure_layout_trees(&mut self) {
        for tab in &self.tabs {
            let Some(tab_id) = tab["tab_id"].as_str() else {
                continue;
            };
            if self.layout_trees.contains_key(tab_id) {
                continue;
            }
            let panes: Vec<String> = self
                .panes
                .iter()
                .filter_map(|p| {
                    (p["tab_id"] == tab_id)
                        .then(|| p["pane_id"].as_str().map(str::to_owned))
                        .flatten()
                })
                .collect();
            let Some(first) = panes.first() else {
                continue;
            };
            let mut node = LayoutNode::Leaf {
                pane_id: first.clone(),
            };
            for pane_id in panes.iter().skip(1) {
                node = LayoutNode::Split {
                    direction: "down".into(),
                    ratio: 0.5,
                    first: Box::new(node),
                    second: Box::new(LayoutNode::Leaf {
                        pane_id: pane_id.clone(),
                    }),
                };
            }
            self.layout_trees.insert(tab_id.to_owned(), node);
        }
    }

    fn layout_panes_for_tab(&self, tab_id: &str) -> Vec<Value> {
        let mut panes = Vec::new();
        if let Some(tree) = self.layout_trees.get(tab_id) {
            tree.collect_rects(Rect::tab(), &mut panes);
        }
        panes
    }

    fn layout_payload(&self, tab_id: &str) -> Value {
        json!({"panes": self.layout_panes_for_tab(tab_id)})
    }

    /// Next `agent start`/`agent rename` ready-screen: a queued banner if
    /// one is waiting, otherwise the default prompt that `wait_ready` can
    /// treat as readable.
    fn take_ready_text(&mut self, kind: &str) -> String {
        if self.pending_text.is_empty() {
            composer_screen("Ready >", kind)
        } else {
            self.pending_text.remove(0)
        }
    }

    fn queue_text(&mut self, args: &[String]) -> FakeResult<Reply> {
        let opts = options(args, &["--file"], &[])?;
        let path = required(&opts, "--file")?;
        let text = fs::read_to_string(path).map_err(|e| format!("read --file {path}: {e}"))?;
        self.pending_text.push(text);
        Ok(Reply::Text(String::new()))
    }

    fn execute(&mut self, args: &[String]) -> FakeResult<Reply> {
        if args == ["--version"] {
            return Ok(Reply::Text("herdr 0.9.3\n".into()));
        }
        // `plugin` is not one of the four shapes below. `config-dir` is
        // state-free; `pane open` mutates like `pane split`. See
        // fixtures/herdr/README.md.
        if arg(args, 0).ok() == Some("plugin") {
            return match (arg(args, 1).ok(), arg(args, 2).ok()) {
                (Some("config-dir"), Some(id)) => {
                    Ok(Reply::Text(format!("/fake-herdr-plugin-config/{id}\n")))
                }
                (Some("pane"), Some("open")) => self.plugin_pane_open(&args[3..]),
                (Some("pane"), Some("focus")) => self.pane_focus(&args[3..]),
                (Some(action), _) => Err(format!("unsupported command: plugin {action}")),
                _ => Err("missing plugin subcommand".into()),
            };
        }
        let group = arg(args, 0)?;
        let action = arg(args, 1)?;
        let tail = &args[2..];
        if group == "script" {
            return match action {
                "queue-text" => self.queue_text(tail),
                _ => Err(format!("unsupported command: script {action}")),
            };
        }
        let shape = match group {
            "workspace" => Shape::Workspace,
            "pane" => Shape::Pane,
            "agent" => Shape::Agent,
            "tab" => Shape::Tab,
            _ => return Err(format!("unsupported group: {group}")),
        };
        if action == "list" {
            let options = options(tail, &["--workspace"], &[])?;
            if group != "pane" && group != "tab" && !options.is_empty() {
                return Err(format!("{group} list does not accept --workspace"));
            }
            let records = self
                .records(shape)
                .iter()
                .filter(|r| {
                    options
                        .get("--workspace")
                        .is_none_or(|id| r["workspace_id"] == *id)
                })
                .cloned()
                .collect();
            return Ok(Reply::Json(
                shape.envelope(records).map_err(|e| e.to_string())?,
            ));
        }
        match (group, action) {
            ("workspace", "create") => self.create_workspace(tail),
            ("workspace", "rename") => {
                let positionals = positionals_skipping_end_of_options(tail, 2)?;
                let index = self.workspace_index(positionals[0])?;
                self.workspaces[index]["label"] = json!(positionals[1]);
                Ok(Reply::Text(String::new()))
            }
            ("workspace", "close") => {
                exact_len(tail, 1)?;
                let id = arg(tail, 0)?;
                let index = self.workspace_index(id)?;
                self.workspaces.remove(index);
                for pane in self.panes.iter().filter(|p| p["workspace_id"] == id) {
                    if let Some(pane_id) = pane["pane_id"].as_str() {
                        self.text.remove(pane_id);
                    }
                }
                self.agents.retain(|a| a["workspace_id"] != id);
                self.panes.retain(|p| p["workspace_id"] != id);
                self.tabs.retain(|t| t["workspace_id"] != id);
                Ok(Reply::Text(String::new()))
            }
            ("pane", "split") => self.split(tail),
            ("pane", "layout") => self.pane_layout(tail),
            ("pane", "resize") => self.pane_resize(tail),
            ("tab", "create") => self.tab_create(tail),
            ("agent", "wait") => self.agent_wait(tail),
            ("pane", "get") => {
                exact_len(tail, 1)?;
                let pane = &self.panes[self.pane_index(arg(tail, 0)?)?];
                Ok(Reply::Json(envelope("pane", "get", json!({"pane": pane}))))
            }
            ("pane", "rename") => {
                let positionals = positionals_skipping_end_of_options(tail, 2)?;
                let index = self.pane_index(positionals[0])?;
                self.panes[index]["label"] = json!(positionals[1]);
                Ok(Reply::Text(String::new()))
            }
            ("pane", "focus") => Err(
                "pane focus requires --direction left|right|up|down [--pane ID|--current]".into(),
            ),
            ("pane", "close") => {
                exact_len(tail, 1)?;
                let id = arg(tail, 0)?;
                let index = self.pane_index(id)?;
                let tab_id = self.panes[index]["tab_id"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                self.panes.remove(index);
                self.agents.retain(|a| a["pane_id"] != id);
                self.text.remove(id);
                if let Some(tree) = self.layout_trees.remove(&tab_id) {
                    if let Some(remaining) = tree.take_leaf(id) {
                        self.layout_trees.insert(tab_id, remaining);
                    }
                }
                self.recount();
                Ok(Reply::Text(String::new()))
            }
            ("pane", "run") => {
                // Intentionally never execute the script or launch a vendor CLI.
                exact_len(tail, 2)?;
                let index = self.pane_index(arg(tail, 0)?)?;
                self.classify_command_route(index, arg(tail, 1)?)?;
                Ok(Reply::Text(String::new()))
            }
            ("agent", "start") => self.start(tail),
            ("agent", "focus") => self.agent_focus(tail),
            ("agent", "rename") => self.rename_agent(tail),
            ("agent", "get") => {
                exact_len(tail, 1)?;
                let agent = &self.agents[self.agent_index(arg(tail, 0)?)?];
                Ok(Reply::Json(envelope(
                    "agent",
                    "get",
                    json!({"agent": agent}),
                )))
            }
            ("agent", "prompt") => self.prompt(tail),
            ("agent", "send-keys") => self.send_keys(tail),
            ("agent" | "pane", "read") => {
                let target = arg(tail, 0)?;
                // `--ansi` changes nothing here: no fake screen has styling.
                let opts = options(&tail[1..], &["--source", "--lines"], &["--ansi"])?;
                let pane = if group == "agent" {
                    self.agents[self.agent_index(target)?]["pane_id"]
                        .as_str()
                        .ok_or("agent has no pane_id")?
                } else {
                    self.pane_index(target)?;
                    target
                };
                let mut text = self.text.get(pane).cloned().unwrap_or_default();
                if let Some(lines) = opts.get("--lines") {
                    let count: usize = lines.parse().map_err(|_| "--lines must be an integer")?;
                    let all: Vec<_> = text.split_inclusive('\n').collect();
                    text = all[all.len().saturating_sub(count)..].concat();
                }
                Ok(Reply::Text(text))
            }
            _ => Err(format!("unsupported command: {group} {action}")),
        }
    }

    /// Create a workspace with one tab and one root pane, rooted at `--cwd`.
    /// The multi-project primitive `fleet_start::create_workspace` opens
    /// with no current pane required, unlike `pane split --current`.
    fn create_workspace(&mut self, args: &[String]) -> FakeResult<Reply> {
        let opts = options(
            args,
            &["--label", "--cwd", "--env"],
            &["--focus", "--no-focus"],
        )?;
        let label = required(&opts, "--label")?;
        let cwd = required(&opts, "--cwd")?;
        let focus = opts.contains_key("--focus");
        let mut workspace_id;
        loop {
            workspace_id = format!("w{}", self.next_workspace);
            self.next_workspace += 1;
            if !self
                .workspaces
                .iter()
                .any(|w| w["workspace_id"] == workspace_id)
            {
                break;
            }
        }
        let tab_id = format!("{workspace_id}:t1");
        let pane_id = format!("{workspace_id}:p1");
        if focus {
            for pane in &mut self.panes {
                pane["focused"] = json!(false);
            }
            for tab in &mut self.tabs {
                tab["focused"] = json!(false);
            }
            for workspace in &mut self.workspaces {
                workspace["focused"] = json!(false);
            }
        }
        let pane = Shape::Pane
            .record(object(json!({
                "pane_id": pane_id, "workspace_id": workspace_id, "tab_id": tab_id,
                "cwd": cwd, "focused": focus,
                "agent_status": "unknown", "revision": 0, "terminal_id": format!("fake-{pane_id}")
            })))
            .map_err(|e| e.to_string())?;
        let tab = Shape::Tab
            .record(object(json!({
                "tab_id": tab_id, "workspace_id": workspace_id, "label": "1",
                "number": 1, "agent_status": "unknown", "focused": focus
            })))
            .map_err(|e| e.to_string())?;
        let workspace = Shape::Workspace
            .record(object(json!({
                "workspace_id": workspace_id, "label": label, "active_tab_id": tab_id,
                "number": self.workspaces.len() as u64 + 1, "agent_status": "unknown",
                "focused": focus
            })))
            .map_err(|e| e.to_string())?;
        self.panes.push(pane.clone());
        self.tabs.push(tab);
        self.workspaces.push(workspace.clone());
        self.layout_trees.insert(
            tab_id.clone(),
            LayoutNode::Leaf {
                pane_id: pane_id.clone(),
            },
        );
        self.recount();
        Ok(Reply::Json(envelope(
            "workspace",
            "create",
            json!({"workspace": workspace, "root_pane": pane}),
        )))
    }

    fn split(&mut self, args: &[String]) -> FakeResult<Reply> {
        let opts = options(
            args,
            &["--pane", "--direction", "--cwd", "--env"],
            &["--current", "--focus", "--no-focus"],
        )?;
        if opts.contains_key("--pane") && opts.contains_key("--current") {
            return Err("--pane and --current are mutually exclusive".into());
        }
        let direction = required(&opts, "--direction")?;
        if direction != "right" && direction != "down" {
            return Err("--direction must be right or down".into());
        }
        let cwd = required(&opts, "--cwd")?;
        let parent = if let Some(id) = opts.get("--pane") {
            &self.panes[self.pane_index(id)?]
        } else {
            self.panes
                .iter()
                .find(|p| p["focused"] == true)
                .or(self.panes.first())
                .ok_or("no current pane")?
        };
        let workspace = parent["workspace_id"]
            .as_str()
            .ok_or("parent has no workspace_id")?;
        let parent_id = parent["pane_id"]
            .as_str()
            .ok_or("parent has no pane_id")?
            .to_owned();
        let tab_id = parent["tab_id"]
            .as_str()
            .ok_or("parent has no tab_id")?
            .to_owned();
        let mut id;
        loop {
            id = format!("{workspace}:p{}", self.next_pane);
            self.next_pane += 1;
            if !self.panes.iter().any(|p| p["pane_id"] == id) {
                break;
            }
        }
        let pane = Shape::Pane
            .record(object(json!({
                "pane_id": id, "workspace_id": workspace, "tab_id": tab_id,
                "cwd": cwd, "focused": opts.contains_key("--focus"),
                "agent_status": "unknown", "revision": 0, "terminal_id": format!("fake-{id}")
            })))
            .map_err(|e| e.to_string())?;
        if opts.contains_key("--focus") {
            for existing in &mut self.panes {
                existing["focused"] = json!(false);
            }
        }
        self.ensure_layout_trees();
        let split_node = LayoutNode::Split {
            direction: direction.to_owned(),
            ratio: 0.5,
            first: Box::new(LayoutNode::Leaf {
                pane_id: parent_id.clone(),
            }),
            second: Box::new(LayoutNode::Leaf {
                pane_id: id.clone(),
            }),
        };
        if let Some(tree) = self.layout_trees.get_mut(&tab_id) {
            if !tree.replace_leaf(&parent_id, split_node.clone()) {
                *tree = LayoutNode::Split {
                    direction: direction.to_owned(),
                    ratio: 0.5,
                    first: Box::new(tree.clone()),
                    second: Box::new(LayoutNode::Leaf {
                        pane_id: id.clone(),
                    }),
                };
            }
        } else {
            self.layout_trees.insert(tab_id, split_node);
        }
        self.panes.push(pane.clone());
        self.recount();
        Ok(Reply::Json(envelope(
            "pane",
            "split",
            json!({"pane": pane}),
        )))
    }

    fn start(&mut self, args: &[String]) -> FakeResult<Reply> {
        let (name, flag_args) = split_start_args(args)?;
        let name = name.as_str();
        let opts = options(&flag_args, &["--kind", "--pane", "--timeout"], &[])?;
        let pane_id = required(&opts, "--pane")?;
        let kind = required(&opts, "--kind")?;
        let index = self.pane_index(pane_id)?;
        if self
            .agents
            .iter()
            .any(|a| a["name"] == name || a["pane_id"] == pane_id)
        {
            return Err(format!("agent name or pane already occupied: {name}"));
        }
        self.sequence += 1;
        let ready = self.take_ready_text(kind);
        let pane = &mut self.panes[index];
        pane["agent"] = json!(kind);
        pane["agent_status"] = json!("idle");
        // A real agent's pane always has *something* on screen once it is
        // up; without this, `pane read`/`agent read` of "visible" stays
        // the empty string `start` never otherwise sets, which a real
        // caller's readiness wait (`mv_engine::runner::wait_ready`'s
        // `visible` check) reads as "pane is unreadable" forever — a real
        // dispatch against this fake could never leave `agent start` no
        // matter how long it polled. `prompt` already overwrites this
        // once a turn actually lands. A queued `script queue-text` banner
        // replaces the default Ready prompt for exactly one start/rename.
        self.text.insert(pane_id.to_string(), ready);
        let agent = Shape::Agent
            .record(object(json!({
                "name": name, "agent": kind, "agent_status": "idle", "pane_id": pane_id,
                "workspace_id": pane["workspace_id"], "tab_id": pane["tab_id"],
                "cwd": pane["cwd"], "foreground_cwd": pane["foreground_cwd"],
                "focused": pane["focused"], "terminal_id": pane["terminal_id"],
                "state_change_seq": self.sequence
            })))
            .map_err(|e| e.to_string())?;
        self.agents.push(agent.clone());
        Ok(Reply::Json(envelope(
            "agent",
            "start",
            json!({"agent": agent}),
        )))
    }

    /// Real Herdr auto-classifies a pane once a seat's own command has run
    /// in it — with a kind and status, but no name until `agent rename`
    /// supplies one (card `20261102-b-c72988`). `rename_agent`'s existing
    /// fallback already covers a rename against a pane this fake never
    /// classified; what was missing is the half before it, the `agent
    /// list` poll `mv_engine::runner::wait_detected` makes between `pane
    /// run` and that rename, which previously never saw this pane and
    /// timed out before the rename the fallback would have answered was
    /// ever attempted.
    ///
    /// The two scripts `pane run` is ever asked to execute without a seat
    /// command are a bare `cd <dir>` and `cd <dir> && unset ...` (clearing
    /// inherited auth before `agent start`, `mv_engine::runner::dispatch`'s
    /// non-command route); the command route splices a seat's own wrapper
    /// in after that same `&& ` instead (`quote_command_words` + native
    /// args), landing here with `agent_status: "unknown"` since
    /// `wait_detected` (the only gate this route waits on, card
    /// `20261102-b-c72988`) only needs the pane to appear at all.
    /// `mv_engine::fleet_start::launch_and_seed` (card `20261103-b-7febbe`)
    /// runs a third shape neither of those: a bare launch command with no
    /// `cd` prefix at all and no `&& `, because the Nexus/orchestrator
    /// seat's pane is already rooted in the project directory at split
    /// time. Every other `pane run` script in this workspace either chains
    /// onto a leading `cd <dir>` or *is* that bare `cd <dir>`, so "does not
    /// start with `cd `" distinguishes this third shape from the
    /// non-command route's bare cd without needing to know the wrapper's
    /// name. Unlike the command route, `launch_and_seed` waits on
    /// `wait_pane_ready`'s `is_ready_for_input` before it will rename —
    /// there is no later tick that would ever move an `"unknown"` status
    /// forward in this fake, so this third shape has to land already
    /// ready, the same immediate-ready contract `agent_start` gives a
    /// freshly launched agent.
    fn classify_command_route(&mut self, pane_index: usize, script: &str) -> FakeResult<()> {
        // Now that `tab create` succeeds, `start` runs `pane run` in the
        // `board`/`dashboard` tab with `multiverse --config ... board ...`.
        // That is a board CLI command, never an agent process, so it must
        // not synthesize a nameless pre-rename agent entry in `self.agents`.
        if script.contains(" board ")
            && (script.contains("--read-only") || script.contains("--watch"))
        {
            return Ok(());
        }
        let agent_status = match script.split_once("&& ") {
            Some((_, rest)) if !rest.starts_with("unset ") => "unknown",
            Some(_) => return Ok(()), // `cd <dir> && unset ...`: not a wrapper
            None if !script.starts_with("cd ") => "idle",
            None => return Ok(()), // bare `cd <dir>`: not a wrapper
        };
        let pane = self.panes[pane_index].clone();
        let pane_id = pane["pane_id"]
            .as_str()
            .ok_or("pane has no pane_id")?
            .to_owned();
        if self.agents.iter().any(|a| a["pane_id"] == pane_id) {
            return Ok(());
        }
        self.sequence += 1;
        let kind = env::var("MV_FAKE_HERDR_COMMAND_KIND").unwrap_or_else(|_| {
            let sourced = sourced_script(script).unwrap_or_default();
            if script
                .split_whitespace()
                .chain(sourced.split_whitespace())
                .any(|word| matches!(word.trim_matches(['\'', '"']), "codex" | "--no-daemon"))
            {
                "codex".into()
            } else {
                "claude".into()
            }
        });
        let agent = pre_rename_agent(object(json!({
            "pane_id": pane_id, "agent": kind, "agent_status": agent_status,
            "workspace_id": pane["workspace_id"], "tab_id": pane["tab_id"],
            "cwd": pane["cwd"], "foreground_cwd": pane["foreground_cwd"],
            "focused": pane["focused"], "terminal_id": pane["terminal_id"],
            "state_change_seq": self.sequence
        })))
        .map_err(|e| e.to_string())?;
        self.panes[pane_index]["agent"] = agent["agent"].clone();
        self.agents.push(agent);
        Ok(())
    }

    fn rename_agent(&mut self, args: &[String]) -> FakeResult<Reply> {
        let positionals = positionals_skipping_end_of_options(args, 2)?;
        let target = positionals[0];
        let name = positionals[1];
        if self.agents.iter().any(|a| a["name"] == name) {
            return Err(format!("agent already exists: {name}"));
        }
        if let Ok(index) = self.agent_index(target) {
            // The only pre-existing, still-unnamed entry a rename target can
            // match is `classify_command_route`'s own pre-rename stub
            // (nothing else in this fake ever adds an agent without a
            // name); bring it up to the same ready baseline `start` gives a
            // freshly-launched agent, rather than leaving it parked at
            // `unknown` forever once it has a name.
            self.agents[index]["name"] = json!(name);
            self.agents[index]["agent_status"] = json!("idle");
            let pane_id = self.agents[index]["pane_id"]
                .as_str()
                .ok_or("agent has no pane_id")?
                .to_owned();
            if let Ok(pane_index) = self.pane_index(&pane_id) {
                self.panes[pane_index]["agent_status"] = json!("idle");
            }
            let kind = self.agents[index]["agent"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let ready = self.take_ready_text(&kind);
            self.text.insert(pane_id, ready);
            return Ok(Reply::Text(String::new()));
        }
        // Command-routed accounts run a wrapper in a pane, then rename it.
        // Flags before `--`, name after: safe regardless of whether `name`
        // itself looks like `--pane`/`--kind`, matching `split_start_args`.
        let pane_index = self.pane_index(target)?;
        let kind = self.panes[pane_index]["agent"]
            .as_str()
            .unwrap_or("claude")
            .to_owned();
        self.start(&[
            "--pane".into(),
            target.into(),
            "--kind".into(),
            kind,
            "--".into(),
            name.into(),
        ])?;
        Ok(Reply::Text(String::new()))
    }

    fn prompt(&mut self, args: &[String]) -> FakeResult<Reply> {
        let (positionals, flag_args) = split_prompt_args(args)?;
        let index = self.agent_index(&positionals[0])?;
        let prompt = positionals[1].as_str();
        options(&flag_args, &["--timeout"], &["--wait"])?;
        if prompt.is_empty() {
            return Ok(Reply::Json(json!({"error": {
                "code": "empty_agent_prompt", "message": "agent prompt must not be empty"
            }})));
        }
        self.complete_prompt(index, prompt, "prompt")
    }

    fn send_keys(&mut self, args: &[String]) -> FakeResult<Reply> {
        let args = args.strip_prefix(&["--".into()]).unwrap_or(args);
        let index = self.agent_index(arg(args, 0)?)?;
        if args.len() < 2 || args[1..].iter().any(|key| key != "Enter") {
            return Err("fake send-keys requires Enter keys".into());
        }
        let pane = self.agents[index]["pane_id"]
            .as_str()
            .ok_or("agent has no pane_id")?;
        if let Some(prompt) = self.pending_prompts.remove(pane) {
            self.complete_prompt(index, &prompt, "send-keys")
        } else {
            Ok(Reply::Text(String::new()))
        }
    }

    fn complete_prompt(&mut self, index: usize, prompt: &str, action: &str) -> FakeResult<Reply> {
        // Match FakeHerdr's completion shortcut: only an existing brief named
        // in the prompt authorizes creation of its sibling result and status.
        if let Some(brief) = brief_path(prompt) {
            let parent = brief.parent().ok_or("brief has no parent")?;
            fs::write(
                parent.join("result.md"),
                "# Fake Herdr result\n\nTask completed.\n",
            )
            .map_err(|e| e.to_string())?;
            fs::write(parent.join("status"), "done\n").map_err(|e| e.to_string())?;
        }
        self.sequence += 1;
        let agent = &mut self.agents[index];
        agent["agent_status"] = json!("done");
        agent["state_change_seq"] = json!(self.sequence);
        agent["completion_seq"] = json!(self.sequence);
        let pane_id = agent["pane_id"]
            .as_str()
            .ok_or("agent has no pane_id")?
            .to_owned();
        let text = composer_screen("Task completed.", agent["agent"].as_str().unwrap_or(""));
        self.text.insert(pane_id.clone(), text);
        let pane_index = self.pane_index(&pane_id)?;
        self.panes[pane_index]["agent_status"] = json!("done");
        Ok(Reply::Json(envelope(
            "agent",
            action,
            json!({"agent": self.agents[index]}),
        )))
    }

    fn pane_layout(&mut self, args: &[String]) -> FakeResult<Reply> {
        let opts = options(args, &["--pane"], &[])?;
        let pane_id = required(&opts, "--pane")?;
        let pane = &self.panes[self.pane_index(pane_id)?];
        let tab_id = pane["tab_id"]
            .as_str()
            .ok_or("pane has no tab_id")?
            .to_owned();
        self.ensure_layout_trees();
        Ok(Reply::Json(envelope(
            "pane",
            "layout",
            json!({"layout": self.layout_payload(&tab_id)}),
        )))
    }

    fn pane_resize(&mut self, args: &[String]) -> FakeResult<Reply> {
        let opts = options(args, &["--pane", "--direction", "--amount"], &[])?;
        let pane_id = required(&opts, "--pane")?.to_owned();
        let direction = required(&opts, "--direction")?.to_owned();
        if !matches!(direction.as_str(), "left" | "right" | "up" | "down") {
            return Err("--direction must be left, right, up, or down".into());
        }
        let amount: f64 = required(&opts, "--amount")?
            .parse()
            .map_err(|_| "--amount must be a number")?;
        if !amount.is_finite() {
            return Err("--amount must be finite".into());
        }
        let tab_id = self.panes[self.pane_index(&pane_id)?]["tab_id"]
            .as_str()
            .ok_or("pane has no tab_id")?
            .to_owned();
        self.ensure_layout_trees();
        let changed = self
            .layout_trees
            .get_mut(&tab_id)
            .is_some_and(|tree| tree.resize(&pane_id, &direction, amount));
        Ok(Reply::Json(envelope(
            "pane",
            "resize",
            json!({"resize": {"changed": changed, "layout": self.layout_payload(&tab_id)}}),
        )))
    }

    fn tab_create(&mut self, args: &[String]) -> FakeResult<Reply> {
        let opts = options(
            args,
            &["--workspace", "--cwd", "--label", "--env"],
            &["--focus", "--no-focus"],
        )?;
        let workspace_id = required(&opts, "--workspace")?.to_owned();
        let cwd = required(&opts, "--cwd")?.to_owned();
        let label = required(&opts, "--label")?.to_owned();
        self.workspace_index(&workspace_id)?;
        let focus = opts.contains_key("--focus");
        let mut number = 1u64;
        let tab_id = loop {
            let candidate = format!("{workspace_id}:t{number}");
            if !self.tabs.iter().any(|t| t["tab_id"] == candidate) {
                break candidate;
            }
            number += 1;
        };
        let mut pane_id;
        loop {
            pane_id = format!("{workspace_id}:p{}", self.next_pane);
            self.next_pane += 1;
            if !self.panes.iter().any(|p| p["pane_id"] == pane_id) {
                break;
            }
        }
        if focus {
            for pane in &mut self.panes {
                pane["focused"] = json!(false);
            }
            for tab in &mut self.tabs {
                tab["focused"] = json!(false);
            }
        }
        let pane = Shape::Pane
            .record(object(json!({
                "pane_id": pane_id, "workspace_id": workspace_id, "tab_id": tab_id,
                "cwd": cwd, "focused": focus,
                "agent_status": "unknown", "revision": 0, "terminal_id": format!("fake-{pane_id}")
            })))
            .map_err(|e| e.to_string())?;
        let tab = Shape::Tab
            .record(object(json!({
                "tab_id": tab_id, "workspace_id": workspace_id, "label": label,
                "number": number, "agent_status": "unknown", "focused": focus
            })))
            .map_err(|e| e.to_string())?;
        self.panes.push(pane.clone());
        self.tabs.push(tab.clone());
        self.layout_trees.insert(
            tab_id,
            LayoutNode::Leaf {
                pane_id: pane_id.clone(),
            },
        );
        self.recount();
        Ok(Reply::Json(envelope(
            "tab",
            "create",
            json!({"tab": tab, "root_pane": pane}),
        )))
    }

    /// Focus the pane hosting a live agent. `target` is a unique live
    /// agent name or the pane id currently hosting that agent, matching
    /// real Herdr's `agent focus`. Never types, never dismisses a picker.
    fn agent_focus(&mut self, args: &[String]) -> FakeResult<Reply> {
        let positionals = positionals_skipping_end_of_options(args, 1)?;
        let target = positionals[0];
        let index = self.agent_index(target)?;
        let pane_id = self.agents[index]["pane_id"]
            .as_str()
            .ok_or("agent has no pane_id")?
            .to_owned();
        self.pane_focus(&[pane_id])
    }

    /// Focus one pane. Never types, never dismisses a picker, never prompts.
    fn pane_focus(&mut self, args: &[String]) -> FakeResult<Reply> {
        let positionals = positionals_skipping_end_of_options(args, 1)?;
        let id = positionals[0];
        let index = self.pane_index(id)?;
        for pane in &mut self.panes {
            pane["focused"] = json!(false);
        }
        self.panes[index]["focused"] = json!(true);
        for agent in &mut self.agents {
            let same = agent["pane_id"].as_str() == Some(id);
            agent["focused"] = json!(same);
        }
        Ok(Reply::Text(String::new()))
    }

    fn plugin_pane_open(&mut self, args: &[String]) -> FakeResult<Reply> {
        let opts = options(
            args,
            &["--plugin", "--entrypoint", "--workspace"],
            &["--focus", "--no-focus"],
        )?;
        let plugin = required(&opts, "--plugin")?.to_owned();
        let entrypoint = required(&opts, "--entrypoint")?.to_owned();
        let workspace_id = if let Some(id) = opts.get("--workspace") {
            self.workspace_index(id)?;
            id.clone()
        } else {
            self.workspaces
                .iter()
                .find(|w| w["focused"] == true)
                .or(self.workspaces.first())
                .and_then(|w| w["workspace_id"].as_str())
                .ok_or("no workspace")?
                .to_owned()
        };
        let parent = self
            .panes
            .iter()
            .find(|p| p["workspace_id"] == workspace_id && p["focused"] == true)
            .or_else(|| {
                self.panes
                    .iter()
                    .find(|p| p["workspace_id"] == workspace_id)
            })
            .ok_or("no pane in workspace")?;
        let parent_id = parent["pane_id"]
            .as_str()
            .ok_or("pane has no pane_id")?
            .to_owned();
        let cwd = parent["cwd"].as_str().unwrap_or("/").to_owned();
        let focus_flag = if opts.contains_key("--focus") {
            "--focus"
        } else {
            "--no-focus"
        };
        let reply = self.split(&[
            "--pane".into(),
            parent_id,
            "--direction".into(),
            "down".into(),
            "--cwd".into(),
            cwd,
            focus_flag.into(),
        ])?;
        let pane = match &reply {
            Reply::Json(value) => value["result"]["pane"].clone(),
            Reply::Text(text) => return Err(format!("split returned text: {text}")),
        };
        Ok(Reply::Json(envelope(
            "plugin",
            "pane_open",
            json!({"pane": pane, "plugin": plugin, "entrypoint": entrypoint}),
        )))
    }

    fn agent_wait(&self, args: &[String]) -> FakeResult<Reply> {
        let mut name = None;
        let mut until = Vec::new();
        let mut index = 0;
        let mut end_of_options = false;
        while index < args.len() {
            let key = args[index].as_str();
            if !end_of_options && key == "--" {
                end_of_options = true;
                index += 1;
                continue;
            }
            if !end_of_options && key == "--until" {
                index += 1;
                until.push(arg(args, index)?.to_owned());
                index += 1;
                continue;
            }
            if !end_of_options && key == "--timeout" {
                index += 1;
                arg(args, index)?;
                index += 1;
                continue;
            }
            if name.is_none() {
                name = Some(args[index].clone());
                index += 1;
                continue;
            }
            return Err(format!("unexpected argument: {key}"));
        }
        let name = name.ok_or_else(|| "missing agent name".to_string())?;
        let agent_index = self.agent_index(&name)?;
        let status = self.agents[agent_index]["agent_status"]
            .as_str()
            .unwrap_or("");
        if !until.is_empty() && !until.iter().any(|wanted| wanted == status) {
            return Err(format!("agent {name} is {status}, not {}", until.join("|")));
        }
        Ok(Reply::Json(envelope(
            "agent",
            "wait",
            json!({"agent": self.agents[agent_index]}),
        )))
    }
}

enum Reply {
    Json(Value),
    Text(String),
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().expect("literal object").clone()
}

// Build the `{"id": "cli:<group>:<action>", "result": {"type": "<group>_<action>", ...fields}}`
// shape every real Herdr reply uses, so each command handler only has to
// supply its own result fields rather than re-deriving `id`/`type` itself.
fn envelope(group: &str, action: &str, fields: Value) -> Value {
    let mut result = object(fields);
    result.insert("type".into(), json!(format!("{group}_{action}")));
    json!({"id": format!("cli:{group}:{action}"), "result": result})
}

fn arg(args: &[String], index: usize) -> FakeResult<&str> {
    args.get(index)
        .map(String::as_str)
        .ok_or_else(|| "missing argument".into())
}

fn exact_len(args: &[String], expected: usize) -> FakeResult<()> {
    if args.len() == expected {
        Ok(())
    } else {
        Err(format!("expected {expected} arguments"))
    }
}

fn required<'a>(opts: &'a BTreeMap<String, String>, key: &str) -> FakeResult<&'a str> {
    opts.get(key)
        .map(String::as_str)
        .ok_or_else(|| format!("missing {key}"))
}

fn positionals_skipping_end_of_options(args: &[String], expected: usize) -> FakeResult<Vec<&str>> {
    let out: Vec<&str> = args
        .iter()
        .filter(|part| part.as_str() != "--")
        .map(String::as_str)
        .collect();
    if out.len() == expected {
        Ok(out)
    } else {
        Err(format!("expected {expected} arguments"))
    }
}

/// Split `agent start` argv into the agent name and `--kind`/`--pane`/
/// `--timeout` flag tokens. The name may sit before the flags (the
/// ordinary shape) or, preceded by `--`, after them (card
/// `20261103-b-0511f0`'s protection for a dash-leading name, mirroring
/// `split_prompt_args`). Whatever follows the name once found is the
/// `-- NATIVE_ARGS` this fake never interprets.
fn split_start_args(args: &[String]) -> FakeResult<(String, Vec<String>)> {
    let mut name = None;
    let mut flag_args = Vec::new();
    let mut index = 0;
    let mut end_of_options = false;
    while index < args.len() {
        let key = args[index].as_str();
        if !end_of_options && key == "--" {
            end_of_options = true;
            index += 1;
            continue;
        }
        if !end_of_options && matches!(key, "--kind" | "--pane" | "--timeout") {
            flag_args.push(args[index].clone());
            index += 1;
            flag_args.push(arg(args, index)?.to_owned());
            index += 1;
            continue;
        }
        if name.is_none() {
            name = Some(args[index].clone());
            index += 1;
            continue;
        }
        break;
    }
    name.ok_or_else(|| "missing agent name".to_string())
        .map(|name| (name, flag_args))
}

/// Split `agent prompt` argv into `[name, text]` and flag tokens. Flags may
/// sit before or after the positionals; `--` ends option parsing so a
/// dash-leading brief is a positional rather than `--wait`/`--help`.
fn split_prompt_args(args: &[String]) -> FakeResult<([String; 2], Vec<String>)> {
    let mut positionals = Vec::new();
    let mut flag_args = Vec::new();
    let mut index = 0;
    let mut end_of_options = false;
    while index < args.len() {
        let key = args[index].as_str();
        if !end_of_options && key == "--" {
            end_of_options = true;
            index += 1;
            continue;
        }
        if !end_of_options
            && (key == "--wait" || key == "--timeout" || key.starts_with("--timeout="))
        {
            flag_args.push(args[index].clone());
            if key == "--timeout" {
                index += 1;
                flag_args.push(arg(args, index)?.to_owned());
            }
            index += 1;
            continue;
        }
        positionals.push(args[index].clone());
        index += 1;
    }
    if positionals.len() != 2 {
        return Err("expected 2 arguments".into());
    }
    Ok(([positionals[0].clone(), positionals[1].clone()], flag_args))
}

fn options(
    args: &[String],
    valued: &[&str],
    flags: &[&str],
) -> FakeResult<BTreeMap<String, String>> {
    let mut opts = BTreeMap::new();
    let mut index = 0;
    while index < args.len() {
        let key = args[index].as_str();
        if let Some((flag, inline)) = key.split_once('=') {
            if valued.contains(&flag) {
                if opts.insert(flag.into(), inline.to_owned()).is_some() && flag != "--env" {
                    return Err(format!("duplicate option: {flag}"));
                }
                index += 1;
                continue;
            }
            return Err(format!("unexpected argument: {key}"));
        }
        let value = if valued.contains(&key) {
            index += 1;
            arg(args, index)?.to_owned()
        } else if flags.contains(&key) {
            String::new()
        } else {
            return Err(format!("unexpected argument: {key}"));
        };
        if opts.insert(key.into(), value).is_some() && key != "--env" {
            return Err(format!("duplicate option: {key}"));
        }
        index += 1;
    }
    if opts.contains_key("--focus") && opts.contains_key("--no-focus") {
        return Err("--focus and --no-focus are mutually exclusive".into());
    }
    Ok(opts)
}

/// The contents of the file a `cd <dir> && . '<file>'` script sources —
/// dispatch's `launch.sh` route, whose typed line never names the vendor.
fn sourced_script(script: &str) -> Option<String> {
    let (_, sourced) = script.split_once("&& . ")?;
    let quoted = sourced.strip_prefix('\'')?.strip_suffix('\'')?;
    fs::read_to_string(quoted.replace("'\"'\"'", "'")).ok()
}

fn brief_path(prompt: &str) -> Option<PathBuf> {
    // Backticks are the dispatch prompt's normal delimiter, and permit spaces.
    prompt
        .split('`')
        .chain(prompt.split_whitespace())
        .find_map(|token| {
            let path = Path::new(token.trim_end_matches(['.', ',']).trim_matches(['"', '\'']));
            (path.file_name().is_some_and(|name| name == "brief.md") && path.is_file())
                .then(|| path.to_owned())
        })
}

fn run(args: &[String], state_path: Option<&Path>) -> FakeResult<Reply> {
    // `list`/`get`/`read`/`layout`/`wait` and `plugin config-dir` never
    // mutate state, so they may run without MV_FAKE_HERDR_STATE set at
    // all — only a write needs a disposable state file to persist into.
    // `plugin pane open` is a split and must persist.
    let readonly = args == ["--version"]
        || args.get(1).is_some_and(|action| {
            matches!(action.as_str(), "list" | "get" | "read" | "layout" | "wait")
        })
        || (args.first().is_some_and(|group| group == "plugin")
            && args.get(1).is_some_and(|action| action == "config-dir"));
    if !readonly && state_path.is_none() {
        return Err("set MV_FAKE_HERDR_STATE to a disposable file before mutating the fake".into());
    }
    let mut state = match state_path.map(fs::read).transpose() {
        Ok(Some(bytes)) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid fake state: {e}"))?
        }
        Ok(None) => State::default(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
        Err(e) => return Err(e.to_string()),
    };
    state.validate()?;
    let reply = state.execute(args)?;
    if !readonly {
        let path = state_path.expect("mutations require state path");
        let bytes = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
        mv_core::atomic::write_atomic(path, &bytes).map_err(|e| e.to_string())?;
    }
    Ok(reply)
}

/// Serialize a fake daemon transaction and its argv log together. Councils
/// issue concurrent subprocesses; none may overwrite a sibling's state.
fn run_logged(
    args: &[String],
    state_path: Option<&Path>,
    calls_path: Option<&Path>,
) -> FakeResult<Reply> {
    // Logging opts into serialized daemon transactions. Ordinary unlogged
    // reads retain the fake's existing no-filesystem-write contract.
    let _guard = state_path
        .filter(|_| calls_path.is_some())
        .map(|path| mv_core::lock::acquire_default(&path.with_extension("lock"), "fake-herdr"))
        .transpose()
        .map_err(|e| e.to_string())?;
    if let Some(path) = calls_path {
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        let line = serde_json::to_string(args).map_err(|e| e.to_string())?;
        writeln!(log, "{line}").map_err(|e| e.to_string())?;
    }
    run(args, state_path)
}

fn main() -> ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    if let Some(reply) = runner::reply(&args) {
        return reply;
    }
    let path = env::var_os("MV_FAKE_HERDR_STATE").map(PathBuf::from);
    let calls_path = env::var_os("MV_FAKE_HERDR_CALLS").map(PathBuf::from);
    match run_logged(&args, path.as_deref(), calls_path.as_deref()) {
        Ok(Reply::Json(value)) if value.get("error").is_some() => {
            eprintln!("{value}");
            ExitCode::from(1)
        }
        Ok(Reply::Json(value)) => {
            println!("{value}");
            ExitCode::SUCCESS
        }
        Ok(Reply::Text(text)) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!(
                "{}",
                json!({"id": "cli:fake-herdr", "error": {"code": "fake_herdr_error", "message": message}})
            );
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new() -> Self {
            let path = env::temp_dir().join(format!(
                "mv-fake-herdr-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn call(&self, args: &[&str]) -> FakeResult<Reply> {
            run(
                &args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
                Some(&self.0.join("state.json")),
            )
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn payload(reply: Reply) -> Value {
        match reply {
            Reply::Json(value) => value,
            Reply::Text(text) => panic!("expected JSON, got {text:?}"),
        }
    }

    fn split(sandbox: &Sandbox) -> String {
        payload(
            sandbox
                .call(&[
                    "pane",
                    "split",
                    "--pane",
                    "w52:p1",
                    "--direction",
                    "right",
                    "--cwd",
                    "/project",
                    "--no-focus",
                ])
                .unwrap(),
        )["result"]["pane"]["pane_id"]
            .as_str()
            .unwrap()
            .into()
    }

    #[test]
    fn capture_queries_are_read_only_and_match_all_four_captures() {
        let sandbox = Sandbox::new();
        for shape in [Shape::Workspace, Shape::Pane, Shape::Agent, Shape::Tab] {
            assert_eq!(
                payload(sandbox.call(&[shape.singular(), "list"]).unwrap()),
                shape.capture()
            );
        }
        assert!(!sandbox.0.join("state.json").exists());
    }

    #[test]
    fn ready_renamed_and_completed_screens_end_with_an_empty_vendor_composer() {
        for (kind, marker) in [
            ("codex", "›"),
            ("claude", "❯"),
            ("grok", "❯"),
            ("other", "❯"),
        ] {
            let sandbox = Sandbox::new();
            let pane = split(&sandbox);
            sandbox
                .call(&[
                    "agent",
                    "start",
                    "test-agent",
                    "--kind",
                    kind,
                    "--pane",
                    &pane,
                ])
                .unwrap();
            for name in ["test-agent", "renamed-agent"] {
                if name == "renamed-agent" {
                    sandbox
                        .call(&["agent", "rename", "test-agent", name])
                        .unwrap();
                }
                match sandbox.call(&["agent", "read", name]).unwrap() {
                    Reply::Text(text) => assert_eq!(text, format!("Ready >\n{marker} \n")),
                    Reply::Json(value) => panic!("agent read must be plain text, got {value:?}"),
                }
            }
            sandbox
                .call(&["agent", "prompt", "renamed-agent", "Execute the task."])
                .unwrap();
            match sandbox.call(&["pane", "read", &pane]).unwrap() {
                Reply::Text(text) => assert_eq!(text, format!("Task completed.\n{marker} \n")),
                Reply::Json(value) => panic!("pane read must be plain text, got {value:?}"),
            }
        }
    }

    #[test]
    fn empty_prompt_is_refused_and_enter_submits_the_pending_composer() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        sandbox
            .call(&[
                "agent",
                "start",
                "--kind",
                "claude",
                "--pane",
                &pane,
                "--",
                "--builder",
            ])
            .unwrap();
        let task_dir = sandbox.0.join("pending-task");
        fs::create_dir(&task_dir).unwrap();
        let brief = task_dir.join("brief.md");
        fs::write(&brief, "Task").unwrap();
        let prompt = format!("Read `{}` and execute it.", brief.display());
        let state_path = sandbox.0.join("state.json");
        let mut state: State = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        state.pending_prompts.insert(pane.clone(), prompt.clone());
        state.text.insert(pane.clone(), format!("❯ {prompt}"));
        fs::write(&state_path, serde_json::to_vec(&state).unwrap()).unwrap();
        let before = fs::read(&state_path).unwrap();
        let error = payload(
            sandbox
                .call(&["agent", "prompt", "--", "--builder", ""])
                .unwrap(),
        );
        assert_eq!(error["error"]["code"], "empty_agent_prompt");
        assert_eq!(error["error"]["message"], "agent prompt must not be empty");
        assert_eq!(fs::read(&state_path).unwrap(), before);
        assert!(!task_dir.join("status").exists());
        sandbox
            .call(&["agent", "send-keys", "--", "--builder", "Enter"])
            .unwrap();
        let state: State = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        assert!(!state.pending_prompts.contains_key(&pane));
        assert_eq!(state.text[&pane], "Task completed.\n❯ \n");
        let agent = &state.agents[state.agent_index("--builder").unwrap()];
        assert_eq!(agent["agent_status"], "done");
        assert_eq!(agent["completion_seq"], agent["state_change_seq"]);
        assert_eq!(
            fs::read_to_string(task_dir.join("status")).unwrap(),
            "done\n"
        );
    }

    #[test]
    fn split_start_prompt_get_read_close_survive_reloading_state() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        let started = payload(
            sandbox
                .call(&[
                    "agent",
                    "start",
                    "test-agent",
                    "--kind",
                    "codex",
                    "--pane",
                    &pane,
                    "--",
                    "--model",
                    "test-model",
                ])
                .unwrap(),
        );
        assert_eq!(started["result"]["agent"]["agent_status"], "idle");
        assert_eq!(started["result"]["agent"]["foreground_cwd"], "/project");
        let baseline = started["result"]["agent"]["state_change_seq"]
            .as_u64()
            .unwrap();
        let task_dir = sandbox.0.join("task with spaces");
        fs::create_dir(&task_dir).unwrap();
        let brief = task_dir.join("brief.md");
        fs::write(&brief, "Task").unwrap();
        let prompt = format!("Read `{}` and execute it.", brief.display());
        sandbox
            .call(&["agent", "prompt", "test-agent", &prompt])
            .unwrap();
        let agent = payload(sandbox.call(&["agent", "get", "test-agent"]).unwrap())["result"]
            ["agent"]
            .clone();
        assert_eq!(agent["agent_status"], "done");
        assert!(agent["state_change_seq"].as_u64().unwrap() > baseline);
        assert_eq!(agent["completion_seq"], agent["state_change_seq"]);
        assert_eq!(
            fs::read_to_string(task_dir.join("status")).unwrap(),
            "done\n"
        );
        assert!(!fs::read_to_string(task_dir.join("result.md"))
            .unwrap()
            .trim()
            .is_empty());
        match sandbox
            .call(&[
                "agent",
                "read",
                "test-agent",
                "--source",
                "visible",
                "--lines",
                "1",
            ])
            .unwrap()
        {
            Reply::Text(text) => {
                assert_eq!(text, "› \n");
                assert!(serde_json::from_str::<Value>(&text).is_err());
            }
            Reply::Json(_) => panic!("agent read must be plain text"),
        }
        sandbox.call(&["pane", "close", &pane]).unwrap();
        assert!(sandbox.call(&["agent", "get", "test-agent"]).is_err());
        assert!(sandbox.call(&["pane", "get", &pane]).is_err());
        assert_eq!(
            payload(sandbox.call(&["pane", "list"]).unwrap()),
            Shape::Pane.capture()
        );
    }

    #[test]
    fn errors_do_not_mutate_persisted_state() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        let before = fs::read(sandbox.0.join("state.json")).unwrap();
        for args in [
            vec![
                "pane",
                "split",
                "--direction",
                "diagonal",
                "--cwd",
                "/project",
            ],
            vec![
                "agent", "start", "test", "--kind", "codex", "--pane", "missing",
            ],
            vec!["pane", "close", &pane, "extra"],
            vec!["pane", "list", "--invented"],
        ] {
            assert!(sandbox.call(&args).is_err());
            assert_eq!(fs::read(sandbox.0.join("state.json")).unwrap(), before);
        }
    }

    #[test]
    fn split_ids_are_unique_and_workspace_filters_are_applied() {
        let sandbox = Sandbox::new();
        let first = split(&sandbox);
        let second = split(&sandbox);
        assert_ne!(first, second);
        let list = payload(
            sandbox
                .call(&["pane", "list", "--workspace", "w52"])
                .unwrap(),
        );
        let panes = list["result"]["panes"].as_array().unwrap();
        assert_eq!(panes.len(), 4);
        assert!(panes.iter().all(|p| p["workspace_id"] == "w52"));
        let workspaces = payload(sandbox.call(&["workspace", "list"]).unwrap());
        assert_eq!(workspaces["result"]["workspaces"][1]["pane_count"], 4);
    }

    #[test]
    fn unlogged_read_does_not_create_state_or_lock_files() {
        let sandbox = Sandbox::new();
        let state = sandbox.0.join("state.json");
        run_logged(&["agent".into(), "list".into()], Some(&state), None).unwrap();
        assert_eq!(fs::read_dir(&sandbox.0).unwrap().count(), 0);
    }

    #[test]
    fn call_log_includes_successful_reads_and_failed_mutations_in_order() {
        let sandbox = Sandbox::new();
        let state = sandbox.0.join("state.json");
        let calls = sandbox.0.join("calls.jsonl");
        let read = vec!["agent".to_owned(), "list".to_owned()];
        let close = vec!["pane".to_owned(), "close".to_owned(), "missing".to_owned()];
        run_logged(&read, Some(&state), Some(&calls)).unwrap();
        assert!(run_logged(&close, Some(&state), Some(&calls)).is_err());
        let logged: Vec<Vec<String>> = fs::read_to_string(&calls)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(logged, vec![read, close]);
    }

    #[test]
    fn workspace_create_returns_a_sibling_root_pane_and_registers_a_tab() {
        let sandbox = Sandbox::new();
        let created = payload(
            sandbox
                .call(&[
                    "workspace",
                    "create",
                    "--label",
                    "demo",
                    "--cwd",
                    "/project",
                    "--no-focus",
                ])
                .unwrap(),
        );
        let workspace_id = created["result"]["workspace"]["workspace_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let pane_id = created["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(created["result"]["workspace"]["label"], "demo");
        assert_eq!(created["result"]["root_pane"]["cwd"], "/project");
        assert_eq!(created["result"]["root_pane"]["workspace_id"], workspace_id);

        let workspaces = payload(sandbox.call(&["workspace", "list"]).unwrap());
        let listed = workspaces["result"]["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["workspace_id"] == workspace_id)
            .expect("new workspace must be listed");
        assert_eq!(listed["pane_count"], 1);
        assert_eq!(listed["tab_count"], 1);

        let tabs = payload(
            sandbox
                .call(&["tab", "list", "--workspace", &workspace_id])
                .unwrap(),
        );
        let tabs = tabs["result"]["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0]["tab_id"], listed["active_tab_id"]);

        let panes = payload(
            sandbox
                .call(&["pane", "list", "--workspace", &workspace_id])
                .unwrap(),
        );
        let panes = panes["result"]["panes"].as_array().unwrap();
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0]["pane_id"], pane_id);
    }

    #[test]
    fn workspace_create_without_label_or_cwd_is_an_error() {
        let sandbox = Sandbox::new();
        assert!(sandbox
            .call(&["workspace", "create", "--cwd", "/project", "--no-focus"])
            .is_err());
        assert!(sandbox
            .call(&["workspace", "create", "--label", "demo", "--no-focus"])
            .is_err());
    }

    #[test]
    fn workspace_close_removes_its_panes_tabs_and_agents() {
        let sandbox = Sandbox::new();
        let created = payload(
            sandbox
                .call(&[
                    "workspace",
                    "create",
                    "--label",
                    "demo",
                    "--cwd",
                    "/project",
                    "--no-focus",
                ])
                .unwrap(),
        );
        let workspace_id = created["result"]["workspace"]["workspace_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let pane_id = created["result"]["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        sandbox
            .call(&[
                "agent",
                "start",
                "demo-nexus",
                "--kind",
                "claude",
                "--pane",
                &pane_id,
            ])
            .unwrap();

        sandbox
            .call(&["workspace", "close", &workspace_id])
            .unwrap();

        let workspaces = payload(sandbox.call(&["workspace", "list"]).unwrap());
        assert!(workspaces["result"]["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .all(|w| w["workspace_id"] != workspace_id));
        assert!(sandbox.call(&["pane", "get", &pane_id]).is_err());
        assert!(sandbox.call(&["agent", "get", "demo-nexus"]).is_err());
        let tabs = payload(sandbox.call(&["tab", "list"]).unwrap());
        assert!(tabs["result"]["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["workspace_id"] != workspace_id));
    }

    #[test]
    fn workspace_close_of_an_unknown_id_is_an_error() {
        let sandbox = Sandbox::new();
        assert!(sandbox.call(&["workspace", "close", "w999"]).is_err());
    }

    #[test]
    fn command_route_rename_creates_an_agent_without_running_script() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        sandbox.call(&["pane", "run", &pane, "exit 99"]).unwrap();
        sandbox
            .call(&["agent", "rename", &pane, "command-agent"])
            .unwrap();
        assert_eq!(
            payload(sandbox.call(&["agent", "get", "command-agent"]).unwrap())["result"]["agent"]
                ["pane_id"],
            pane
        );
        assert!(sandbox
            .call(&[
                "agent",
                "start",
                "command-agent",
                "--kind",
                "codex",
                "--pane",
                &pane
            ])
            .is_err());
    }

    #[test]
    fn pane_run_classifies_a_seat_command_wrapper_but_not_a_bare_cd_or_auth_clear() {
        // Card 20261102-b-c72988: a bare `cd <dir>` (the non-command
        // route's own pane-run script when there is nothing to clear) and
        // `cd <dir> && unset ...` (the same route clearing inherited auth)
        // must not synthesize an agent -- only a seat's own wrapper,
        // spliced in after that same `&& `, does.
        let sandbox = Sandbox::new();
        let before = payload(sandbox.call(&["agent", "list"]).unwrap())["result"]["agents"]
            .as_array()
            .unwrap()
            .len();
        for script in [
            "cd '/project'",
            "cd '/project' && unset FOO BAR",
            "multiverse --config '/tmp/config.toml' board --all --read-only",
            "'/usr/local/bin/multiverse' --config '/tmp/config.toml' board demo --watch",
        ] {
            let pane = split(&sandbox);
            sandbox.call(&["pane", "run", &pane, script]).unwrap();
            let agents = payload(sandbox.call(&["agent", "list"]).unwrap())["result"]["agents"]
                .as_array()
                .unwrap()
                .len();
            assert_eq!(agents, before, "{script:?} must not classify a pane");
        }
    }

    #[test]
    fn pane_run_auto_classifies_a_command_route_wrapper_so_wait_detected_can_see_it() {
        let sandbox = Sandbox::new();
        let before = payload(sandbox.call(&["agent", "list"]).unwrap())["result"]["agents"]
            .as_array()
            .unwrap()
            .len();
        let pane = split(&sandbox);
        sandbox
            .call(&[
                "pane",
                "run",
                &pane,
                "cd '/project' && CACHE='1' 'claude-interactive' '--model' 'test-model'",
            ])
            .unwrap();
        let agents = payload(sandbox.call(&["agent", "list"]).unwrap())["result"]["agents"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(agents.len(), before + 1);
        let classified = agents
            .iter()
            .find(|a| a["pane_id"] == pane)
            .expect("pane_run must classify the pane");
        assert_eq!(classified["agent_status"], "unknown");
        assert!(classified.get("name").is_none());

        // `mv_engine::runner::dispatch`'s command route renames this
        // already-classified entry; it must not hit the "agent already
        // occupied"/"already exists" refusal `agent start` or a second
        // classification would.
        sandbox
            .call(&["agent", "rename", &pane, "command-agent"])
            .unwrap();
        assert_eq!(
            payload(sandbox.call(&["agent", "get", "command-agent"]).unwrap())["result"]["agent"]
                ["pane_id"],
            pane
        );
        let agents = payload(sandbox.call(&["agent", "list"]).unwrap())["result"]["agents"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(agents, before + 1, "rename must not add a second agent");

        // Re-running `pane run` against the same already-classified pane
        // (a retried split-and-run, say) must stay idempotent.
        sandbox
            .call(&[
                "pane",
                "run",
                &pane,
                "cd '/project' && CACHE='1' 'claude-interactive' '--model' 'test-model'",
            ])
            .unwrap();
        let agents = payload(sandbox.call(&["agent", "list"]).unwrap())["result"]["agents"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(agents, before + 1);
    }

    #[test]
    fn pane_run_classifies_a_bare_launch_command_with_no_cd_prefix() {
        // Card 20261103-b-7febbe: `mv_engine::fleet_start::launch_and_seed`
        // runs the seat's launch command directly, with no `cd` prefix and
        // no `&& ` at all (the pane is already rooted at the project
        // directory from `pane split`). This must classify just like the
        // command route's `cd <dir> && <wrapper>` shape does, or the
        // Nexus/orchestrator seat it seeds is reported unseeded. Unlike
        // that route, `launch_and_seed` waits for `is_ready_for_input`
        // before it renames (`wait_pane_ready`, not `wait_detected`), so
        // this shape must land ready rather than "unknown" -- there is no
        // later tick in this fake that would ever move "unknown" forward.
        let sandbox = Sandbox::new();
        let before = payload(sandbox.call(&["agent", "list"]).unwrap())["result"]["agents"]
            .as_array()
            .unwrap()
            .len();
        let pane = split(&sandbox);
        sandbox
            .call(&[
                "pane",
                "run",
                &pane,
                "claude --disallowedTools Edit(/etc/passwd)",
            ])
            .unwrap();
        let agents = payload(sandbox.call(&["agent", "list"]).unwrap())["result"]["agents"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(agents.len(), before + 1);
        let classified = agents
            .iter()
            .find(|a| a["pane_id"] == pane)
            .expect("pane_run must classify the pane");
        assert_eq!(classified["agent_status"], "idle");
        assert!(classified.get("name").is_none());
    }

    #[test]
    fn pane_run_codex_launch_redraws_a_codex_composer() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        sandbox
            .call(&["pane", "run", &pane, "CODEX_HOME='/tmp/codex-home' codex"])
            .unwrap();
        sandbox
            .call(&["agent", "rename", &pane, "test-nexus"])
            .unwrap();
        let agent = payload(sandbox.call(&["agent", "get", "test-nexus"]).unwrap());
        assert_eq!(agent["result"]["agent"]["agent"], "codex");
        for expected in ["Ready >\n› \n", "Task completed.\n› \n"] {
            match sandbox.call(&["pane", "read", &pane]).unwrap() {
                Reply::Text(text) => assert_eq!(text, expected),
                Reply::Json(value) => panic!("pane read must be plain text, got {value:?}"),
            }
            sandbox
                .call(&["agent", "prompt", "test-nexus", "Execute the task."])
                .unwrap();
        }
        let mut state: State =
            serde_json::from_slice(&fs::read(sandbox.0.join("state.json")).unwrap()).unwrap();
        let index = state.agent_index("test-nexus").unwrap();
        state.agents.remove(index);
        state
            .rename_agent(&[pane.clone(), "recovered-nexus".into()])
            .unwrap();
        assert_eq!(state.text[&pane], "Ready >\n› \n");
    }

    #[test]
    fn pane_run_reads_the_vendor_from_a_sourced_launch_script() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        let lane = sandbox.0.join("writer's lane");
        fs::create_dir(&lane).unwrap();
        let launch = lane.join("launch.sh");
        fs::write(&launch, "cd '/project' && unset A && codex '--no-daemon'\n").unwrap();
        let quoted = launch.to_str().unwrap().replace('\'', "'\"'\"'");
        sandbox
            .call(&[
                "pane",
                "run",
                &pane,
                &format!("cd '/project' && . '{quoted}'"),
            ])
            .unwrap();
        sandbox
            .call(&["agent", "rename", &pane, "sourced-agent"])
            .unwrap();
        let agent = payload(sandbox.call(&["agent", "get", "sourced-agent"]).unwrap());
        assert_eq!(agent["result"]["agent"]["agent"], "codex");
    }

    #[test]
    fn corrupt_or_invented_state_fails_closed_and_mutation_needs_a_path() {
        let sandbox = Sandbox::new();
        fs::write(sandbox.0.join("state.json"), "broken").unwrap();
        assert!(sandbox.call(&["agent", "list"]).is_err());
        let mut state = State::default();
        state.workspaces[0]["cwd"] = json!("/invented");
        fs::write(
            sandbox.0.join("state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
        assert!(sandbox.call(&["workspace", "list"]).is_err());
        assert!(run(&["pane".into(), "close".into(), "w52:p1".into()], None).is_err());
    }

    #[test]
    fn plugin_config_dir_is_readonly_and_needs_no_state_path() {
        // `doctor::run`'s herdr-reachable check shells out to exactly this
        // (card 20261102-b-a61e83); it must succeed with no
        // `MV_FAKE_HERDR_STATE`, the same as `--version`.
        let reply = run(
            &["plugin".into(), "config-dir".into(), "multiverse".into()],
            None,
        )
        .unwrap();
        match reply {
            Reply::Text(text) => assert!(text.contains("multiverse")),
            Reply::Json(value) => panic!("expected text, got {value:?}"),
        }
    }

    #[test]
    fn plugin_without_config_dir_is_still_an_unsupported_group() {
        assert!(run(&["plugin".into(), "list".into()], None).is_err());
    }

    #[test]
    fn queued_pane_text_is_shown_on_the_next_start_and_consumed_once() {
        let sandbox = Sandbox::new();
        let banner = sandbox.0.join("banner.txt");
        fs::write(&banner, "Usage limit reached\n").unwrap();
        sandbox
            .call(&["script", "queue-text", "--file", banner.to_str().unwrap()])
            .unwrap();
        let pane = split(&sandbox);
        sandbox
            .call(&[
                "agent",
                "start",
                "test-agent",
                "--kind",
                "codex",
                "--pane",
                &pane,
            ])
            .unwrap();
        match sandbox.call(&["pane", "read", &pane]).unwrap() {
            Reply::Text(text) => assert_eq!(text, "Usage limit reached\n"),
            Reply::Json(value) => panic!("pane read must be plain text, got {value:?}"),
        }

        let pane2 = split(&sandbox);
        sandbox
            .call(&[
                "agent",
                "start",
                "second-agent",
                "--kind",
                "codex",
                "--pane",
                &pane2,
            ])
            .unwrap();
        match sandbox.call(&["pane", "read", &pane2]).unwrap() {
            Reply::Text(text) => assert_eq!(text, "Ready >\n› \n"),
            Reply::Json(value) => panic!("pane read must be plain text, got {value:?}"),
        }
    }

    #[test]
    fn queued_pane_text_is_shown_on_command_route_rename() {
        let sandbox = Sandbox::new();
        let banner = sandbox.0.join("banner.txt");
        fs::write(&banner, "You hit your weekly limit.\n").unwrap();
        sandbox
            .call(&["script", "queue-text", "--file", banner.to_str().unwrap()])
            .unwrap();
        let pane = split(&sandbox);
        sandbox
            .call(&[
                "pane",
                "run",
                &pane,
                "cd '/project' && CACHE='1' 'claude-interactive' '--model' 'test-model'",
            ])
            .unwrap();
        sandbox
            .call(&["agent", "rename", &pane, "command-agent"])
            .unwrap();
        match sandbox.call(&["pane", "read", &pane]).unwrap() {
            Reply::Text(text) => assert_eq!(text, "You hit your weekly limit.\n"),
            Reply::Json(value) => panic!("pane read must be plain text, got {value:?}"),
        }
    }

    #[test]
    fn script_queue_text_is_a_mutation_and_unknown_script_actions_fail() {
        assert!(run(
            &[
                "script".into(),
                "queue-text".into(),
                "--file".into(),
                "/dev/null".into()
            ],
            None
        )
        .is_err());
        let sandbox = Sandbox::new();
        assert!(sandbox.call(&["script", "invented"]).is_err());
    }

    #[test]
    fn workspace_create_accepts_a_dash_leading_label_via_equals_form() {
        let sandbox = Sandbox::new();
        let created = payload(
            sandbox
                .call(&[
                    "workspace",
                    "create",
                    "--label=--help",
                    "--cwd",
                    "/project",
                    "--no-focus",
                ])
                .unwrap(),
        );
        assert_eq!(created["result"]["workspace"]["label"], "--help");
    }

    /// Card `20261116-b-34a189`: `pane rename`'s label must round-trip
    /// through `pane get` in the same shape real Herdr uses (a `label`
    /// field on the `pane` record), since `mv_state::tasks::
    /// reclaimable_panes`'s occupancy witness (`AgentPanes::pane_label` ->
    /// `label_names_task`) reads `pane get`'s `label` directly and has no
    /// other way to confirm a live occupant is still the task that labelled
    /// it.
    #[test]
    fn pane_rename_label_round_trips_through_pane_get() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        let before = payload(sandbox.call(&["pane", "get", &pane]).unwrap());
        assert_eq!(before["result"]["pane"]["pane_id"], pane);
        assert_ne!(
            before["result"]["pane"]["label"],
            "builder 20250101-builder-aaaaaa"
        );
        sandbox
            .call(&["pane", "rename", &pane, "builder 20250101-builder-aaaaaa"])
            .unwrap();
        let after = payload(sandbox.call(&["pane", "get", &pane]).unwrap());
        assert_eq!(
            after["result"]["pane"]["label"],
            "builder 20250101-builder-aaaaaa"
        );
    }

    #[test]
    fn pane_rename_and_agent_prompt_accept_end_of_options_before_dash_values() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        sandbox
            .call(&["pane", "rename", "--", &pane, "--focus"])
            .unwrap();
        assert_eq!(
            payload(sandbox.call(&["pane", "get", &pane]).unwrap())["result"]["pane"]["label"],
            "--focus"
        );
        sandbox
            .call(&[
                "agent",
                "start",
                "test-agent",
                "--kind",
                "codex",
                "--pane",
                &pane,
            ])
            .unwrap();
        sandbox
            .call(&["agent", "prompt", "--wait", "--", "test-agent", "--help"])
            .unwrap();
        assert_eq!(
            payload(sandbox.call(&["agent", "get", "test-agent"]).unwrap())["result"]["agent"]
                ["agent_status"],
            "done"
        );
    }

    /// Card `20261103-b-0511f0`: `argv::agent_start` moves NAME after
    /// `--kind`/`--pane`/`--` once it looks like a flag. This fake must
    /// read that shape identically to the ordinary one, including the
    /// `-- NAME NATIVE_ARGS` run forwarding native args this fake never
    /// interprets.
    #[test]
    fn agent_start_accepts_a_dash_leading_name_after_end_of_options() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        let started = payload(
            sandbox
                .call(&[
                    "agent",
                    "start",
                    "--kind",
                    "codex",
                    "--pane",
                    &pane,
                    "--",
                    "--help",
                    "--model",
                    "test-model",
                ])
                .unwrap(),
        );
        assert_eq!(started["result"]["agent"]["name"], "--help");
        assert_eq!(started["result"]["agent"]["agent_status"], "idle");
        assert_eq!(
            payload(sandbox.call(&["agent", "get", "--help"]).unwrap())["result"]["agent"]
                ["pane_id"],
            pane
        );
    }

    /// Card `20261103-b-0511f0`: `argv::agent_rename` protects both
    /// positionals with `push_positionals`, so either a dash-leading
    /// target or a dash-leading name can arrive after a single `--`.
    #[test]
    fn agent_rename_accepts_dash_leading_target_or_name_after_end_of_options() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        sandbox.call(&["pane", "run", &pane, "exit 99"]).unwrap();
        sandbox
            .call(&["agent", "rename", "--", &pane, "--kind"])
            .unwrap();
        assert_eq!(
            payload(sandbox.call(&["agent", "get", "--kind"]).unwrap())["result"]["agent"]
                ["pane_id"],
            pane
        );
    }

    /// The command-routed fallback inside `rename_agent` (no pre-existing
    /// agent at `target`) must survive a dash-leading name too, since it
    /// builds its own internal `agent start` argv.
    #[test]
    fn agent_rename_command_route_fallback_accepts_a_dash_leading_name() {
        let sandbox = Sandbox::new();
        let pane = split(&sandbox);
        sandbox.call(&["agent", "rename", &pane, "--kind"]).unwrap();
        assert_eq!(
            payload(sandbox.call(&["agent", "get", "--kind"]).unwrap())["result"]["agent"]
                ["pane_id"],
            pane
        );
    }

    fn create_workspace(sandbox: &Sandbox) -> (String, String) {
        let created = payload(
            sandbox
                .call(&[
                    "workspace",
                    "create",
                    "--label",
                    "demo",
                    "--cwd",
                    "/project",
                    "--no-focus",
                ])
                .unwrap(),
        );
        (
            created["result"]["workspace"]["workspace_id"]
                .as_str()
                .unwrap()
                .into(),
            created["result"]["root_pane"]["pane_id"]
                .as_str()
                .unwrap()
                .into(),
        )
    }

    fn layout_of(sandbox: &Sandbox, pane: &str) -> Vec<Value> {
        payload(sandbox.call(&["pane", "layout", "--pane", pane]).unwrap())["result"]["layout"]
            ["panes"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn rect_of<'a>(panes: &'a [Value], pane: &str) -> &'a Value {
        panes
            .iter()
            .find(|p| p["pane_id"] == pane)
            .map(|p| &p["rect"])
            .unwrap_or_else(|| panic!("pane {pane} missing from layout"))
    }

    fn split_named(sandbox: &Sandbox, pane: &str, direction: &str) -> String {
        payload(
            sandbox
                .call(&[
                    "pane",
                    "split",
                    "--pane",
                    pane,
                    "--direction",
                    direction,
                    "--cwd",
                    "/project",
                    "--no-focus",
                ])
                .unwrap(),
        )["result"]["pane"]["pane_id"]
            .as_str()
            .unwrap()
            .into()
    }

    #[test]
    fn pane_layout_is_read_only_and_scopes_rects_to_the_panes_tab() {
        let sandbox = Sandbox::new();
        let panes = layout_of(&sandbox, "w52:p1");
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0]["pane_id"], "w52:p1");
        assert_eq!(panes[0]["rect"]["x"], 0.0);
        assert_eq!(panes[0]["rect"]["y"], 0.0);
        assert_eq!(panes[0]["rect"]["width"], TAB_WIDTH);
        assert_eq!(panes[0]["rect"]["height"], TAB_HEIGHT);
        assert!(!sandbox.0.join("state.json").exists());
        assert!(sandbox
            .call(&["pane", "layout", "--pane", "missing"])
            .is_err());
    }

    #[test]
    fn layout_placement_stacks_a_right_column_then_equalizes_and_overflows() {
        let sandbox = Sandbox::new();
        let (workspace, origin) = create_workspace(&sandbox);

        let right = split_named(&sandbox, &origin, "right");
        let after_right = layout_of(&sandbox, &origin);
        assert_eq!(after_right.len(), 2);
        assert_eq!(rect_of(&after_right, &origin)["x"], 0.0);
        assert_eq!(rect_of(&after_right, &origin)["width"], TAB_WIDTH / 2.0);
        assert_eq!(rect_of(&after_right, &right)["x"], TAB_WIDTH / 2.0);
        assert_eq!(rect_of(&after_right, &right)["width"], TAB_WIDTH / 2.0);
        assert_eq!(rect_of(&after_right, &origin)["height"], TAB_HEIGHT);
        assert_eq!(rect_of(&after_right, &right)["height"], TAB_HEIGHT);

        let lower = split_named(&sandbox, &right, "down");
        let stacked = layout_of(&sandbox, &origin);
        assert_eq!(stacked.len(), 3);
        assert_eq!(rect_of(&stacked, &origin)["height"], TAB_HEIGHT);
        assert_eq!(rect_of(&stacked, &right)["height"], TAB_HEIGHT / 2.0);
        assert_eq!(rect_of(&stacked, &lower)["y"], TAB_HEIGHT / 2.0);
        assert_eq!(rect_of(&stacked, &lower)["height"], TAB_HEIGHT / 2.0);

        let shortest = split_named(&sandbox, &lower, "down");
        let uneven = layout_of(&sandbox, &origin);
        let column: Vec<_> = uneven
            .iter()
            .filter(|p| (p["rect"]["x"].as_f64().unwrap() - TAB_WIDTH / 2.0).abs() <= 1.0)
            .cloned()
            .collect();
        assert_eq!(column.len(), 3);
        let total: f64 = column
            .iter()
            .map(|p| p["rect"]["height"].as_f64().unwrap())
            .sum();
        let share = total / column.len() as f64;
        let furthest = column
            .iter()
            .max_by(|a, b| {
                (share - a["rect"]["height"].as_f64().unwrap())
                    .abs()
                    .total_cmp(&(share - b["rect"]["height"].as_f64().unwrap()).abs())
            })
            .unwrap();
        let before_dev = (share - furthest["rect"]["height"].as_f64().unwrap()).abs();
        assert!(
            before_dev > 1.0,
            "the stacked column must be uneven before equalize: {column:?}"
        );
        let delta = share - furthest["rect"]["height"].as_f64().unwrap();
        let resized = payload(
            sandbox
                .call(&[
                    "pane",
                    "resize",
                    "--pane",
                    furthest["pane_id"].as_str().unwrap(),
                    "--direction",
                    "down",
                    "--amount",
                    &format!("{}", delta / total),
                ])
                .unwrap(),
        );
        assert_eq!(resized["result"]["type"], "pane_resize");
        assert_eq!(resized["result"]["resize"]["changed"], true);
        let equalized = resized["result"]["resize"]["layout"]["panes"]
            .as_array()
            .unwrap();
        let column_after: Vec<f64> = equalized
            .iter()
            .filter(|p| (p["rect"]["x"].as_f64().unwrap() - TAB_WIDTH / 2.0).abs() <= 1.0)
            .map(|p| p["rect"]["height"].as_f64().unwrap())
            .collect();
        let max_dev = column_after
            .iter()
            .map(|h| (share - h).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_dev < before_dev,
            "equalize must shrink the furthest pane toward the share: before {} after {column_after:?}",
            furthest["rect"]["height"]
        );

        let _ = split_named(&sandbox, &right, "down");
        let cramped = layout_of(&sandbox, &origin);
        let tallest_in_column = cramped
            .iter()
            .filter(|p| (p["rect"]["x"].as_f64().unwrap() - TAB_WIDTH / 2.0).abs() <= 1.0)
            .map(|p| p["rect"]["height"].as_f64().unwrap())
            .fold(0.0_f64, f64::max);
        assert!(
            tallest_in_column < 2.0 * 12.0,
            "after filling the right column every pane must be below 24 rows: {tallest_in_column}"
        );

        let created = payload(
            sandbox
                .call(&[
                    "tab",
                    "create",
                    "--workspace",
                    &workspace,
                    "--cwd",
                    "/project",
                    "--label",
                    "overflow",
                    "--no-focus",
                ])
                .unwrap(),
        );
        assert_eq!(created["result"]["type"], "tab_create");
        let overflow = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
        assert_ne!(overflow, origin);
        assert_ne!(overflow, shortest);
        assert_eq!(created["result"]["root_pane"]["workspace_id"], workspace);
        assert_eq!(created["result"]["tab"]["label"], "overflow");
        let overflow_layout = layout_of(&sandbox, overflow);
        assert_eq!(overflow_layout.len(), 1);
        assert_eq!(overflow_layout[0]["pane_id"], overflow);
        assert_eq!(overflow_layout[0]["rect"]["height"], TAB_HEIGHT);
        let tabs = payload(
            sandbox
                .call(&["tab", "list", "--workspace", &workspace])
                .unwrap(),
        );
        assert!(
            tabs["result"]["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["label"] == "overflow"),
            "{tabs}"
        );
    }

    #[test]
    fn pane_resize_reports_unchanged_when_the_tab_has_a_single_pane() {
        let sandbox = Sandbox::new();
        let (_, origin) = create_workspace(&sandbox);
        let reply = payload(
            sandbox
                .call(&[
                    "pane",
                    "resize",
                    "--pane",
                    &origin,
                    "--direction",
                    "down",
                    "--amount",
                    "0.1",
                ])
                .unwrap(),
        );
        assert_eq!(reply["result"]["resize"]["changed"], false);
        assert_eq!(
            reply["result"]["resize"]["layout"]["panes"][0]["pane_id"],
            origin
        );
    }

    #[test]
    fn plugin_pane_open_splits_a_workspace_pane_and_returns_it() {
        let sandbox = Sandbox::new();
        let (workspace, origin) = create_workspace(&sandbox);
        let before = payload(
            sandbox
                .call(&["pane", "list", "--workspace", &workspace])
                .unwrap(),
        )["result"]["panes"]
            .as_array()
            .unwrap()
            .len();
        let opened = payload(
            sandbox
                .call(&[
                    "plugin",
                    "pane",
                    "open",
                    "--plugin",
                    "multiverse",
                    "--entrypoint",
                    "dashboard",
                    "--workspace",
                    &workspace,
                    "--no-focus",
                ])
                .unwrap(),
        );
        assert_eq!(opened["result"]["type"], "plugin_pane_open");
        assert_eq!(opened["result"]["plugin"], "multiverse");
        assert_eq!(opened["result"]["entrypoint"], "dashboard");
        let pane_id = opened["result"]["pane"]["pane_id"].as_str().unwrap();
        assert_ne!(pane_id, origin);
        assert_eq!(opened["result"]["pane"]["workspace_id"], workspace);
        let after = payload(
            sandbox
                .call(&["pane", "list", "--workspace", &workspace])
                .unwrap(),
        )["result"]["panes"]
            .as_array()
            .unwrap()
            .len();
        assert_eq!(after, before + 1);
        let stacked = layout_of(&sandbox, origin.as_str());
        assert!(
            stacked.iter().any(|p| p["pane_id"] == pane_id),
            "plugin pane must appear in the origin tab layout: {stacked:?}"
        );
    }

    #[test]
    fn pane_focus_with_a_positional_id_is_refused() {
        let sandbox = Sandbox::new();
        let (_workspace, origin) = create_workspace(&sandbox);
        assert!(
            sandbox.call(&["pane", "focus", &origin]).is_err(),
            "real Herdr pane focus is directional and takes no positional pane id"
        );
        sandbox.call(&["plugin", "pane", "focus", &origin]).unwrap();
        let listed = payload(sandbox.call(&["pane", "list"]).unwrap());
        let pane = listed["result"]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["pane_id"] == origin)
            .unwrap();
        assert_eq!(pane["focused"], true);
    }

    #[test]
    fn agent_focus_marks_the_agent_pane_and_never_prompts() {
        let sandbox = Sandbox::new();
        let (_workspace, origin) = create_workspace(&sandbox);
        sandbox
            .call(&[
                "agent",
                "start",
                "demo-agent",
                "--kind",
                "codex",
                "--pane",
                &origin,
            ])
            .unwrap();
        sandbox.call(&["agent", "focus", &origin]).unwrap();
        let listed = payload(sandbox.call(&["pane", "list"]).unwrap());
        let pane = listed["result"]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["pane_id"] == origin)
            .unwrap();
        assert_eq!(pane["focused"], true);
        sandbox.call(&["agent", "focus", "demo-agent"]).unwrap();
        let agents = payload(sandbox.call(&["agent", "list"]).unwrap());
        let agent = agents["result"]["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "demo-agent")
            .unwrap();
        assert_eq!(agent["focused"], true);
        assert_eq!(agent["pane_id"], origin);
    }

    #[test]
    fn agent_wait_returns_the_agent_when_status_already_matches() {
        let sandbox = Sandbox::new();
        let reply = payload(
            sandbox
                .call(&[
                    "agent",
                    "wait",
                    "ob-orch-claude",
                    "--until",
                    "done",
                    "--timeout",
                    "1000",
                ])
                .unwrap(),
        );
        assert_eq!(reply["result"]["type"], "agent_wait");
        assert_eq!(reply["result"]["agent"]["name"], "ob-orch-claude");
        assert_eq!(reply["result"]["agent"]["agent_status"], "done");
        assert!(!sandbox.0.join("state.json").exists());
        assert!(sandbox
            .call(&["agent", "wait", "demo-orch-claude", "--until", "idle"])
            .is_err());
        assert!(sandbox.call(&["agent", "wait", "missing"]).is_err());
        let dash = payload(
            sandbox
                .call(&[
                    "agent",
                    "wait",
                    "--until",
                    "working",
                    "--",
                    "demo-orch-claude",
                ])
                .unwrap(),
        );
        assert_eq!(dash["result"]["agent"]["name"], "demo-orch-claude");
    }

    #[test]
    fn tab_create_and_plugin_pane_open_require_state_and_known_targets() {
        let sandbox = Sandbox::new();
        assert!(sandbox
            .call(&[
                "tab",
                "create",
                "--workspace",
                "missing",
                "--cwd",
                "/project",
                "--label",
                "overflow",
                "--no-focus",
            ])
            .is_err());
        assert!(sandbox
            .call(&[
                "plugin",
                "pane",
                "open",
                "--plugin",
                "multiverse",
                "--entrypoint",
                "dashboard",
                "--workspace",
                "missing",
                "--no-focus",
            ])
            .is_err());
    }

    #[test]
    fn workspace_rename_updates_label_in_state() {
        let sandbox = Sandbox::new();
        let created = payload(
            sandbox
                .call(&[
                    "workspace",
                    "create",
                    "--label",
                    "alpha",
                    "--cwd",
                    "/tmp/alpha",
                    "--no-focus",
                ])
                .unwrap(),
        );
        let ws_id = created["result"]["workspace"]["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        sandbox
            .call(&["workspace", "rename", &ws_id, "beta"])
            .unwrap();
        let listed = payload(sandbox.call(&["workspace", "list"]).unwrap());
        let renamed = listed["result"]["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["workspace_id"] == ws_id)
            .unwrap();
        assert_eq!(renamed["label"], "beta");
    }
}
