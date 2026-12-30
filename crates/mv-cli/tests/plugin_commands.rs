//! The guards of the public CLI hold for the command inside the hidden
//! `multiverse plugin action`. What the plugin commands print and run is
//! compared with the scripts in `scripts/tests/test_plugin_parity.py`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use support::{assert_code, stderr, stdout, Sandbox};

/// The built binary as `bin/multiverse` of a plugin checkout. A link, not a
/// copy: a file this process has just written can be busy when it is started.
/// Beside the sandbox, so that its snapshots do not read the program.
struct Plugin {
    _temp: tempfile::TempDir,
    binary: PathBuf,
}

impl Plugin {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("plugin checkout");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(
            root.join("herdr-plugin.toml"),
            format!("version = \"{}\"\n", env!("CARGO_PKG_VERSION")),
        )
        .unwrap();
        let binary = root.join("bin/multiverse");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_multiverse"), &binary).unwrap();
        Self {
            _temp: temp,
            binary,
        }
    }

    fn command(&self, sandbox: &Sandbox, words: &[&str]) -> Command {
        let mut command = sandbox.command(&self.binary);
        command.arg("plugin").args(words);
        command
    }
}

/// Runs the command and requires that it changed no file.
fn unchanged(sandbox: &Sandbox, mut command: Command) -> Output {
    let before = sandbox.snapshot();
    let output = command.output().unwrap();
    assert_eq!(sandbox.snapshot(), before, "{command:?}");
    output
}

/// Fails if the action skips `commands::run`: a retired Nexus session could
/// then start projects through the plugin.
#[test]
fn the_nexus_guard_applies_to_the_action() {
    let (sandbox, plugin) = (Sandbox::new(), Plugin::new());
    fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/nexus.claim"),
        serde_json::to_vec(&serde_json::json!({
            "project_root": sandbox.project,
            "workspace_id": "w52",
            "pane_id": "w52:p1",
            "agent_name": "sandbox-nexus",
            "token": "current-token",
            "started_at": "2026-12-01T00:00:00Z"
        }))
        .unwrap(),
    )
    .unwrap();
    let mut start = plugin.command(&sandbox, &["action", "start", "sandbox"]);
    start.env("MULTIVERSE_NEXUS_TOKEN", "old-token");
    let output = unchanged(&sandbox, start);
    assert_code(&output, 2);
    assert!(
        stderr(&output).contains("this session is no longer the Nexus for sandbox"),
        "{}",
        stderr(&output)
    );
    assert_eq!(stdout(&output), "");
}

/// Fails if the action reaches the handler without the `--yes` check.
#[test]
fn dispatch_and_council_still_need_yes() {
    let (sandbox, plugin) = (Sandbox::new(), Plugin::new());
    let project = sandbox.project.to_str().unwrap().to_owned();
    for words in [
        &["action", "dispatch", &project, "task"][..],
        // Refused for `--yes` before the missing task is reported.
        &["action", "dispatch", &project],
    ] {
        let command = plugin.command(&sandbox, words);
        let output = unchanged(&sandbox, command);
        assert_code(&output, 1);
        assert!(
            stderr(&output).contains("--yes"),
            "{words:?}: {}",
            stderr(&output)
        );
    }
    let mut council = plugin.command(&sandbox, &["action", "council", &project, "question"]);
    let output = council.output().unwrap();
    assert_code(&output, 1);
    assert!(stderr(&output).contains("--yes"), "{}", stderr(&output));
}

/// Fails if an inherited marker survives: `status --write` would write.
#[test]
fn an_inherited_read_only_marker_is_replaced() {
    let (sandbox, plugin) = (Sandbox::new(), Plugin::new());
    for inherited in ["", "0"] {
        let mut command = plugin.command(&sandbox, &["action", "status", "--write"]);
        command.env("MULTIVERSE_READ_ONLY", inherited);
        let output = unchanged(&sandbox, command);
        assert_code(&output, 1);
        assert!(
            stderr(&output).contains("refused under MULTIVERSE_READ_ONLY=1"),
            "{}",
            stderr(&output)
        );
    }
}

/// Fails if a named configuration is ignored in favour of Herdr's.
#[test]
fn commands_for_herdrs_fleet_refuse_a_config_flag() {
    let (sandbox, plugin) = (Sandbox::new(), Plugin::new());
    for words in [
        &["inspect-task"][..],
        &["reclaim-preview"],
        &["open", "dashboard"],
        &["pane", "pickers"],
    ] {
        let words = [words, &["--config", "other.toml"]].concat();
        let command = plugin.command(&sandbox, &words);
        let output = unchanged(&sandbox, command);
        assert_code(&output, 3);
        assert!(
            stderr(&output).contains("takes no --config"),
            "{}",
            stderr(&output)
        );
    }
}
