//! Setting a fleet up and reading its records: `add`, `onboard`, `doctor`,
//! `check`, `halt`, `backlog`, `tasks` and `result`, against the built program
//! in a `support::Sandbox`. No test here starts an agent, so all of them run on
//! every system.
//!
//! Run with `cargo test -p mv-cli --test setup_and_records --locked`.

#[allow(dead_code)]
mod support;

use std::fs;

use support::{assert_code, stand_in, stderr, stdout, Sandbox};

#[test]
fn halt_on_status_and_off_round_trip_only_in_isolated_runtime_state() {
    let sandbox = Sandbox::new();
    let before = sandbox.snapshot();
    let initial = sandbox.cli(&["halt", "status"]);
    assert_code(&initial, 0);
    assert!(stdout(&initial).contains("not halted"));
    assert_eq!(sandbox.snapshot(), before);

    let on = sandbox.cli(&["halt", "on", "--reason", "integration maintenance"]);
    assert_code(&on, 0);
    assert!(stdout(&on).contains("fleet halted since"));
    assert!(stdout(&on).contains("integration maintenance"));
    let halted = sandbox.snapshot();
    let changed: Vec<_> = halted
        .iter()
        .filter(|(path, bytes)| before.get(*path) != Some(*bytes))
        .collect();
    assert!(!changed.is_empty(), "halt must persist its state");
    assert!(changed.iter().all(|(path, _)| path.starts_with("runtime")));
    for (path, bytes) in &before {
        assert_eq!(
            halted.get(path),
            Some(bytes),
            "halt changed an existing fixture file"
        );
    }
    let status = sandbox.cli(&["halt", "status"]);
    assert_code(&status, 0);
    assert_eq!(stdout(&status), stdout(&on));
    assert_eq!(sandbox.snapshot(), halted);

    let off = sandbox.cli(&["halt", "off"]);
    assert_code(&off, 0);
    let status = sandbox.cli(&["halt", "status"]);
    assert_code(&status, 0);
    assert_eq!(stdout(&status), stdout(&initial));
    assert!(!sandbox.root.join("fake-herdr.json").exists());
    assert!(!sandbox.project.join(".multiverse").exists());
}

/// Python's `_sweep` (`cli.py:12592-12594`) only prints `_fleet_halt_line`
/// `if halt is not None` — an unhalted fleet gets no banner line at all,
/// never an explicit "fleet is not halted." (that text is `halt status`'s
/// own, a different command). Found via `conformance/diff_fuzz.py` seed
/// 50001.
#[test]
fn sweep_prints_no_halt_banner_when_the_fleet_is_not_halted() {
    let sandbox = Sandbox::new();
    let output = sandbox.cli(&["sweep", "--dry-run"]);
    assert_code(&output, 0);
    assert!(
        !stdout(&output).contains("not halted"),
        "{}",
        stdout(&output)
    );
}

/// Regression for card `20261102-b-a61e83`: `fake-herdr` now implements
/// `plugin config-dir <id>` alongside `--version`, so `doctor`'s
/// binary and plugin checks have happy paths to run against. Before this test,
/// nothing in this suite ever drove `doctor::run`'s success line at all —
/// a regression there (a broken version parse, a dropped `plugin`
/// subcommand call) would have shipped unnoticed.
#[test]
fn doctor_reports_herdr_reachable_against_the_fake_binary() {
    let sandbox = Sandbox::new();
    let doctor = sandbox.cli(&["doctor"]);
    let output = stdout(&doctor);
    assert!(
        output.contains("herdr 0.9.3, minimum 0.9.0"),
        "doctor did not report the herdr-reachable success line: {output}"
    );
    assert!(
        output.contains("✓ multiverse plugin config-dir"),
        "{output}"
    );
    assert!(
        !output.contains("herdr reachable"),
        "doctor fell back to the herdr-unreachable line: {output}"
    );
}

