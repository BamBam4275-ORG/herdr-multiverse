//! Card `20261204-b-ccb42c`: bare `multiverse start` with no arguments acts on
//! the current project resolved from `cwd` (including the `multiverse` hub when
//! `cwd` is its home directory): focusing its open Nexus pane if already open,
//! starting it as `multiverse start <project>` otherwise, and falling back to
//! today's configured-projects listing plus a one-line hint when `cwd` matches
//! no registered project.
//!
//! Driven against the built `multiverse` binary and an isolated fake Herdr
//! wrapper (delegating to the repository's `fake-herdr`, plus `agent focus` and
//! `workspace focus` validation/logging) in temporary HOME/config/state
//! directories — never the real fleet.
//!
//! Run with `cargo test -p mv-cli --test start_bare --locked`.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use serde_json::Value;
use support::{assert_code, stdout, Sandbox};

/// Locate the repository's built `fake-herdr` executable from `Sandbox::command`
/// without widening `support/mod.rs`.
fn fake_herdr_bin(sandbox: &Sandbox) -> PathBuf {
    sandbox
        .command("true")
        .get_envs()
        .find_map(|(k, v)| (k == "HERDR_BIN_PATH").then(|| PathBuf::from(v.unwrap())))
        .expect("Sandbox::command must export HERDR_BIN_PATH")
}

/// Install a POSIX sh fake Herdr wrapper inside `sandbox.root` that intercepts
/// `agent focus <target>` and `workspace focus <workspace_id>` (validating the
/// target exists in `$MV_FAKE_HERDR_STATE`, flipping `focused`, and logging the
/// argv JSON array to `$MV_FAKE_HERDR_CALLS`) and execs the repository's
/// `fake-herdr` for every other command.
fn install_focus_aware_fake_herdr(sandbox: &Sandbox) -> PathBuf {
    let real_fake = fake_herdr_bin(sandbox);
    let wrapper = sandbox.root.join("fake-herdr-focus.sh");
    let script = format!(
        r#"#!/bin/sh
set -eu
if [ "$#" -ge 3 ] && {{ [ "$1" = "agent" ] || [ "$1" = "workspace" ]; }} && [ "$2" = "focus" ]; then
    python3 - "$MV_FAKE_HERDR_STATE" "${{MV_FAKE_HERDR_CALLS:-}}" "$@" <<'PY'
import json, os, sys

state_path, calls_path, *argv = sys.argv[1:]
if calls_path:
    with open(calls_path, "a", encoding="utf-8") as fh:
        fh.write(json.dumps(argv) + "\n")

with open(state_path, "r", encoding="utf-8") as fh:
    state = json.load(fh)

group, action, *rest = argv
if rest and rest[0] == "--":
    rest = rest[1:]
if len(rest) != 1:
    sys.stderr.write("expected 1 target\n")
    sys.exit(1)
target = rest[0]

if group == "agent":
    agent = next(
        (a for a in state["agents"] if a.get("name") == target or a.get("pane_id") == target),
        None,
    )
    if agent is None:
        sys.stderr.write(f"agent not found: {{target}}\n")
        sys.exit(1)
    pane_id = agent["pane_id"]
    ws_id = agent["workspace_id"]
    for a in state["agents"]:
        a["focused"] = a.get("pane_id") == pane_id
    for p in state["panes"]:
        p["focused"] = p.get("pane_id") == pane_id
    for w in state["workspaces"]:
        w["focused"] = w.get("workspace_id") == ws_id
else:
    ws = next((w for w in state["workspaces"] if w.get("workspace_id") == target), None)
    if ws is None:
        sys.stderr.write(f"workspace not found: {{target}}\n")
        sys.exit(1)
    for w in state["workspaces"]:
        w["focused"] = w.get("workspace_id") == target

tmp = state_path + ".tmp"
with open(tmp, "w", encoding="utf-8") as fh:
    json.dump(state, fh)
os.replace(tmp, state_path)
PY
    exit 0
fi
exec "{real}" "$@"
"#,
        real = real_fake.display(),
    );
    fs::write(&wrapper, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    }
    wrapper
}

fn logged_calls(path: &Path) -> Vec<Vec<String>> {
    if !path.exists() {
        return Vec::new();
    }
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn run_start(
    sandbox: &Sandbox,
    wrapper: &Path,
    cwd: &Path,
    calls_path: &Path,
    args: &[&str],
) -> Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .current_dir(cwd)
        .env("HERDR_BIN_PATH", wrapper)
        .env("MV_FAKE_HERDR_CALLS", calls_path)
        .args(args)
        .output()
        .expect("run built multiverse binary")
}

