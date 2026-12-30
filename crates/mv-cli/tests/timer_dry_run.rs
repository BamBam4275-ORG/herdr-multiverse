//! `multiverse timer install --dry-run` (backlog `20261203-b-57df22`,
//! quota park slice 5), driven against the real built binary in an
//! isolated `support::Sandbox` (temp HOME, config, state). Only the
//! dry-run path runs here: it resolves the job's program and fleet
//! environment from the process exactly as a real install would, and
//! writes and loads nothing. Real install/uninstall/status, which reach
//! `launchctl`/`systemctl`, are covered against a fake runner in
//! `commands::timer`'s own unit tests — never here.
//!
//! Run with `cargo test -p mv-cli --test timer_dry_run --locked`.
//!
//! On Windows even `--dry-run` and `refresh` ask Task Scheduler what it has
//! under the task's name, and no test of this crate may reach it. So all but
//! one test here are for launchd and systemd only; the task's files and
//! commands are covered in `commands::timer`'s unit tests.

#[allow(dead_code)]
mod support;

#[cfg(unix)]
use std::path::Path;

use support::{assert_code, Sandbox};
#[cfg(unix)]
use support::{stderr, stdout};

// Unix only: Windows would ask the real Task Scheduler.
#[cfg(unix)]
#[test]
fn dry_run_bakes_the_absolute_fleet_env_and_this_binary_and_writes_nothing() {
    let sandbox = Sandbox::new();
    let before = sandbox.snapshot();
    let output = sandbox.cli(&["timer", "install", "--dry-run", "--interval-minutes", "30"]);
    assert_code(&output, 0);
    let out = stdout(&output);
    assert_eq!(
        sandbox.snapshot(),
        before,
        "dry run wrote something:\n{out}"
    );

    // As the OS reports it: never canonicalized (fix round for
    // `20261203-b-57df22`).
    let binary = Path::new(env!("CARGO_BIN_EXE_multiverse"));
    let config = sandbox.root.join("config/config.toml");
    let state = sandbox.root.join("runtime");
    let home = sandbox.root.join("home");
    if cfg!(target_os = "macos") {
        assert!(out.contains("nothing written"), "{out}");
        let plist = home.join("Library/LaunchAgents/multiverse.sweep-tick.plist");
        assert!(
            out.contains(&format!("would write {}:", plist.display())),
            "{out}"
        );
        assert!(
            out.contains(&format!("<string>{}</string>", binary.display())),
            "{out}"
        );
        for (key, value) in [
            ("MULTIVERSE_CONFIG", &config),
            ("MULTIVERSE_STATE_DIR", &state),
        ] {
            assert!(
                out.contains(&format!(
                    "<key>{key}</key>\n\t\t<string>{}</string>",
                    value.display()
                )),
                "{key}: {out}"
            );
        }
        assert!(out.contains("<integer>1800</integer>"), "{out}");
        assert!(out.contains("would run: launchctl bootstrap gui/"), "{out}");
    } else if out.contains("systemd --user is not available") {
        // `install_systemd` prints this and a crontab line when no user
        // manager answers — including `--dry-run`. "nothing written" is
        // `print_plan`'s phrasing, used only when systemd is available.
        assert!(out.contains("nothing was written"), "{out}");
        assert!(out.contains("*/30 * * * *"), "{out}");
        assert!(
            out.contains(&format!("MULTIVERSE_CONFIG={}", config.display())),
            "{out}"
        );
        assert!(
            out.contains(&format!("MULTIVERSE_STATE_DIR={}", state.display())),
            "{out}"
        );
        assert!(out.contains(&binary.display().to_string()), "{out}");
    } else {
        // `Sandbox` points XDG_CONFIG_HOME at `home/.config`.
        assert!(out.contains("nothing written"), "{out}");
        let timer = home.join(".config/systemd/user/multiverse-sweep-tick.timer");
        assert!(
            out.contains(&format!("would write {}:", timer.display())),
            "{out}"
        );
        assert!(out.contains(&format!("ExecStart=\"{}\" sweep --tick", binary.display())));
        assert!(out.contains(&format!(
            "Environment=\"MULTIVERSE_CONFIG={}\"",
            config.display()
        )));
        assert!(out.contains(&format!(
            "Environment=\"MULTIVERSE_STATE_DIR={}\"",
            state.display()
        )));
    }
    assert!(!out.contains("MULTIVERSE_READ_ONLY"), "{out}");
}

/// No LaunchAgent/systemd unit in the sandbox HOME: refresh is a no-op.
/// Does not install a timer first — that path reaches `id`/`pgrep` through
/// the real runner, and a live `sweep --tick` on the host would refuse it.
// Unix only: Windows would ask the real Task Scheduler.
#[cfg(unix)]
#[test]
fn refresh_with_no_timer_exits_0_and_writes_nothing() {
    let sandbox = Sandbox::new();
    let before = sandbox.snapshot();
    for args in [
        &["timer", "refresh"][..],
        &["timer", "refresh", "--dry-run"],
    ] {
        let output = sandbox.cli(args);
        assert_code(&output, 0);
        let out = stdout(&output);
        assert_eq!(
            sandbox.snapshot(),
            before,
            "{} wrote something:\n{out}",
            args.join(" ")
        );
        assert!(out.contains("not installed"), "{out}");
        assert!(out.contains("nothing to refresh"), "{out}");
        assert!(!out.contains("would run:"), "{out}");
        assert!(!out.contains("launchctl"), "{out}");
        assert!(!out.contains("systemctl"), "{out}");
    }
}

