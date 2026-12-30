//! `multiverse upgrade-prep` and `multiverse down --for-upgrade` (card
//! `20261204-b-a5fa56`, slice 2 of card `e5a941`): end-to-end tests against
//! the real built `multiverse` binary and the repository's `fake-herdr`, in
//! isolated config/state/HOME (`support::Sandbox`) — never the live fleet.
//!
//! Run with `cargo test -p mv-cli --test lifecycle_upgrade_prep --locked`.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use mv_state::activity::HUB_PROJECT_NAME;
use mv_state::lifecycle::{self as manifest_store, ManifestState, PassdownState};
use mv_state::queue_store::{self, QueueStore, Ticket};
use mv_state::worktrees::Worktrees;
use serde_json::Value;
use support::{assert_code, stderr, stdout, Sandbox};

/// Configure an interactive seat plus optional extra projects (`alpha`, `beta`,
/// `gamma`, `zebra`, `hub`) inside `sandbox`, returning their paths.
fn configure_fleet(sandbox: &Sandbox, extra_projects: &[&str]) -> Vec<(String, PathBuf)> {
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str(&format!(
        "\n[accounts.nexus-seat]\nkind = \"codex\"\nconfig_dir_var = \"CODEX_HOME\"\nconfig_dir = '{codex_home}'\npool = \"codex:nexus\"\ninteractive = true\n",
        codex_home = sandbox.root.join("codex-home").display(),
    ));

    let mut created = Vec::new();
    for &name in extra_projects {
        let dir = sandbox.root.join(format!("proj-{name}"));
        fs::create_dir_all(&dir).unwrap();
        let mut git = sandbox.command("git");
        git.current_dir(&dir).args(["init", "-q", "-b", "main"]);
        assert_code(&git.output().unwrap(), 0);
        fs::write(dir.join("README.md"), format!("{name} fixture\n")).unwrap();
        let mut git = sandbox.command("git");
        git.current_dir(&dir).args(["add", "README.md"]);
        assert_code(&git.output().unwrap(), 0);
        let mut git = sandbox.command("git");
        git.current_dir(&dir).args([
            "-c",
            "user.name=Integration Test",
            "-c",
            "user.email=integration@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ]);
        assert_code(&git.output().unwrap(), 0);

        config.push_str(&format!(
            "\n[projects.{name}]\npath = '{path}'\n",
            path = dir.display()
        ));
        created.push((name.to_string(), dir));
    }

    fs::write(&config_path, &config).unwrap();
    fs::copy(
        &config_path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
    created
}

fn state_dir(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("runtime")
}

#[test]
fn upgrade_prep_corrupt_manifest_names_path_and_recovery_without_rewriting() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.canonicalize().unwrap();
    let path = manifest_store::manifest_path(&root.join("runtime"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes = b"{truncated";
    fs::write(&path, bytes).unwrap();

    let output = sandbox.cli(&["upgrade-prep"]);
    assert_code(&output, 1);
    let message = stderr(&output);
    assert!(message.contains(&format!(
        "inspect {}; to abandon the pending resume and start fresh, move it aside (projects already wrapped stay wrapped; re-run `multiverse up <project>` to bring each back)",
        path.display()
    )), "{message}");
    assert!(
        message.contains("ordinary autostart selection"),
        "{message}"
    );
    assert!(
        message.contains("does not clear an upgrade-prep halt"),
        "{message}"
    );
    assert!(
        message.contains("This abandons the recorded fleet resume selection, order, progress, and halt ownership"),
        "{message}"
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert!(!halt_file(&sandbox).exists());
}

#[test]
fn manifest_version_and_file_type_refusals_name_path_and_recovery() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.canonicalize().unwrap();
    let path = manifest_store::manifest_path(&root.join("runtime"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();

    for version in [0, 99] {
        let bytes = format!(r#"{{"schema_version":{version}}}"#);
        fs::write(&path, &bytes).unwrap();
        for command in ["up", "upgrade-prep"] {
            let output = sandbox.cli(&[command]);
            assert_code(&output, 1);
            let message = stderr(&output);
            assert!(message.contains(path.to_str().unwrap()), "{message}");
            assert!(message.contains("move it aside"), "{message}");
            assert!(
                message.contains("unsupported lifecycle manifest schema_version"),
                "{message}"
            );
            assert_eq!(
                message.contains("written by a newer multiverse; upgrade, or move it aside"),
                version > 1,
                "{message}"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes.as_bytes());
        }
    }
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    for command in ["up", "upgrade-prep"] {
        let output = sandbox.cli(&[command]);
        assert_code(&output, 1);
        let message = stderr(&output);
        assert!(message.contains(path.to_str().unwrap()), "{message}");
        assert!(message.contains("move it aside"), "{message}");
        assert!(path.is_dir());
    }

    #[cfg(unix)]
    {
        fs::remove_dir(&path).unwrap();
        let target = root.join("manifest-target.json");
        let bytes = b"{truncated";
        fs::write(&target, bytes).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        for command in ["up", "upgrade-prep"] {
            let output = sandbox.cli(&[command]);
            assert_code(&output, 1);
            let message = stderr(&output);
            assert!(message.contains(path.to_str().unwrap()), "{message}");
            assert!(message.contains("move it aside"), "{message}");
            assert!(fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(fs::read(&target).unwrap(), bytes);
        }
    }
}

fn halt_file(sandbox: &Sandbox) -> PathBuf {
    state_dir(sandbox).join("halt")
}

fn fake_state_path(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("fake-herdr.json")
}

fn read_fake_state(sandbox: &Sandbox) -> Value {
    serde_json::from_slice(&fs::read(fake_state_path(sandbox)).unwrap())
        .expect("MV_FAKE_HERDR_STATE must be JSON")
}

fn write_fake_state(sandbox: &Sandbox, state: &Value) {
    fs::write(fake_state_path(sandbox), serde_json::to_vec(state).unwrap()).unwrap();
}

fn set_agent_status(sandbox: &Sandbox, agent_name: &str, status: &str) {
    let mut state = read_fake_state(sandbox);
    let agent = state["agents"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|agent| agent["name"].as_str() == Some(agent_name))
        .unwrap_or_else(|| panic!("no agent named {agent_name} in fake Herdr state"));
    agent["agent_status"] = Value::String(status.to_string());
    write_fake_state(sandbox, &state);
}

fn add_worker_agent(sandbox: &Sandbox, workspace_label: &str, cwd: &Path, name: &str) {
    let state = read_fake_state(sandbox);
    let workspace_id = state["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|ws| ws["label"].as_str() == Some(workspace_label))
        .unwrap_or_else(|| panic!("workspace {workspace_label:?} must be open"))["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let parent_pane = state["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["workspace_id"].as_str() == Some(workspace_id.as_str()))
        .expect("workspace must have a pane")["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let split = sandbox.herdr(&[
        "pane",
        "split",
        "--pane",
        &parent_pane,
        "--direction",
        "right",
        "--cwd",
        cwd.to_str().unwrap(),
    ]);
    let split_json: Value =
        serde_json::from_slice(&split.stdout).expect("fake herdr pane split returns JSON");
    let pane_id = split_json["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    sandbox.herdr(&[
        "agent", "start", name, "--kind", "codex", "--pane", &pane_id,
    ]);
}

fn workspace_is_open(sandbox: &Sandbox, label: &str) -> bool {
    let state = read_fake_state(sandbox);
    state["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|ws| ws["label"].as_str() == Some(label))
}

fn workspace_id_for(sandbox: &Sandbox, label: &str) -> String {
    let state = read_fake_state(sandbox);
    state["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|ws| ws["label"].as_str() == Some(label))
        .unwrap_or_else(|| panic!("workspace {label:?} must be open"))["workspace_id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Look up the real `fake-herdr` executable path that `Sandbox` already builds
/// and exposes via `HERDR_BIN_PATH`.
fn fake_herdr_bin(sandbox: &Sandbox) -> PathBuf {
    let cmd = sandbox.command("true");
    cmd.get_envs()
        .find_map(|(k, v)| (k == "HERDR_BIN_PATH").then(|| PathBuf::from(v.unwrap())))
        .expect("Sandbox must always set HERDR_BIN_PATH")
}

/// Write a POSIX `sh` wrapper around `fake-herdr` that:
/// - logs every `agent prompt` call along with whether `<state_dir>/halt` and
///   `<state_dir>/lifecycle/upgrade-resume.json` ALREADY existed at that exact
///   instant;
/// - logs every `workspace close` call;
/// - for each project in `auto_wrap_dirs`, writes a valid `PASSDOWN.md` and
///   `passdown.state = wrapped` when that project's Nexus is prompted
///   (matched by the Nexus agent's `cwd` in `fake-herdr.json`), simulating a
///   real Nexus completing its wrap.
fn write_observing_herdr_wrapper(
    sandbox: &Sandbox,
    script_name: &str,
    log_path: &Path,
    auto_wrap_dirs: &[&Path],
) -> PathBuf {
    let real_herdr = fake_herdr_bin(sandbox);
    let state_json = fake_state_path(sandbox);
    let halt = halt_file(sandbox);
    let manifest = manifest_store::manifest_path(&state_dir(sandbox));

    let wrap_list = auto_wrap_dirs
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    let wrap_list_file = sandbox.root.join(format!("{script_name}.wrap-dirs"));
    fs::write(&wrap_list_file, format!("{wrap_list}\n")).unwrap();

    let script_path = sandbox.root.join(script_name);
    let script = format!(
        r###"#!/bin/sh
set -eu
LOG="{log}"
STATE="{state}"
HALT="{halt}"
MANIFEST="{manifest}"
WRAP_LIST="{wrap_list}"

if [ "${{1:-}}" = "agent" ] && [ "${{2:-}}" = "prompt" ]; then
  AGENT="${{3:-}}"
  if [ "$AGENT" = "--" ]; then
    AGENT="${{4:-}}"
  fi
  HALT_EXISTS=0
  HALT_PREFIX=0
  if [ -f "$HALT" ]; then
    HALT_EXISTS=1
    if grep -q "fleet upgrade-prep:" "$HALT"; then
      HALT_PREFIX=1
    fi
  fi
  MANIFEST_EXISTS=0
  if [ -f "$MANIFEST" ]; then
    MANIFEST_EXISTS=1
  fi
  python3 - "$STATE" "$AGENT" "$WRAP_LIST" "$LOG" "$HALT_EXISTS" "$HALT_PREFIX" "$MANIFEST_EXISTS" "$@" <<'PY'
import json, os, subprocess, sys

state_path, agent_name, wrap_list_path, log_path, h_ex, h_pre, m_ex = sys.argv[1:8]
with open(state_path, "r", encoding="utf-8") as fh:
    state = json.load(fh)

cwd = ""
for agent in state.get("agents", []):
    if agent.get("name") == agent_name:
        cwd = agent.get("cwd", "")
        break

if not cwd:
    for pane in state.get("panes", []):
        if pane.get("label") == agent_name:
            cwd = pane.get("cwd", "")
            break

with open(log_path, "a", encoding="utf-8") as fh:
    fh.write(f"prompt|agent={{agent_name}}|cwd={{cwd}}|halt_exists={{h_ex}}|halt_prefix={{h_pre}}|manifest_exists={{m_ex}}\n")

with open(wrap_list_path, "r", encoding="utf-8") as fh:
    wrap_dirs = [os.path.realpath(line.strip()) for line in fh if line.strip()]

if cwd and os.path.realpath(cwd) in wrap_dirs:
    mv_dir = os.path.join(cwd, ".multiverse")
    os.makedirs(mv_dir, exist_ok=True)
    scenario = os.environ.get("MV_PROD_SCENARIO")
    if scenario:
        prompt_args = sys.argv[8:]
        prompt = prompt_args[4] if prompt_args[2] == "--" else prompt_args[3]
        with open(os.environ["MV_PROD_PROMPTS"], "a") as prompts:
            prompts.write(json.dumps(dict(cwd=cwd, prompt=prompt)) + "\n")
        with open(os.environ["MV_PROD_MANIFEST"]) as manifest_file:
            current = json.load(manifest_file)
        project = next(p for p in current["projects"] if os.path.realpath(p["path"]) == os.path.realpath(cwd))
        if project["prod_stop"]["requested"] and scenario != "missing":
            receipt = dict(attempt=current["created_at"], backup_verified=False, stopped=False)
            command = os.environ["MV_PROD_COMMAND"]
            if subprocess.run([command, "backup"]).returncode == 0:
                receipt["backup_verified"] = True
                receipt_path = os.path.join(mv_dir, "upgrade-prod-result.json")
                with open(receipt_path, "w") as report:
                    json.dump(receipt, report)
                if scenario != "destructive":
                    receipt["stopped"] = subprocess.run([command, "compose", "down"]).returncode == 0
            if scenario == "stale":
                receipt["attempt"] = "previous-attempt"
            with open(os.path.join(mv_dir, "upgrade-prod-result.json"), "w") as report:
                json.dump(receipt, report)
    with open(os.path.join(mv_dir, "PASSDOWN.md"), "w", encoding="utf-8") as fh:
        fh.write("## STATE\nWrapped cleanly.\n")
    with open(os.path.join(mv_dir, "passdown.state"), "w", encoding="utf-8") as fh:
        fh.write("wrapped\n")
PY
elif [ "${{1:-}}" = "workspace" ] && [ "${{2:-}}" = "close" ]; then
  printf 'close|ws=%s\n' "${{3:-}}" >> "$LOG"
fi

exec "{real}" "$@"
"###,
        log = log_path.display(),
        state = state_json.display(),
        halt = halt.display(),
        manifest = manifest.display(),
        wrap_list = wrap_list_file.display(),
        real = real_herdr.display(),
    );
    fs::write(&script_path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    script_path
}

fn cli_with_herdr(sandbox: &Sandbox, herdr_bin: &Path, args: &[&str]) -> Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", herdr_bin)
        .args(args)
        .output()
        .expect("run built multiverse binary with wrapper")
}

/// Observe launch order and simulate BRING-UP acknowledgements after the real
/// fake-Herdr accepts each seed prompt. The confirmation list can change on retry.
fn write_resume_wrapper(sandbox: &Sandbox, confirm: &[&Path]) -> (PathBuf, PathBuf, PathBuf) {
    let wrapper = sandbox.root.join("resume-herdr.sh");
    let events = sandbox.root.join("resume-events.jsonl");
    let confirmations = sandbox.root.join("resume-confirmations.json");
    fs::write(&confirmations, serde_json::to_vec(confirm).unwrap()).unwrap();
    let script = format!(
        r#"#!/bin/sh
exec python3 - "$@" <<'PY'
import json, os, subprocess, sys
from pathlib import Path
args = sys.argv[1:]
manifest = Path({manifest})
halt = Path({halt})
events = Path({events})
if args[:2] == ['workspace', 'create']:
    name = args[args.index('--label') + 1]
    snapshot = json.loads(manifest.read_text())
    with events.open('a') as log:
        log.write(json.dumps(dict(project=name, state=snapshot['state'],
                                  halt=halt.exists())) + '\n')
    if name == os.environ.get('MV_RESUME_FAIL_CREATE'):
        sys.exit(1)
result = subprocess.run([{real}] + args)
if result.returncode == 0 and args[:2] == ['agent', 'prompt']:
    name = args[3] if args[2] == '--' else args[2]
    state = json.loads(Path({fake_state}).read_text())
    cwd = next((a.get('cwd') for a in state['agents'] if a['name'] == name), None)
    if not cwd:
        cwd = next((p.get('cwd') for p in state['panes'] if p.get('label') == name), None)
    if cwd in json.loads(Path({confirmations}).read_text()):
        Path(cwd, '.multiverse/passdown.state').write_text('up\n')
sys.exit(result.returncode)
PY
"#,
        manifest =
            serde_json::to_string(&manifest_store::manifest_path(&state_dir(sandbox))).unwrap(),
        halt = serde_json::to_string(&halt_file(sandbox)).unwrap(),
        events = serde_json::to_string(&events).unwrap(),
        real = serde_json::to_string(&fake_herdr_bin(sandbox)).unwrap(),
        fake_state = serde_json::to_string(&fake_state_path(sandbox)).unwrap(),
        confirmations = serde_json::to_string(&confirmations).unwrap(),
    );
    fs::write(&wrapper, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    }
    (wrapper, events, confirmations)
}

fn prepare_for_resume(sandbox: &Sandbox, names: &[&str], paths: &[&Path]) -> Vec<(String, String)> {
    sandbox.herdr(&["workspace", "close", "w52"]);
    let mut start = vec!["start"];
    start.extend_from_slice(names);
    assert_code(&sandbox.cli(&start), 0);
    let workspaces = names
        .iter()
        .map(|name| (name.to_string(), workspace_id_for(sandbox, name)))
        .collect();
    let wrapper = write_observing_herdr_wrapper(
        sandbox,
        "resume-prep.sh",
        &sandbox.root.join("resume-prep.log"),
        paths,
    );
    let mut prep = vec!["upgrade-prep", "--timeout", "5"];
    prep.extend_from_slice(names);
    assert_code(&cli_with_herdr(sandbox, &wrapper, &prep), 0);
    workspaces
}

fn resume_events(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn upgrade_resume_bare_up_opens_only_recorded_autostart_projects_hub_first() {
    let sandbox = Sandbox::new();
    let extra = configure_fleet(
        &sandbox,
        &["alpha", HUB_PROJECT_NAME, "zebra", "omitted", "closed"],
    );
    let alpha = &extra[0].1;
    let hub = &extra[1].1;
    let zebra = &extra[2].1;
    let workspaces = prepare_for_resume(
        &sandbox,
        &["alpha", HUB_PROJECT_NAME, "zebra"],
        &[alpha, hub, zebra],
    );
    // A selected, already-wrapped project that was closed before prep is
    // recorded but must not be reopened. Exercise prep's real snapshot path.
    let closed = &extra[4].1;
    fs::create_dir_all(closed.join(".multiverse")).unwrap();
    fs::write(closed.join(".multiverse/PASSDOWN.md"), "Already down\n").unwrap();
    fs::write(closed.join(".multiverse/passdown.state"), "wrapped\n").unwrap();
    assert_code(
        &sandbox.cli(&[
            "upgrade-prep",
            "alpha",
            HUB_PROJECT_NAME,
            "zebra",
            "closed",
            "--timeout",
            "1",
        ]),
        0,
    );
    // Config changes must not turn resume back into start --all. Even a
    // previously open project is skipped if autostart has since been disabled.
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        config.replace("[projects.zebra]", "[projects.zebra]\nautostart = false"),
    )
    .unwrap();
    let (wrapper, events, _) = write_resume_wrapper(&sandbox, &[alpha, hub]);
    let before = sandbox.snapshot();
    let preview = cli_with_herdr(&sandbox, &wrapper, &["up", "--dry-run"]);
    assert_code(&preview, 0);
    assert!(stdout(&preview).contains("would start: multiverse, alpha"));
    assert_eq!(sandbox.snapshot(), before, "dry-run writes nothing");

    let output = cli_with_herdr(&sandbox, &wrapper, &["up", "--timeout", "1"]);
    assert_code(&output, 0);
    let events = resume_events(&events);
    assert_eq!(
        events
            .iter()
            .map(|e| e["project"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [HUB_PROJECT_NAME, "alpha"]
    );
    assert!(events
        .iter()
        .all(|e| e["halt"] == true && e["state"] == "resuming"));
    assert!(workspace_is_open(&sandbox, HUB_PROJECT_NAME));
    assert!(workspace_is_open(&sandbox, "alpha"));
    for name in ["zebra", "omitted", "closed", "sandbox", "recipient"] {
        assert!(!workspace_is_open(&sandbox, name), "must not open {name}");
    }
    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(manifest.state, ManifestState::Consumed);
    assert_eq!(manifest.projects[0].passdown.state, PassdownState::Up);
    assert!(!halt_file(&sandbox).exists());
    // A consumed manifest no longer constrains ordinary startup.
    let ordinary = sandbox.cli(&["up", "--dry-run"]);
    assert_code(&ordinary, 0);
    assert!(stdout(&ordinary).contains("omitted"));
    let prep = fs::read_to_string(sandbox.root.join("resume-prep.log")).unwrap();
    let closes: Vec<_> = prep
        .lines()
        .filter(|line| line.starts_with("close|"))
        .collect();
    assert_eq!(closes.len(), 3);
    let hub_ws = &workspaces
        .iter()
        .find(|(name, _)| name == HUB_PROJECT_NAME)
        .unwrap()
        .1;
    assert_eq!(closes.last().unwrap(), &format!("close|ws={hub_ws}"));
}

#[test]
fn upgrade_resume_falsifier() {
    let sandbox = Sandbox::new();
    let extra = configure_fleet(&sandbox, &["alpha", HUB_PROJECT_NAME, "beta", "omitted"]);
    let alpha = &extra[0].1;
    let hub = &extra[1].1;
    let beta = &extra[2].1;
    let workspaces = prepare_for_resume(
        &sandbox,
        &["beta", "alpha", HUB_PROJECT_NAME],
        &[beta, alpha, hub],
    );
    let prep = fs::read_to_string(sandbox.root.join("resume-prep.log")).unwrap();
    let hub_ws = &workspaces
        .iter()
        .find(|(name, _)| name == HUB_PROJECT_NAME)
        .unwrap()
        .1;
    assert_eq!(
        prep.lines().rfind(|line| line.starts_with("close|")),
        Some(format!("close|ws={hub_ws}").as_str())
    );
    let original_halt = fs::read(halt_file(&sandbox)).unwrap();
    let (wrapper, events, _) = write_resume_wrapper(&sandbox, &[alpha, hub, beta]);
    let failed = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .env("HERDR_BIN_PATH", &wrapper)
        .env("MV_RESUME_FAIL_CREATE", "alpha")
        .args(["up", "--timeout", "0.01"])
        .output()
        .unwrap();
    let first = resume_events(&events);
    assert_eq!(
        first
            .iter()
            .map(|event| event["project"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [HUB_PROJECT_NAME, "alpha", "beta"],
        "resume must use hub-first ordering even when config sorts alpha/beta first"
    );
    assert_code(&failed, 1);
    assert_eq!(fs::read(halt_file(&sandbox)).unwrap(), original_halt);
    assert_eq!(
        manifest_store::load(&state_dir(&sandbox))
            .unwrap()
            .unwrap()
            .state,
        ManifestState::Failed
    );
    assert!(!workspace_is_open(&sandbox, "omitted"));

    // Replace the prep-owned halt between failed resume and retry. Reusing its
    // reason must not make an operator's replacement ours to clear.
    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    let replacement = serde_json::to_vec(&serde_json::json!({
        "reason": manifest.fleet.halt_reason,
        "since": "2020-01-01T00:00:00Z"
    }))
    .unwrap();
    fs::write(halt_file(&sandbox), &replacement).unwrap();
    let retry = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .env("HERDR_BIN_PATH", &wrapper)
        .args(["up", "--timeout", "1"])
        .output()
        .unwrap();
    assert_code(&retry, 0);
    assert_eq!(fs::read(halt_file(&sandbox)).unwrap(), replacement);
    assert_eq!(
        manifest_store::load(&state_dir(&sandbox))
            .unwrap()
            .unwrap()
            .state,
        ManifestState::Consumed
    );
    let all = resume_events(&events);
    assert_eq!(
        all.iter()
            .map(|event| event["project"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [HUB_PROJECT_NAME, "alpha", "beta", "alpha"],
        "retry must reuse confirmed workspaces and open only the failed recorded project"
    );
    assert!(all
        .iter()
        .all(|event| event["halt"] == true && event["state"] == "resuming"));
    assert!(!workspace_is_open(&sandbox, "omitted"));
}

#[test]
fn upgrade_resume_hub_timeout_blocks_other_starts_and_interrupted_resume_retries() {
    let sandbox = Sandbox::new();
    let extra = configure_fleet(&sandbox, &["alpha", HUB_PROJECT_NAME]);
    let alpha = &extra[0].1;
    let hub = &extra[1].1;
    prepare_for_resume(&sandbox, &["alpha", HUB_PROJECT_NAME], &[alpha, hub]);
    let halt = fs::read(halt_file(&sandbox)).unwrap();
    let (wrapper, events, _) = write_resume_wrapper(&sandbox, &[alpha]);
    assert_code(
        &cli_with_herdr(&sandbox, &wrapper, &["up", "--timeout", "0.01"]),
        1,
    );
    assert_eq!(fs::read(halt_file(&sandbox)).unwrap(), halt);
    assert!(!workspace_is_open(&sandbox, "alpha"));
    assert_eq!(resume_events(&events).len(), 1);
    assert_eq!(resume_events(&events)[0]["project"], HUB_PROJECT_NAME);
    // Simulate a Nexus finishing after the CLI timed out, and a CLI process
    // interrupted while the manifest still said resuming.
    fs::write(hub.join(".multiverse/passdown.state"), "up\n").unwrap();
    let mut manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    manifest.state = ManifestState::Resuming;
    manifest_store::save(&state_dir(&sandbox), &manifest).unwrap();
    assert_code(
        &cli_with_herdr(&sandbox, &wrapper, &["up", "--timeout", "1"]),
        0,
    );
    assert_eq!(resume_events(&events).len(), 2);
    assert!(!halt_file(&sandbox).exists());
}

#[test]
fn upgrade_resume_invalid_manifest_or_config_refuses_before_any_writes() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    prepare_for_resume(&sandbox, &["sandbox"], &[&sandbox.project]);
    let path = manifest_store::manifest_path(&state_dir(&sandbox));
    let original = fs::read(&path).unwrap();
    let original_manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    let explicit = sandbox.cli(&["up", "sandbox", "--dry-run"]);
    assert_code(&explicit, 0);
    assert_eq!(fs::read(&path).unwrap(), original);
    for defect in [
        "corrupt",
        "project-path",
        "config-path",
        "preparing",
        "failed-prep",
    ] {
        let mut manifest = original_manifest.clone();
        match defect {
            "corrupt" => fs::write(&path, b"{broken manifest").unwrap(),
            "project-path" => {
                manifest.projects[0].path = sandbox.recipient.to_string_lossy().into_owned();
                manifest_store::save(&state_dir(&sandbox), &manifest).unwrap();
            }
            "config-path" => {
                manifest.config_path = sandbox
                    .root
                    .join("other-config.toml")
                    .to_string_lossy()
                    .into_owned();
                manifest_store::save(&state_dir(&sandbox), &manifest).unwrap();
            }
            "preparing" => {
                manifest.state = ManifestState::Preparing;
                manifest_store::save(&state_dir(&sandbox), &manifest).unwrap();
            }
            "failed-prep" => {
                manifest.state = ManifestState::Failed;
                manifest.projects[0].failure = Some("busy agent prevented close".to_string());
                manifest_store::save(&state_dir(&sandbox), &manifest).unwrap();
            }
            _ => unreachable!(),
        }
        let before = sandbox.snapshot();
        for args in [vec!["up", "--timeout", "0.01"], vec!["up", "--dry-run"]] {
            assert_code(&sandbox.cli(&args), 1);
            assert_eq!(
                sandbox.snapshot(),
                before,
                "must refuse {defect} without writes"
            );
        }
    }
}

#[test]
fn upgrade_resume_partial_failure_keeps_halt_and_retries_without_duplicate_workspaces() {
    let sandbox = Sandbox::new();
    let extra = configure_fleet(&sandbox, &["alpha", HUB_PROJECT_NAME]);
    let alpha = &extra[0].1;
    let hub = &extra[1].1;
    prepare_for_resume(&sandbox, &["alpha", HUB_PROJECT_NAME], &[alpha, hub]);
    let original_halt = fs::read(halt_file(&sandbox)).unwrap();
    let (wrapper, events, _) = write_resume_wrapper(&sandbox, &[alpha, hub]);
    let failed = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &wrapper)
        .env("MV_RESUME_FAIL_CREATE", "alpha")
        .args(["up", "--timeout", "0.01"])
        .output()
        .unwrap();
    assert_code(&failed, 1);
    assert_eq!(fs::read(halt_file(&sandbox)).unwrap(), original_halt);
    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(manifest.state, ManifestState::Failed);
    assert!(manifest
        .projects
        .iter()
        .find(|p| p.name == "alpha")
        .unwrap()
        .failure
        .is_some());
    assert_eq!(
        manifest
            .projects
            .iter()
            .find(|p| p.hub)
            .unwrap()
            .passdown
            .state,
        PassdownState::Up
    );
    let hub_ws = workspace_id_for(&sandbox, HUB_PROJECT_NAME);
    assert_code(
        &cli_with_herdr(&sandbox, &wrapper, &["up", "--timeout", "1"]),
        0,
    );
    assert_eq!(workspace_id_for(&sandbox, HUB_PROJECT_NAME), hub_ws);
    assert_eq!(
        resume_events(&events)
            .iter()
            .filter(|e| e["project"] == HUB_PROJECT_NAME)
            .count(),
        1
    );
    assert_eq!(
        manifest_store::load(&state_dir(&sandbox))
            .unwrap()
            .unwrap()
            .state,
        ManifestState::Consumed
    );
    assert!(!halt_file(&sandbox).exists());
}

#[test]
fn upgrade_resume_requires_explicit_up_even_when_passdown_is_missing() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    prepare_for_resume(&sandbox, &["sandbox"], &[&sandbox.project]);
    fs::remove_file(sandbox.project.join(".multiverse/PASSDOWN.md")).unwrap();
    let halt = fs::read(halt_file(&sandbox)).unwrap();
    let output = sandbox.cli(&["up", "--timeout", "0.01"]);
    assert_code(&output, 1);
    assert_eq!(fs::read(halt_file(&sandbox)).unwrap(), halt);
    assert_eq!(
        manifest_store::load(&state_dir(&sandbox))
            .unwrap()
            .unwrap()
            .state,
        ManifestState::Failed
    );
}

#[test]
fn upgrade_resume_preserves_operator_and_replacement_halts() {
    for replacement in [
        None,
        Some("maintenance"),
        Some("fleet upgrade-prep: operator requested"),
    ] {
        let sandbox = Sandbox::new();
        configure_fleet(&sandbox, &[]);
        if replacement.is_none() {
            assert_code(
                &sandbox.cli(&["halt", "on", "--reason", "operator maintenance"]),
                0,
            );
        }
        prepare_for_resume(&sandbox, &["sandbox"], &[&sandbox.project]);
        if let Some(reason) = replacement {
            // Same reason, different timestamp is still a replacement halt.
            fs::write(
                halt_file(&sandbox),
                serde_json::to_vec(&serde_json::json!({
                    "reason": reason, "since": "2020-01-01T00:00:00Z"
                }))
                .unwrap(),
            )
            .unwrap();
        }
        let halt = fs::read(halt_file(&sandbox)).unwrap();
        let (wrapper, _, _) = write_resume_wrapper(&sandbox, &[&sandbox.project]);
        assert_code(
            &cli_with_herdr(&sandbox, &wrapper, &["up", "--timeout", "1"]),
            0,
        );
        assert_eq!(fs::read(halt_file(&sandbox)).unwrap(), halt);
        assert_eq!(
            manifest_store::load(&state_dir(&sandbox))
                .unwrap()
                .unwrap()
                .state,
            ManifestState::Consumed
        );
    }
}

// ---------------------------------------------------------------------
// 1. Dry run is strictly write-free (both `upgrade-prep` and `down --for-upgrade`).
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_and_down_for_upgrade_dry_run_are_write_free() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);

    let before = sandbox.snapshot();

    let prep = sandbox.cli(&["upgrade-prep", "--project", "sandbox", "--dry-run"]);
    assert_code(&prep, 0);
    let prep_out = stdout(&prep);
    assert!(
        prep_out.contains("would halt: fleet upgrade-prep:"),
        "{prep_out}"
    );
    assert!(prep_out.contains("would write manifest:"), "{prep_out}");
    assert!(prep_out.contains("would wrap"), "{prep_out}");
    assert!(
        !prep_out.contains("Safe to shut down"),
        "dry-run must never claim safe shutdown: {prep_out}"
    );
    assert_eq!(
        sandbox.snapshot(),
        before,
        "upgrade-prep --dry-run must leave the sandbox filesystem byte-for-byte unchanged"
    );

    let alias = sandbox.cli(&["down", "--for-upgrade", "--dry-run", "sandbox"]);
    assert_code(&alias, 0);
    let alias_out = stdout(&alias);
    assert!(
        alias_out.contains("would halt: fleet upgrade-prep:"),
        "{alias_out}"
    );
    assert!(
        !alias_out.contains("Safe to shut down"),
        "down --for-upgrade --dry-run must never claim safe shutdown: {alias_out}"
    );
    assert_eq!(
        sandbox.snapshot(),
        before,
        "down --for-upgrade --dry-run must leave the sandbox filesystem byte-for-byte unchanged"
    );
}

// ---------------------------------------------------------------------
// 2. Halt is set (and manifest written as preparing) BEFORE any wrap prompt,
//    then manifest transitions to ready (mode 0600) and prints the exact
//    safe-to-shut-down line.
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_sets_halt_before_any_prompt_and_writes_ready_manifest() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);

    let log_path = sandbox.root.join("herdr-events.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "observe-halt-before-prompt.sh",
        &log_path,
        &[sandbox.project.as_path()],
    );

    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &["upgrade-prep", "--project", "sandbox", "--timeout", "5"],
    );
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(
        text.contains("Safe to shut down / upgrade now"),
        "completed prep must print exact safe-to-shut-down line: {text}"
    );
    assert!(
        !workspace_is_open(&sandbox, "sandbox"),
        "completed project workspace must be closed"
    );

    let events = fs::read_to_string(&log_path).unwrap();
    let prompt_lines: Vec<&str> = events
        .lines()
        .filter(|line| line.starts_with("prompt|"))
        .collect();
    assert_eq!(
        prompt_lines.len(),
        1,
        "expected exactly one wrap prompt: {events}"
    );
    assert!(
        prompt_lines[0].contains("halt_exists=1") && prompt_lines[0].contains("halt_prefix=1"),
        "fleet halt must already be written before the first wrap prompt: {}",
        prompt_lines[0]
    );
    assert!(
        prompt_lines[0].contains("manifest_exists=1"),
        "manifest must already be written in preparing state before prompting: {}",
        prompt_lines[0]
    );

    let manifest = manifest_store::load(&state_dir(&sandbox))
        .expect("manifest must validate cleanly")
        .expect("manifest must exist on disk");
    assert_eq!(manifest.state, ManifestState::Ready);
    assert!(manifest.fleet.halt_owned_by_prep);
    assert_eq!(
        manifest.fleet.halt_reason.as_deref(),
        Some("fleet upgrade-prep: operator requested")
    );
    assert!(manifest.fleet.halt_owner_token.is_some());
    assert!(!manifest.queue_supported);
    assert!(manifest.heavy_slot_queue.is_empty());
    assert_eq!(manifest.projects.len(), 1);
    assert_eq!(manifest.projects[0].name, "sandbox");
    assert!(manifest.projects[0].was_open);
    assert_eq!(manifest.projects[0].passdown.state, PassdownState::Wrapped);
    assert!(manifest.projects[0].failure.is_none());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(manifest_store::manifest_path(&state_dir(&sandbox)))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "manifest must be owner-only (0600)");
    }
}

// ---------------------------------------------------------------------
// 3. Hub is wrapped and closed strictly last, regardless of input order.
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_wraps_and_closes_hub_last() {
    let sandbox = Sandbox::new();
    let extra = configure_fleet(&sandbox, &[HUB_PROJECT_NAME, "zebra", "alpha"]);
    let hub_dir = extra
        .iter()
        .find(|(n, _)| n == HUB_PROJECT_NAME)
        .unwrap()
        .1
        .clone();
    let zebra_dir = extra.iter().find(|(n, _)| n == "zebra").unwrap().1.clone();
    let alpha_dir = extra.iter().find(|(n, _)| n == "alpha").unwrap().1.clone();

    // Close fake-herdr's default seeded demo workspace (`w52`, labeled
    // `"multiverse"` with a `working` demo agent at `w52:p1`) so this test's
    // own `multiverse` hub workspace is the only one open.
    sandbox.herdr(&["workspace", "close", "w52"]);

    assert_code(
        &sandbox.cli(&["start", HUB_PROJECT_NAME, "zebra", "alpha"]),
        0,
    );
    let hub_ws = workspace_id_for(&sandbox, HUB_PROJECT_NAME);
    let zebra_ws = workspace_id_for(&sandbox, "zebra");
    let alpha_ws = workspace_id_for(&sandbox, "alpha");

    let log_path = sandbox.root.join("hub-order.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "observe-hub-last.sh",
        &log_path,
        &[alpha_dir.as_path(), zebra_dir.as_path(), hub_dir.as_path()],
    );

    // Deliberately pass the hub (`multiverse`, which also sorts between
    // `alpha` and `zebra` alphabetically) first to prove deterministic
    // hub-last sorting.
    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &[
            "upgrade-prep",
            "--project",
            HUB_PROJECT_NAME,
            "--project",
            "zebra",
            "--project",
            "alpha",
            "--timeout",
            "5",
        ],
    );
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("Safe to shut down / upgrade now"), "{text}");

    let events = fs::read_to_string(&log_path).unwrap();
    let prompted_cwds: Vec<PathBuf> = events
        .lines()
        .filter(|l| l.starts_with("prompt|"))
        .map(|l| {
            let cwd = l
                .split('|')
                .find_map(|part| part.strip_prefix("cwd="))
                .unwrap();
            fs::canonicalize(cwd).unwrap()
        })
        .collect();
    assert_eq!(
        prompted_cwds,
        vec![
            fs::canonicalize(&alpha_dir).unwrap(),
            fs::canonicalize(&zebra_dir).unwrap(),
            fs::canonicalize(&hub_dir).unwrap(),
        ],
        "wrap prompts must be delivered deterministically with hub last:\n{events}"
    );

    let closed_ws: Vec<&str> = events
        .lines()
        .filter_map(|l| l.strip_prefix("close|ws="))
        .collect();
    assert_eq!(
        closed_ws,
        vec![alpha_ws.as_str(), zebra_ws.as_str(), hub_ws.as_str()],
        "workspaces must close deterministically with hub last:\n{events}"
    );

    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    let names: Vec<&str> = manifest.projects.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "zebra", HUB_PROJECT_NAME]);
    assert!(!manifest.projects[0].hub);
    assert!(!manifest.projects[1].hub);
    assert!(manifest.projects[2].hub);
    assert!(manifest.projects[0].close_order < manifest.projects[1].close_order);
    assert!(manifest.projects[1].close_order < manifest.projects[2].close_order);
}

// ---------------------------------------------------------------------
// 4. Scout's falsifier: one project never completes and another does —
//    continue the second, exit failure, keep halt and retryable failed
//    manifest, and NEVER print "Safe to shut down".
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_falsifier_continues_second_project_and_never_claims_safe_shutdown() {
    let sandbox = Sandbox::new();
    let extra = configure_fleet(&sandbox, &["alpha", "beta"]);
    let alpha_dir = extra.iter().find(|(n, _)| n == "alpha").unwrap().1.clone();
    let beta_dir = extra.iter().find(|(n, _)| n == "beta").unwrap().1.clone();

    assert_code(&sandbox.cli(&["start", "alpha", "beta"]), 0);

    // Only `beta` wraps; `alpha` never updates its sidecar.
    let log_path = sandbox.root.join("falsifier.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "falsifier-herdr.sh",
        &log_path,
        &[beta_dir.as_path()],
    );

    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &[
            "upgrade-prep",
            "--project",
            "alpha",
            "--project",
            "beta",
            "--timeout",
            "1",
        ],
    );
    let out = stdout(&output);
    let err = stderr(&output);
    assert_code(&output, 1);

    // Never claim safe shutdown on partial failure.
    assert!(
        !out.contains("Safe to shut down") && !err.contains("Safe to shut down"),
        "partial failure must NEVER print 'Safe to shut down':\nstdout:\n{out}\nstderr:\n{err}"
    );
    assert!(out.contains("TIMEOUT"), "{out}");
    assert!(out.contains("Upgrade prep summary:"), "{out}");

    // Second project (`beta`) continued, wrapped, and closed; `alpha` stayed open.
    assert!(
        !workspace_is_open(&sandbox, "beta"),
        "beta must still complete and close even though alpha timed out"
    );
    assert!(
        workspace_is_open(&sandbox, "alpha"),
        "timed-out alpha must stay open"
    );

    // Fleet halt stays active.
    let halt_text = fs::read_to_string(halt_file(&sandbox)).unwrap();
    assert!(
        halt_text.contains("fleet upgrade-prep:"),
        "prep halt must be retained on failure: {halt_text}"
    );

    // Manifest is persisted in retryable `failed` state with per-project detail.
    let failed = manifest_store::load(&state_dir(&sandbox))
        .expect("failed manifest must still be valid")
        .expect("failed manifest must exist");
    assert_eq!(failed.state, ManifestState::Failed);
    assert!(failed.fleet.halt_owned_by_prep);
    let alpha_entry = failed.projects.iter().find(|p| p.name == "alpha").unwrap();
    let beta_entry = failed.projects.iter().find(|p| p.name == "beta").unwrap();
    assert!(
        alpha_entry
            .failure
            .as_deref()
            .is_some_and(|f| f.contains("TIMEOUT")),
        "alpha must record its timeout failure: {alpha_entry:?}"
    );
    assert_eq!(alpha_entry.passdown.state, PassdownState::Pending);
    assert!(beta_entry.failure.is_none());
    assert_eq!(beta_entry.passdown.state, PassdownState::Wrapped);
    assert!(beta_entry.was_open);

    // Retrying after `alpha` finishes wrapping succeeds, closes `alpha`,
    // preserves `beta.was_open = true`, and transitions the manifest to `ready`.
    fs::create_dir_all(alpha_dir.join(".multiverse")).unwrap();
    fs::write(
        alpha_dir.join(".multiverse/PASSDOWN.md"),
        "## STATE\nDone.\n",
    )
    .unwrap();
    fs::write(alpha_dir.join(".multiverse/passdown.state"), "wrapped\n").unwrap();

    let retry = sandbox.cli(&[
        "upgrade-prep",
        "--project",
        "alpha",
        "--project",
        "beta",
        "--timeout",
        "2",
    ]);
    let retry_out = stdout(&retry);
    assert_code(&retry, 0);
    assert!(
        retry_out.contains("Safe to shut down / upgrade now"),
        "{retry_out}"
    );
    assert!(!workspace_is_open(&sandbox, "alpha"));

    let ready = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(ready.state, ManifestState::Ready);
    assert!(ready.projects.iter().all(|p| p.failure.is_none()));
    assert!(
        ready
            .projects
            .iter()
            .find(|p| p.name == "beta")
            .unwrap()
            .was_open,
        "retry must preserve beta's was_open=true from the failed attempt"
    );
    assert_eq!(ready.fleet.halt_owner_token, failed.fleet.halt_owner_token);
}

// ---------------------------------------------------------------------
// 5. `down --for-upgrade` works as an exact alias for `upgrade-prep`.
// ---------------------------------------------------------------------

#[test]
fn down_for_upgrade_alias_writes_ready_manifest_and_safe_shutdown_line() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);

    let log_path = sandbox.root.join("alias.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "alias-herdr.sh",
        &log_path,
        &[sandbox.project.as_path()],
    );

    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &[
            "down",
            "--for-upgrade",
            "--reason",
            "binary upgrade",
            "--timeout",
            "5",
            "sandbox",
        ],
    );
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("Safe to shut down / upgrade now"), "{text}");
    assert!(!workspace_is_open(&sandbox, "sandbox"));

    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(manifest.state, ManifestState::Ready);
    assert!(manifest.fleet.halt_owned_by_prep);
    assert_eq!(
        manifest.fleet.halt_reason.as_deref(),
        Some("fleet upgrade-prep: binary upgrade")
    );
}

