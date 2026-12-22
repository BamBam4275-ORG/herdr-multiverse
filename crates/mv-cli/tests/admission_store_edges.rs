//! Store refusals must remain visible without consuming reports or halting prep.
//! Sandbox canonicalizes its temporary root and isolates config/state/HOME/Herdr.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::Path;

use mv_state::activity::{self, ProjectLog, HUB_PROJECT_NAME};
use serde_json::Value;
use support::{assert_code, stderr, stdout, Sandbox};

const DAMAGED: &[u8] = b"{not json";

fn damage(path: &Path, directory: bool) {
    if directory {
        fs::create_dir(path).unwrap();
    } else {
        fs::write(path, DAMAGED).unwrap();
    }
}

fn assert_damage_preserved(path: &Path, directory: bool) {
    if directory {
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(path).unwrap().count(), 0);
    } else {
        assert_eq!(fs::read(path).unwrap(), DAMAGED);
    }
}

fn prep_refuses_store(file: &str) {
    for directory in [false, true] {
        let sandbox = Sandbox::new();
        let state = sandbox.root.join("runtime");
        let path = state.join(file);
        damage(&path, directory);
        for args in [
            vec!["upgrade-prep", "--project", "sandbox", "--timeout", "1"],
            vec![
                "down",
                "--for-upgrade",
                "--project",
                "sandbox",
                "--timeout",
                "1",
            ],
            vec!["upgrade-prep", "--project", "sandbox", "--dry-run"],
        ] {
            let output = sandbox.cli(&args);
            assert_code(&output, 1);
            let diagnostic = stderr(&output);
            assert!(
                diagnostic.contains(&path.display().to_string()),
                "{diagnostic}"
            );
            assert!(diagnostic.contains("aside to reset"), "{diagnostic}");
            assert!(
                !state.join("halt").exists(),
                "prep wrote a halt before refusing"
            );
            assert!(!mv_state::lifecycle::manifest_path(&state).exists());
            assert_damage_preserved(&path, directory);
        }
    }
}

#[test]
fn upgrade_prep_refuses_damaged_seat_store_before_halt_or_manifest() {
    prep_refuses_store("seat-state.json");
}

#[test]
fn upgrade_prep_refuses_damaged_breaker_store_before_halt_or_manifest() {
    prep_refuses_store("breaker-state.json");
}

#[test]
fn tasks_refused_seat_out_trip_keeps_cursor_and_later_mail_unread_until_retry() {
    for directory in [false, true] {
        // Exercise named projects, the cwd-outside-projects fleet view, and
        // the implicit fleet view from inside the hub.
        for scope in ["named", "fleet", "hub"] {
            let sandbox = Sandbox::new();
            let hub = sandbox.root.join("hub");
            fs::create_dir(&hub).unwrap();
            let config_path = sandbox.root.join("config/config.toml");
            let mut config = fs::read_to_string(&config_path).unwrap();
            config.push_str(&format!(
                "\n[projects.{HUB_PROJECT_NAME}]\npath = '{}'\n",
                hub.display()
            ));
            fs::write(config_path, config).unwrap();
            let log = ProjectLog::open(HUB_PROJECT_NAME, &hub);
            let hub_state = hub.join(".multiverse");
            let send = |id, body| {
                activity::send_message(
                    &log,
                    id,
                    "sandbox",
                    HUB_PROJECT_NAME,
                    body,
                    false,
                    None,
                    true,
                    &mv_core::redact::redact,
                )
                .unwrap();
            };
            send("prior", "Already handled");
            let prior = activity::read_inbox(&hub_state, &log, usize::MAX, true).unwrap();
            let cursor = prior.through_seq.unwrap();
            activity::acknowledge(&hub_state, &log, cursor, 1).unwrap();
            send("outage", "SEAT OUT: codex:integration - budget exhausted");
            send("later", "Later report must remain unread too");
            let cursor_bytes = fs::read(hub_state.join("activity.cursor")).unwrap();
            let ack_bytes = fs::read(hub_state.join("activity.lastack")).unwrap();
            let state = sandbox.root.join("runtime");
            let path = mv_state::breaker_store::store_path(&state);
            damage(&path, directory);
            let run = || {
                let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
                command.arg("tasks").arg("--reconcile");
                match scope {
                    "named" => {
                        command.arg(HUB_PROJECT_NAME);
                    }
                    "fleet" => {
                        command.current_dir(&sandbox.root);
                    }
                    "hub" => {
                        command.current_dir(&hub);
                    }
                    _ => unreachable!(),
                }
                command.output().unwrap()
            };
            let output = run();
            assert_code(&output, 1);
            let text = stdout(&output);
            assert!(text.contains(&path.display().to_string()), "{text}");
            assert!(text.contains("aside to reset"), "{text}");
            assert_eq!(activity::read_cursor(&hub_state, &log).unwrap(), cursor);
            assert_eq!(
                fs::read(hub_state.join("activity.cursor")).unwrap(),
                cursor_bytes
            );
            assert_eq!(
                fs::read(hub_state.join("activity.lastack")).unwrap(),
                ack_bytes
            );
            let unread = activity::read_inbox(&hub_state, &log, usize::MAX, true).unwrap();
            assert_eq!(
                unread
                    .messages
                    .iter()
                    .map(|m| m.id.as_str())
                    .collect::<Vec<_>>(),
                vec!["outage", "later"]
            );
            assert_damage_preserved(&path, directory);

            // Apply the diagnostic's reset, then prove the original report
            // is processed and acknowledged by the same command.
            fs::rename(&path, state.join("breaker-state.saved")).unwrap();
            let retried = run();
            assert_code(&retried, 0);
            assert!(stdout(&retried).contains("fenced: codex:integration"));
            assert!(
                mv_engine::breaker::pool_status(&state, "codex:integration")
                    .unwrap()
                    .open
            );
            assert!(activity::read_inbox(&hub_state, &log, usize::MAX, true)
                .unwrap()
                .messages
                .is_empty());
        }
    }
}