/// Card `20261219-b-bf7dfc`: plugin registration and binary reachability
/// are independent probes. A failed config-dir must not blame PATH.
#[test]
fn doctor_reports_plugin_config_dir_failure_separately_from_version() {
    let sandbox = Sandbox::new();
    let healthy = sandbox.cli(&["doctor"]);
    // Every call but this one gets the answer of the ordinary fake.
    let unregistered = stand_in(
        &sandbox.root,
        "unregistered",
        serde_json::json!([
            {"args": ["plugin", "config-dir", "..."], "code": 1},
            {"pass": true},
        ]),
    );
    let doctor = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &unregistered)
        .arg("doctor")
        .output()
        .unwrap();
    assert_code(&doctor, 1);
    let output = stdout(&doctor);
    assert!(output.contains("✓ herdr 0.9.3, minimum 0.9.0"), "{output}");
    assert!(
        output.contains("✗ multiverse plugin config-dir"),
        "{output}"
    );
    assert!(
        output.contains("Fix: Register the multiverse plugin"),
        "{output}"
    );
    assert!(!output.contains("✗ herdr reachable"), "{output}");
    assert!(!output.contains("Fix: Install herdr"), "{output}");
    let issue_count = |text: &str| text.lines().filter(|line| line.starts_with('✗')).count();
    assert_eq!(issue_count(&output), issue_count(&stdout(&healthy)) + 1);
}

#[test]
fn tasks_reads_completed_legacy_role_history_without_rewriting_it() {
    let sandbox = Sandbox::new();
    let task = sandbox.seed_task();
    let before = sandbox.snapshot();
    let output = sandbox.cli(&["tasks", "--no-reconcile", "--read-only"]);
    assert_code(&output, 0);
    let tasks = stdout(&output);
    assert!(tasks.contains(task), "{tasks}");
    assert!(tasks.contains("done"), "{tasks}");
    assert!(tasks.contains("test-seat"), "{tasks}");
    assert_eq!(sandbox.snapshot(), before);
}

#[test]
fn result_reads_completed_legacy_role_artifact_without_rewriting_it() {
    let sandbox = Sandbox::new();
    let task = sandbox.seed_task();
    // `Sandbox::new()` disables Git auto-maintenance and auto-gc so fixture
    // commits never spawn detached `git maintenance` children that race this
    // full-tree snapshot (card `20261206-b-a039fb`).
    let before = sandbox.snapshot();
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .args(["result", task])
        .env_remove("HERDR_PANE_ID")
        .env_remove("HERDR_SOCKET_PATH")
        .output()
        .expect("read result outside a Herdr pane");
    assert_code(&output, 0);
    let expected = fs::read_to_string(
        sandbox
            .project
            .join(".multiverse/tasks")
            .join(task)
            .join("result.md"),
    )
    .unwrap();
    assert_eq!(stdout(&output).trim_end(), expected.trim_end());
    let after = sandbox.snapshot();
    assert!(
        after == before,
        "result changed sandbox files: {:?}",
        before
            .keys()
            .chain(after.keys())
            .filter(|path| before.get(*path) != after.get(*path))
            .collect::<std::collections::BTreeSet<_>>()
    );
}

#[test]
fn backlog_add_list_show_and_done_persist_a_card() {
    let sandbox = Sandbox::new();
    let added = sandbox.cli(&[
        "backlog",
        "add",
        "Repair fixture issue",
        "--why",
        "A reproducible failure",
        "--role",
        "builder",
    ]);
    assert_code(&added, 0);
    let text = stdout(&added);
    let id = text
        .split_whitespace()
        .nth(1)
        .expect("added <id> to sandbox");
    assert!(text.starts_with("added "), "{text}");
    let listed = sandbox.cli(&["backlog", "list"]);
    assert_code(&listed, 0);
    assert!(stdout(&listed).contains(id));
    assert!(stdout(&listed).contains("Repair fixture issue"));
    let shown = sandbox.cli(&["backlog", "show", id]);
    assert_code(&shown, 0);
    assert!(stdout(&shown).contains("A reproducible failure"));
    assert_code(
        &sandbox.cli(&["backlog", "done", id, "--evidence", "Verified in fixture"]),
        0,
    );
    let shown = sandbox.cli(&["backlog", "show", id]);
    assert_code(&shown, 0);
    assert!(stdout(&shown).contains("done"));
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(log.contains("event=backlog"), "{log}");
    assert!(log.contains("state=open"), "{log}");
    assert!(log.contains("state=done"), "{log}");
    assert!(log.contains("role=builder"), "{log}");
    assert!(!log.contains("role=fixer"), "{log}");
}