// ---------------------------------------------------------------------
// 6. Missing Nexus and sidecar errors leave retryable failed state and
//    still process the remaining healthy projects.
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_missing_nexus_and_sidecar_error_continue_other_projects() {
    let sandbox = Sandbox::new();
    let extra = configure_fleet(&sandbox, &["alpha", "beta", "gamma"]);
    let beta_dir = extra.iter().find(|(n, _)| n == "beta").unwrap().1.clone();
    let gamma_dir = extra.iter().find(|(n, _)| n == "gamma").unwrap().1.clone();

    // Start `beta` and `gamma` only; leave `alpha` with no open Nexus.
    assert_code(&sandbox.cli(&["start", "beta", "gamma"]), 0);

    // Plant a symlink at `beta`'s sidecar so `ensure_pending_sidecar` fails.
    let outside = sandbox.root.join("outside-target.txt");
    fs::write(&outside, "untouched").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, beta_dir.join(".multiverse/passdown.state")).unwrap();

    let log_path = sandbox.root.join("mixed-failures.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "mixed-failures-herdr.sh",
        &log_path,
        &[gamma_dir.as_path()],
    );

    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &[
            "upgrade-prep",
            "--project",
            "alpha",
            "--project",
            "beta",
            "--project",
            "gamma",
            "--timeout",
            "2",
        ],
    );
    let text = stdout(&output);
    assert_code(&output, 1);
    assert!(
        !text.contains("Safe to shut down"),
        "missing nexus / sidecar failure must never claim safe shutdown: {text}"
    );
    assert!(text.contains("MISSING NEXUS"), "{text}");
    assert!(text.contains("FAILED (sidecar)"), "{text}");

    // Symlink target must remain untouched.
    assert_eq!(fs::read_to_string(&outside).unwrap(), "untouched");

    // Healthy third project (`gamma`) still wrapped and closed!
    assert!(!workspace_is_open(&sandbox, "gamma"));
    assert!(workspace_is_open(&sandbox, "beta"));
    assert!(halt_file(&sandbox).exists());

    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(manifest.state, ManifestState::Failed);
    let alpha_entry = manifest
        .projects
        .iter()
        .find(|p| p.name == "alpha")
        .unwrap();
    let beta_entry = manifest.projects.iter().find(|p| p.name == "beta").unwrap();
    let gamma_entry = manifest
        .projects
        .iter()
        .find(|p| p.name == "gamma")
        .unwrap();
    assert!(alpha_entry
        .failure
        .as_deref()
        .unwrap()
        .contains("no open Nexus"));
    assert!(beta_entry
        .failure
        .as_deref()
        .unwrap()
        .contains("passdown.state"));
    assert!(gamma_entry.failure.is_none());
    assert_eq!(gamma_entry.passdown.state, PassdownState::Wrapped);
}

