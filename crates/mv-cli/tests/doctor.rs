//! Project Git checks with isolated config, state, HOME and fake Herdr.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::Path;
use std::process::Command;

use mv_core::path::join;

fn doctor(project_name: &str, git_repo: bool, expected_code: i32) -> String {
    doctor_with(project_name, git_repo, expected_code, "", None)
}

/// `extra_config` is appended to `config.toml`; `roster` is the project's own
/// `.multiverse/roster.toml`.
fn doctor_with(
    project_name: &str,
    git_repo: bool,
    expected_code: i32,
    extra_config: &str,
    roster: Option<&str>,
) -> String {
    let root = mv_core::test_support::private_tempdir();
    for directory in ["home", "config", "state", "project"] {
        fs::create_dir(root.path().join(directory)).unwrap();
    }
    // Any other call ends with a code of its own and fails the check.
    let fake = support::stand_in(
        root.path(),
        "fake-herdr",
        serde_json::json!([
            {"args": ["--version"], "stdout": "herdr 0.9.5\n"},
            {"args": ["plugin", "config-dir", "multiverse"], "stdout": "config\n"},
        ]),
    );
    if let Some(roster) = roster {
        let directory = root.path().join("project/.multiverse");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("roster.toml"), roster).unwrap();
    }
    let config = root.path().join("config/config.toml");
    fs::write(
        &config,
        format!(
            "[accounts.test-seat]\nkind = 'codex'\nconfig_dir_var = 'CODEX_HOME'\nconfig_dir = {:?}\n\n[projects.{project_name}]\npath = {:?}\n{extra_config}",
            root.path().join("home"),
            root.path().join("project"),
        ),
    )
    .unwrap();
    fs::write(
        root.path().join("home/.gitconfig"),
        "[user]\nname = Test\nemail = test@example.invalid\n",
    )
    .unwrap();
    let command = |binary: &Path| {
        let mut command = Command::new(binary);
        command.env_clear();
        support::keep_system_environment(&mut command);
        command
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", root.path().join("home"))
            .env("USERPROFILE", root.path().join("home"))
            .env("HERDR_PLUGIN_CONFIG_DIR", root.path().join("config"))
            .env("HERDR_PLUGIN_STATE_DIR", root.path().join("state"))
            .env("MULTIVERSE_CONFIG", &config)
            .env("MULTIVERSE_STATE_DIR", root.path().join("state"))
            .env("MULTIVERSE_ALLOW_TEMP_PROJECTS", "1")
            .env("HERDR_BIN_PATH", &fake)
            .env("MV_TEST_FORBID_REAL_HERDR", "1")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", root.path().join("home/.gitconfig"))
            .current_dir(root.path().join("project"));
        command
    };
    if git_repo {
        let output = command(Path::new("git"))
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    let output = command(Path::new(env!("CARGO_BIN_EXE_multiverse")))
        .arg("doctor")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(expected_code),
        "stdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
    stdout
}

#[test]
fn home_hub_without_git_is_informational_and_passes() {
    let name = mv_state::activity::HUB_PROJECT_NAME;
    let output = doctor(name, false, 0);
    assert!(
        output.contains(&format!("- project {name}: not a git repo (home hub)")),
        "{output}"
    );
    assert!(!output.contains("git init"), "{output}");
    assert!(output.contains("All checks passed."), "{output}");
}

#[test]
fn ordinary_project_without_git_remains_an_issue() {
    let output = doctor("sandbox", false, 1);
    assert!(output.contains("✗ project sandbox git repo"), "{output}");
    assert!(output.contains("git init"), "{output}");
    assert!(!output.contains("(home hub)"), "{output}");
    assert!(output.contains("Doctor found 1 issue(s)."), "{output}");
}

#[test]
fn home_hub_with_git_still_passes_the_git_check() {
    let name = mv_state::activity::HUB_PROJECT_NAME;
    let output = doctor(name, true, 0);
    assert!(
        output.contains(&format!("✓ project {name} git repo")),
        "{output}"
    );
    assert!(!output.contains("not a git repo"), "{output}");
}

#[test]
fn a_roster_vendor_the_fleet_chain_leaves_out_is_a_warning_only() {
    let chains = "\n[projects.sandbox.chains]\nbuilder = ['test-seat']\n\n\
        [accounts.grok-seat]\nkind = 'grok'\nconfig_dir_var = 'GROK_HOME'\n\
        config_dir = '<<PLACEHOLDER: x>>'\n";
    let roster = "[chains]\nbuilder = ['test-seat', 'grok-seat']\n";
    let output = doctor_with("sandbox", true, 0, chains, Some(roster));
    let roster = join(Path::new("project"), ".multiverse/roster.toml");
    let fix = format!(
        "{}, or add it to `builder` under [projects.sandbox.chains]",
        roster.display()
    );
    for part in [
        "warning: project sandbox: roster.toml puts vendor grok in the builder chain",
        "Fix: Remove grok-seat from `builder` under [chains] in ",
        &fix,
        "All checks passed.",
    ] {
        assert!(output.contains(part), "missing {part:?}:\n{output}");
    }

    for roster in [None, Some("[chains]\nbuilder = ['test-seat']\n")] {
        let output = doctor_with("sandbox", true, 0, chains, roster);
        assert!(!output.contains("warning:"), "{roster:?}:\n{output}");
    }
}
