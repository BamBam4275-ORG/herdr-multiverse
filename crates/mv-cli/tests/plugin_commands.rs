//! The guards of the public CLI hold for the command inside the hidden
//! `multiverse plugin action`. What the plugin commands print and run is
//! compared with the scripts in `scripts/tests/test_plugin_parity.py`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use support::{assert_code, stderr, stdout, Sandbox};
#[cfg(unix)]
use support::{manifest_dir, KillOnDrop};

/// The built binary as `bin/multiverse` of a plugin checkout. A link, not a
/// copy: a file this process has just written can be busy when it is started.
/// Windows, where a link needs a right that few users have, gets a copy.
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
        let binary = root
            .join("bin")
            .join(format!("multiverse{}", std::env::consts::EXE_SUFFIX));
        #[cfg(unix)]
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_multiverse"), &binary).unwrap();
        #[cfg(windows)]
        fs::copy(env!("CARGO_BIN_EXE_multiverse"), &binary).unwrap();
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

/// How every action and every step of an event ends on Windows: card
/// `20261229-b-ca0f0b`.
#[cfg(windows)]
const NOT_ON_WINDOWS: &str = "plugin actions do not run on Windows yet";

/// Fails if an action gets as far as its command, or changes a file, while the
/// form of `MULTIVERSE_INVOCATION` on Windows is not decided.
#[cfg(windows)]
#[test]
fn every_action_is_refused_on_windows() {
    let (sandbox, plugin) = (Sandbox::new(), Plugin::new());
    let project = sandbox.project.to_str().unwrap().to_owned();
    for words in [
        &["action", "start", "sandbox"][..],
        &["action", "dispatch", &project, "task", "--yes"],
        &["action", "status", "--write"],
        &["action", "board"],
    ] {
        let output = unchanged(&sandbox, plugin.command(&sandbox, words));
        assert_code(&output, 3);
        let error = stderr(&output);
        assert!(error.contains(NOT_ON_WINDOWS), "{words:?}: {error}");
        assert_eq!(stdout(&output), "", "{words:?}");
    }
}

/// Fails if the action skips `commands::run`: a retired Nexus session could
/// then start projects through the plugin.
// Unix only: no plugin action runs on Windows yet.
#[cfg(unix)]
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
// Unix only: no plugin action runs on Windows yet.
#[cfg(unix)]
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
// Unix only: no plugin action runs on Windows yet.
#[cfg(unix)]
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
        &["event"],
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

/// The pane that [`Sandbox::seed_task`] gives its task.
const TASK_PANE: &str = "w52:p100";

/// [`Sandbox::seed_task`] without its last line, the recorded outcome: the
/// status file says `done`, and reconcile has that to record.
fn seed_unrecorded_task(sandbox: &Sandbox) {
    sandbox.seed_task();
    let log = sandbox.project.join(".multiverse/routing.log");
    let text = fs::read_to_string(&log).unwrap();
    let (open, _) = text.split_once("2025-01-01T00:02:00").unwrap();
    fs::write(&log, open).unwrap();
}

#[cfg(unix)]
fn recorded_outcomes(sandbox: &Sandbox) -> usize {
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    log.matches("event=result").count()
}

/// `command` as Herdr starts it for an event, with a window that outlasts any
/// test.
fn with_event(mut command: Command, name: &str, payload: &str) -> Command {
    command
        .env_remove("HERDR_PANE_ID")
        .env("HERDR_PLUGIN_EVENT", name)
        .env("HERDR_PLUGIN_EVENT_JSON", payload)
        .env("MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS", "3600")
        .stdin(Stdio::null());
    command
}