// ---------------------------------------------------------------------
// 7. Operator halt is preserved (not claimed by prep); corrupt manifest
//    is refused before mutating halt or prompting.
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_preserves_operator_halt_and_refuses_corrupt_manifest() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    assert_code(&sandbox.cli(&["halt", "on", "--reason", "maintenance"]), 0);

    let log_path = sandbox.root.join("op-halt.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "op-halt-herdr.sh",
        &log_path,
        &[sandbox.project.as_path()],
    );

    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &["upgrade-prep", "--project", "sandbox", "--timeout", "5"],
    );
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("Safe to shut down / upgrade now"), "{text}");
    assert!(
        text.contains("existing operator halt") && text.contains("maintenance"),
        "preserved operator halt must be called out for the user: {text}"
    );
    assert!(
        fs::read_to_string(halt_file(&sandbox))
            .unwrap()
            .contains("maintenance"),
        "operator halt must not be overwritten"
    );

    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(manifest.state, ManifestState::Ready);
    assert!(!manifest.fleet.halt_owned_by_prep);
    assert_eq!(manifest.fleet.halt_reason.as_deref(), Some("maintenance"));
    assert_eq!(manifest.fleet.halt_owner_token, None);

    // Now clear halt, plant a corrupt manifest, and confirm upgrade-prep
    // fails closed BEFORE setting halt or touching any workspace.
    assert_code(&sandbox.cli(&["halt", "off"]), 0);
    fs::write(
        manifest_store::manifest_path(&state_dir(&sandbox)),
        b"{truncated",
    )
    .unwrap();
    let refused = sandbox.cli(&["upgrade-prep", "--project", "sandbox", "--timeout", "1"]);
    assert_code(&refused, 1);
    assert!(
        stderr(&refused).contains("incompatible or corrupt"),
        "{}",
        stderr(&refused)
    );
    assert!(
        !halt_file(&sandbox).exists(),
        "corrupt manifest refusal must happen before writing halt"
    );
}