fn preview_sweep(shape: &str) {
    for read_only in [false, true] {
        for tick in [false, true] {
            let sandbox = Sandbox::new();
            let state = sandbox.root.join("runtime");
            let path = mv_state::breaker_store::store_path(&state);
            match shape {
                "damaged" => damage(&path, false),
                "directory" => damage(&path, true),
                "healthy" => fs::write(&path, b"{}").unwrap(),
                "missing" => {}
                _ => unreachable!(),
            }
            let before = fs::metadata(&path).ok().map(|m| m.modified().unwrap());
            let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
            command
                .args(["sweep"])
                .env("MULTIVERSE_CODEX_BIN", sandbox.root.join("never-run-codex"));
            if tick {
                command.arg("--tick");
            }
            if read_only {
                command.env("MULTIVERSE_READ_ONLY", "1");
            } else {
                command.arg("--dry-run");
            }
            let output = command.output().unwrap();
            let damaged = matches!(shape, "damaged" | "directory");
            assert_code(&output, i32::from(damaged));
            let text = stdout(&output);
            if damaged {
                assert!(
                    text.contains("degraded: admission state unreadable:"),
                    "{text}"
                );
                assert!(text.contains(&path.display().to_string()), "{text}");
                assert!(text.contains("aside to reset"), "{text}");
                assert_damage_preserved(&path, shape == "directory");
            } else {
                assert!(!text.contains("admission state unreadable:"), "{text}");
                if shape == "healthy" {
                    assert_eq!(fs::read(&path).unwrap(), b"{}");
                } else {
                    assert!(!path.exists());
                }
            }
            assert_eq!(
                fs::metadata(&path).ok().map(|m| m.modified().unwrap()),
                before
            );
            assert!(!state.join("breaker-state.json.lock").exists());
            assert!(!state.join("status/status.json").exists());
        }
    }
}

#[test]
fn preview_sweeps_report_damaged_breaker_store_and_exit_one_without_store_writes() {
    preview_sweep("damaged");
    preview_sweep("directory");
}

#[test]
fn preview_sweeps_keep_healthy_and_missing_breaker_stores_unchanged() {
    preview_sweep("healthy");
    preview_sweep("missing");
}

#[test]
fn status_json_marks_damaged_caps_unknown_and_keeps_healthy_caps_distinct() {
    let sandbox = Sandbox::new();
    let path = mv_state::seatstate_store::store_path(&sandbox.root.join("runtime"));
    for shape in [
        "missing",
        "healthy",
        "capped",
        "damaged",
        "directory",
        "breaker-only",
    ] {
        match shape {
            "healthy" => fs::write(&path, b"{}").unwrap(),
            "capped" => fs::write(&path, br#"{"test-seat":{"cap":2}}"#).unwrap(),
            "damaged" => fs::write(&path, DAMAGED).unwrap(),
            "directory" => {
                fs::remove_file(&path).unwrap();
                fs::create_dir(&path).unwrap();
            }
            "breaker-only" => {
                fs::remove_dir(&path).unwrap();
                fs::write(sandbox.root.join("runtime/breaker-state.json"), DAMAGED).unwrap();
            }
            _ => {}
        }
        let output = sandbox.cli(&["status", "--json"]);
        assert_code(&output, 0);
        assert!(stderr(&output).is_empty());
        let doc: Value = serde_json::from_str(&stdout(&output)).unwrap();
        let seat = doc["seats"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "test-seat")
            .unwrap();
        if matches!(shape, "damaged" | "directory") {
            assert!(seat["cap"].is_null(), "{seat}");
            assert_eq!(seat["cap_unknown"], true, "{seat}");
            assert_eq!(seat["available"], false, "{seat}");
            assert!(seat["degraded"]
                .as_str()
                .unwrap()
                .contains("seat-state.json"));
            assert_damage_preserved(&path, shape == "directory");
        } else {
            assert!(seat.get("cap_unknown").is_none(), "{seat}");
            if shape == "capped" {
                assert_eq!(seat["cap"], 2);
            } else {
                assert!(seat["cap"].is_null(), "{seat}");
            }
        }
    }
}
