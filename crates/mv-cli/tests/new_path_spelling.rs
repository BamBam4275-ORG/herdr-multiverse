//! Card `20261207-b-1822c8`: `multiverse new --path` names an already
//! registered project by any spelling of its path. A relative path, a path
//! with a `..` component, and a symlink to the registered directory each
//! take the documented already-registered path — the same exit code and
//! plan as the exact spelling — instead of being refused as "not empty and
//! is not registered as a project".
//!
//! Revert check: compare the raw `--path` against the raw configured path
//! again (`project_path(project) == Some(target.as_path())` in
//! `commands/new.rs`) and each spelling test exits 1 with the "not empty"
//! refusal instead of 0.
//!
//! Driven against the built `multiverse` binary with `--dry-run` inside
//! `support::Sandbox` (fake `HERDR_BIN_PATH`, temp HOME/config/state), which
//! registers `[projects.sandbox]` at the absolute, canonical
//! `<root>/project with spaces` — a non-empty git repository.
//!
//! Run with `cargo test -p mv-cli --test new_path_spelling --locked`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::Path;
use std::process::Output;

use support::{assert_code, stdout, Sandbox};

fn new_dry_run(sandbox: &Sandbox, cwd: &Path, name: &str, path: &str) -> Output {
    sandbox.cli_in(cwd, &["new", name, "--path", path, "--dry-run"])
}

/// The exact, absolute spelling of the registered path: the baseline every
/// other spelling must match.
fn exact_spelling(sandbox: &Sandbox) -> (String, Output) {
    let exact = sandbox.project.to_str().unwrap().to_owned();
    let output = new_dry_run(sandbox, &sandbox.project, "sandbox", &exact);
    assert_code(&output, 0);
    assert!(
        stdout(&output).contains("4. start 'sandbox' (already registered)"),
        "{}",
        stdout(&output)
    );
    (exact, output)
}

/// `spelled` must take the same path as the exact spelling: same exit code,
/// and the same plan with only the echoed `--path` spelling differing.
fn assert_matches_exact(sandbox: &Sandbox, spelling: &str, spelled: &Output) {
    let config_before = fs::read(sandbox.root.join("config/config.toml")).unwrap();
    let (exact, exact_output) = exact_spelling(sandbox);
    assert_eq!(
        spelled.status.code(),
        exact_output.status.code(),
        "{spelling:?} should exit like the exact spelling: {}",
        stdout(spelled)
    );
    let text = stdout(spelled);
    assert!(
        !text.contains("is not registered as a project"),
        "{spelling:?} was treated as unregistered: {text}"
    );
    assert!(
        !text.contains("register project"),
        "{spelling:?} planned a duplicate registration: {text}"
    );
    assert_eq!(
        text,
        stdout(&exact_output).replace(&exact, spelling),
        "{spelling:?} should print the exact spelling's plan"
    );
    assert_eq!(
        fs::read(sandbox.root.join("config/config.toml")).unwrap(),
        config_before,
        "dry-run must not change the config"
    );
}

#[test]
fn new_relative_path_to_registered_project_takes_already_registered_path() {
    let sandbox = Sandbox::new();
    let spelling = "project with spaces";
    let output = new_dry_run(&sandbox, &sandbox.root, "sandbox", spelling);
    assert_matches_exact(&sandbox, spelling, &output);
}

#[test]
fn new_dotdot_path_to_registered_project_takes_already_registered_path() {
    let sandbox = Sandbox::new();
    let spelling = sandbox
        .root
        .join("recipient")
        .join("..")
        .join("project with spaces")
        .to_str()
        .unwrap()
        .to_owned();
    let output = new_dry_run(&sandbox, &sandbox.project, "sandbox", &spelling);
    assert_matches_exact(&sandbox, &spelling, &output);
}

#[test]
fn new_symlink_to_registered_project_takes_already_registered_path() {
    let sandbox = Sandbox::new();
    let link = sandbox.root.join("linked-project");
    // On Windows a junction, which leads there like a symlink.
    mv_core::test_support::link_dir(&sandbox.project, &link);
    let spelling = link.to_str().unwrap().to_owned();
    let output = new_dry_run(&sandbox, &sandbox.project, "sandbox", &spelling);
    assert_matches_exact(&sandbox, &spelling, &output);
}

/// The normalization must not change a not-yet-created target: it is still
/// unregistered, and the plan still registers it at the spelling given.
#[test]
fn new_nonexistent_path_still_plans_a_registration() {
    let sandbox = Sandbox::new();
    let target = sandbox.root.join("fresh-project");
    let output = new_dry_run(
        &sandbox,
        &sandbox.project,
        "fresh-project",
        target.to_str().unwrap(),
    );
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.contains(&format!(
            "4. register project 'fresh-project' at {} in config.toml",
            target.display()
        )),
        "{text}"
    );
    assert!(!target.exists(), "dry-run must not create the target");
}