// ---------------------------------------------------------------------
// 8. Exit codes stay in 0/1/2/3 across success, operation/validation
//    failure, CLI usage error, and config/project lookup errors.
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_exit_codes_stay_in_0_1_2_3() {
    let sandbox = Sandbox::new();

    // Exit 0: dry-run
    assert_code(
        &sandbox.cli(&["upgrade-prep", "--project", "sandbox", "--dry-run"]),
        0,
    );

    // Exit 1: invalid --timeout
    let bad_timeout = sandbox.cli(&["upgrade-prep", "--project", "sandbox", "--timeout", "-5"]);
    assert_code(&bad_timeout, 1);
    assert!(stderr(&bad_timeout).contains("--timeout"));
    assert!(!halt_file(&sandbox).exists());

    // Exit 2: clap usage error
    let bad_flag = sandbox.cli(&["upgrade-prep", "--not-a-real-flag"]);
    assert_code(&bad_flag, 2);

    // Exit 3: unknown project name (no writes!)
    let unknown = sandbox.cli(&["upgrade-prep", "--project", "does-not-exist"]);
    assert_code(&unknown, 3);
    assert!(stderr(&unknown).contains("does-not-exist"));
    assert!(!halt_file(&sandbox).exists());
    assert!(!manifest_store::manifest_path(&state_dir(&sandbox)).exists());

    // Exit 3 for alias `down --for-upgrade` on unknown project
    let unknown_alias = sandbox.cli(&["down", "--for-upgrade", "does-not-exist"]);
    assert_code(&unknown_alias, 3);
    assert!(!halt_file(&sandbox).exists());
}