#[test]
fn backlog_retitle_updates_list_records_annotation_and_survives_log_replay() {
    let sandbox = Sandbox::new();
    let added = sandbox.cli(&[
        "backlog",
        "add",
        "FOR OPERATOR: decide rollout strategy",
        "--why",
        "Decided hours ago; card is open, not asked",
    ]);
    assert_code(&added, 0);
    let added_text = stdout(&added);
    let id = added_text
        .split_whitespace()
        .nth(1)
        .expect("added <id> to sandbox");

    // Multi-word unquoted <title...> joins into the new title.
    let retitled = sandbox.cli(&[
        "backlog", "retitle", id, "Rollout:", "use", "staged", "canary",
    ]);
    assert_code(&retitled, 0);
    assert!(
        stdout(&retitled).contains(&format!("{id} retitled.")),
        "{}",
        stdout(&retitled)
    );

    // `backlog list` shows the new title and drops the stale one.
    let listed = sandbox.cli(&["backlog", "list"]);
    assert_code(&listed, 0);
    let list_out = stdout(&listed);
    assert!(
        list_out.contains("Rollout: use staged canary"),
        "{list_out}"
    );
    assert!(!list_out.contains("FOR OPERATOR:"), "{list_out}");

    // `backlog show` displays the new title and lists the old title as an annotation.
    let shown = sandbox.cli(&["backlog", "show", id]);
    assert_code(&shown, 0);
    let show_out = stdout(&shown);
    assert!(
        show_out.contains("  title: Rollout: use staged canary"),
        "{show_out}"
    );
    assert!(
        show_out.contains("retitled from: FOR OPERATOR: decide rollout strategy"),
        "{show_out}"
    );

    // Remove the sidecar index so the next reads replay routing.log from scratch.
    let log_path = sandbox.project.join(".multiverse/routing.log");
    let _ = fs::remove_file(sandbox.project.join(".multiverse/routing.idx"));
    let _ = fs::remove_file(sandbox.project.join(".multiverse/routing.idx.fp"));

    let replayed_items = mv_state::backlog::read_items(&sandbox.project, false);
    assert_eq!(replayed_items.len(), 1);
    assert_eq!(replayed_items[0].title, "Rollout: use staged canary");
    assert_eq!(replayed_items[0].annotations.len(), 1);
    assert_eq!(
        replayed_items[0].annotations[0].note,
        "retitled from: FOR OPERATOR: decide rollout strategy"
    );

    let shown_after_replay = sandbox.cli(&["backlog", "show", id]);
    assert_code(&shown_after_replay, 0);
    assert_eq!(stdout(&shown_after_replay), show_out);

    // Log uses only standard event=backlog and event=annotation records so older readers keep working.
    let raw_log = fs::read_to_string(&log_path).unwrap();
    let events: Vec<String> = raw_log
        .lines()
        .map(|line| mv_state::log::parse(line).unwrap().event().to_string())
        .collect();
    assert_eq!(events, vec!["backlog", "backlog", "annotation"]);

    // Retitling with the same title is a no-op and does not append another annotation.
    let repeat = sandbox.cli(&["backlog", "retitle", id, "Rollout: use staged canary"]);
    assert_code(&repeat, 0);
    assert!(
        stdout(&repeat).contains("already has that title"),
        "{}",
        stdout(&repeat)
    );
    assert_eq!(fs::read_to_string(&log_path).unwrap(), raw_log);
}