/// Add an interactive Claude Nexus seat and the built-in `multiverse` hub
/// project (omitting `path` so `mv-config` defaults it to `<state dir>/home`).
fn enable_interactive_nexus_and_hub(sandbox: &Sandbox) -> PathBuf {
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    let claude_home = sandbox.root.join("claude-home");
    fs::create_dir_all(&claude_home).unwrap();
    config.push_str(&format!(
        "\n[accounts.nexus-seat]\nkind = \"claude\"\nconfig_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
         config_dir = '{claude_home}'\npool = \"claude:nexus\"\ncommand = \"claude-nexus\"\n\
         interactive = true\n\n\
         [projects.multiverse]\nshort = \"mv\"\n",
        claude_home = claude_home.display(),
    ));
    fs::write(&config_path, &config).unwrap();
    fs::copy(
        &config_path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
    let hub_home = sandbox.root.join("runtime/home");
    fs::create_dir_all(&hub_home).unwrap();
    hub_home
}

fn state_counts(sandbox: &Sandbox) -> (usize, usize) {
    let state: Value =
        serde_json::from_slice(&fs::read(sandbox.root.join("fake-herdr.json")).unwrap()).unwrap();
    (
        state["workspaces"].as_array().unwrap().len(),
        state["panes"].as_array().unwrap().len(),
    )
}

/// Evidence (1): `cwd` inside a registered project with no open Nexus -> starts
/// that project exactly as `multiverse start <project>` would.
#[test]
fn bare_start_in_registered_project_with_no_nexus_starts_it() {
    let sandbox = Sandbox::new();
    enable_interactive_nexus_and_hub(&sandbox);
    let wrapper = install_focus_aware_fake_herdr(&sandbox);
    let calls_path = sandbox.root.join("calls-start.jsonl");

    // Also prove nested directories inside the project resolve to it.
    let nested = sandbox.project.join("src/nested");
    fs::create_dir_all(&nested).unwrap();

    let output = run_start(&sandbox, &wrapper, &nested, &calls_path, &["start"]);
    assert_code(&output, 0);
    let out = stdout(&output);
    assert!(out.contains("sandbox"), "{out}");
    assert!(out.contains("sandbox-nexu-ne"), "{out}");
    assert!(out.contains("opened 1 of 1"), "{out}");
    assert!(sandbox.project.join(".multiverse/nexus.md").is_file());

    let calls = logged_calls(&calls_path);
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with(&["workspace".into(), "create".into()])),
        "expected workspace create call: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c == &["agent", "rename", "w100:p1", "sandbox-nexu-ne"]
                || (c.len() == 4
                    && c[0] == "agent"
                    && c[1] == "rename"
                    && c[3] == "sandbox-nexu-ne")),
        "expected Nexus agent rename: {calls:?}"
    );
    assert!(
        calls.iter().all(|c| !(c.len() >= 2 && c[1] == "focus")),
        "fresh start must not issue a focus call: {calls:?}"
    );
}

/// Evidence (2): Nexus pane already open -> issues focus call (`agent focus`)
/// and creates no new workspace or pane.
#[test]
fn bare_start_when_nexus_is_already_open_focuses_it_without_opening_a_new_pane() {
    let sandbox = Sandbox::new();
    enable_interactive_nexus_and_hub(&sandbox);
    let wrapper = install_focus_aware_fake_herdr(&sandbox);

    // First start opens the workspace and launches/names the Nexus agent.
    let first_calls = sandbox.root.join("calls-first.jsonl");
    let first = run_start(
        &sandbox,
        &wrapper,
        &sandbox.project,
        &first_calls,
        &["start"],
    );
    assert_code(&first, 0);
    let counts_before = state_counts(&sandbox);

    // Second bare `multiverse start` from inside the project must focus the
    // existing Nexus pane and create no new workspace or pane.
    let second_calls = sandbox.root.join("calls-second.jsonl");
    let second = run_start(
        &sandbox,
        &wrapper,
        &sandbox.project,
        &second_calls,
        &["start"],
    );
    assert_code(&second, 0);
    let out = stdout(&second);
    assert!(out.contains("focused (sandbox-nexu-ne"), "{out}");
    assert!(!out.contains("Configured projects:"), "{out}");

    let calls = logged_calls(&second_calls);
    assert!(
        calls
            .iter()
            .any(|c| c == &["agent", "focus", "sandbox-nexu-ne"]),
        "expected `agent focus sandbox-nexu-ne`, got: {calls:?}"
    );
    assert!(
        calls.iter().all(|c| {
            !(c.starts_with(&["workspace".into(), "create".into()])
                || c.starts_with(&["pane".into(), "split".into()])
                || c.starts_with(&["tab".into(), "create".into()])
                || c.starts_with(&["pane".into(), "run".into()])
                || c.starts_with(&["agent".into(), "start".into()]))
        }),
        "must not create any new workspace, pane, tab, or agent: {calls:?}"
    );
    assert_eq!(
        state_counts(&sandbox),
        counts_before,
        "workspace and pane counts must not grow"
    );
}