// ---------------------------------------------------------------------
// 9. Slice 3: Lane artifact rescue copies lane output, skips regenerable
//    caches, records per-lane reports in the manifest, and closes.
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_rescues_lane_artifact_skips_regenerable_caches_and_closes() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);

    let task_id = "20261205-builder-111111";
    let worktrees = Worktrees::new(&sandbox.project).unwrap();
    let lane = worktrees.create(task_id, "HEAD").unwrap();

    // Plant a lane-only artifact alongside regenerable caches (a venv with a
    // symlink, __pycache__, and *.egg-info).
    let lane_task_dir = lane.path.join(".multiverse/tasks").join(task_id);
    fs::create_dir_all(&lane_task_dir).unwrap();
    fs::write(lane_task_dir.join("result.md"), "# Rescued findings\n").unwrap();
    fs::write(lane_task_dir.join("status"), "done\n").unwrap();

    let venv_bin = lane_task_dir.join("venv/bin");
    fs::create_dir_all(&venv_bin).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/usr/bin/python3", venv_bin.join("python")).unwrap();
    let pycache = lane_task_dir.join("__pycache__");
    fs::create_dir_all(&pycache).unwrap();
    fs::write(pycache.join("mod.cpython-312.pyc"), b"pyc").unwrap();
    let egg = lane_task_dir.join("demo.egg-info");
    fs::create_dir_all(&egg).unwrap();
    fs::write(egg.join("PKG-INFO"), "Name: demo\n").unwrap();

    let log_path = sandbox.root.join("rescue-close.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "rescue-close-herdr.sh",
        &log_path,
        &[sandbox.project.as_path()],
    );

    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &["upgrade-prep", "--project", "sandbox", "--timeout", "5"],
    );
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(
        text.contains("Safe to shut down / upgrade now"),
        "expected safe shutdown after rescue: {text}"
    );
    assert!(
        !workspace_is_open(&sandbox, "sandbox"),
        "workspace must close after lane artifacts are rescued"
    );

    // Rescued artifacts landed in the project checkout; regenerable caches stayed skipped.
    let project_task_dir = sandbox.project.join(".multiverse/tasks").join(task_id);
    assert_eq!(
        fs::read_to_string(project_task_dir.join("result.md")).unwrap(),
        "# Rescued findings\n"
    );
    assert_eq!(
        fs::read_to_string(project_task_dir.join("status")).unwrap(),
        "done\n"
    );
    assert!(!project_task_dir.join("venv").exists());
    assert!(!project_task_dir.join("__pycache__").exists());
    assert!(!project_task_dir.join("demo.egg-info").exists());
    assert!(
        lane.path.exists(),
        "rescue must preserve the lane directory on disk"
    );

    // Manifest persists the per-lane rescue report and transitions to Ready.
    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(manifest.state, ManifestState::Ready);
    assert!(manifest.projects[0].failure.is_none());
    assert!(manifest.projects[0].rescue_conflicts.is_empty());
    assert_eq!(manifest.projects[0].rescue_reports.len(), 1);
    let report = &manifest.projects[0].rescue_reports[0];
    assert_eq!(report.lane, task_id);
    assert_eq!(report.error, None);
    assert_eq!(
        report.copied,
        vec![
            format!(".multiverse/tasks/{task_id}/result.md"),
            format!(".multiverse/tasks/{task_id}/status"),
        ]
    );
    assert_eq!(
        report.skipped,
        vec![
            format!(".multiverse/worktrees/{task_id}/.multiverse/tasks/{task_id}/__pycache__"),
            format!(".multiverse/worktrees/{task_id}/.multiverse/tasks/{task_id}/demo.egg-info"),
            format!(".multiverse/worktrees/{task_id}/.multiverse/tasks/{task_id}/venv"),
        ]
    );
}