#[test]
fn a_missing_config_is_needs_config_before_anything_else() {
    let sandbox = Sandbox::new();
    let missing = sandbox.root.join("config/absent.toml");
    let output = sandbox.cli(&["timer", "status", "--config", missing.to_str().unwrap()]);
    assert_code(&output, 3);
}

/// One job environment value out of a dry run's plist or unit, whichever
/// this host would write (`None` for the crontab fallback).
#[cfg(unix)]
fn job_env(out: &str, key: &str) -> Option<String> {
    if let Some((_, rest)) = out.split_once(&format!("<key>{key}</key>\n\t\t<string>")) {
        return rest.split_once("</string>").map(|(v, _)| v.to_owned());
    }
    out.split_once(&format!("Environment=\"{key}="))
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(v, _)| v.to_owned())
}

/// Run through a `PATH`-style symlink, the job runs the symlink — not the
/// binary it points at — and its `PATH` is minimal: the symlink's
/// directory, `herdr`'s, then the system directories, each once. Revert
/// `SelfInvocation`'s no-canonicalize rule (canonicalize `current_exe`)
/// and this fails on macOS. Linux's `/proc/self/exe` is already resolved
/// by the kernel, so there only the `PATH` half is asserted.
// Unix only: Windows would ask the real Task Scheduler.
#[cfg(unix)]
#[test]
fn dry_run_through_a_symlink_writes_the_symlink_and_a_minimal_path() {
    let sandbox = Sandbox::new();
    let link_dir = sandbox.root.join("home/.local/bin");
    std::fs::create_dir_all(&link_dir).unwrap();
    let link = link_dir.join("multiverse");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_multiverse"), &link).unwrap();
    let before = sandbox.snapshot();
    let output = sandbox
        .command(&link)
        .args(["timer", "install", "--dry-run"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let out = stdout(&output);
    assert_eq!(sandbox.snapshot(), before, "dry run wrote something");
    let binary = Path::new(env!("CARGO_BIN_EXE_multiverse"));
    if cfg!(target_os = "macos") {
        assert!(
            out.contains(&format!("<string>{}</string>", link.display())),
            "{out}"
        );
        assert!(
            !out.contains(&format!("<string>{}</string>", binary.display())),
            "{out}"
        );
    }
    let Some(path) = job_env(&out, "PATH") else {
        return; // crontab fallback: no systemd --user on this host
    };
    let dirs: Vec<&str> = path.split(':').collect();
    let mut unique = dirs.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(dirs.len(), unique.len(), "duplicate PATH entry: {path}");
    let program_dir = if cfg!(target_os = "macos") {
        link_dir.clone()
    } else {
        binary
            .canonicalize()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf()
    };
    assert_eq!(dirs[0], program_dir.display().to_string(), "{path}");
    // The sandbox's fake `HERDR_BIN_PATH`, baked into the job as well.
    let herdr = job_env(&out, "HERDR_BIN_PATH").expect("HERDR_BIN_PATH in the job env");
    let herdr_dir = Path::new(&herdr).parent().unwrap().display().to_string();
    assert_eq!(dirs[1], herdr_dir, "{path}");
    let system = if cfg!(target_os = "macos") {
        "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
    } else {
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
    };
    assert_eq!(&path[path.len() - system.len()..], system, "{path}");
    assert_eq!(dirs.len(), 2 + system.split(':').count(), "{path}");
}

/// `MULTIVERSE_INVOCATION` (the plugin wrapper's quoted script-derived
/// binary) wins over the running binary's own path.
// Unix only: Windows would ask the real Task Scheduler.
#[cfg(unix)]
#[test]
fn dry_run_runs_multiverse_invocation_when_set() {
    let sandbox = Sandbox::new();
    let plugin = sandbox.root.join("plugin dir/bin/multiverse");
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .args(["timer", "install", "--dry-run"])
        .env("MULTIVERSE_INVOCATION", format!("'{}'", plugin.display()))
        .output()
        .unwrap();
    assert_code(&output, 0);
    let out = stdout(&output);
    if cfg!(target_os = "macos") {
        assert!(
            out.contains(&format!("<string>{}</string>", plugin.display())),
            "{out}"
        );
    } else if !out.contains("systemd --user is not available") {
        assert!(
            out.contains(&format!("ExecStart=\"{}\" sweep --tick", plugin.display())),
            "{out}"
        );
    }
    assert!(
        !out.contains(env!("CARGO_BIN_EXE_multiverse")),
        "{out}\n{}",
        stderr(&output)
    );
}
