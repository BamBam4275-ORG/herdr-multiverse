//! Corrupt or unreadable `grant-state.json` must fail open for dispatch
//! admission with one stderr warning while ordinary caps still hold.

#[allow(dead_code)]
mod support;

use std::fs;

use support::{assert_code, stderr, stdout, Sandbox};

const WARNING_PREFIX: &str = "warning: grant state unreadable (";
const WARNING_SUFFIX: &str = "); grants ignored, ordinary caps enforced";

fn grant_state_path(sandbox: &Sandbox) -> std::path::PathBuf {
    mv_state::grant_store::store_path(&sandbox.root.join("runtime"))
}

fn assert_single_unreadable_grant_warning(err_text: &str) {
    let matches: Vec<&str> = err_text
        .lines()
        .filter(|line| line.starts_with(WARNING_PREFIX) && line.ends_with(WARNING_SUFFIX))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one unreadable grant-state warning on stderr, got {}: {err_text:?}",
        matches.len()
    );
}

#[test]
fn dry_run_proceeds_with_single_warning_when_grant_state_is_corrupt() {
    let sandbox = Sandbox::new();
    let store = grant_state_path(&sandbox);
    fs::write(&store, "{corrupt").unwrap();

    let output = sandbox.dispatch("Inspect unreadable grant state", &["--dry-run"]);
    assert_code(&output, 0);
    assert!(stdout(&output).contains("selected    test-seat"));
    assert_single_unreadable_grant_warning(&stderr(&output));
    assert_eq!(fs::read_to_string(&store).unwrap(), "{corrupt");
}

// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn real_dispatch_proceeds_under_ordinary_caps_with_single_warning_when_grant_state_is_corrupt() {
    let sandbox = Sandbox::new();
    let store = grant_state_path(&sandbox);
    fs::write(&store, "{corrupt").unwrap();

    let output = sandbox.dispatch("Dispatch under ordinary caps", &["--yes"]);
    assert_code(&output, 0);
    let out = stdout(&output);
    assert!(
        out.contains("Dispatched scout on test-seat"),
        "expected ordinary dispatch to succeed:\nstdout:\n{out}\nstderr:\n{}",
        stderr(&output)
    );
    assert_single_unreadable_grant_warning(&stderr(&output));
    assert_eq!(
        fs::read_to_string(&store).unwrap(),
        "{corrupt",
        "ordinary dispatch must not overwrite or consume corrupt grant-state.json"
    );
}

#[test]
fn corrupt_grant_state_does_not_bypass_ordinary_fleet_cap() {
    let sandbox = Sandbox::new();
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    fs::write(&config_path, format!("max_concurrent = 1\n{config}")).unwrap();

    let log = sandbox.project.join(".multiverse/routing.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(
        log,
        "2026-12-06T00:00:00Z\tevent=dispatch\ttask=20261206-scout-aaaaaa\trole=scout\taccount=test-seat\tagent=sandbox-scout-1-test-seat\n\
         2026-12-06T00:00:01Z\tevent=started\ttask=20261206-scout-aaaaaa\tpane=w52:p2\n",
    )
    .unwrap();
    // Register the live pane in fake-herdr so live recount confirms 1 running agent.
    fs::write(
        sandbox.root.join("fake-herdr.json"),
        r#"{"panes":{},"agents":{"sandbox-scout-1-test-seat":{"name":"sandbox-scout-1-test-seat","pane_id":"w52:p2","agent_status":"working","state_change_seq":1}}}"#,
    )
    .unwrap();
    fs::write(grant_state_path(&sandbox), "{corrupt").unwrap();

    let output = sandbox.dispatch("Refuse full fleet with corrupt grants", &["--dry-run"]);
    assert_code(&output, 3);
    let err = stderr(&output);
    assert_single_unreadable_grant_warning(&err);
    assert!(err.contains("max_concurrent is 1"), "{err}");
    assert!(!err.contains("could not verify grant state"), "{err}");
}