// ---------------------------------------------------------------------
// 10. Slice 3: Identical artifacts are idempotent (0 newly copied, closes cleanly).
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_identical_lane_artifacts_are_idempotent() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);

    let task_id = "20261205-builder-222222";
    let worktrees = Worktrees::new(&sandbox.project).unwrap();
    let lane = worktrees.create(task_id, "HEAD").unwrap();

    let rel = format!(".multiverse/tasks/{task_id}/result.md");
    fs::create_dir_all(lane.path.join(&rel).parent().unwrap()).unwrap();
    fs::write(lane.path.join(&rel), "identical bytes\n").unwrap();
    fs::create_dir_all(sandbox.project.join(&rel).parent().unwrap()).unwrap();
    fs::write(sandbox.project.join(&rel), "identical bytes\n").unwrap();

    let log_path = sandbox.root.join("idempotent-rescue.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "idempotent-rescue-herdr.sh",
        &log_path,
        &[sandbox.project.as_path()],
    );

    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &["down", "--for-upgrade", "--timeout", "5", "sandbox"],
    );
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("Safe to shut down / upgrade now"), "{text}");
    assert!(!workspace_is_open(&sandbox, "sandbox"));
    assert_eq!(
        fs::read_to_string(sandbox.project.join(&rel)).unwrap(),
        "identical bytes\n"
    );

    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(manifest.state, ManifestState::Ready);
    assert!(manifest.projects[0].rescue_conflicts.is_empty());
    assert_eq!(manifest.projects[0].rescue_reports.len(), 1);
    let report = &manifest.projects[0].rescue_reports[0];
    assert_eq!(report.lane, task_id);
    assert!(
        report.copied.is_empty(),
        "identical artifacts must not be re-copied: {report:?}"
    );
    assert!(report.skipped.is_empty());
    assert_eq!(report.error, None);
}

// ---------------------------------------------------------------------
// 11. Slice 3 Scout's falsifier: lane-only result + conflicting project
//     result — prep reports the conflict, keeps the lane and workspace,
//     never overwrites conflicting bytes, never claims safe shutdown, and
//     succeeds on retry once the conflict is resolved.
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_falsifier_conflict_keeps_lane_and_workspace_and_never_claims_safe_shutdown() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);

    let clean_task = "20261205-builder-333333";
    let conflict_task = "20261205-builder-444444";
    let worktrees = Worktrees::new(&sandbox.project).unwrap();
    let clean_lane = worktrees.create(clean_task, "HEAD").unwrap();
    let conflict_lane = worktrees.create(conflict_task, "HEAD").unwrap();

    // Lane 1: lane-only result that can be rescued cleanly.
    let clean_rel = format!(".multiverse/tasks/{clean_task}/result.md");
    fs::create_dir_all(clean_lane.path.join(&clean_rel).parent().unwrap()).unwrap();
    fs::write(clean_lane.path.join(&clean_rel), "clean lane result\n").unwrap();

    // Lane 2: a lane-only file PLUS a conflicting project result.
    let conflict_only_rel = format!(".multiverse/tasks/{conflict_task}/lane-only.md");
    let conflict_rel = format!(".multiverse/tasks/{conflict_task}/result.md");
    fs::create_dir_all(conflict_lane.path.join(&conflict_rel).parent().unwrap()).unwrap();
    fs::write(
        conflict_lane.path.join(&conflict_only_rel),
        "only in lane\n",
    )
    .unwrap();
    fs::write(conflict_lane.path.join(&conflict_rel), "lane version\n").unwrap();
    fs::create_dir_all(sandbox.project.join(&conflict_rel).parent().unwrap()).unwrap();
    fs::write(sandbox.project.join(&conflict_rel), "project version\n").unwrap();

    let log_path = sandbox.root.join("conflict-falsifier.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "conflict-falsifier-herdr.sh",
        &log_path,
        &[sandbox.project.as_path()],
    );

    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &["upgrade-prep", "--project", "sandbox", "--timeout", "5"],
    );
    let out = stdout(&output);
    let err = stderr(&output);
    assert_code(&output, 1);

    // Must report the conflict and NEVER claim safe shutdown.
    assert!(
        !out.contains("Safe to shut down") && !err.contains("Safe to shut down"),
        "rescue conflict must NEVER claim safe shutdown:\nstdout:\n{out}\nstderr:\n{err}"
    );
    assert!(
        out.contains("rescue conflict") && out.contains(conflict_task),
        "stdout must name the conflicting lane and conflict reason:\n{out}"
    );

    // Workspace and conflicting lane must stay open and intact; project bytes untouched.
    assert!(
        workspace_is_open(&sandbox, "sandbox"),
        "conflicting lane must keep workspace open"
    );
    assert!(
        conflict_lane.path.exists(),
        "conflicting lane directory must be retained"
    );
    assert_eq!(
        fs::read_to_string(sandbox.project.join(&conflict_rel)).unwrap(),
        "project version\n",
        "conflicting project artifact must NEVER be overwritten"
    );
    assert_eq!(
        fs::read_to_string(conflict_lane.path.join(&conflict_rel)).unwrap(),
        "lane version\n",
        "conflicting lane artifact must remain untouched"
    );
    assert_eq!(
        fs::read_to_string(sandbox.project.join(&clean_rel)).unwrap(),
        "clean lane result\n",
        "non-conflicting sibling lane artifact should still rescue cleanly"
    );

    // Halt retained and manifest persisted as Failed with per-lane rescue reports + conflicts.
    assert!(halt_file(&sandbox).exists());
    let failed = manifest_store::load(&state_dir(&sandbox))
        .expect("failed manifest must remain valid")
        .expect("failed manifest must exist");
    assert_eq!(failed.state, ManifestState::Failed);
    let proj = &failed.projects[0];
    assert!(
        proj.failure
            .as_deref()
            .is_some_and(|f| f.contains("rescue conflict")),
        "project failure must record rescue conflict: {proj:?}"
    );
    assert_eq!(proj.rescue_conflicts.len(), 1);
    assert!(proj.rescue_conflicts[0].contains(conflict_task));
    assert!(proj.rescue_conflicts[0].contains("rescue conflict"));
    assert_eq!(proj.rescue_reports.len(), 2);
    assert_eq!(proj.rescue_reports[0].lane, clean_task);
    assert_eq!(proj.rescue_reports[0].copied, vec![clean_rel.clone()]);
    assert_eq!(proj.rescue_reports[0].error, None);
    assert_eq!(proj.rescue_reports[1].lane, conflict_task);
    assert!(proj.rescue_reports[1].copied.is_empty());
    assert!(proj.rescue_reports[1]
        .error
        .as_deref()
        .is_some_and(|e| e.contains("rescue conflict")));

    // Resolve the conflict by reconciling the project copy to match the lane,
    // then retry upgrade-prep: lane-only.md rescues, workspace closes, manifest becomes Ready.
    fs::write(sandbox.project.join(&conflict_rel), "lane version\n").unwrap();
    let retry = cli_with_herdr(
        &sandbox,
        &wrapper,
        &["upgrade-prep", "--project", "sandbox", "--timeout", "5"],
    );
    let retry_out = stdout(&retry);
    assert_code(&retry, 0);
    assert!(
        retry_out.contains("Safe to shut down / upgrade now"),
        "{retry_out}"
    );
    assert!(!workspace_is_open(&sandbox, "sandbox"));
    assert_eq!(
        fs::read_to_string(sandbox.project.join(&conflict_only_rel)).unwrap(),
        "only in lane\n"
    );
    let ready = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(ready.state, ManifestState::Ready);
    assert!(ready.projects[0].rescue_conflicts.is_empty());
    assert!(ready.projects[0]
        .rescue_reports
        .iter()
        .all(|r| r.error.is_none()));
}

