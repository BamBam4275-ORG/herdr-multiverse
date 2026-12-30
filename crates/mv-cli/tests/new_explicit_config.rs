//! Card `20261207-b-09a343`: `multiverse --config <explicit> new ... --yes`
//! registers the new project in the explicit config and starts it from that
//! same explicit config, leaving the default config untouched. When `--config`
//! is absent, `new` keeps registering and starting from the default config.
//!
//! Driven against the built `multiverse` binary and the repository's
//! `fake-herdr`, in isolated temp `HOME` / `HERDR_PLUGIN_CONFIG_DIR` / state
//! directories (`support::Sandbox`) with no pane or socket variables — never
//! the real fleet.
//!
//! Run with `cargo test -p mv-cli --test new_explicit_config --locked`.

// Unix only: its tests start agents, which is not supported on Windows yet.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use support::{assert_code, stdout, Sandbox};

struct ConfigSpec<'a> {
    seat_name: &'a str,
    short: &'a str,
    command: &'a str,
    pool: &'a str,
    extra_projects: &'a str,
}

fn write_fleet_config(sandbox: &Sandbox, dest: &Path, spec: &ConfigSpec<'_>) {
    let claude_home = sandbox.root.join(format!("{}-home", spec.seat_name));
    fs::create_dir_all(&claude_home).unwrap();
    let codex_home = sandbox.root.join("codex-home");
    let text = format!(
        r#"[accounts.{seat}]
kind = "claude"
short = "{short}"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{claude_home}'
pool = "{pool}"
command = "{command}"
interactive = true

[accounts.worker-a]
kind = "codex"
short = "wa"
config_dir_var = "CODEX_HOME"
config_dir = '{codex_home}'
pool = "codex:a"

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.scout.models]
codex = "gpt-test"
{extra}"#,
        seat = spec.seat_name,
        short = spec.short,
        claude_home = claude_home.display(),
        pool = spec.pool,
        command = spec.command,
        codex_home = codex_home.display(),
        extra = spec.extra_projects,
    );
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(dest, text).unwrap();
    mv_config::load::load_config(dest)
        .expect("test fixture config must load cleanly under the real schema");
}

fn calls_path(sandbox: &Sandbox) -> PathBuf {
    sandbox.root.join("fake-herdr-calls.jsonl")
}

/// Run the built `multiverse` binary with isolated temp `HOME` and
/// `HERDR_PLUGIN_CONFIG_DIR` (from `Sandbox::command`) and fake-herdr call
/// logging. When `keep_env_config` is `false`, `MULTIVERSE_CONFIG` is cleared
/// so the default config path resolves under the temp `HOME`.
fn cli_logged(sandbox: &Sandbox, keep_env_config: bool, args: &[&str]) -> Output {
    let _ = fs::remove_file(calls_path(sandbox));
    let mut cmd = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    cmd.env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .env("MV_FAKE_HERDR_CALLS", calls_path(sandbox));
    if !keep_env_config {
        cmd.env_remove("MULTIVERSE_CONFIG");
    }
    cmd.args(args)
        .output()
        .expect("run built multiverse binary")
}