#[test]
fn backlog_add_fills_a_missing_source_from_the_task_id_and_an_explicit_one_wins() {
    let sandbox = Sandbox::new();
    let lane = "20261229-builder-aaaaaa";
    for (task_id, extra, expected) in [
        (Some(lane), None, lane),
        (Some(lane), Some("proj#6000"), "proj#6000"),
        (None, None, ""),
        // Never a reason to refuse the card.
        (Some("not a task id"), None, ""),
    ] {
        let mut command = sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
        command.args(["backlog", "add", "a finding"]);
        if let Some(source) = extra {
            command.args(["--source", source]);
        }
        if let Some(task_id) = task_id {
            command.env("MULTIVERSE_TASK_ID", task_id);
        }
        assert_code(&command.output().unwrap(), 0);
        let items = mv_state::backlog::read_items(&sandbox.project, false);
        assert_eq!(
            items.last().unwrap().source,
            expected,
            "{task_id:?} {extra:?}"
        );
    }
}

#[test]
fn backlog_add_names_similar_open_cards_and_still_adds() {
    let sandbox = Sandbox::new();
    let add = |title: &str| {
        let output = sandbox.cli(&["backlog", "add", title]);
        assert_code(&output, 0);
        let id = stdout(&output)
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_owned();
        // The result line is all of stdout, match or no match.
        assert_eq!(stdout(&output), format!("added {id} to sandbox.\n"));
        (id, stderr(&output))
    };
    let (first, hint) = add("Sweep drops the retry marker");
    assert_eq!(hint, "1 open card in this project.\n");
    let (_, hint) = add("Board colors are unreadable");
    assert_eq!(hint, "2 open cards in this project.\n");

    // The same title word for word: named, and added all the same.
    let (second, hint) = add("Sweep drops the retry marker");
    assert!(
        hint.starts_with("3 open cards in this project.\n"),
        "{hint}"
    );
    assert!(
        hint.contains(&format!("multiverse backlog annotate {first} --note")),
        "{hint}"
    );
    assert!(
        !hint.contains(&format!("annotate {second}")),
        "the new card is not its own duplicate: {hint}"
    );
    let items = mv_state::backlog::read_items(&sandbox.project, true);
    assert_eq!(items.len(), 3);
    assert_eq!(items[2].item, second);
}

#[test]
fn backlog_retitle_rejects_empty_titles_unknown_ids_and_done_cards() {
    let sandbox = Sandbox::new();
    let added = sandbox.cli(&["backlog", "add", "Initial title"]);
    assert_code(&added, 0);
    let added_text = stdout(&added);
    let id = added_text
        .split_whitespace()
        .nth(1)
        .expect("added <id> to sandbox");

    let log_path = sandbox.project.join(".multiverse/routing.log");
    let before = fs::read_to_string(&log_path).unwrap();

    // Unknown id exits with the same code as other backlog commands (3).
    let show_unknown = sandbox.cli(&["backlog", "show", "20261204-b-ffffff"]);
    let retitle_unknown = sandbox.cli(&["backlog", "retitle", "20261204-b-ffffff", "New title"]);
    assert_code(&show_unknown, 3);
    assert_code(&retitle_unknown, 3);
    assert_eq!(retitle_unknown.status.code(), show_unknown.status.code());

    // Empty and whitespace-only titles are rejected without mutating the log.
    for blank in ["", "   "] {
        let empty = sandbox.cli(&["backlog", "retitle", id, blank]);
        assert_code(&empty, 1);
        assert!(
            stderr(&empty).contains("title must not be empty"),
            "{}",
            stderr(&empty)
        );
    }
    assert_eq!(fs::read_to_string(&log_path).unwrap(), before);

    // Done cards are refused with exit 3, matching `backlog reprioritize`.
    assert_code(
        &sandbox.cli(&["backlog", "done", id, "--evidence", "done"]),
        0,
    );
    let after_done = fs::read_to_string(&log_path).unwrap();
    let retitle_done = sandbox.cli(&["backlog", "retitle", id, "Too late"]);
    assert_code(&retitle_done, 3);
    assert_eq!(fs::read_to_string(&log_path).unwrap(), after_done);
}

