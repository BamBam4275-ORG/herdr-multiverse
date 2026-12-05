//! `multiverse upgrade-prep` and `multiverse down --for-upgrade` (card
//! `20261204-b-a5fa56`, slice 2 of card `e5a941`): end-to-end tests against
//! the real built `multiverse` binary and the repository's `fake-herdr`, in
//! isolated config/state/HOME (`support::Sandbox`) — never the live fleet.
//!
//! Run with `cargo test -p mv-cli --test lifecycle_upgrade_prep --locked`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use mv_state::activity::HUB_PROJECT_NAME;
use mv_state::lifecycle::{self as manifest_store, ManifestState, PassdownState};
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
  python3 - "$STATE" "$AGENT" "$WRAP_LIST" "$LOG" "$HALT_EXISTS" "$HALT_PREFIX" "$MANIFEST_EXISTS" <<'PY'
import json, os, sys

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