fn calls(sandbox: &Sandbox) -> Vec<Vec<String>> {
    fs::read_to_string(calls_path(sandbox))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn launch_scripts(sandbox: &Sandbox) -> Vec<String> {
    calls(sandbox)
        .into_iter()
        .filter(|argv| argv.len() > 2 && argv[0] == "pane" && argv[1] == "run")
        .filter_map(|argv| argv.last().cloned())
        .collect()
}

fn renamed_agents(sandbox: &Sandbox) -> Vec<String> {
    calls(sandbox)
        .into_iter()
        .filter(|argv| argv.len() == 4 && argv[0] == "agent" && argv[1] == "rename")
        .map(|argv| argv[3].clone())
        .collect()
}

#[test]
fn new_with_explicit_config_starts_from_explicit_config_and_leaves_default_untouched() {
    let sandbox = Sandbox::new();
    let home_default = sandbox.root.join("home/.config/multiverse/config.toml");
    let plugin_default = sandbox.root.join("config/config.toml");
    let explicit = sandbox.root.join("explicit/config.toml");

    let default_spec = ConfigSpec {
        seat_name: "default-nexus",
        short: "ds",
        command: "claude-default",
        pool: "claude:default",
        extra_projects: "",
    };
    let explicit_spec = ConfigSpec {
        seat_name: "explicit-nexus",
        short: "es",
        command: "claude-explicit",
        pool: "claude:explicit",
        extra_projects: "",
    };
    write_fleet_config(&sandbox, &home_default, &default_spec);
    write_fleet_config(&sandbox, &plugin_default, &default_spec);
    write_fleet_config(&sandbox, &explicit, &explicit_spec);

    let home_default_before = fs::read(&home_default).unwrap();
    let plugin_default_before = fs::read(&plugin_default).unwrap();
    let target = sandbox.root.join("project-a");

    let output = cli_logged(
        &sandbox,
        false,
        &[
            "--config",
            explicit.to_str().unwrap(),
            "new",
            "project-a",
            "--path",
            target.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        !text.contains("did not start"),
        "new --config should start from the explicit config: {text}"
    );
    assert!(text.contains("project-a-nexu-es"), "{text}");
    assert!(text.contains("claude-explicit"), "{text}");
    assert_eq!(renamed_agents(&sandbox), ["project-a-nexu-es"], "{text}");
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-explicit"), "{scripts:?}");
    assert!(!scripts[0].contains("claude-default"), "{scripts:?}");
    assert!(
        target.join(".multiverse/nexus.md").is_file(),
        "start should write the project's Nexus seed"
    );

    let loaded = mv_config::load::load_config(&explicit).unwrap();
    assert!(
        loaded.projects.contains_key("project-a"),
        "explicit config should contain the registered project"
    );
    assert_eq!(
        fs::read(&home_default).unwrap(),
        home_default_before,
        "default config under HOME must stay untouched"
    );
    assert_eq!(
        fs::read(&plugin_default).unwrap(),
        plugin_default_before,
        "default config under HERDR_PLUGIN_CONFIG_DIR must stay untouched"
    );
}

#[test]
fn new_with_explicit_config_starts_explicit_fleet_when_default_also_has_same_name() {
    let sandbox = Sandbox::new();
    let home_default = sandbox.root.join("home/.config/multiverse/config.toml");
    let plugin_default = sandbox.root.join("config/config.toml");
    let explicit = sandbox.root.join("explicit/config.toml");

    let existing_project = format!(
        "\n[projects.project-a]\npath = '{}'\n",
        sandbox.project.display()
    );
    let default_spec = ConfigSpec {
        seat_name: "default-nexus",
        short: "ds",
        command: "claude-default",
        pool: "claude:default",
        extra_projects: &existing_project,
    };
    let explicit_spec = ConfigSpec {
        seat_name: "explicit-nexus",
        short: "es",
        command: "claude-explicit",
        pool: "claude:explicit",
        extra_projects: "",
    };
    write_fleet_config(&sandbox, &home_default, &default_spec);
    write_fleet_config(&sandbox, &plugin_default, &default_spec);
    write_fleet_config(&sandbox, &explicit, &explicit_spec);

    let home_default_before = fs::read(&home_default).unwrap();
    let plugin_default_before = fs::read(&plugin_default).unwrap();
    let target = sandbox.root.join("project-a");

    // Keep MULTIVERSE_CONFIG pointing at plugin_default so an unfixed
    // start_one_by_path would silently start from that fleet instead of
    // erroring on a missing project.
    let output = cli_logged(
        &sandbox,
        true,
        &[
            "--config",
            explicit.to_str().unwrap(),
            "new",
            "project-a",
            "--path",
            target.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(!text.contains("did not start"), "{text}");
    assert_eq!(renamed_agents(&sandbox), ["project-a-nexu-es"], "{text}");
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-explicit"), "{scripts:?}");
    assert!(!scripts[0].contains("claude-default"), "{scripts:?}");
    assert!(target.join(".multiverse/nexus.md").is_file());
    assert!(
        !sandbox.project.join(".multiverse/nexus.md").exists(),
        "default config's project with the same name must not be started"
    );

    let loaded = mv_config::load::load_config(&explicit).unwrap();
    assert!(loaded.projects.contains_key("project-a"));
    assert_eq!(fs::read(&home_default).unwrap(), home_default_before);
    assert_eq!(fs::read(&plugin_default).unwrap(), plugin_default_before);
}

#[test]
fn new_without_explicit_config_registers_and_starts_from_default_config() {
    let sandbox = Sandbox::new();
    let home_default = sandbox.root.join("home/.config/multiverse/config.toml");
    let explicit = sandbox.root.join("explicit/config.toml");

    let default_spec = ConfigSpec {
        seat_name: "default-nexus",
        short: "ds",
        command: "claude-default",
        pool: "claude:default",
        extra_projects: "",
    };
    let explicit_spec = ConfigSpec {
        seat_name: "explicit-nexus",
        short: "es",
        command: "claude-explicit",
        pool: "claude:explicit",
        extra_projects: "",
    };
    write_fleet_config(&sandbox, &home_default, &default_spec);
    write_fleet_config(&sandbox, &explicit, &explicit_spec);

    let explicit_before = fs::read(&explicit).unwrap();
    let target = sandbox.root.join("project-b");

    let output = cli_logged(
        &sandbox,
        false,
        &[
            "new",
            "project-b",
            "--path",
            target.to_str().unwrap(),
            "--yes",
        ],
    );
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(!text.contains("did not start"), "{text}");
    assert_eq!(renamed_agents(&sandbox), ["project-b-nexu-ds"], "{text}");
    let scripts = launch_scripts(&sandbox);
    assert_eq!(scripts.len(), 1, "{scripts:?}");
    assert!(scripts[0].contains("claude-default"), "{scripts:?}");
    assert!(!scripts[0].contains("claude-explicit"), "{scripts:?}");
    assert!(target.join(".multiverse/nexus.md").is_file());

    let loaded = mv_config::load::load_config(&home_default).unwrap();
    assert!(loaded.projects.contains_key("project-b"));
    assert_eq!(fs::read(&explicit).unwrap(), explicit_before);
}