/// Evidence (2b): workspace already open when no interactive seat is configured
/// -> issues `workspace focus <workspace_id>` and creates no new pane.
#[test]
fn bare_start_when_open_without_interactive_seat_focuses_workspace() {
    let sandbox = Sandbox::new();
    let wrapper = install_focus_aware_fake_herdr(&sandbox);

    let first_calls = sandbox.root.join("calls-first.jsonl");
    let first = run_start(
        &sandbox,
        &wrapper,
        &sandbox.project,
        &first_calls,
        &["start"],
    );
    assert_code(&first, 0);
    let counts_before = state_counts(&sandbox);

    let second_calls = sandbox.root.join("calls-second.jsonl");
    let second = run_start(
        &sandbox,
        &wrapper,
        &sandbox.project,
        &second_calls,
        &["start"],
    );
    assert_code(&second, 0);
    let out = stdout(&second);
    assert!(out.contains("focused (workspace "), "{out}");

    let calls = logged_calls(&second_calls);
    assert!(
        calls
            .iter()
            .any(|c| c.len() == 3 && c[0] == "workspace" && c[1] == "focus"),
        "expected `workspace focus <id>`, got: {calls:?}"
    );
    assert!(
        calls
            .iter()
            .all(|c| !c.starts_with(&["workspace".into(), "create".into()])),
        "must not create another workspace: {calls:?}"
    );
    assert_eq!(state_counts(&sandbox), counts_before);
}

/// Evidence (3): `cwd` in the multiverse hub home dir (`<state dir>/home`, when
/// `[projects.multiverse]` omits `path`) resolves to the `multiverse` hub
/// project: starts it when closed, and focuses its Nexus pane when already open.
#[test]
fn bare_start_in_hub_home_starts_then_focuses_hub() {
    let sandbox = Sandbox::new();
    let hub_home = enable_interactive_nexus_and_hub(&sandbox);
    let wrapper = install_focus_aware_fake_herdr(&sandbox);

    // Closed hub -> starts `multiverse` hub.
    let first_calls = sandbox.root.join("calls-hub-first.jsonl");
    let first = run_start(&sandbox, &wrapper, &hub_home, &first_calls, &["start"]);
    assert_code(&first, 0);
    let first_out = stdout(&first);
    assert!(first_out.contains("multiverse"), "{first_out}");
    assert!(first_out.contains("mv-nexu-ne"), "{first_out}");
    assert!(first_out.contains("opened 1 of 1"), "{first_out}");
    assert!(hub_home.join(".multiverse/nexus.md").is_file());
    assert!(!sandbox.project.join(".multiverse/nexus.md").exists());

    let counts_before = state_counts(&sandbox);

    // Open hub -> focuses `mv-nexu-ne`, no new pane.
    let second_calls = sandbox.root.join("calls-hub-second.jsonl");
    let second = run_start(&sandbox, &wrapper, &hub_home, &second_calls, &["start"]);
    assert_code(&second, 0);
    let second_out = stdout(&second);
    assert!(second_out.contains("focused (mv-nexu-ne"), "{second_out}");

    let calls = logged_calls(&second_calls);
    assert!(
        calls.iter().any(|c| c == &["agent", "focus", "mv-nexu-ne"]),
        "expected `agent focus mv-nexu-ne`, got: {calls:?}"
    );
    assert!(
        calls.iter().all(|c| {
            !(c.starts_with(&["workspace".into(), "create".into()])
                || c.starts_with(&["pane".into(), "split".into()])
                || c.starts_with(&["tab".into(), "create".into()])
                || c.starts_with(&["plugin".into(), "pane".into(), "open".into()]))
        }),
        "focusing an open hub must not open new workspaces/panes/tabs: {calls:?}"
    );
    assert_eq!(state_counts(&sandbox), counts_before);
}

/// Evidence (4): `cwd` matching no registered project keeps today's
/// configured-projects listing and adds a one-line hint, exiting 1 without
/// starting or focusing anything.
#[test]
fn bare_start_in_unknown_cwd_lists_projects_with_hint() {
    let sandbox = Sandbox::new();
    enable_interactive_nexus_and_hub(&sandbox);
    let wrapper = install_focus_aware_fake_herdr(&sandbox);
    let outside = sandbox.root.join("unregistered-dir");
    fs::create_dir_all(&outside).unwrap();
    let calls_path = sandbox.root.join("calls-outside.jsonl");

    let output = run_start(&sandbox, &wrapper, &outside, &calls_path, &["start"]);
    assert_code(&output, 1);
    let out = stdout(&output);
    assert!(out.contains("Configured projects:"), "{out}");
    assert!(out.contains("sandbox") && out.contains("not open"), "{out}");
    assert!(out.contains("recipient"), "{out}");
    assert!(out.contains("multiverse"), "{out}");
    assert!(
        out.contains("name the projects to start, or use --all"),
        "{out}"
    );
    assert!(
        out.contains("hint: run `multiverse start` from inside a registered project"),
        "{out}"
    );

    let calls = logged_calls(&calls_path);
    assert!(
        calls
            .iter()
            .all(|c| { c == &["workspace", "list"] || c == &["pane", "list"] }),
        "unknown cwd must only list, never create or focus: {calls:?}"
    );
}
