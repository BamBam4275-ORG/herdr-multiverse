//! `start --reseed` through the built binary: the closing line, and `check`
//! naming a Nexus that is still owed a re-point (card `20261230-b-027c35`,
//! `20261230-b-ed421d`). Each refusal is a unit test in `commands::start`.
//!
//! Uses an isolated fake Herdr and temporary HOME/config/state directories,
//! never the real fleet.
//!
//! Run with `cargo test -p mv-cli --test start_reseed --locked`.

#[allow(dead_code)]
mod support;

#[cfg(unix)]
use std::fs;

use mv_engine::nexus_seed;
use support::{assert_code, stdout, Sandbox};

/// Fails without `owed_repoint_note` in `check`, when it moves behind
/// `--verbose`, or when it changes the exit code or the mark.
#[test]
fn check_names_an_owed_repoint_with_and_without_verbose() {
    let sandbox = Sandbox::new();
    let seed = nexus_seed::seed_path(&sandbox.project);
    for args in [&["check"][..], &["check", "--verbose"][..]] {
        let before = sandbox.cli(args);
        assert!(!stdout(&before).contains("owed a re-point"), "{before:?}");
        assert!(
            !nexus_seed::repoint_is_owed(&seed).unwrap(),
            "check must write no mark"
        );

        nexus_seed::owe_repoint(&seed).unwrap();
        let output = sandbox.cli(args);
        let text = stdout(&output);
        assert_code(&output, before.status.code().unwrap());
        assert!(
            text.contains("note: sandbox's Nexus is still owed a re-point")
                && text.contains("Run `multiverse start sandbox --reseed`"),
            "{text}"
        );
        assert!(!text.contains("recipient's Nexus"), "{text}");
        assert!(
            nexus_seed::repoint_is_owed(&seed).unwrap(),
            "check must not clear the mark"
        );
        nexus_seed::clear_repoint(&seed).unwrap();
    }
}

/// Fails when `run` stops counting a closed project or a failed one, or
/// prints the line of a run without `--reseed`.
// Unix only: starts an agent, which is not supported on Windows yet.
#[cfg(unix)]
#[test]
fn the_closing_line_of_a_reseed_counts_closed_and_failed_projects() {
    let sandbox = Sandbox::new();
    fs::rename(&sandbox.recipient, sandbox.root.join("moved")).unwrap();
    let output = sandbox.cli(&["start", "sandbox", "recipient", "--reseed"]);
    let text = stdout(&output);
    assert_code(&output, 1);
    assert!(
        text.contains("\nreloaded 0 of 2; 0 already current, 0 refused, 1 failed, 1 not open\n"),
        "{text}"
    );
    assert!(!text.contains("opened 0 of"), "{text}");
}