// ---------------------------------------------------------------------
// 12. Slice 3: A busy agent still prevents close even after rescue succeeds.
// ---------------------------------------------------------------------

#[test]
fn upgrade_prep_busy_agent_still_prevents_close_after_rescue() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);

    let task_id = "20261205-builder-555555";
    let worktrees = Worktrees::new(&sandbox.project).unwrap();
    let lane = worktrees.create(task_id, "HEAD").unwrap();
    let rel = format!(".multiverse/tasks/{task_id}/result.md");
    fs::create_dir_all(lane.path.join(&rel).parent().unwrap()).unwrap();
    fs::write(lane.path.join(&rel), "partial or finished output\n").unwrap();

    // Add a live worker agent in the same workspace and mark it `working`.
    add_worker_agent(&sandbox, "sandbox", &sandbox.project, "busy-worker");
    set_agent_status(&sandbox, "busy-worker", "working");

    let log_path = sandbox.root.join("busy-agent.log");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "busy-agent-herdr.sh",
        &log_path,
        &[sandbox.project.as_path()],
    );

    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &["upgrade-prep", "--project", "sandbox", "--timeout", "5"],
    );
    let out = stdout(&output);
    let err = stderr(&output);
    assert_code(&output, 1);
    assert!(
        !out.contains("Safe to shut down") && !err.contains("Safe to shut down"),
        "busy agent must prevent safe shutdown:\nstdout:\n{out}\nstderr:\n{err}"
    );
    assert!(
        out.contains("is still working"),
        "stdout must explain why the workspace stayed open:\n{out}"
    );
    assert!(
        workspace_is_open(&sandbox, "sandbox"),
        "busy worker must keep workspace open"
    );

    let failed = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(failed.state, ManifestState::Failed);
    assert!(failed.projects[0]
        .failure
        .as_deref()
        .is_some_and(|f| f.contains("is still working")));
    assert_eq!(failed.projects[0].rescue_reports.len(), 1);
    assert_eq!(failed.projects[0].rescue_reports[0].copied, vec![rel]);
    assert!(failed.projects[0].rescue_conflicts.is_empty());

    // Once the worker settles to `done`, retry closes cleanly.
    set_agent_status(&sandbox, "busy-worker", "done");
    let retry = cli_with_herdr(
        &sandbox,
        &wrapper,
        &["upgrade-prep", "--project", "sandbox", "--timeout", "5"],
    );
    assert_code(&retry, 0);
    assert!(stdout(&retry).contains("Safe to shut down / upgrade now"));
    assert!(!workspace_is_open(&sandbox, "sandbox"));
}

// Slice 4 falsifier: idle Nexus, unread mail, and an open ask survive two
// prep/seed-resume attempts, retaining original routing-log identities.
#[test]
fn upgrade_prep_repeated_seed_resume_replays_originals_without_new_asks_or_annotations() {
    use mv_state::{activity, backlog};
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    let card = backlog::add(
        &sandbox.project,
        "Continue checks",
        "sandbox",
        "",
        None,
        None,
        None,
        "P2",
        None,
    )
    .unwrap();
    backlog::append_annotation_if_absent(
        &sandbox.project,
        &card.item,
        "sandbox",
        "Restart after upgrade: run checks",
        None,
    )
    .unwrap();
    let log = activity::ProjectLog::open("sandbox", &sandbox.project);
    for (id, body, ask) in [
        ("notice", "Unread upgrade mail", false),
        ("question", "Open upgrade question", true),
    ] {
        activity::send_message(
            &log,
            id,
            "sender",
            "sandbox",
            body,
            ask,
            None,
            true,
            &str::to_string,
        )
        .unwrap();
    }
    let original_log = fs::read(log.log_path()).unwrap();
    let events = sandbox.root.join("recovery-events.log");
    let wrapper =
        write_observing_herdr_wrapper(&sandbox, "recovery.sh", &events, &[&sandbox.project]);
    for _ in 0..2 {
        assert_code(
            &cli_with_herdr(
                &sandbox,
                &wrapper,
                &["upgrade-prep", "sandbox", "--timeout", "5"],
            ),
            0,
        );
        let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
        let project = &manifest.projects[0];
        assert!(
            project.was_open,
            "retry must preserve the original resume target"
        );
        assert_eq!(project.pending_asks.len(), 1);
        assert_eq!(project.restart_notes.len(), 1);
        assert_eq!(project.pending_mail.unwrap().cursor, 0);
        assert_eq!(project.pending_mail.unwrap().high_water, 4);
    }
    // No second prep wake to the already wrapped/closed Nexus.
    assert_eq!(
        fs::read_to_string(&events)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("prompt|"))
            .count(),
        1
    );
    for args in [
        vec!["start", "sandbox"],
        vec!["start", "sandbox", "--reseed"],
    ] {
        assert_code(&sandbox.cli(&args), 0);
        let seed = fs::read_to_string(sandbox.project.join(".multiverse/nexus.md")).unwrap();
        assert_eq!(seed.matches("Unread upgrade mail").count(), 1);
        assert_eq!(seed.matches("Open upgrade question").count(), 1);
        assert_eq!(seed.matches("Restart after upgrade: run checks").count(), 1);
        assert_eq!(fs::read(log.log_path()).unwrap(), original_log);
        assert_eq!(activity::open_asks(&log).unwrap().len(), 1);
        assert_eq!(
            backlog::read_items(&sandbox.project, true)[0]
                .annotations
                .len(),
            1
        );
        assert_eq!(
            activity::read_cursor(&sandbox.project.join(".multiverse"), &log).unwrap(),
            0
        );
        assert_eq!(
            activity::read_marker(&sandbox.project.join(".multiverse")),
            None
        );
    }
    fs::write(sandbox.project.join(".multiverse/passdown.state"), "up\n").unwrap();
    assert_code(&sandbox.cli(&["start", "sandbox", "--reseed"]), 0);
    let seed = fs::read_to_string(sandbox.project.join(".multiverse/nexus.md")).unwrap();
    assert!(!seed.contains("## Upgrade recovery"));
    // A later ordinary down must not reuse the prior upgrade's snapshot.
    assert_code(
        &cli_with_herdr(&sandbox, &wrapper, &["down", "sandbox", "--timeout", "5"]),
        0,
    );
    assert!(!sandbox
        .project
        .join(mv_engine::nexus_seed::UPGRADE_RECOVERY_FILE)
        .exists());
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    let seed = fs::read_to_string(sandbox.project.join(".multiverse/nexus.md")).unwrap();
    assert!(!seed.contains("## Upgrade recovery"));
}

#[test]
fn upgrade_prep_never_types_into_blocked_or_dialog_panes() {
    for (status, dialog) in [
        ("blocked", None),
        ("working", None),
        ("unknown", None),
        (
            "idle",
            Some("Do you trust the contents of this directory?\n1. Yes\n2. No\n"),
        ),
        (
            "idle",
            Some(include_str!(
                "../../../tests/fixtures/rate-limit/codex-model-switch-offer.txt"
            )),
        ),
    ] {
        let sandbox = Sandbox::new();
        configure_fleet(&sandbox, &[]);
        assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
        let mut state = read_fake_state(&sandbox);
        let agent = state["agents"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|agent| agent["cwd"].as_str() == sandbox.project.to_str())
            .unwrap();
        let pane = agent["pane_id"].as_str().unwrap().to_string();
        agent["agent_status"] = Value::String(status.into());
        if let Some(dialog) = dialog {
            state["text"][&pane] = Value::String(dialog.into());
        }
        write_fake_state(&sandbox, &state);
        let events = sandbox.root.join("refused-events.log");
        let wrapper =
            write_observing_herdr_wrapper(&sandbox, "refused.sh", &events, &[&sandbox.project]);
        let output = cli_with_herdr(
            &sandbox,
            &wrapper,
            &["upgrade-prep", "sandbox", "--timeout", "1"],
        );
        assert_code(&output, 1);
        assert!(workspace_is_open(&sandbox, "sandbox"));
        assert!(
            !events.exists(),
            "parked Nexus must receive no prompt or close"
        );
        assert!(halt_file(&sandbox).is_file());
    }
}

#[test]
fn ordinary_activity_nudge_still_refuses_unrelated_halt_without_waking_nexus() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    mv_state::halt::write_halt_state(
        &state_dir(&sandbox),
        &mv_state::halt::HaltState {
            halted: true,
            reason: Some("maintenance".into()),
            at: None,
        },
    )
    .unwrap();
    let events = sandbox.root.join("nudge-events.log");
    let wrapper = write_observing_herdr_wrapper(&sandbox, "nudge.sh", &events, &[]);
    let output = cli_with_herdr(&sandbox, &wrapper, &["activity", "nudge", "sandbox"]);
    assert_code(&output, 1);
    assert!(stderr(&output).contains("activity nudge refused"));
    assert!(!events.exists());
}