#[test]
fn backlog_uses_configured_project_from_subdirectories_and_lanes() {
    let sandbox = Sandbox::new();
    let created = sandbox.cli(&["backlog", "add", "project root card"]);
    assert_code(&created, 0);
    let item = stdout(&created)
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned();
    let lane = sandbox.project.join(".multiverse/worktrees/fixture/src");
    fs::create_dir_all(lane.join(".multiverse")).unwrap();
    let shown = sandbox.cli_in(&lane, &["backlog", "show", &item]);
    assert_code(&shown, 0);
    assert!(stdout(&shown).contains("project root card"));
    let added = sandbox.cli_in(&lane, &["backlog", "add", "from lane"]);
    assert_code(&added, 0);
    assert_eq!(
        mv_state::backlog::read_items(&sandbox.project, false).len(),
        2
    );
    assert!(!lane.join(".multiverse/backlog.jsonl").exists());
    let outside = sandbox.root.join("outside");
    fs::create_dir_all(outside.join(".multiverse")).unwrap();
    assert_code(&sandbox.cli_in(&outside, &["backlog", "add", "refuse"]), 3);
}

#[test]
fn add_non_git_refusal_keeps_config_and_project_unchanged() {
    let sandbox = Sandbox::new();
    let project = sandbox.root.join("non-git");
    fs::create_dir(&project).unwrap();
    let config = sandbox.root.join("config/config.toml");
    let before = fs::read(&config).unwrap();
    for flags in [vec![], vec!["--dry-run"]] {
        let mut args = vec!["add", project.to_str().unwrap()];
        args.extend(flags);
        let output = sandbox.cli(&args);
        assert_code(&output, 3);
        assert!(stderr(&output).contains("git init"));
        assert_eq!(fs::read(&config).unwrap(), before);
        assert_eq!(fs::read_dir(&project).unwrap().count(), 0);
    }
}

#[test]
fn check_reports_oversized_logs_docker_context_and_idle_sleep_without_writes() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
    let log = sandbox.project.join(".multiverse/routing.log");
    let content = "comment\n".repeat(10_001);
    fs::write(&log, &content).unwrap();
    fs::write(
        sandbox.project.join("Dockerfile"),
        "FROM scratch\nCOPY . /app\n",
    )
    .unwrap();
    let fake_pmset = stand_in(
        &sandbox.root,
        "fake-pmset",
        serde_json::json!([{
            "stdout": "System-wide power settings:\nCurrently in use:\n sleep 10\n",
        }]),
    );
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MULTIVERSE_PMSET_BIN", &fake_pmset)
        .arg("check")
        .output()
        .unwrap();
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(text.contains("routing log is 10,001 lines"), "{text}");
    assert!(
        text.contains("without excluding .multiverse in .dockerignore"),
        "{text}"
    );
    assert!(text.contains("idle-sleep"), "{text}");
    assert_eq!(fs::read_to_string(log).unwrap(), content);
    assert!(!sandbox.root.join("runtime/breaker-state.json").exists());
}

/// One folder has many spellings on Windows; on Unix the two here are the same.
#[test]
fn add_refuses_a_folder_that_the_config_names_in_another_spelling() {
    let sandbox = Sandbox::new();
    let config = sandbox.root.join("config/config.toml");
    let project = sandbox.project.display().to_string();
    let other = if cfg!(windows) {
        project.to_lowercase().replace('\\', "/")
    } else {
        project.clone()
    };
    let text = fs::read_to_string(&config).unwrap();
    assert!(text.contains(&project), "{text}");
    fs::write(&config, text.replace(&project, &other)).unwrap();
    let before = fs::read(&config).unwrap();
    let output = sandbox.cli(&["add", &project, "--name", "again"]);
    assert_code(&output, 3);
    assert!(
        stdout(&output).contains("is already registered as a project."),
        "{}",
        stdout(&output)
    );
    assert_eq!(fs::read(&config).unwrap(), before);
}

