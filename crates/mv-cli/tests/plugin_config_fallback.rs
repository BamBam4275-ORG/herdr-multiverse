//! Card 20261225-b-27814b: ambiguous legacy fallback and lane plugin dirs.
//! Uses only the repository fake Herdr and isolated support::Sandbox paths.

#[allow(dead_code)]
mod support;

use std::fs;
use std::process::Command;

use mv_core::path::join;
use support::{assert_code, stderr, stdout, Sandbox};

fn without_config_override(sandbox: &Sandbox) -> Command {
    let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
    command
        .env_remove("MULTIVERSE_CONFIG")
        .env_remove("HERDR_PLUGIN_CONFIG_DIR");
    command
}

#[test]
fn legacy_fallback_with_a_default_plugin_directory_refuses_before_loading_either_config() {
    let sandbox = Sandbox::new();
    let legacy = join(&sandbox.root, "home/.config/multiverse/config.toml");
    let plugin_dir = join(
        &sandbox.root,
        "home/.config/herdr/plugins/config/multiverse",
    );
    fs::create_dir_all(&plugin_dir).unwrap();
    // Directory existence alone triggers the refusal, including before the
    // plugin config is created. A malformed legacy file must never be parsed.
    for legacy_contents in [fs::read_to_string(&legacy).unwrap(), "[broken".into()] {
        fs::write(&legacy, legacy_contents).unwrap();
        let before = sandbox.snapshot();
        let output = without_config_override(&sandbox)
            .args(["projects", "--names"])
            .output()
            .unwrap();
        assert_code(&output, 3);
        let error = stderr(&output);
        assert!(error.contains("refusing legacy config fallback"), "{error}");
        assert!(error.contains(&legacy.display().to_string()), "{error}");
        assert!(error.contains(&plugin_dir.display().to_string()), "{error}");
        assert!(error.contains("--config"), "{error}");
        assert!(error.contains("MULTIVERSE_CONFIG"), "{error}");
        assert!(stdout(&output).is_empty());
        assert_eq!(sandbox.snapshot(), before);
    }
}

#[test]
fn explicit_config_overrides_still_win_with_both_locations_present() {
    let sandbox = Sandbox::new();
    let legacy = join(&sandbox.root, "home/.config/multiverse/config.toml");
    let plugin_dir = join(
        &sandbox.root,
        "home/.config/herdr/plugins/config/multiverse",
    );
    fs::create_dir_all(&plugin_dir).unwrap();
    let plugin_config = plugin_dir.join("config.toml");
    fs::copy(sandbox.root.join("config/config.toml"), &plugin_config).unwrap();
    fs::write(&legacy, "[broken").unwrap();
    let before = sandbox.snapshot();
    for cli_override in [false, true] {
        let mut command = without_config_override(&sandbox);
        if cli_override {
            command
                .env("MULTIVERSE_CONFIG", &legacy)
                .args(["--config", plugin_config.to_str().unwrap()]);
        } else {
            command.env("MULTIVERSE_CONFIG", &plugin_config);
        }
        let output = command.args(["projects", "--names"]).output().unwrap();
        assert_code(&output, 0);
        assert!(stdout(&output).contains("sandbox"));
        assert!(stderr(&output).is_empty(), "{}", stderr(&output));
        assert_eq!(sandbox.snapshot(), before);
    }
}

#[test]
fn legacy_only_config_keeps_the_standalone_default() {
    let sandbox = Sandbox::new();
    let before = sandbox.snapshot();
    let output = without_config_override(&sandbox)
        .args(["projects", "--names"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(stdout(&output).contains("sandbox"));
    assert_eq!(sandbox.snapshot(), before);
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn codex_native_and_command_dispatches_supply_resolved_plugin_directories() {
    for account_command in ["", "codex-wrap"] {
        let sandbox = Sandbox::new();
        let config_path = sandbox.root.join("config/config.toml");
        if !account_command.is_empty() {
            let config = fs::read_to_string(&config_path).unwrap();
            fs::write(
                &config_path,
                format!("[accounts.test-seat]\ncommand = '{account_command}'\n")
                    + config.strip_prefix("[accounts.test-seat]\n").unwrap(),
            )
            .unwrap();
        }
        let before = sandbox.snapshot();
        let dry = sandbox.dispatch("Inspect the layout", &["--dry-run"]);
        assert_code(&dry, 0);
        let report = stdout(&dry);
        for (name, directory) in [
            ("HERDR_PLUGIN_CONFIG_DIR", sandbox.root.join("config")),
            ("HERDR_PLUGIN_STATE_DIR", sandbox.root.join("runtime")),
        ] {
            assert!(
                report.contains(&format!("  env         {name}={}\n", directory.display())),
                "{report}"
            );
        }
        assert_eq!(sandbox.snapshot(), before);

        let calls_path = sandbox.root.join("herdr-calls.jsonl");
        let output = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            // Stale inherited plugin values must not reach the worker.
            .env("HERDR_PLUGIN_CONFIG_DIR", sandbox.root.join("stale-config"))
            .env("HERDR_PLUGIN_STATE_DIR", sandbox.root.join("stale-state"))
            .env("MV_FAKE_HERDR_CALLS", &calls_path)
            .env("MV_FAKE_HERDR_COMMAND_KIND", "codex")
            .args([
                "dispatch",
                sandbox.project.to_str().unwrap(),
                "Inspect the layout",
                "--role",
                "scout",
                "--timeout",
                "5",
                "--yes",
            ])
            .output()
            .unwrap();
        assert_code(&output, 0);
        let calls: Vec<Vec<String>> = fs::read_to_string(&calls_path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let split = calls
            .iter()
            .find(|argv| argv.starts_with(&["pane".into(), "split".into()]))
            .expect("dispatch creates a pane with the worker environment");
        for (name, directory) in [
            ("HERDR_PLUGIN_CONFIG_DIR", sandbox.root.join("config")),
            ("HERDR_PLUGIN_STATE_DIR", sandbox.root.join("runtime")),
        ] {
            let value = format!("{name}={}", directory.display());
            assert!(
                split
                    .windows(2)
                    .any(|pair| pair[0] == "--env" && pair[1] == value),
                "command={account_command:?}: {split:?}"
            );
        }
        assert!(
            split
                .windows(2)
                .any(|pair| pair[0] == "--env" && pair[1] == "MULTIVERSE_PROJECT=sandbox"),
            "command={account_command:?}: {split:?}"
        );
        assert!(calls
            .iter()
            .any(|argv| argv.starts_with(&["agent".into(), "prompt".into()])));
    }
}