/// Exercise the backup/compose boundary through fake commands only. The fake
/// Nexus deliberately writes wrapped even on failure, testing the independent
/// receipt gate rather than relying on prompt compliance for readiness.
#[test]
fn upgrade_prod_backup_failure_falsifier_and_destructive_compose_refusal() {
    for scenario in [
        "backup-fails",
        "destructive",
        "compose-fails",
        "missing",
        "stale",
    ] {
        let sandbox = Sandbox::new();
        configure_fleet(&sandbox, &[]);
        assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
        let output = run_production_prep(&sandbox, scenario);
        assert_code(&output, 1);
        assert!(!stdout(&output).contains("Safe to shut down"));
        assert!(workspace_is_open(&sandbox, "sandbox"));
        assert!(halt_file(&sandbox).exists());
        let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
        assert_eq!(manifest.state, ManifestState::Failed);
        assert!(manifest.projects[0]
            .failure
            .as_ref()
            .unwrap()
            .contains("production stop"));
        assert!(manifest.projects[0].prod_stop.requested);
        assert!(!manifest.projects[0].prod_stop.stopped);
        let commands = fs::read_to_string(sandbox.root.join("production.log")).unwrap_or_default();
        assert!(!commands.contains("-v"), "{commands}");
        if matches!(scenario, "backup-fails" | "destructive") {
            assert_eq!(commands, "backup\n", "{scenario}");
        }
        // A new attempt must prompt again rather than accepting the fake's
        // wrapped sidecar or any stale receipt left above.
        let retry = run_production_prep(&sandbox, "success");
        assert_code(&retry, 0);
        assert!(stdout(&retry).contains("Safe to shut down"));
    }
}

fn run_production_prep(sandbox: &Sandbox, scenario: &str) -> Output {
    fs::write(
        sandbox.project.join(manifest_store::PROD_STOP_REQUEST_FILE),
        if scenario == "default" {
            r#"{"requested":false}"#
        } else {
            r#"{"requested":true}"#
        },
    )
    .unwrap();
    let command = sandbox.root.join("production-command.sh");
    fs::write(&command, r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$MV_PROD_COMMAND_LOG"
if [ "$1" = "backup" ] && [ "$MV_PROD_SCENARIO" = "backup-fails" ]; then exit 1; fi
if [ "$1" = "compose" ]; then
  [ "$2" = "down" ] && [ "$#" -eq 2 ] || exit 99
  [ "$MV_PROD_SCENARIO" != "compose-fails" ] || exit 1
  python3 -c 'import json, os; assert json.load(open(os.environ["MV_PROD_RECEIPT"]))["backup_verified"]'
fi
"#).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&command, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let wrapper = write_observing_herdr_wrapper(
        sandbox,
        "production-herdr.sh",
        &sandbox.root.join("production-events.log"),
        &[sandbox.project.as_path()],
    );
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .env("HERDR_BIN_PATH", wrapper)
        .env("MV_PROD_SCENARIO", scenario)
        .env("MV_PROD_COMMAND", command)
        .env("MV_PROD_COMMAND_LOG", sandbox.root.join("production.log"))
        .env(
            "MV_PROD_PROMPTS",
            sandbox.root.join("production-prompts.jsonl"),
        )
        .env(
            "MV_PROD_MANIFEST",
            manifest_store::manifest_path(&state_dir(sandbox)),
        )
        .env(
            "MV_PROD_RECEIPT",
            sandbox.project.join(manifest_store::PROD_STOP_RECEIPT_FILE),
        )
        .args(["upgrade-prep", "sandbox", "--timeout", "1"])
        .output()
        .unwrap()
}

#[test]
fn upgrade_prod_opt_in_records_backup_before_down_and_survives_prep_retry() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    assert_code(&run_production_prep(&sandbox, "success"), 0);
    let commands = fs::read_to_string(sandbox.root.join("production.log")).unwrap();
    assert_eq!(commands, "backup\ncompose down\n");
    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    let stop = manifest.projects[0].prod_stop;
    assert!(stop.requested && stop.backup_verified && stop.stopped);
    let prompts = fs::read_to_string(sandbox.root.join("production-prompts.jsonl")).unwrap();
    let prompt: Value = serde_json::from_str(prompts.lines().next().unwrap()).unwrap();
    let text = prompt["prompt"].as_str().unwrap();
    assert!(text.contains("explicitly opted in"));
    assert!(text.find("atomically record").unwrap() < text.find("`compose down`").unwrap());
    assert!(!text.contains("compose down -v"));
    assert_code(&run_production_prep(&sandbox, "success"), 0);
    let retried = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(retried.projects[0].prod_stop, stop);
    assert_eq!(
        fs::read_to_string(sandbox.root.join("production.log")).unwrap(),
        commands
    );

    // Bare up renders from canonical stopped flags even if the local copy
    // predates the stop receipt. Only the recorded stack receives restart.
    let log = mv_state::activity::ProjectLog::open("sandbox", &sandbox.project);
    mv_state::activity::send_message(
        &log,
        "late-mail",
        "example",
        "sandbox",
        "Mail after prep",
        false,
        None,
        true,
        &str::to_string,
    )
    .unwrap();
    let (wrapper, _, _) = write_resume_wrapper(&sandbox, &[sandbox.project.as_path()]);
    assert_code(
        &cli_with_herdr(&sandbox, &wrapper, &["up", "--timeout", "1"]),
        0,
    );
    let recovery: Value = serde_json::from_slice(
        &fs::read(
            sandbox
                .project
                .join(mv_engine::nexus_seed::UPGRADE_RECOVERY_FILE),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(recovery["prod_stop"]["stopped"], true);
    assert_eq!(
        recovery["pending_mail"],
        serde_json::to_value(manifest.projects[0].pending_mail).unwrap()
    );
}

const UNIQUE_BRIEF_MARKER: &str = "UNIQUE-BRIEF-MARKER-dq-slice6";

fn enqueue_waiting_ticket(sandbox: &Sandbox, task_id: &str, project: &str) {
    let ticket = Ticket {
        schema_version: queue_store::SCHEMA_VERSION,
        task_id: task_id.to_string(),
        project: project.to_string(),
        card: String::new(),
        role: "builder".to_string(),
        priority: 0,
        enqueued_at: "2026-12-09T10:00:00+00:00".to_string(),
        seat_chain: vec!["seat-a".to_string()],
        prefer: Vec::new(),
        pin: "unpinned".to_string(),
        pool: "fleet".to_string(),
        reviewing: Vec::new(),
        into: None,
        exclude_vendor: Vec::new(),
        commits: Vec::new(),
        scope: Vec::new(),
        input: Vec::new(),
        title: None,
        column: None,
        full: false,
        from_revise: None,
    };
    QueueStore::new(&state_dir(sandbox))
        .enqueue(
            &ticket,
            &format!("# Task {task_id}\n{UNIQUE_BRIEF_MARKER}\n"),
            &serde_json::json!({ "task": task_id }),
        )
        .unwrap();
}

#[test]
fn upgrade_prep_snapshots_waiting_tickets_without_brief_text_and_resume_warns_if_one_is_gone() {
    let sandbox = Sandbox::new();
    let extra = configure_fleet(&sandbox, &["local"]);
    let local = &extra[0].1;
    assert_code(&sandbox.cli(&["start", "local"]), 0);
    enqueue_waiting_ticket(&sandbox, "20261209-builder-local01", "local");
    enqueue_waiting_ticket(&sandbox, "20261209-builder-local02", "local");
    let wrapper = write_observing_herdr_wrapper(
        &sandbox,
        "observe-dispatch-queue.sh",
        &sandbox.root.join("prep-events.log"),
        &[local.as_path()],
    );
    let output = cli_with_herdr(
        &sandbox,
        &wrapper,
        &["upgrade-prep", "--project", "local", "--timeout", "5"],
    );
    assert_code(&output, 0);
    let manifest = manifest_store::load(&state_dir(&sandbox))
        .expect("manifest must validate")
        .expect("manifest must exist");
    assert_eq!(manifest.state, ManifestState::Ready);
    assert!(manifest.dispatch_queue_supported);
    assert_eq!(manifest.dispatch_queue.len(), 2);
    let ids: Vec<&str> = manifest
        .dispatch_queue
        .iter()
        .map(|entry| entry.task_id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["20261209-builder-local01", "20261209-builder-local02"]
    );
    assert!(manifest
        .dispatch_queue
        .iter()
        .all(|entry| entry.project == "local" && entry.role == "builder"));
    let manifest_bytes = fs::read(manifest_store::manifest_path(&state_dir(&sandbox))).unwrap();
    let manifest_text = String::from_utf8(manifest_bytes).unwrap();
    assert!(
        !manifest_text.contains(UNIQUE_BRIEF_MARKER),
        "manifest must not carry brief text: {manifest_text}"
    );
    assert!(queue_store::brief_path(&state_dir(&sandbox), "20261209-builder-local01").is_file());
    assert!(queue_store::brief_path(&state_dir(&sandbox), "20261209-builder-local02").is_file());

    QueueStore::new(&state_dir(&sandbox))
        .cancel("20261209-builder-local02")
        .unwrap();
    let (resume_wrapper, _, _) = write_resume_wrapper(&sandbox, &[local.as_path()]);
    let preview = cli_with_herdr(&sandbox, &resume_wrapper, &["up", "--dry-run"]);
    assert_code(&preview, 0);
    let warn = stderr(&preview);
    assert!(
        warn.contains("20261209-builder-local02") && warn.contains("not recreated"),
        "resume must warn about the missing ticket:\n{warn}"
    );
    assert!(
        !warn.contains("20261209-builder-local01"),
        "resume must not warn about the ticket that is still queued:\n{warn}"
    );
}

#[test]
fn upgrade_prod_default_project_receives_no_stop_instruction() {
    let sandbox = Sandbox::new();
    configure_fleet(&sandbox, &[]);
    assert_code(&sandbox.cli(&["start", "sandbox"]), 0);
    assert_code(&run_production_prep(&sandbox, "default"), 0);
    assert!(!sandbox.root.join("production.log").exists());
    let prompts = fs::read_to_string(sandbox.root.join("production-prompts.jsonl")).unwrap();
    let prompt: Value = serde_json::from_str(prompts.lines().next().unwrap()).unwrap();
    assert!(prompt["prompt"]
        .as_str()
        .unwrap()
        .contains("Leave production stacks running"));
    assert!(!prompt["prompt"].as_str().unwrap().contains("compose down"));
    let manifest = manifest_store::load(&state_dir(&sandbox)).unwrap().unwrap();
    assert_eq!(
        manifest.projects[0].prod_stop,
        manifest_store::ProdStopState::default()
    );
}