#[cfg(unix)]
fn task_pane_exited(command: Command) -> Command {
    let payload = format!(r#"{{"data":{{"pane_id":"{TASK_PANE}"}}}}"#);
    with_event(command, "pane.exited", &payload)
}

/// The old script in the checkout of `plugin`, which starts the same program.
#[cfg(unix)]
fn old_script(sandbox: &Sandbox, plugin: &Plugin) -> Command {
    let scripts = plugin.binary.parent().unwrap().with_file_name("scripts");
    let script = scripts.join("reconcile-event.sh");
    if !script.exists() {
        fs::create_dir(&scripts).unwrap();
        let source = manifest_dir().join("../../scripts/reconcile-event.sh");
        fs::copy(source, &script).unwrap();
    }
    let mut command = sandbox.command("/bin/sh");
    command.arg(script);
    command
}

/// Starts all of `commands` before it waits for the first; requires exit code
/// 0 and returns how many reconciled, which only those print about.
#[cfg(unix)]
fn reconciled_at_once(commands: Vec<Command>) -> usize {
    let running: Vec<_> = commands
        .into_iter()
        .map(|mut command| {
            command.stdout(Stdio::piped()).stderr(Stdio::piped());
            KillOnDrop::new(command.spawn().unwrap())
        })
        .collect();
    let outputs: Vec<_> = running
        .into_iter()
        .map(|child| child.wait_with_output().unwrap())
        .collect();
    for output in &outputs {
        assert_code(output, 0);
    }
    outputs
        .iter()
        .filter(|output| !output.stdout.is_empty())
        .count()
}

/// Fails if an event that names no finished task is an error, prints, or
/// leaves a file behind: Herdr sends them all day.
#[test]
fn an_event_without_a_finished_task_does_nothing() {
    let (sandbox, plugin) = (Sandbox::new(), Plugin::new());
    seed_unrecorded_task(&sandbox);
    let changed = "pane.agent_status_changed";
    let working = format!(r#"{{"data":{{"pane_id":"{TASK_PANE}","agent_status":"working"}}}}"#);
    let created = format!(r#"{{"data":{{"pane_id":"{TASK_PANE}"}}}}"#);
    for (name, payload) in [
        ("pane.exited", "{}"),
        ("pane.exited", "not json"),
        ("pane.exited", r#"{"data":{"pane_id":"$(touch surprise)"}}"#),
        // A pane of no project.
        ("pane.exited", r#"{"data":{"pane_id":"w99:p99"}}"#),
        (
            changed,
            r#"{"data":{"pane_id":"w99:p99","agent_status":"idle"}}"#,
        ),
        (changed, working.as_str()),
        ("pane.created", created.as_str()),
    ] {
        let command = with_event(plugin.command(&sandbox, &["event"]), name, payload);
        let output = unchanged(&sandbox, command);
        // Whether a pane belongs to a task is a question for a step, which
        // Windows refuses. It must still change nothing.
        #[cfg(windows)]
        if payload.contains("w99:p99") {
            assert_code(&output, 3);
            assert_eq!(stdout(&output), "", "{name} {payload}");
            let error = stderr(&output);
            assert!(error.contains(NOT_ON_WINDOWS), "{name} {payload}: {error}");
            continue;
        }
        assert_code(&output, 0);
        assert_eq!(stdout(&output) + &stderr(&output), "", "{name} {payload}");
    }
}

/// Fails if events of one pane reconcile more than once, or record more than
/// one outcome, or if the project of another task is touched.
// Unix only: no step of a plugin event runs on Windows yet.
#[cfg(unix)]
#[test]
fn six_events_at_once_give_one_reconcile() {
    let (sandbox, plugin) = (Sandbox::new(), Plugin::new());
    seed_unrecorded_task(&sandbox);
    let events = (0..6)
        .map(|_| task_pane_exited(plugin.command(&sandbox, &["event"])))
        .collect();
    assert_eq!(reconciled_at_once(events), 1);
    assert_eq!(recorded_outcomes(&sandbox), 1);
    assert!(sandbox.root.join("runtime/status/status.json").is_file());
    assert!(!sandbox.recipient.join(".multiverse/routing.log").exists());
}

/// Fails if one side does not read the stamp of the other: a checkout can have
/// both while its manifest changes over.
// Unix only: runs the shell script that the command replaces.
#[cfg(unix)]
#[test]
fn the_script_and_the_command_respect_each_others_stamp() {
    for script_first in [true, false] {
        let plugin = Plugin::new();
        let (first, second) = (Sandbox::new(), Sandbox::new());
        for (sandbox, use_script, reconciles) in
            [(&first, script_first, 1), (&second, !script_first, 0)]
        {
            seed_unrecorded_task(sandbox);
            let mut command = task_pane_exited(if use_script {
                old_script(sandbox, &plugin)
            } else {
                plugin.command(sandbox, &["event"])
            });
            // One state directory for both, so that the second event finds a
            // stamp for a task that is not recorded yet.
            command.env("HERDR_PLUGIN_STATE_DIR", first.root.join("runtime"));
            assert_eq!(reconciled_at_once(vec![command]), reconciles);
            assert_eq!(recorded_outcomes(sandbox), reconciles);
        }
    }
}

/// Fails if a script and a command in the same instant disturb each other.
/// They have different locks, so each side may reconcile once; the outcome is
/// recorded once all the same.
// Unix only: runs the shell script that the command replaces.
#[cfg(unix)]
#[test]
fn the_script_and_the_command_at_once_record_one_outcome() {
    let (sandbox, plugin) = (Sandbox::new(), Plugin::new());
    seed_unrecorded_task(&sandbox);
    let events = (0..6)
        .map(|number| {
            task_pane_exited(if number % 2 == 0 {
                old_script(&sandbox, &plugin)
            } else {
                plugin.command(&sandbox, &["event"])
            })
        })
        .collect();
    let reconciled = reconciled_at_once(events);
    assert!((1..=2).contains(&reconciled), "{reconciled}");
    assert_eq!(recorded_outcomes(&sandbox), 1);
    // The script takes a file `task-*.lock` for somebody's lock.
    let mut left: Vec<_> = fs::read_dir(sandbox.root.join("runtime/reconcile-event"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "debounce.lock")
        .collect();
    left.sort();
    assert_eq!(left, ["task-20250101-fixer-abcdef.stamp"]);
}