/// The whole first run without questions: a config that loads, with the three
/// default seats below the sandbox's home and the first project, and nothing
/// asked of Herdr.
#[test]
fn onboard_without_questions_writes_a_config_with_seats_and_project() {
    let sandbox = Sandbox::new();
    let config = sandbox.root.join("fresh").join("config.toml");
    let output = sandbox.cli(&[
        "onboard",
        "--non-interactive",
        "--config",
        config.to_str().unwrap(),
        "--project",
        sandbox.project.to_str().unwrap(),
        "--name",
        "first",
    ]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(text.contains("Day-one cheat sheet"), "{text}");
    assert_eq!(
        text.contains("On Windows `multiverse start`, `up` and `dispatch` are not supported yet."),
        cfg!(windows),
        "{text}"
    );

    // Only the program itself loads it: this process has no state folder of
    // its own, which the hub project's default path needs.
    let config_word = config.to_str().unwrap();
    assert_code(&sandbox.cli(&["projects", "--config", config_word]), 0);
    let written: toml_edit::DocumentMut = fs::read_to_string(&config).unwrap().parse().unwrap();
    let home = sandbox.root.join("home");
    for (seat, folder) in [
        ("claude-personal", ".claude-personal"),
        ("chatgpt-personal", ".codex-personal"),
        ("grok", ".grok"),
    ] {
        assert_eq!(
            written["accounts"][seat]["config_dir"].as_str(),
            home.join(folder).to_str(),
            "{seat}"
        );
    }
    assert_eq!(
        written["projects"]["first"]["path"].as_str(),
        sandbox.project.to_str()
    );
    assert!(!sandbox.root.join("fake-herdr.json").exists());
}

/// Row #39: a Claude seat without `command` exhausts the chain that names
/// it (`SkipCause.NO_COMMAND` → `ChainExhaustedError`). `check` reports
/// the row and exits 3, matching `test_check_reports_a_missing_claude_command_wrapper`.
#[test]
fn check_reports_unresolved_claude_chain_as_needs_config() {
    let sandbox = Sandbox::new();
    let config = format!(
        r#"[accounts.primary]
kind = "claude"
short = "pr"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{home}'
pool = "claude:primary"

[roles.scout]
write_scope = "none"
effort = "low"
on_exhausted = "degrade"
skills = []

[roles.scout.models]
claude = "m"

[projects.sandbox]
path = '{project}'

[projects.sandbox.chains]
scout = ["primary"]
"#,
        home = sandbox.root.join("codex-home").display(),
        project = sandbox.project.display(),
    );
    fs::write(sandbox.root.join("config/config.toml"), config).unwrap();
    let output = sandbox.cli(&["check"]);
    let text = stdout(&output);
    assert_code(&output, 3);
    assert!(text.contains("UNRESOLVED: ChainExhaustedError"), "{text}");
    assert!(text.contains("note: account primary"), "{text}");
    assert!(text.contains("required command wrapper"), "{text}");
    assert!(text.contains("accounts.primary.command"), "{text}");
}

/// Row #39: `--verbose` names a seed whose digest no longer matches the
/// current dispatch table / role prompt. Written at the legacy filename
/// (not `nexus.md`) to prove `check` still judges a project that has not
/// been reseeded since the rename, rather than reporting it missing.
#[test]
fn check_verbose_reports_a_stale_nexus_seed() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.project.join(".multiverse")).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/orchestrator.md"),
        "# Nexus — sandbox\n<!-- multiverse:seed-digest 0123456789abcdef -->\nstale body\n",
    )
    .unwrap();
    let output = sandbox.cli(&["check", "--verbose"]);
    let text = stdout(&output);
    assert_code(&output, 0);
    assert!(text.contains("Nexus seed is stale"), "{text}");
    // What `check` did not look at, it says.
    assert_eq!(
        text.contains("idle sleep and leftover temporary copies are not checked on Windows."),
        cfg!(windows),
        "{text}"
    );
    assert!(!text.to_lowercase().contains("orchestrator"), "{text}");
}
