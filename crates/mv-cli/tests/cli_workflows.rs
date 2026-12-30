//! Public-process contracts, independent of the CLI's private command traits.
//! Run with `cargo test -p mv-cli --test cli_workflows --locked`.
//! Ignored cases contain the intended acceptance assertions, not stub success
//! checks; remove each ignore when its production CLI adapter is bound.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use support::{assert_code, stderr, stdout, Sandbox};

#[test]
fn council_requires_yes_before_any_side_effect() {
    let sandbox = Sandbox::new();
    let before = sandbox.snapshot();
    let output = sandbox.cli(&[
        "council",
        sandbox.project.to_str().unwrap(),
        "Which approach should we take?",
    ]);
    assert_code(&output, 1);
    assert!(stdout(&output).is_empty());
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains("council requires --yes"),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("--dry-run"), "{diagnostic}");
    assert_eq!(sandbox.snapshot(), before);
}

#[test]
fn dispatch_requires_yes_before_any_side_effect() {
    let sandbox = Sandbox::new();
    let before = sandbox.snapshot();
    let output = sandbox.dispatch("Map the repository", &[]);
    assert_code(&output, 1);
    assert!(stdout(&output).is_empty());
    assert!(stderr(&output).contains("dispatch requires --yes"));
    assert_eq!(sandbox.snapshot(), before);
}

/// Card `20261115-b-c8bcb5`: dispatch must not hold the project's
/// `routing.log.lock` across a Herdr call. `mv_engine::runner::start_dispatch`
/// scopes that lock to `prepare`/`validate`/`write_brief` only — pure
/// filesystem work — and drops it before the first Herdr round trip pane
/// placement makes (`pane layout`). A fake Herdr parks on exactly that call
/// until this test releases it, so a concurrent `activity send` into the same
/// project (which takes the identical lock file under `mv_state::activity`'s
/// own "activity" name) runs while dispatch is provably still inside the
/// call. Nothing here is timed (card `20261123-b-d8749d`): the park lasts as
/// long as the test needs, however loaded the host. The decisive check is a
/// non-blocking `flock` probe of the lock file taken the moment the fake is
/// parked: a regression that holds the lock across pane creation makes it
/// report "would block" at once, with no wait to run out. The `activity send`
/// after it is the end-to-end form of the same property.
#[test]
fn dispatch_releases_the_project_lock_before_pane_creation() {
    let sandbox = Sandbox::new();
    let mut dispatch = sandbox.dispatch_background_with_slow_pane_layout("Map the repository");

    // Parked in `pane layout` implies prepare/validate/write_brief — the only
    // span that should ever hold the project lock — already ran.
    dispatch.wait_until_pane_layout_parked();
    assert!(
        !sandbox.task_dirs().is_empty(),
        "dispatch reached pane layout without writing its task directory"
    );

    let lock = fs::File::open(sandbox.project.join(".multiverse/routing.log.lock"))
        .expect("prepare must have created the project lock file");
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).expect(
        "dispatch is parked in its pane layout call yet still holds routing.log.lock \
         — the project lock must be dropped before pane creation",
    );
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::Unlock).unwrap();
    drop(lock);

    let send = sandbox.cli_in(
        &sandbox.recipient,
        &[
            "activity",
            "send",
            "sandbox",
            "concurrent while dispatch is parked in pane layout",
        ],
    );
    assert_code(&send, 0);
    dispatch.release_pane_layout();

    let output = dispatch.wait_with_output();
    assert_code(&output, 0);
}

/// Card `20261212-b-8cb203`: `start` must not hold `routing.log.lock` across
/// the Herdr `workspace create` call. Same parking handshake as the dispatch
/// pane-layout test above: a fake Herdr parks on that call, then a
/// non-blocking `flock` proves the log lock is free while `start.lock` is
/// held. Nothing here is timed.
#[test]
fn start_releases_the_log_lock_across_workspace_create() {
    let sandbox = Sandbox::new();
    let mut start = sandbox.start_background_with_slow_workspace_create();

    start.wait_until_workspace_create_parked();

    let start_lock_path = sandbox.project.join(".multiverse/start.lock");
    let start_lock = fs::File::open(&start_lock_path)
        .expect("start is parked in workspace create so it must already have created start.lock");
    rustix::fs::flock(
        &start_lock,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .expect_err(
        "start is parked in workspace create yet does not hold start.lock \
             — the dedicated start lock must cover workspace creation",
    );

    let log_lock_path = sandbox.project.join(".multiverse/routing.log.lock");
    let log_lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&log_lock_path)
        .expect("open routing.log.lock to probe it");
    rustix::fs::flock(
        &log_lock,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .expect(
        "start is parked in workspace create yet still holds routing.log.lock \
         — the log lock must be free during workspace creation",
    );
    rustix::fs::flock(&log_lock, rustix::fs::FlockOperation::Unlock).unwrap();
    drop(log_lock);

    let send = sandbox.cli_in(
        &sandbox.recipient,
        &[
            "activity",
            "send",
            "sandbox",
            "concurrent while start is parked in workspace create",
        ],
    );
    assert_code(&send, 0);

    start.release_workspace_create();

    let output = start.wait_with_output();
    assert_code(&output, 0);
}

#[test]
fn retired_role_inputs_exit_three_and_hint_at_current_names() {
    let sandbox = Sandbox::new();
    let before = sandbox.snapshot();
    for (old, current) in [
        ("explorer", "scout"),
        ("fixer", "builder"),
        ("librarian", "archivist"),
        ("reviewer", "critic"),
        ("oracle", "seer"),
        ("designer", "artisan"),
        ("observer", "watcher"),
    ] {
        for prefix in [
            vec![
                "dispatch",
                sandbox.project.to_str().unwrap(),
                "Map the repository",
                "--yes",
            ],
            vec!["backlog", "add", "Track the issue"],
            vec![
                "backlog",
                "ask",
                "Choose an approach",
                "--option",
                "first",
                "--option",
                "second",
                "--recommend",
                "1",
            ],
        ] {
            let mut args = prefix;
            args.extend(["--role", old]);
            let output = sandbox.cli(&args);
            assert_code(&output, 3);
            assert!(stdout(&output).is_empty());
            let diagnostic = stderr(&output);
            assert!(diagnostic.contains("unknown role"), "{diagnostic}");
            assert!(diagnostic.contains(old), "{diagnostic}");
            assert!(diagnostic.contains(current), "{diagnostic}");
            assert_eq!(sandbox.snapshot(), before, "{args:?} changed sandbox files");
        }
    }
}

#[test]
fn fake_fixture_completes_only_a_brief_inside_the_sandbox() {
    let sandbox = Sandbox::new();
    let before = stdout(&sandbox.herdr(&["pane", "list"]));
    sandbox.herdr(&[
        "pane",
        "split",
        "--pane",
        "w52:p1",
        "--direction",
        "right",
        "--cwd",
        sandbox.project.to_str().unwrap(),
        "--no-focus",
    ]);
    let panes = stdout(&sandbox.herdr(&["pane", "list"]));
    assert_ne!(panes, before);
    assert!(panes.contains("w52:p100"));
    sandbox.herdr(&[
        "agent",
        "start",
        "integration-worker",
        "--kind",
        "codex",
        "--pane",
        "w52:p100",
    ]);
    let directory = sandbox.project.join("fixture task");
    fs::create_dir(&directory).unwrap();
    let brief = directory.join("brief.md");
    fs::write(&brief, "# Fixture task\n").unwrap();
    sandbox.herdr(&[
        "agent",
        "prompt",
        "integration-worker",
        &format!("Read `{}` and execute it.", brief.display()),
    ]);
    assert_eq!(
        fs::read_to_string(directory.join("status")).unwrap(),
        "done\n"
    );
    assert!(fs::read_to_string(directory.join("result.md"))
        .unwrap()
        .contains("Task completed."));
    let agent = stdout(&sandbox.herdr(&["agent", "get", "integration-worker"]));
    assert!(agent.contains("\"agent_status\":\"done\""), "{agent}");
    sandbox.herdr(&["pane", "close", "w52:p100"]);
    assert_eq!(stdout(&sandbox.herdr(&["pane", "list"])), before);
}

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
#[cfg(unix)]
fn doctor_reports_plugin_config_dir_failure_separately_from_version() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    let healthy = sandbox.cli(&["doctor"]);
    let fake = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .expect("sandbox pins HERDR_BIN_PATH to fake-herdr");
    let wrapper = sandbox.root.join("unregistered-herdr.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = plugin ] && [ \"$2\" = config-dir ]; then\n\
               exit 1\n\
             fi\n\
             exec '{}' \"$@\"\n",
            fake.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let doctor = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &wrapper)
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

/// Was `#[ignore]`d (task `20261102-fixer-d5b3b8`): the real planner used to
/// render the retired role name (`Explorer`) in the `--dry-run` card, to
/// match the `dispatch-*.json` conformance scenarios it was scoped to — see
/// `commands::dispatch`'s module doc. Task `20261103-fixer-fa9c70` made
/// dry-run and a real dispatch render the same, current name on every path
/// (release policy: no aliases, old names shown only via a history read),
/// moving the conformance bridge to `conformance/role_translate`'s
/// replay-time translation instead — this fixture's `config.toml` already
/// uses the renamed key (`scout`), so this assertion now matches the card.
#[test]
fn dispatch_dry_run_prints_plan_without_creating_files_or_panes() {
    let sandbox = Sandbox::new();
    let panes = stdout(&sandbox.herdr(&["pane", "list"]));
    let before = sandbox.snapshot();
    let output = sandbox.dispatch("Map the repository", &["--dry-run"]);
    assert_code(&output, 0);
    let plan = stdout(&output);
    assert!(plan.contains("scout") || plan.contains("Scout"), "{plan}");
    assert!(plan.contains("test-seat"), "{plan}");
    assert!(
        plan.contains("Would dispatch") || plan.contains("DRY RUN"),
        "{plan}"
    );
    assert_eq!(sandbox.snapshot(), before);
    assert_eq!(stdout(&sandbox.herdr(&["pane", "list"])), panes);
}

/// Task `20261106-fixer-7c20f3`: a `--wait` dispatch that settles `done` now
/// closes its own pane immediately (`runner::teardown`, matching Python's
/// `close_pane_when_done` in `runner.py:2906-2907`), so the pane this
/// dispatch created is already gone from `pane list` by the time the CLI
/// call returns — there is no live pane left to read a terminal
/// `agent_status` from. The routing log's own `event=started ... pane=...`
/// line is the still-available evidence a pane existed at all; the on-disk
/// `status`/`result.md` files (checked below) are the terminal status
/// itself, exactly as `wait_for_result`'s own usable-result check reads it.
#[test]
fn fake_dispatch_writes_brief_creates_pane_and_reads_terminal_status() {
    let sandbox = Sandbox::new();
    let panes = stdout(&sandbox.herdr(&["pane", "list"]));
    let output = sandbox.dispatch("Map the repository", &["--yes", "--wait"]);
    assert_code(&output, 0);
    let directories = sandbox.task_dirs();
    assert_eq!(directories.len(), 1);
    let task = &directories[0];
    let brief = fs::read_to_string(task.join("brief.md")).unwrap();
    assert!(brief.contains("Map the repository"), "{brief}");
    assert!(
        brief.contains("Scout") || brief.contains("scout"),
        "{brief}"
    );
    assert_eq!(
        fs::read_to_string(task.join("status")).unwrap().trim(),
        "done"
    );
    assert!(fs::read_to_string(task.join("result.md"))
        .unwrap()
        .contains("Task completed."));
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(log.contains("event=dispatch"), "{log}");
    assert!(
        log.contains("event=started\ttask=") && log.contains("\tpane=w52:p100"),
        "{log}"
    );
    assert!(
        log.contains(task.file_name().unwrap().to_str().unwrap()),
        "{log}"
    );
    let after = stdout(&sandbox.herdr(&["pane", "list"]));
    assert_eq!(
        after, panes,
        "a settled done dispatch tears its own pane down, leaving the \
         workspace exactly as it was before: {after}"
    );
}

/// Card `20261105-b-e79993`: Python's waiting dispatch writes its own
/// completion record (`accounts.append_outcome_log`, called from
/// `DispatchRunner.dispatch`, `runner.py:2869-2877`) the instant `--wait`
/// observes a settled turn with a usable status — unconditionally, never
/// waiting for a later `tasks`/`board`/`sweep` reconcile pass to notice the
/// status file. Without a matching write here, a task that settled under
/// `--wait` stayed `unrecorded` through every later read until something
/// else happened to reconcile it (`conformance/diff_fuzz.py --seed 50007`).
#[test]
fn wait_dispatch_records_its_own_settled_outcome_without_a_later_reconcile_pass() {
    let sandbox = Sandbox::new();
    let output = sandbox.dispatch("Map the repository", &["--yes", "--wait"]);
    assert_code(&output, 0);
    let task = &sandbox.task_dirs()[0];
    let task_id = task.file_name().unwrap().to_str().unwrap();
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(
        log.contains(&format!("event=result\ttask={task_id}\tstatus=done")),
        "a --wait dispatch that settled with a status must record its own \
         outcome immediately, not wait for a later reconcile pass: {log}"
    );
    assert!(
        !log.contains("state=reconciled"),
        "the dispatch's own record carries the real settled Herdr state, not a \
         later reconciler's guess: {log}"
    );
    let plain = stdout(&sandbox.cli(&["tasks", "--no-reconcile", "--read-only"]));
    assert!(
        plain.contains("recorded"),
        "a plain, non-reconciling read right after a settled --wait dispatch \
         must already show the task recorded: {plain}"
    );
    assert!(!plain.contains("unrecorded"), "{plain}");
}

/// Card `20261105-b-28cb36`: a second live `--yes` dispatch of the exact
/// same task text (same project/role/day, so `task_id_for`'s hash collides)
/// must rebind to the `-2` suffix rather than refusing or silently
/// overwriting the first — `supersede_collision_predecessor`'s port of
/// Python's `runner.supersede_open_redispatch`, run from
/// `RealDispatchStore::recheck_admission` before the new pane is ever
/// admitted.
///
/// Task `20261106-fixer-7c20f3`: a `--wait` dispatch that settles `done` now
/// closes its own pane immediately (`runner::teardown`, matching Python's
/// `close_pane_when_done` in `runner.py:2906-2907`), so by the time a second
/// dispatch's collision check runs, the predecessor is already both RECORDED
/// and gone from `pane list` — `supersede_collision_predecessor` finds no
/// live occupant at its recorded pane (`live_agent` resolves to `None`) and
/// takes its no-op branch, same as "nothing to close" (never an
/// `event=supersede` correction; that branch's own live-pane case is covered
/// directly, with a still-open fake pane, by
/// `supersede_collision_predecessor_closes_a_clean_idle_recorded_predecessor`
/// in `commands::dispatch`'s unit tests). This test's own job, end to end,
/// is narrower now: the collision still rebinds to a fresh task id and both
/// dispatches still complete cleanly, without tripping over a
/// recorded-and-already-closed predecessor.
#[test]
fn a_colliding_redispatch_rebinds_to_a_fresh_task_id_over_an_already_closed_predecessor() {
    let sandbox = Sandbox::new();
    let first = sandbox.dispatch("Map the repository", &["--yes", "--wait"]);
    assert_code(&first, 0);
    let before_dirs = sandbox.task_dirs();
    assert_eq!(before_dirs.len(), 1);
    let predecessor = before_dirs[0]
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let panes_after_first = stdout(&sandbox.herdr(&["pane", "list"]));
    assert!(
        !panes_after_first.contains("w52:p100"),
        "a --wait dispatch that settles done closes its own pane immediately: \
         {panes_after_first}"
    );

    // `read_writer_status`/`read_status_since` (mirroring Python's
    // `_status_predates_run`) only trust a status file newer than this
    // task's own `event=started`, logged at whole-second resolution — a
    // one-second gap keeps this test's own predecessor-status assertion
    // below deterministic rather than riding that boundary.
    std::thread::sleep(std::time::Duration::from_millis(1100));

    let second = sandbox.dispatch("Map the repository", &["--yes", "--wait"]);
    assert_code(&second, 0);

    let after_dirs = sandbox.task_dirs();
    assert_eq!(after_dirs.len(), 2, "{after_dirs:?}");
    let redispatched = after_dirs
        .iter()
        .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
        .find(|id| id != &predecessor)
        .expect("a second, collision-suffixed task directory");
    assert_eq!(redispatched, format!("{predecessor}-2"), "{after_dirs:?}");

    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(
        log.contains(&format!("event=result\ttask={predecessor}\tstatus=done")),
        "the predecessor's own --wait dispatch must have recorded its outcome \
         immediately, before any collision was ever detected: {log}"
    );
    assert!(
        !log.contains("event=supersede"),
        "nothing was live at the predecessor's recorded pane, so there is \
         nothing for the collision check to supersede: {log}"
    );
    assert!(
        log.contains(&format!("event=result\ttask={redispatched}\tstatus=done")),
        "the rebound redispatch must settle and record its own outcome too: {log}"
    );

    let panes_after_second = stdout(&sandbox.herdr(&["pane", "list"]));
    assert!(
        !panes_after_second.contains("w52:p100") && !panes_after_second.contains("w52:p101"),
        "both dispatches settled done, so neither leaves its pane open: {panes_after_second}"
    );
}

/// Card `20261103-b-25cc83`: a live `multiverse dispatch --yes` against
/// stock fake-herdr (not a test double wrapping it) must be able to drive
/// `limits::classify`'s vendor-exhaustion path through `RealDispatchStore`
/// — trip the first seat's pool, write redacted evidence, and have the
/// next chain walk fall back to the next seat.
#[test]
fn dispatch_trips_breaker_writes_evidence_and_falls_back_to_the_next_seat() {
    let sandbox = Sandbox::new();
    enable_fallback_chain(&sandbox);
    let fixture = rate_limit_fixture("codex-out-of-credits.txt");
    sandbox.herdr(&["script", "queue-text", "--file", fixture.to_str().unwrap()]);

    let first = sandbox.dispatch("Map the repository", &["--yes"]);
    assert_code(&first, 1);
    let diagnostic = stderr(&first);
    assert!(
        diagnostic.contains("dialog (codex_usage_limit_reached)"),
        "{diagnostic}"
    );

    let listing = stdout(&sandbox.cli(&["accounts"]));
    assert!(listing.contains("test-seat"), "{listing}");
    assert!(listing.contains("FENCED"), "{listing}");
    assert!(listing.contains("codex_usage_limit_reached"), "{listing}");
    assert!(listing.contains("fallback-seat"), "{listing}");

    let evidence_dir = sandbox.project.join(".multiverse/evidence");
    let mut entries: Vec<_> = fs::read_dir(&evidence_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let evidence = fs::read_to_string(entries.remove(0)).unwrap();
    assert!(evidence.contains("Usage limit reached"), "{evidence}");

    let second = sandbox.dispatch("Summarize the README", &["--yes", "--wait"]);
    assert_code(&second, 0);
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(log.contains("account=test-seat"), "{log}");
    assert!(log.contains("pool=codex:integration"), "{log}");
    assert!(log.contains("state=failed-to-start"), "{log}");
    assert!(log.contains("account=fallback-seat"), "{log}");
    assert!(log.contains("pool=codex:fallback"), "{log}");
    assert!(log.contains("outcome=chain-fallback"), "{log}");
    assert!(log.contains("event=started"), "{log}");
}

fn rate_limit_fixture(name: &str) -> PathBuf {
    support::manifest_dir()
        .join("../../tests/fixtures/rate-limit")
        .join(name)
        .canonicalize()
        .expect("rate-limit fixture")
}

fn enable_fallback_chain(sandbox: &Sandbox) {
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config = config.replace(
        "scout = [\"test-seat\"]",
        "scout = [\"test-seat\", \"fallback-seat\"]",
    );
    config = config.replace("on_exhausted = \"queue\"", "on_exhausted = \"degrade\"");
    config.push_str(&format!(
        "\n[accounts.fallback-seat]\n\
         kind = \"codex\"\n\
         config_dir_var = \"CODEX_HOME\"\n\
         config_dir = '{codex_home}'\n\
         pool = \"codex:fallback\"\n\
         short = \"fb\"\n",
        codex_home = sandbox.root.join("codex-home").display(),
    ));
    fs::write(&config_path, &config).unwrap();
    fs::copy(
        &config_path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
    mv_config::load::load_config(&config_path)
        .expect("fallback-chain fixture must be valid under the real config schema");
}

/// A `HERDR_BIN_PATH` wrapper around the sandbox's own fake-herdr that
/// stands in for a rival dispatch from another project landing between
/// this dispatch's seat selection and its admission recheck (card
/// `20261122-b-e78b3b`). Selection reads `agent list` without the fleet
/// lock; admission reads it again while holding `dispatch.lock`. On each
/// `agent list` made while that lock is held, the wrapper takes the next
/// seat from `seats` (one per locked call, until the list runs out) and
/// appends a just-dispatched, unrecorded task on it to the `recipient`
/// project's routing log — which the post-start grace window counts as one
/// open agent on that seat. Every call, that one included, then runs the
/// real fake-herdr unchanged.
fn rival_takes_seat_at_admission(sandbox: &Sandbox, seats: &[&str]) -> PathBuf {
    let real = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .expect("sandbox pins HERDR_BIN_PATH to fake-herdr");
    let fleet_lock = sandbox.root.join("runtime/dispatch.lock");
    let queue = sandbox.root.join("rival-seats");
    fs::write(
        &queue,
        seats.iter().map(|s| format!("{s}\n")).collect::<String>(),
    )
    .unwrap();
    fs::create_dir_all(sandbox.recipient.join(".multiverse")).unwrap();
    let rival_log = sandbox.recipient.join(".multiverse/routing.log");
    let script = sandbox.root.join("rival-herdr.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = agent ] && [ \"$2\" = list ] && [ -f '{lock}' ] \\\n\
                && ! python3 -c 'import fcntl, sys; fcntl.flock(open(sys.argv[1], \"a\"), fcntl.LOCK_EX | fcntl.LOCK_NB)' '{lock}' 2>/dev/null; then\n\
               seat=$(head -n 1 '{queue}')\n\
               if [ -n \"$seat\" ]; then\n\
                 tail -n +2 '{queue}' > '{queue}.next' && mv '{queue}.next' '{queue}'\n\
                 n=$(printf '%s' \"$seat\" | cksum | cut -c1-6)\n\
                 printf '%s\\tevent=dispatch\\ttask=20261122-scout-%s\\tproject=recipient\\trole=scout\\taccount=%s\\tpool=rival\\toutcome=chain-primary\\treason=\\tagent=recipient-scou-%s\\tbranch=main\\n' \\\n\
                   \"$(date -u +%Y-%m-%dT%H:%M:%S+00:00)\" \"$n\" \"$seat\" \"$n\" >> '{rival_log}'\n\
               fi\n\
             fi\n\
             exec '{real}' \"$@\"\n",
            lock = fleet_lock.display(),
            queue = queue.display(),
            rival_log = rival_log.display(),
            real = real.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    }
    script
}

/// Card `20261122-b-e78b3b`: selection picks the first seat while it still
/// has room, a rival takes that seat's last slot before admission, and the
/// dispatch falls through the chain to the next seat instead of refusing.
#[test]
fn a_seat_filled_between_selection_and_admission_falls_through_the_chain() {
    let sandbox = Sandbox::new();
    enable_fallback_chain(&sandbox);
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    let herdr = rival_takes_seat_at_admission(&sandbox, &["test-seat"]);

    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &herdr)
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Map the repository",
            "--role",
            "scout",
            "--timeout",
            "5",
            "--yes",
        ])
        .output()
        .unwrap();
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.contains("reached its open-agent cap before admission (1/1 open)"),
        "{text}"
    );
    assert!(text.contains("Dispatched scout on fallback-seat"), "{text}");
    assert!(
        fs::read_to_string(sandbox.recipient.join(".multiverse/routing.log"))
            .unwrap()
            .contains("account=test-seat"),
        "the rival must have landed under the fleet lock, or this proves nothing"
    );

    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(!log.contains("account=test-seat"), "{log}");
    assert!(log.contains("account=fallback-seat"), "{log}");
    assert!(log.contains("outcome=chain-fallback"), "{log}");
    assert!(
        log.contains("skipped test-seat (at cap: 1/1 open agents"),
        "{log}"
    );
}

/// A dispatch whose two chain seats each lose their last slot to a rival
/// between selection and admission. Asserts that no pane, task directory, or
/// dispatch record was left behind, whatever the dispatch answered.
fn dispatch_with_every_seat_filled_at_admission(extra: &[&str]) -> (Sandbox, Output) {
    let sandbox = Sandbox::new();
    enable_fallback_chain(&sandbox);
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    assert_code(
        &sandbox.cli(&["accounts", "limit", "fallback-seat", "1"]),
        0,
    );
    let herdr = rival_takes_seat_at_admission(&sandbox, &["test-seat", "fallback-seat"]);
    let panes = stdout(&sandbox.herdr(&["pane", "list"]));

    // `--no-reconcile`: exactly one locked `agent list` per admission
    // attempt, so each attempt's rival lands on the seat that attempt chose.
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &herdr)
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Map the repository",
            "--role",
            "scout",
            "--timeout",
            "5",
            "--no-reconcile",
            "--yes",
        ])
        .args(extra)
        .output()
        .unwrap();
    assert_eq!(stdout(&sandbox.herdr(&["pane", "list"])), panes);
    assert!(!sandbox.project.join(".multiverse/tasks").exists());
    let log =
        fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap_or_default();
    assert!(!log.contains("event=dispatch"), "{log}");
    (sandbox, output)
}

/// Card `20261122-b-e78b3b`: when every seat the chain falls through to is
/// also full by admission, a `--no-queue` dispatch still refuses with the
/// same exit code an admission-time seat-cap refusal always had, and names
/// every seat it tried.
#[test]
fn every_seat_filled_before_admission_still_refuses_and_names_each_seat_tried() {
    let (sandbox, output) = dispatch_with_every_seat_filled_at_admission(&["--no-queue"]);
    assert_code(&output, 1);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains("no seat could be admitted"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("test-seat (1/1 open), fallback-seat (1/1 open)"),
        "{diagnostic}"
    );
    assert!(!sandbox.root.join("runtime/dispatch-queue").exists());
}

/// Without `--no-queue` the same dispatch is queued, naming both seats.
/// Revert: return `no_seat_admitted` without the `AtCapacity` wrap and it
/// exits 1.
#[test]
fn every_seat_filled_before_admission_queues_and_names_each_seats_cap() {
    let (sandbox, output) = dispatch_with_every_seat_filled_at_admission(&[]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.starts_with("queued ") && text.ends_with(" position 1\n"),
        "{text}"
    );
    let queue = stdout(&sandbox.cli(&["queue"]));
    assert!(
        queue.contains("test-seat at its cap 1/1; fallback-seat at its cap 1/1"),
        "{queue}"
    );
}

/// Sets the sandbox's top-level `max_concurrent`, in both config copies.
fn set_max_concurrent(sandbox: &Sandbox, cap: u32) {
    let config_path = sandbox.root.join("config/config.toml");
    let config = format!(
        "max_concurrent = {cap}\n\n{}",
        fs::read_to_string(&config_path).unwrap()
    );
    fs::write(&config_path, &config).unwrap();
    fs::copy(
        &config_path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
    mv_config::load::load_config(&config_path).expect("max_concurrent fixture must be valid");
}

/// One just-dispatched, unrecorded worker task in the `recipient`
/// project's routing log — inside the post-start grace window, so it
/// holds a fleet slot on both the conservative and the live count.
fn rival_dispatch_line(id: &str) -> String {
    format!(
        "{}\tevent=dispatch\ttask=20261122-scout-{id}\tproject=recipient\trole=scout\t\
         account=test-seat\tpool=rival\toutcome=chain-primary\treason=\t\
         agent=recipient-scou-{id}\tbranch=main\n",
        time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    )
}

/// A `HERDR_BIN_PATH` wrapper around the sandbox's fake-herdr that moves
/// the fleet's open count for card `20261122-b-4c82c5`. `seeded` rival
/// tasks are written up front. With `land_at_admission`, the first
/// `agent list` made while `dispatch.lock` is held (admission's own
/// recheck) adds one more rival, filling the fleet after selection saw
/// room. Every `drop` id (a seeded or landed rival) is recorded finished
/// on the `drop_on`-th `agent list` made *without* the fleet lock, counted
/// from after the landing (or from the start, without one) — the live
/// re-count a `--wait-for-seat` poll makes — so the fleet frees only once
/// dispatch has gone back to waiting. Every call then runs the real
/// fake-herdr unchanged.
fn fleet_shifting_herdr(
    sandbox: &Sandbox,
    seeded: &[&str],
    land_at_admission: Option<&str>,
    drop: &[&str],
    drop_on: u32,
) -> PathBuf {
    let real = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .expect("sandbox pins HERDR_BIN_PATH to fake-herdr");
    fs::create_dir_all(sandbox.recipient.join(".multiverse")).unwrap();
    let rival_log = sandbox.recipient.join(".multiverse/routing.log");
    fs::write(
        &rival_log,
        seeded
            .iter()
            .map(|id| rival_dispatch_line(id))
            .collect::<String>(),
    )
    .unwrap();
    let landing = sandbox.root.join("rival-landing");
    let landed = sandbox.root.join("rival-landed");
    match land_at_admission {
        Some(id) => fs::write(&landing, rival_dispatch_line(id)).unwrap(),
        None => fs::write(&landed, "").unwrap(),
    }
    let drops = sandbox.root.join("rival-drops");
    fs::write(
        &drops,
        drop.iter()
            .map(|id| format!("20261122-scout-{id}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let script = sandbox.root.join("fleet-herdr.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n\
               if [ -f '{lock}' ] \\\n\
                  && ! python3 -c 'import fcntl, sys; fcntl.flock(open(sys.argv[1], \"a\"), fcntl.LOCK_EX | fcntl.LOCK_NB)' '{lock}' 2>/dev/null; then\n\
                 if [ ! -f '{landed}' ]; then\n\
                   cat '{landing}' >> '{rival_log}'\n\
                   : > '{landed}'\n\
                 fi\n\
               elif [ -f '{landed}' ] && [ ! -f '{dropped}' ]; then\n\
                 n=$(( $(cat '{count}' 2>/dev/null || echo 0) + 1 ))\n\
                 echo \"$n\" > '{count}'\n\
                 if [ \"$n\" -ge {drop_on} ]; then\n\
                   while read -r task; do\n\
                     printf '%s\\tevent=result\\ttask=%s\\tstatus=done\\tstate=done\\trevisions=0\\n' \\\n\
                       \"$(date -u +%Y-%m-%dT%H:%M:%S+00:00)\" \"$task\" >> '{rival_log}'\n\
                   done < '{drops}'\n\
                   : > '{dropped}'\n\
                 fi\n\
               fi\n\
             fi\n\
             exec '{real}' \"$@\"\n",
            lock = sandbox.root.join("runtime/dispatch.lock").display(),
            landing = landing.display(),
            landed = landed.display(),
            rival_log = rival_log.display(),
            count = sandbox.root.join("unlocked-lists").display(),
            dropped = sandbox.root.join("rival-dropped").display(),
            drops = drops.display(),
            drop_on = drop_on,
            real = real.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    }
    script
}

fn dispatch_waiting_for_seat(sandbox: &Sandbox, herdr: &Path, seconds: &str) -> Output {
    sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", herdr)
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Map the repository",
            "--role",
            "scout",
            "--timeout",
            "5",
            "--wait-for-seat",
            "--wait-for-seat-seconds",
            seconds,
            "--yes",
        ])
        .output()
        .unwrap()
}

/// A waiting dispatch says so once, on stderr, before its first sleep: a
/// caller that gives up mid-wait must not be left with no output at all.
/// Revert: drop either wait's notice and its count is zero.
fn assert_one_wait_notice(diagnostic: &str, waiting_on: &str) {
    let notices: Vec<&str> = diagnostic
        .lines()
        .filter(|line| line.starts_with("dispatch: nothing started yet (--wait-for-seat, up to "))
        .collect();
    assert_eq!(notices.len(), 1, "{diagnostic}");
    assert!(notices[0].contains(waiting_on), "{diagnostic}");
}

/// Card `20261122-b-4c82c5`: selection sees a free fleet slot, but by
/// admission (under the fleet lock) a rival has taken it. A
/// `--wait-for-seat` dispatch used to exit 1 at once with "max_concurrent
/// … nothing was started"; it now waits, re-plans on fresh counts once the
/// rival finishes, and starts.
#[test]
fn wait_for_seat_waits_when_admission_finds_the_fleet_full_then_starts() {
    let sandbox = Sandbox::new();
    set_max_concurrent(&sandbox, 1);
    let herdr = fleet_shifting_herdr(&sandbox, &[], Some("aaaaaa"), &["aaaaaa"], 1);

    let output = dispatch_waiting_for_seat(&sandbox, &herdr, "1");
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.contains("admission found the fleet full (workers 1/1:"),
        "{text}"
    );
    assert_one_wait_notice(
        &stderr(&output),
        "admission found the fleet full: workers 1/1:",
    );
    assert!(text.contains("Dispatched scout on test-seat"), "{text}");
    assert!(
        sandbox.root.join("rival-dropped").exists(),
        "the rival must have finished during the wait, or this proves nothing"
    );
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(log.contains("event=started"), "{log}");
}

/// Card `20261122-b-4c82c5`: the same admission-time full fleet that never
/// frees refuses once `--wait-for-seat-seconds` runs out — after waiting,
/// not at once — and says how long it waited; nothing is started.
#[test]
fn wait_for_seat_on_a_fleet_that_stays_full_refuses_saying_how_long_it_waited() {
    let sandbox = Sandbox::new();
    set_max_concurrent(&sandbox, 1);
    let herdr = fleet_shifting_herdr(&sandbox, &[], Some("aaaaaa"), &[], 1);
    let panes = stdout(&sandbox.herdr(&["pane", "list"]));

    let started = std::time::Instant::now();
    let output = dispatch_waiting_for_seat(&sandbox, &herdr, "1");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "refused after {:?}, without waiting",
        started.elapsed()
    );
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains(
            "1 agent(s) already running and max_concurrent is 1; nothing was started \
             (gave up after waiting 1s with --wait-for-seat)"
        ),
        "{diagnostic}"
    );
    assert_eq!(stdout(&sandbox.herdr(&["pane", "list"])), panes);
    assert!(!sandbox.project.join(".multiverse/tasks").exists());
}

/// Card `20261122-b-4c82c5`: a fleet already over its cap (3 open, cap 2
/// — the cap lowered under live agents) waits at plan time just as a fleet
/// at its cap does, re-counting each poll, and starts once the count
/// drops to cap - 1.
#[test]
fn wait_for_seat_on_a_fleet_over_its_cap_waits_for_the_count_to_drop() {
    let sandbox = Sandbox::new();
    set_max_concurrent(&sandbox, 2);
    let herdr = fleet_shifting_herdr(
        &sandbox,
        &["aaaaaa", "bbbbbb", "cccccc"],
        None,
        &["aaaaaa", "bbbbbb"],
        2,
    );

    let started = std::time::Instant::now();
    let output = dispatch_waiting_for_seat(&sandbox, &herdr, "1");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "started after {:?}, without a poll in between",
        started.elapsed()
    );
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(text.contains("Dispatched scout on test-seat"), "{text}");
    assert!(
        sandbox.root.join("rival-dropped").exists(),
        "the fleet must have dropped during the wait, or this proves nothing"
    );
}

/// Card `20261122-b-4c82c5`: over its cap and never dropping, a short
/// limit refuses after polling, saying how long it waited.
#[test]
fn wait_for_seat_on_a_fleet_over_its_cap_with_a_short_limit_reports_the_wait() {
    let sandbox = Sandbox::new();
    set_max_concurrent(&sandbox, 2);
    let herdr = fleet_shifting_herdr(&sandbox, &["aaaaaa", "bbbbbb", "cccccc"], None, &[], 1);

    let output = dispatch_waiting_for_seat(&sandbox, &herdr, "1");
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains(
            "workers 3/2: 3 agent(s) already running and max_concurrent is 2; nothing was \
             started (gave up after waiting 1s with --wait-for-seat)"
        ),
        "{diagnostic}"
    );
    assert_one_wait_notice(&diagnostic, "waiting for fleet capacity: workers 3/2:");
    assert!(!sandbox.project.join(".multiverse/tasks").exists());
}

/// Card `20261123-b-31b32b`: a `--wait-for-seat` dispatch whose only seat
/// is at its open-agent cap re-reads that seat's live count each poll, so
/// the seat is picked up once its rival finishes. With the chain handed to
/// the wait as a static snapshot, it stayed at cap until the limit ran out.
#[test]
fn wait_for_seat_picks_up_a_capped_seat_that_frees_mid_wait() {
    let sandbox = Sandbox::new();
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    let herdr = fleet_shifting_herdr(&sandbox, &["aaaaaa"], None, &["aaaaaa"], 2);

    let output = dispatch_waiting_for_seat(&sandbox, &herdr, "1");
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(text.contains("Dispatched scout on test-seat"), "{text}");
    assert!(
        sandbox.root.join("rival-dropped").exists(),
        "the seat must have freed during the wait, or this proves nothing"
    );
}

/// Card `20261123-b-a80bc1`: a fleet `workers` reads as full — one working
/// lane, one settled `done-unrecorded` lane, and two live worker panes no task
/// history accounts for, at `max_concurrent = 3` — must refuse a dispatch,
/// and a `--wait-for-seat` dispatch must wait on it rather than start.
/// Planning's Herdr-free count sees only 2/3 (the untracked pane has no
/// history), so it is admission, under the fleet lock, that refuses —
/// exit 1, the code an admission refusal has always had. Revert check:
/// restore the conservative first pass (no `agent list` unless it already
/// refuses) in `recheck_admission`, and dispatch counts 2/3 and starts a
/// fourth unsettled lane.
fn full_fleet_with_done_unrecorded_and_untracked_rows(sandbox: &Sandbox) {
    set_max_concurrent(sandbox, 3);
    let working = lane_name("sandbox", "scou");
    let finished = format!("{working}-2");
    let untracked = lane_name("sandbox", "buil");
    let mut log = String::new();
    for (index, (task_id, name)) in [
        ("20261123-scout-aaaaaa", &working),
        ("20261123-scout-bbbbbb", &finished),
    ]
    .into_iter()
    .enumerate()
    {
        let pane_id = split_pane(sandbox);
        sandbox.herdr(&["agent", "rename", &pane_id, name]);
        log.push_str(&format!(
            "2026-11-23T00:00:0{index}+00:00\tevent=dispatch\ttask={task_id}\t\
             branch=\trole=scout\taccount=test-seat\tagent={name}\n\
             2026-11-23T00:00:0{index}+00:00\tevent=started\ttask={task_id}\tpane={pane_id}\n"
        ));
    }
    let pane_id = split_pane(sandbox);
    sandbox.herdr(&["agent", "rename", &pane_id, &untracked]);
    let pane_id = split_pane(sandbox);
    sandbox.herdr(&["agent", "rename", &pane_id, &format!("{untracked}-2")]);
    fs::create_dir_all(
        sandbox
            .project
            .join(".multiverse/tasks/20261123-scout-bbbbbb"),
    )
    .unwrap();
    fs::write(
        sandbox
            .project
            .join(".multiverse/tasks/20261123-scout-bbbbbb/status"),
        "done\n",
    )
    .unwrap();
    fs::write(sandbox.project.join(".multiverse/routing.log"), log).unwrap();

    let workers = sandbox.cli(&["workers", "--read-only"]);
    assert_code(&workers, 0);
    let table = stdout(&workers);
    assert!(table.contains("done-unrecorded"), "{table}");
    assert!(table.contains("workers 3/3"), "{table}");
}

#[test]
fn dispatch_refuses_a_fleet_workers_reads_as_full() {
    let sandbox = Sandbox::new();
    full_fleet_with_done_unrecorded_and_untracked_rows(&sandbox);
    let routing_log = sandbox.project.join(".multiverse/routing.log");
    let before = fs::read_to_string(&routing_log).unwrap();

    let output = sandbox.dispatch(
        "Map the repository",
        &["--no-reconcile", "--yes", "--no-queue"],
    );
    assert_code(&output, 1);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains(
            "workers 3/3: 3 agent(s) already running and max_concurrent is 3; nothing was started"
        ),
        "{diagnostic}"
    );
    assert_eq!(fs::read_to_string(&routing_log).unwrap(), before);
}

#[test]
fn wait_for_seat_waits_on_a_fleet_workers_reads_as_full() {
    let sandbox = Sandbox::new();
    full_fleet_with_done_unrecorded_and_untracked_rows(&sandbox);
    let routing_log = sandbox.project.join(".multiverse/routing.log");
    let before = fs::read_to_string(&routing_log).unwrap();

    let started = std::time::Instant::now();
    let output = sandbox.dispatch(
        "Map the repository",
        &[
            "--no-reconcile",
            "--wait-for-seat",
            "--wait-for-seat-seconds",
            "1",
            "--yes",
        ],
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "refused after {:?}, without waiting",
        started.elapsed()
    );
    assert_code(&output, 1);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.contains(
            "workers 3/3: 3 agent(s) already running and max_concurrent is 3; nothing was \
             started (gave up after waiting 1s with --wait-for-seat)"
        ),
        "{diagnostic}"
    );
    assert_eq!(fs::read_to_string(&routing_log).unwrap(), before);
}

/// Card `20261123-b-6a9e97`: `council --yes` admission must count the
/// fleet the way `workers` does. One live worker pane no task history
/// accounts for, at `max_concurrent = 2`, leaves no room for a two-seat
/// council (1 + 2 > 2): convene must refuse under the fleet lock and seat
/// nobody — no council pane, no `role=council` dispatch line, no council
/// task directory. Revert check: restore `fleet_capacity_inputs`'s
/// conservative first pass (no `agent list` unless it already refuses),
/// and convene counts 0/2, admits, and starts both councillors.
#[test]
fn council_refuses_a_fleet_an_untracked_worker_pane_fills() {
    let sandbox = Sandbox::new();
    fs::create_dir(sandbox.root.join("claude-home")).unwrap();
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap().replace(
        "builder = [\"test-seat\"]\n",
        "builder = [\"test-seat\"]\ncouncil = [\"claude-seat\", \"test-seat\"]\n",
    );
    let config = format!(
        "{config}\n[accounts.claude-seat]\nkind = \"claude\"\nshort = \"cs\"\n\
         config_dir_var = \"CLAUDE_CONFIG_DIR\"\nconfig_dir = '{}'\n\
         pool = \"claude:integration\"\ncommand = \"claude-seat\"\n\n\
         [roles.council]\nwrite_scope = \"none\"\n\n\
         [roles.council.models]\nclaude = \"opus\"\ncodex = \"gpt-test\"\n",
        sandbox.root.join("claude-home").display(),
    );
    fs::write(&config_path, &config).unwrap();
    set_max_concurrent(&sandbox, 2);

    let pane_id = split_pane(&sandbox);
    sandbox.herdr(&["agent", "rename", &pane_id, &lane_name("sandbox", "buil")]);
    let workers = sandbox.cli(&["workers", "--read-only"]);
    assert_code(&workers, 0);
    let table = stdout(&workers);
    assert!(table.contains("workers 1/2"), "{table}");

    let routing_log = sandbox.project.join(".multiverse/routing.log");
    let log_before = fs::read_to_string(&routing_log).ok();
    let agents_before = stdout(&sandbox.herdr(&["agent", "list"]));

    let output = sandbox.cli(&[
        "council",
        sandbox.project.to_str().unwrap(),
        "should we ship?",
        "--yes",
        "--timeout",
        "5",
    ]);
    assert_code(&output, 1);
    let diagnostic = stderr(&output);
    // Card `20261122-b-8a6be8`: council's refusal leads with the same
    // `workers N/CAP` count the panel above printed.
    assert!(
        diagnostic.contains(
            "workers 1/2: 1 agent(s) already running and max_concurrent is 2; nothing was started"
        ),
        "{diagnostic}"
    );
    assert_eq!(fs::read_to_string(&routing_log).ok(), log_before);
    assert_eq!(stdout(&sandbox.herdr(&["agent", "list"])), agents_before);
    let council_tasks = fs::read_dir(sandbox.project.join(".multiverse/tasks"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().contains("-council-"))
        .count();
    assert_eq!(council_tasks, 0);
}

/// Card `20261123-b-03108f`: a single-seat (`queue`) chain whose seat
/// has room at selection but is full by admission — a rival took its last
/// slot under the fleet lock. A `--wait-for-seat` dispatch used to refuse
/// at once (the one-seat chain had nowhere to fall through to), and even
/// a re-plan read the seat pinned at its cap for the rest of the wait. It
/// now waits, re-reads the seat's live count on the next poll, and starts
/// once the rival finishes.
#[test]
fn wait_for_seat_waits_when_admission_finds_its_only_seat_full_then_starts() {
    let sandbox = Sandbox::new();
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    let herdr = fleet_shifting_herdr(&sandbox, &[], Some("aaaaaa"), &["aaaaaa"], 1);

    let started = std::time::Instant::now();
    let output = dispatch_waiting_for_seat(&sandbox, &herdr, "1");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "started after {:?}, without a poll in between",
        started.elapsed()
    );
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.contains(
            "seat \"test-seat\" reached its open-agent cap before admission (1/1 open); \
             waited for it to free (--wait-for-seat)"
        ),
        "{text}"
    );
    assert!(text.contains("Dispatched scout on test-seat"), "{text}");
    assert!(
        sandbox.root.join("rival-dropped").exists(),
        "the rival must have finished during the wait, or this proves nothing"
    );
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(log.contains("event=started"), "{log}");
}

/// Cards `20261123-b-03108f` + `20261123-b-853616`: the same seat, full at
/// admission and never freeing, refuses once `--wait-for-seat-seconds`
/// runs out — after waiting, not at once — and says how long it waited,
/// the way a timed-out fleet-capacity wait already does. Nothing starts.
#[test]
fn wait_for_seat_on_a_seat_that_stays_full_refuses_saying_how_long_it_waited() {
    let sandbox = Sandbox::new();
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    let herdr = fleet_shifting_herdr(&sandbox, &[], Some("aaaaaa"), &[], 1);
    let panes = stdout(&sandbox.herdr(&["pane", "list"]));

    let started = std::time::Instant::now();
    let output = dispatch_waiting_for_seat(&sandbox, &herdr, "1");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(900),
        "refused after {:?}, without waiting",
        started.elapsed()
    );
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(diagnostic.contains("test-seat: at cap"), "{diagnostic}");
    assert_one_wait_notice(&diagnostic, "(test-seat: at cap: 1/1 open agents");
    assert!(
        diagnostic.contains("(gave up after waiting 1s with --wait-for-seat)"),
        "{diagnostic}"
    );
    assert_eq!(stdout(&sandbox.herdr(&["pane", "list"])), panes);
    assert!(!sandbox.project.join(".multiverse/tasks").exists());
}

/// A `HERDR_BIN_PATH` wrapper around the sandbox's fake-herdr whose first
/// two `agent list` calls made while `dispatch.lock` is held — admission's
/// own seat-cap recheck plus its one retry, under `--no-reconcile` — fail,
/// so admission reads the selected capped seat's count as unknown while
/// every unlocked read, selection's included, still sees it free. Every
/// other call runs the real fake-herdr unchanged.
fn herdr_unreadable_at_first_admission(sandbox: &Sandbox) -> PathBuf {
    let real = sandbox
        .command("true")
        .get_envs()
        .find(|(key, _)| *key == "HERDR_BIN_PATH")
        .and_then(|(_, value)| value.map(PathBuf::from))
        .expect("sandbox pins HERDR_BIN_PATH to fake-herdr");
    let failed = sandbox.root.join("admission-list-failed");
    let script = sandbox.root.join("stale-herdr.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = agent ] && [ \"$2\" = list ] && [ -f '{lock}' ] \\\n\
                && ! python3 -c 'import fcntl, sys; fcntl.flock(open(sys.argv[1], \"a\"), fcntl.LOCK_EX | fcntl.LOCK_NB)' '{lock}' 2>/dev/null; then\n\
               n=0\n\
               [ -f '{failed}' ] && n=$(cat '{failed}')\n\
               n=$((n + 1))\n\
               printf '%s\\n' \"$n\" > '{failed}'\n\
               if [ \"$n\" -le 2 ]; then\n\
                 echo 'herdr: socket unavailable' >&2\n\
                 exit 1\n\
               fi\n\
             fi\n\
             exec '{real}' \"$@\"\n",
            lock = sandbox.root.join("runtime/dispatch.lock").display(),
            failed = failed.display(),
            real = real.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    }
    script
}

/// An unreadable count at admission must keep the selected seat and warn,
/// rather than treating an unknown as a full seat and falling through.
#[test]
fn an_unreadable_seat_count_at_admission_warns_and_keeps_the_selected_seat() {
    let sandbox = Sandbox::new();
    enable_fallback_chain(&sandbox);
    assert_code(&sandbox.cli(&["accounts", "limit", "test-seat", "1"]), 0);
    let herdr = herdr_unreadable_at_first_admission(&sandbox);

    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &herdr)
        .args([
            "dispatch",
            sandbox.project.to_str().unwrap(),
            "Map the repository",
            "--role",
            "scout",
            "--timeout",
            "5",
            "--no-reconcile",
            "--yes",
        ])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(
        sandbox.root.join("admission-list-failed").exists(),
        "admission's recheck must have hit the failing list, or this proves nothing"
    );
    let text = stdout(&output);
    assert!(!text.contains("reached its open-agent cap"), "{text}");
    assert!(text.contains("Dispatched scout on test-seat"), "{text}");
    let diagnostic = stderr(&output);
    assert!(
        diagnostic
            .contains("warning: open-agent count unreadable (Herdr unreachable: non-zero exit)"),
        "{diagnostic}"
    );
    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(log.contains("account=test-seat"), "{log}");
    assert!(!log.contains("account=fallback-seat"), "{log}");
}

#[test]
fn halt_refuses_dispatch_and_force_overrides_without_clearing_halt() {
    let sandbox = Sandbox::new();
    assert_code(
        &sandbox.cli(&["halt", "on", "--reason", "integration maintenance"]),
        0,
    );
    let status = sandbox.cli(&["halt", "status"]);
    assert_code(&status, 0);
    assert!(stdout(&status).contains("integration maintenance"));
    let before = sandbox.snapshot();
    let refused = sandbox.dispatch("Map the repository", &["--yes"]);
    assert_code(&refused, 1);
    let diagnostic = stderr(&refused);
    assert!(diagnostic.contains("halt"), "{diagnostic}");
    assert!(diagnostic.contains("--force"), "{diagnostic}");
    assert_eq!(sandbox.snapshot(), before);
    assert_code(
        &sandbox.dispatch("Map the repository", &["--yes", "--force", "--wait"]),
        0,
    );
    assert_eq!(sandbox.task_dirs().len(), 1);
    assert_eq!(stdout(&sandbox.cli(&["halt", "status"])), stdout(&status));
    assert_code(&sandbox.cli(&["halt", "off"]), 0);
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

/// Card `20261106-b-2c3d2f` Decision 1: `tasks --close-stranded --yes` must
/// never record `failed` for a still-live agent that simply has no status
/// file yet. `pane run` with a bare launch command (no `cd` prefix) is
/// real Herdr's own auto-classify route (`fake-herdr`'s
/// `classify_command_route`, card `20261103-b-7febbe`): the pane is live
/// and `agent list` already reports it `idle`, but it carries no name at
/// all until a later `agent rename` supplies one — the live-but-unnamed
/// gap this decision exists to close, distinct from a *confirmed
/// different* name (card `20261108-b-152b33`, which must still read as
/// gone).
#[test]
fn close_stranded_leaves_a_live_idle_task_with_no_status_file_unrecorded() {
    let sandbox = Sandbox::new();

    let split = sandbox.herdr(&[
        "pane",
        "split",
        "--pane",
        "w52:p1",
        "--direction",
        "right",
        "--cwd",
        sandbox.project.to_str().unwrap(),
        "--no-focus",
    ]);
    let split_reply: serde_json::Value = serde_json::from_slice(&split.stdout).unwrap();
    let pane_id = split_reply["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    sandbox.herdr(&["pane", "run", &pane_id, "claude --model test-model"]);

    let task_id = "20261116-scout-aaaaaa";
    fs::create_dir_all(sandbox.project.join(".multiverse/tasks").join(task_id)).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!(
            "2026-11-16T00:00:00+00:00\tevent=dispatch\ttask={task_id}\t\
             branch=\trole=scout\taccount=test-seat\tagent=agent-a\n\
             2026-11-16T00:00:01+00:00\tevent=started\ttask={task_id}\tpane={pane_id}\n"
        ),
    )
    .unwrap();

    let output = sandbox.cli(&["tasks", "--close-stranded", "--yes"]);
    assert_code(&output, 0);
    let plain = stdout(&output);
    assert!(
        plain.contains("refusing to close") && plain.contains(task_id),
        "a STALLED row must be refused by name, exactly as a RUNNING row is: {plain}"
    );

    let log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(
        !log.contains("event=result"),
        "a still-live agent with no status file must never be recorded as an \
         outcome: {log}"
    );
}

/// Card `20261229-b-b74759`: `tasks --close-stranded` names an empty lane
/// `git status` cannot read, says why, and records nothing for it, with
/// `--yes` or without. Revert: record `abandoned-empty-lane` for it again.
#[test]
fn close_stranded_leaves_a_lane_git_cannot_read_unrecorded() {
    let sandbox = Sandbox::new();
    let task_id = "20261116-builder-aaaaaa";
    let lane = mv_state::worktrees::Worktrees::new(&sandbox.project)
        .unwrap()
        .create(task_id, "HEAD")
        .unwrap();
    fs::write(lane.path.join(".git"), "gitdir: /nonexistent\n").unwrap();
    let log = sandbox.project.join(".multiverse/routing.log");
    fs::write(
        &log,
        format!(
            "2026-11-16T00:00:00+00:00\tevent=dispatch\ttask={task_id}\t\
             branch=multiverse/{task_id}\trole=builder\taccount=test-seat\n\
             2026-11-16T00:00:01+00:00\tevent=started\ttask={task_id}\tpane=w99:p1\n"
        ),
    )
    .unwrap();

    for args in [
        &["tasks", "--close-stranded"][..],
        &["tasks", "--close-stranded", "--yes"],
    ] {
        let output = sandbox.cli(args);
        assert_code(&output, 0);
        let plain = stdout(&output);
        assert!(
            plain.contains(&format!(
                "left {task_id} unrecorded (state=lane-unreadable)"
            )),
            "{plain}"
        );
        assert!(plain.contains("git status could not be read"), "{plain}");
        assert!(!plain.contains("Add --yes to record"), "{plain}");
        let log = fs::read_to_string(&log).unwrap();
        assert!(!log.contains("event=result"), "{log}");
    }
}

/// Card `20261118-b-fde912` step 1: `tasks --reconcile`'s orphan-pane line.
/// A live Herdr agent is an orphan only when its dispatch-time name
/// matches this project's own lane naming (`naming::agent_name`, the same
/// call a real dispatch mints a name through) *and* its pane has no
/// record anywhere in this project's routing log. Splits a fresh pane and
/// names it directly through the fake Herdr's `agent rename` (the same
/// primitive `close_stranded_leaves_a_live_idle_task_with_no_status_file_
/// unrecorded` above uses) rather than running a real dispatch, so the
/// pane stays live and unrecorded with no task of its own to settle.
fn split_pane(sandbox: &Sandbox) -> String {
    let split = sandbox.herdr(&[
        "pane",
        "split",
        "--pane",
        "w52:p1",
        "--direction",
        "right",
        "--cwd",
        sandbox.project.to_str().unwrap(),
        "--no-focus",
    ]);
    serde_json::from_slice::<serde_json::Value>(&split.stdout).unwrap()["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// The exact name `naming::agent_name` would mint for a lane of
/// `project`'s own `role`, dispatched through the sandbox's `test-seat`
/// account (`load.rs`'s default `short`: the account name's first two
/// lowercase characters, `"te"` for `test-seat`) — never hand-typed, so
/// this test fails the moment the naming algorithm or the fixture's
/// account name changes instead of silently matching the wrong thing.
fn lane_name(project: &str, role: &str) -> String {
    mv_engine::runner::naming::agent_name(project, role, None, "te", "").unwrap()
}

#[test]
fn reconcile_reports_nothing_when_there_are_no_orphan_panes() {
    let sandbox = Sandbox::new();
    let output = sandbox.cli(&["tasks", "--reconcile"]);
    assert_code(&output, 0);
    assert!(
        !stdout(&output).contains("orphan pane"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn reconcile_reports_one_orphan_pane_for_a_live_agent_with_no_task_record() {
    let sandbox = Sandbox::new();
    let pane_id = split_pane(&sandbox);
    let name = lane_name("sandbox", "buil");
    sandbox.herdr(&["agent", "rename", &pane_id, &name]);

    let output = sandbox.cli(&["tasks", "--reconcile"]);
    assert_code(&output, 0);
    let plain = stdout(&output);
    let expected = format!(
        "orphan pane {pane_id} (agent {name}): no task record — close it in Herdr if it is \
         not yours"
    );
    assert_eq!(
        plain.matches("orphan pane").count(),
        1,
        "exactly one orphan line: {plain}"
    );
    assert!(plain.contains(&expected), "{plain}");
}

#[test]
fn reconcile_never_reports_a_live_agent_named_for_a_different_project() {
    let sandbox = Sandbox::new();
    let pane_id = split_pane(&sandbox);
    // This project's own naming ("sandbox-buil-te") never collides with
    // another project's ("recipient-buil-te") — `tasks --reconcile`
    // (implicitly scoped to the cwd project, "sandbox") must never report
    // a pane carrying a name minted for "recipient".
    let name = lane_name("recipient", "buil");
    sandbox.herdr(&["agent", "rename", &pane_id, &name]);

    let output = sandbox.cli(&["tasks", "--reconcile"]);
    assert_code(&output, 0);
    assert!(
        !stdout(&output).contains("orphan pane"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn reconcile_never_reports_a_recorded_lanes_pane_as_an_orphan() {
    let sandbox = Sandbox::new();
    let pane_id = split_pane(&sandbox);
    let name = lane_name("sandbox", "scou");
    sandbox.herdr(&["agent", "rename", &pane_id, &name]);

    let task_id = "20261118-scout-aaaaaa";
    fs::create_dir_all(sandbox.project.join(".multiverse/tasks").join(task_id)).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!(
            "2026-11-18T00:00:00+00:00\tevent=dispatch\ttask={task_id}\t\
             branch=\trole=scout\taccount=test-seat\tagent={name}\n\
             2026-11-18T00:00:01+00:00\tevent=started\ttask={task_id}\tpane={pane_id}\n"
        ),
    )
    .unwrap();

    let output = sandbox.cli(&["tasks", "--reconcile"]);
    assert_code(&output, 0);
    assert!(
        !stdout(&output).contains("orphan pane"),
        "{}",
        stdout(&output)
    );
}

/// Card `20261118-b-c328a3` M1: `known_panes` used to union every pane a
/// project's log ever named, forever — so once a pane was recorded for
/// one dispatch, it stayed "known" even after Herdr recycled that same
/// pane id for a completely different, never-dispatched lane-named agent.
/// The check must key off (agent name, pane) as the log's *current*
/// record, not raw pane-id membership: renaming the live occupant to a
/// second lane-matching name, with no new routing-log line for it,
/// simulates exactly that recycling without needing Herdr to actually
/// reuse a numeric pane id. Revert check: restore the plain
/// `known_panes.contains(&agent.pane_id)` membership test and this fails
/// (no orphan line — the recorded pane still reads as "known").
#[test]
fn reconcile_reports_an_orphan_when_a_recorded_panes_agent_no_longer_matches() {
    let sandbox = Sandbox::new();
    let pane_id = split_pane(&sandbox);
    let recorded_name = lane_name("sandbox", "buil");
    sandbox.herdr(&["agent", "rename", &pane_id, &recorded_name]);

    let task_id = "20261118-builder-aaaaaa";
    fs::create_dir_all(sandbox.project.join(".multiverse/tasks").join(task_id)).unwrap();
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!(
            "2026-11-18T00:00:00+00:00\tevent=dispatch\ttask={task_id}\t\
             branch=\trole=builder\taccount=test-seat\tagent={recorded_name}\n\
             2026-11-18T00:00:01+00:00\tevent=started\ttask={task_id}\tpane={pane_id}\n"
        ),
    )
    .unwrap();

    // Herdr recycles the same pane id for a different, never-dispatched
    // lane-named agent (instance 2) — no routing-log line names it.
    let recycled_name =
        mv_engine::runner::naming::agent_name("sandbox", "buil", Some("2"), "te", "").unwrap();
    sandbox.herdr(&["agent", "rename", &pane_id, &recycled_name]);

    let output = sandbox.cli(&["tasks", "--reconcile"]);
    assert_code(&output, 0);
    let plain = stdout(&output);
    let expected = format!(
        "orphan pane {pane_id} (agent {recycled_name}): no task record — close it in Herdr if \
         it is not yours"
    );
    assert_eq!(
        plain.matches("orphan pane").count(),
        1,
        "exactly one orphan line: {plain}"
    );
    assert!(plain.contains(&expected), "{plain}");
}

/// Card `20261118-b-c328a3` M4: `project_lane_agent_names` used to
/// hand-copy `naming::unique_agent_name`'s own collision budget and stop
/// at instance 9 instead of sharing the constant — a tenth same-role/
/// same-seat collision minted a live, unrecorded pane this check silently
/// missed. Revert check: restore the literal `1..=9u32` range and this
/// fails (no orphan line for the instance-10 name).
#[test]
fn reconcile_reports_an_orphan_pane_past_the_old_nine_instance_cap() {
    let sandbox = Sandbox::new();
    let pane_id = split_pane(&sandbox);
    let name =
        mv_engine::runner::naming::agent_name("sandbox", "buil", Some("10"), "te", "").unwrap();
    sandbox.herdr(&["agent", "rename", &pane_id, &name]);

    let output = sandbox.cli(&["tasks", "--reconcile"]);
    assert_code(&output, 0);
    let plain = stdout(&output);
    let expected = format!(
        "orphan pane {pane_id} (agent {name}): no task record — close it in Herdr if it is \
         not yours"
    );
    assert_eq!(
        plain.matches("orphan pane").count(),
        1,
        "exactly one orphan line: {plain}"
    );
    assert!(plain.contains(&expected), "{plain}");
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
fn activity_send_is_durable_idempotent_and_peek_keeps_message_visible() {
    let sandbox = Sandbox::new();
    let args = [
        "activity",
        "send",
        "recipient",
        "Ready for review",
        "--id",
        "integration-msg",
    ];
    assert_code(&sandbox.cli(&args), 0);
    let log_path = sandbox.recipient.join(".multiverse/routing.log");
    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("event=message"), "{log}");
    assert!(log.contains("from=sandbox"), "{log}");
    assert!(log.contains("to=recipient"), "{log}");
    assert!(log.contains("Ready for review"), "{log}");
    assert_code(&sandbox.cli(&args), 0);
    assert_eq!(fs::read_to_string(&log_path).unwrap(), log);
    for _ in 0..2 {
        let inbox = sandbox.cli_in(&sandbox.recipient, &["activity", "inbox", "--peek"]);
        assert_code(&inbox, 0);
        assert!(stdout(&inbox).contains("Ready for review"));
        assert!(stdout(&inbox).contains("sandbox"));
    }
    assert_eq!(fs::read_to_string(&log_path).unwrap(), log);
    assert!(!sandbox.project.join(".multiverse/routing.log").exists());
}

/// `activity.py`'s `_print_unacked_mail_hint` (`cli.py:13270-13288`) backs
/// a successful `send`/`reply`/`close` with a peek at the *caller's own*
/// inbox, purely to print a nudge — but that peek still goes through
/// `read_inbox`, which writes the PR-E `activity.lastseen` marker on every
/// call, peek or not (`activity.py:2573-2581`). So the sender's own
/// `activity.lastseen` is a byproduct of a successful `send`, even though
/// `send` never reads its own inbox for any other reason (card
/// `20261103-b-00824c`). Rust's `send` skipped this peek entirely, so the
/// marker was never written.
#[test]
fn activity_send_writes_the_sender_s_own_lastseen_marker() {
    let sandbox = Sandbox::new();
    let marker_path = sandbox.project.join(".multiverse/activity.lastseen");
    assert!(!marker_path.exists());
    assert_code(
        &sandbox.cli(&["activity", "send", "recipient", "Ready for review"]),
        0,
    );
    assert!(
        marker_path.exists(),
        "sandbox's own activity.lastseen should be written as a side effect of send, \
         same as a successful reply/close (cli.py:13270-13288)"
    );
}

#[test]
fn activity_send_refuses_a_missing_recipient_directory() {
    let sandbox = Sandbox::new();
    fs::remove_dir_all(&sandbox.recipient).unwrap();
    let output = sandbox.cli(&["activity", "send", "recipient", "hello"]);
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(diagnostic.contains("does not exist"), "{diagnostic}");
    assert!(
        !diagnostic.contains(sandbox.recipient.to_str().unwrap()),
        "missing-dir refusal must be path-free, got {diagnostic}"
    );
    assert!(!sandbox.recipient.exists());
}

#[test]
fn activity_send_question_prints_the_ask_hint() {
    let sandbox = Sandbox::new();
    let output = sandbox.cli(&["activity", "send", "recipient", "are you up?"]);
    assert_code(&output, 0);
    let body = stdout(&output);
    assert!(body.contains("sent to recipient."), "{body}");
    assert!(body.contains("that reads like a question"), "{body}");
    assert!(body.contains("--ask"), "{body}");
}

/// Card `20261115-b-8d103d`: the sender's own inbox sitting on unacked mail
/// must never block an outgoing `send` — delivery and the existing
/// `print_unacked_mail_hint` nudge both still happen, and the command still
/// exits 0, mirroring the question-heuristic case above rather than
/// introducing a refusal.
#[test]
fn activity_send_delivers_despite_the_sender_s_own_unacked_mail() {
    let sandbox = Sandbox::new();
    assert_code(
        &sandbox.cli_in(
            &sandbox.recipient,
            &["activity", "send", "sandbox", "heads up"],
        ),
        0,
    );
    let output = sandbox.cli(&["activity", "send", "recipient", "Ready for review"]);
    assert_code(&output, 0);
    let body = stdout(&output);
    assert!(body.contains("sent to recipient."), "{body}");
    assert!(body.contains("inbox still has unacked mail"), "{body}");
    let log = fs::read_to_string(sandbox.recipient.join(".multiverse/routing.log")).unwrap();
    assert!(log.contains("Ready for review"), "{log}");
}

// Reuse the recipient directory as the configured hub, keeping all paths
// canonical through Sandbox and all commands on its isolated HOME/state.
fn activity_recipient_is_hub(sandbox: &Sandbox) {
    let path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path)
        .unwrap()
        .replace("[projects.recipient]", "[projects.multiverse]")
        .replace("sandbox = [\"recipient\"]", "sandbox = [\"multiverse\"]")
        .replace("recipient = [\"sandbox\"]", "multiverse = [\"sandbox\"]");
    fs::write(&path, config).unwrap();
    mv_config::load::load_config(&path).expect("valid isolated hub config");
}

/// Card `20261115-b-51cb75`: `send --ask` must still land the post when the
/// notify hook (`curl`) cannot be found on `PATH` — a warning names what
/// failed, the post is unaffected, and the command still exits 0.
#[test]
fn activity_send_ask_delivers_and_warns_when_the_notify_hook_binary_is_missing() {
    let sandbox = Sandbox::new();
    activity_recipient_is_hub(&sandbox);
    fs::write(sandbox.root.join("config/ntfy-topic"), "ask-alerts\n").unwrap();
    let output = sandbox.cli_without_curl(&[
        "activity",
        "send",
        "multiverse",
        "is anyone around to help?",
        "--ask",
    ]);
    assert_code(&output, 0);
    let body = stdout(&output);
    assert!(body.contains("sent to multiverse."), "{body}");
    assert!(body.to_lowercase().contains("notify hook"), "{body}");
    assert!(body.to_lowercase().contains("curl"), "{body}");
    assert!(body.contains("queued to outbox"), "{body}");
    let queued =
        mv_state::notify::load_outbox(&sandbox.root.join("runtime/notify-outbox.jsonl")).unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued[0].message,
        "sandbox has an ask waiting in the hub's mail."
    );
    assert!(!queued[0].message.contains("is anyone around to help?"));
    let log = fs::read_to_string(sandbox.recipient.join(".multiverse/mail/routing.log")).unwrap();
    assert!(log.contains("is anyone around to help?"), "{log}");
    assert!(log.contains("ask=1"), "{log}");
}

/// Companion to the missing-hook case above, card `20261229-b-65bafd`: with no
/// ntfy topic configured at all (this sandbox's default), the ask lands and
/// its alert is named and queued like any other failed one. Revert that fails
/// it: return before the alert when no topic is found.
#[test]
fn activity_send_ask_names_a_missing_topic_and_queues_the_alert() {
    let sandbox = Sandbox::new();
    activity_recipient_is_hub(&sandbox);
    let output = sandbox.cli(&[
        "activity",
        "send",
        "multiverse",
        "can you take a look?",
        "--ask",
    ]);
    assert_code(&output, 0);
    let body = stdout(&output);
    assert!(body.contains("sent to multiverse."), "{body}");
    assert!(body.contains("no usable ntfy topic"), "{body}");
    assert!(body.contains("queued to outbox"), "{body}");
    let queued =
        mv_state::notify::load_outbox(&sandbox.root.join("runtime/notify-outbox.jsonl")).unwrap();
    assert_eq!(queued.len(), 1);
    assert!(!queued[0].message.contains("can you take a look?"));
}

#[test]
fn activity_send_ask_between_projects_never_attempts_a_phone_alert() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.root.join("config/ntfy-topic"), "ask-alerts\n").unwrap();
    let output = sandbox.cli_without_curl(&[
        "activity",
        "send",
        "recipient",
        "please review the card",
        "--ask",
    ]);
    assert_code(&output, 0);
    assert_eq!(stdout(&output), "sent to recipient.\n");
    assert!(stderr(&output).is_empty());
    assert!(!sandbox.root.join("runtime/notify-state.json").exists());
    assert!(!sandbox.root.join("runtime/notify-outbox.jsonl").exists());
    let log = fs::read_to_string(sandbox.recipient.join(".multiverse/routing.log")).unwrap();
    assert!(log.contains("please review the card"));
    assert!(log.contains("ask=1"));
}

#[test]
fn activity_hub_ask_survives_notification_state_failure() {
    let sandbox = Sandbox::new();
    activity_recipient_is_hub(&sandbox);
    fs::write(sandbox.root.join("config/ntfy-topic"), "ask-alerts\n").unwrap();
    // A directory is unreadable as a state file even when tests run as root.
    fs::create_dir(sandbox.root.join("runtime/notify-state.json")).unwrap();
    let output = sandbox.cli_without_curl(&[
        "activity",
        "send",
        "multiverse",
        "please check the failed alert",
        "--ask",
    ]);
    assert_code(&output, 0);
    let body = stdout(&output);
    assert!(body.contains("sent to multiverse."), "{body}");
    assert!(
        body.contains("could not prepare or queue the alert"),
        "{body}"
    );
    assert!(!body.contains("queued to outbox"), "{body}");
    let log = fs::read_to_string(sandbox.recipient.join(".multiverse/mail/routing.log")).unwrap();
    assert!(log.contains("please check the failed alert"));
    assert!(log.contains("ask=1"));
}

#[test]
fn activity_hub_ask_burst_lands_every_ask_and_queues_only_one_alert() {
    let sandbox = Sandbox::new();
    activity_recipient_is_hub(&sandbox);
    fs::write(sandbox.root.join("config/ntfy-topic"), "ask-alerts\n").unwrap();
    for (index, message) in ["first private question", "second private question"]
        .iter()
        .enumerate()
    {
        let output = sandbox.cli_without_curl(&[
            "activity",
            "send",
            "multiverse",
            message,
            "--ask",
            "--id",
            &format!("ask-{index}"),
        ]);
        assert_code(&output, 0);
        let body = stdout(&output);
        assert!(body.contains("sent to multiverse."), "{body}");
        if index == 0 {
            assert!(body.contains("queued to outbox"), "{body}");
        } else {
            assert!(body.contains("held back"), "{body}");
            assert!(!body.contains("notify hook"), "{body}");
        }
    }
    let queued =
        mv_state::notify::load_outbox(&sandbox.root.join("runtime/notify-outbox.jsonl")).unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued[0].message,
        "sandbox has an ask waiting in the hub's mail."
    );
    assert_eq!(queued[0].dedup_key.as_deref(), Some("hub-ask:sandbox"));
    let log = fs::read_to_string(sandbox.recipient.join(".multiverse/mail/routing.log")).unwrap();
    assert!(log.contains("first private question"));
    assert!(log.contains("second private question"));
    assert_eq!(log.matches("ask=1").count(), 2);
}

#[test]
fn activity_send_auto_routes_through_reply_when_it_answers_one_open_ask() {
    let sandbox = Sandbox::new();
    assert_code(
        &sandbox.cli_in(
            &sandbox.recipient,
            &[
                "activity",
                "send",
                "sandbox",
                "please rotate the staging creds before 9am",
                "--ask",
                "--id",
                "ask-1",
            ],
        ),
        0,
    );
    let output = sandbox.cli(&[
        "activity",
        "send",
        "recipient",
        "rotated the staging creds before 9am",
        "--id",
        "answer-1",
    ]);
    assert_code(&output, 0);
    let body = stdout(&output);
    assert!(body.contains("linked as reply to #1."), "{body}");
    let holder = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(holder.contains("event=close"), "{holder}");
}

/// Reproduces card `20261110-b-657008`: a plain `activity send` while the
/// recipient has more than one open ask on record must refuse — never
/// silently send nothing while reporting success. It must exit non-zero,
/// write no `event=message` into the recipient's log, and name
/// `multiverse activity reply <seq>` so the caller can act on the
/// refusal without re-deriving the command.
#[test]
fn activity_send_refuses_rather_than_guess_among_several_open_asks() {
    let sandbox = Sandbox::new();
    for (id, seq_body) in [("ask-1", "an ask from days ago"), ("ask-2", "a newer ask")] {
        assert_code(
            &sandbox.cli_in(
                &sandbox.recipient,
                &["activity", "send", "sandbox", seq_body, "--ask", "--id", id],
            ),
            0,
        );
    }
    let output = sandbox.cli(&["activity", "send", "recipient", "a plain status update"]);
    // Exit 3, not 0 having sent nothing: which ask to answer is a question
    // for the human (`Failure::ItemLookup`).
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.starts_with("recipient has multiple open asks from you (#1: "),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("multiverse activity reply"),
        "refusal must name `multiverse activity reply <seq>`: {diagnostic}"
    );
    assert!(diagnostic.contains("#1"), "{diagnostic}");
    assert!(diagnostic.contains("#2"), "{diagnostic}");
    let log_path = sandbox.recipient.join(".multiverse/routing.log");
    if log_path.exists() {
        let log = fs::read_to_string(&log_path).unwrap();
        assert!(
            !log.contains("event=message"),
            "a refused send must record no message event: {log}"
        );
    }
}

#[test]
fn activity_update_refuses_an_unknown_card() {
    let sandbox = Sandbox::new();
    let output = sandbox.cli(&["activity", "update", "not-a-card", "--phase", "working"]);
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(diagnostic.contains("no dispatched card"), "{diagnostic}");
    assert!(!sandbox.project.join(".multiverse/routing.log").exists());
}

#[test]
fn activity_reply_resolves_a_bare_seq_against_the_holders_own_log() {
    let sandbox = Sandbox::new();
    assert_code(
        &sandbox.cli_in(
            &sandbox.recipient,
            &[
                "activity",
                "send",
                "sandbox",
                "which seat are you on?",
                "--ask",
                "--id",
                "ask-1",
            ],
        ),
        0,
    );
    let output = sandbox.cli(&["activity", "reply", "1", "seat-a"]);
    assert_code(&output, 0);
    assert!(stdout(&output).contains("replied to recipient as seq"));
    let holder = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(holder.contains("event=close"), "{holder}");
    let asker = fs::read_to_string(sandbox.recipient.join(".multiverse/routing.log")).unwrap();
    assert!(
        asker.contains("seat-a") && asker.contains("from=sandbox"),
        "{asker}"
    );
}

/// Adds a `[projects.multiverse]` entry — `mv_state::activity::
/// HUB_PROJECT_NAME` — to this sandbox's own config, widening
/// `[activity.pairs]` both ways against `sandbox`, so a test can exercise
/// an ask the hub itself sent (card `20261115-b-91722d`). Appends rather
/// than rebuilding the config from scratch, the same pattern
/// `legacy_name_guard.rs`'s own `enable_interactive_nexus_and_hub` uses —
/// not shared directly, since that helper lives in a sibling test binary
/// this crate does not expose as a library. `[activity.pairs]` is already
/// the last table `Sandbox::new`'s own config defines, so the appended
/// `multiverse = [...]` line lands inside it rather than redefining it.
fn enable_hub_project(sandbox: &Sandbox) -> PathBuf {
    let hub = sandbox.root.join("multiverse");
    fs::create_dir_all(&hub).unwrap();
    let config_path = sandbox.root.join("config/config.toml");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config = config.replace(
        "sandbox = [\"recipient\"]",
        "sandbox = [\"recipient\", \"multiverse\"]",
    );
    config.push_str(&format!(
        "multiverse = [\"sandbox\", \"recipient\"]\n\n[projects.multiverse]\npath = '{hub}'\n",
        hub = hub.display(),
    ));
    fs::write(&config_path, &config).unwrap();
    fs::copy(
        &config_path,
        sandbox.root.join("home/.config/multiverse/config.toml"),
    )
    .unwrap();
    hub
}

/// Card `20261115-b-91722d`'s exact failing repro: the hub asks a project a
/// question, and answering it with a bare `SEQ` from the hub's own
/// directory fails — the hub's own log holds asks addressed *to* it, never
/// one it sent, so `reply`'s unqualified form has nothing to resolve
/// against. Before this fix that was a flat "not found"; now it names the
/// project to requalify against, and the qualified retry succeeds and lands
/// the answer where the asker (the hub) actually reads it.
#[test]
fn activity_reply_resolves_a_hub_sent_ask_via_project_hash_seq() {
    let sandbox = Sandbox::new();
    let hub = enable_hub_project(&sandbox);
    assert_code(
        &sandbox.cli_in(
            &hub,
            &[
                "activity",
                "send",
                "sandbox",
                "which seat are you on?",
                "--ask",
                "--id",
                "ask-1",
            ],
        ),
        0,
    );

    let bare = sandbox.cli_in(&hub, &["activity", "reply", "1", "seat-a"]);
    assert_code(&bare, 3);
    let diagnostic = stderr(&bare);
    assert!(
        diagnostic.contains("sandbox#1"),
        "refusal must suggest the holder's qualifier: {diagnostic}"
    );
    assert!(!hub.join(".multiverse/mail/routing.log").exists());
    assert!(!hub.join(".multiverse/routing.log").exists());

    let qualified = sandbox.cli_in(&hub, &["activity", "reply", "sandbox#1", "seat-a"]);
    assert_code(&qualified, 0);
    assert!(
        stdout(&qualified).contains("replied to multiverse as seq 1, relayed on behalf of sandbox"),
        "the hub composed this reply itself, on sandbox's behalf — its own \
         stdout must say so: {:?}",
        stdout(&qualified)
    );
    let hub_log = fs::read_to_string(hub.join(".multiverse/mail/routing.log")).unwrap();
    assert!(
        hub_log.contains("from=sandbox") && hub_log.contains("seat-a"),
        "the reply must land where the asker (the hub) reads it: {hub_log}"
    );
    assert!(
        hub_log.contains("relayed_by=multiverse"),
        "the hub, not sandbox, actually wrote this reply's words — the stored \
         line must say so (card `20261116-b-57998b` finding 2): {hub_log}"
    );
    let holder_log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(holder_log.contains("event=close"), "{holder_log}");

    // The relay marker must show up wherever this message is printed, not
    // just on disk: `inbox`/`show` both read it back through the hub's own
    // log, which is where the reply actually landed.
    let shown = sandbox.cli_in(&hub, &["activity", "show", "1"]);
    assert_code(&shown, 0);
    assert!(
        stdout(&shown).contains("relayed by: multiverse"),
        "{:?}",
        stdout(&shown)
    );
    let inbox = sandbox.cli_in(&hub, &["activity", "inbox", "--peek"]);
    assert_code(&inbox, 0);
    assert!(
        stdout(&inbox).contains("sandbox (relayed by multiverse):"),
        "{:?}",
        stdout(&inbox)
    );
}

/// Card `20261116-b-40aecf`: naming yourself as an ask's own sender in a
/// `Holder#SEQ` qualifier is authorization to *act* on that ask, not a
/// bypass of `[activity.pairs]` deny-by-default messaging — relaying a
/// reply into the holder's log is itself a send from the caller to that
/// holder, and the same reverse-direction pair `close_ref` already
/// re-checks before acting on a remote ask must hold here too.
///
/// Deliberately avoids `enable_hub_project`: `mv-config`'s own
/// `merge_hub_activity_pairs` (card `20261108-b-81cb2b`) grants the hub
/// project implicit, unrevokable bidirectional `[activity.pairs]` with
/// every other project, so a hub-as-asker fixture could never exercise
/// this refusal. `sandbox`/`recipient` carry no such implicit grant, so
/// revoking one explicit direction between them actually takes effect.
/// The pair is revoked *after* the ask is sent (so sending it still
/// exercised the old permission) and *before* the reply — the same
/// ordering that lets `close_ref`'s own re-check ever matter, since a pair
/// unchanged since the ask was sent would pass either way.
#[test]
fn activity_reply_refuses_a_relay_the_askers_own_pair_does_not_permit() {
    let sandbox = Sandbox::new();
    assert_code(
        &sandbox.cli_in(
            &sandbox.recipient,
            &[
                "activity",
                "send",
                "sandbox",
                "which seat are you on?",
                "--ask",
                "--id",
                "ask-1",
            ],
        ),
        0,
    );

    // Revoke `recipient -> sandbox` now that the ask is already sent;
    // `sandbox -> recipient` (the direction `reply`'s own
    // `may_send_reverse` write needs) stays granted, so only the new
    // relay re-check is what's missing.
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    let config = config.replace("recipient = [\"sandbox\"]", "recipient = []");
    fs::write(&config_path, &config).unwrap();

    let qualified = sandbox.cli_in(
        &sandbox.recipient,
        &["activity", "reply", "sandbox#1", "seat-a"],
    );
    // recipient -> sandbox is not permitted, so the relay is refused with
    // the same needs-config exit (3) every other `[activity.pairs]` refusal
    // returns.
    assert_code(&qualified, 3);
    let diagnostic = stderr(&qualified);
    assert!(
        diagnostic.starts_with("\"recipient\" may not relay a reply into \"sandbox\"'s log"),
        "{diagnostic}"
    );
    assert!(
        diagnostic.contains("recipient") && diagnostic.contains("sandbox"),
        "{diagnostic}"
    );
    assert!(
        !sandbox.recipient.join(".multiverse/routing.log").exists(),
        "a refused relay must write nothing into the asker's own log"
    );
    let holder_log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(
        !holder_log.contains("event=close"),
        "the real holder's ask must remain open: {holder_log}"
    );
}

/// A project that is neither the ask's holder nor its original sender may
/// not act on `holder#seq` just by naming it — the same authorization
/// [`close`]'s own qualifier already enforces.
#[test]
fn activity_reply_refuses_project_hash_seq_for_an_uninvolved_caller() {
    let sandbox = Sandbox::new();
    let hub = enable_hub_project(&sandbox);
    assert_code(
        &sandbox.cli_in(
            &hub,
            &[
                "activity",
                "send",
                "sandbox",
                "which seat are you on?",
                "--ask",
                "--id",
                "ask-1",
            ],
        ),
        0,
    );
    let output = sandbox.cli_in(
        &sandbox.recipient,
        &["activity", "reply", "sandbox#1", "seat-a"],
    );
    // An uninvolved project must not reply on another's behalf: an
    // authorization refusal (`Failure::Operation`, exit 1).
    assert_code(&output, 1);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.starts_with(
            "\"recipient\" cannot act on sandbox#1: that ask is multiverse -> sandbox"
        ),
        "{diagnostic}"
    );
}

/// Card `20261116-builder-9a50a2`'s exact failing repro, from the other
/// side of `20261115-b-91722d`'s own fixture: the hub asks `sandbox` a
/// question, and *`sandbox` itself* — the ask's actual recipient, not the
/// hub — answers it from its own directory, qualifying with the ask's own
/// sender (`multiverse#1`) rather than the bare `1` that already worked.
/// Before this fix, the qualified branch always opened the *named*
/// project's own log to look for the ask, so `multiverse#1` opened the
/// hub's log — which never holds an ask addressed to someone else — and
/// missed with the raw "no ask #1 found in this project's own routing log"
/// text, never `sandbox`'s own log where the ask actually lives.
#[test]
fn activity_reply_resolves_a_recipients_bare_or_sender_qualified_seq() {
    for raw_seq in ["1", "multiverse#1"] {
        let sandbox = Sandbox::new();
        let hub = enable_hub_project(&sandbox);
        assert_code(
            &sandbox.cli_in(
                &hub,
                &[
                    "activity",
                    "send",
                    "sandbox",
                    "which seat are you on?",
                    "--ask",
                    "--id",
                    "ask-1",
                ],
            ),
            0,
        );

        // From `sandbox`'s own directory — its actual recipient, not the hub.
        let reply = sandbox.cli(&["activity", "reply", raw_seq, "seat-a"]);
        assert_code(&reply, 0);
        assert!(
            stdout(&reply).contains("replied to multiverse as seq"),
            "{:?}",
            stdout(&reply)
        );

        // The answer lands where the asker (the hub) reads it...
        let hub_log = fs::read_to_string(hub.join(".multiverse/mail/routing.log")).unwrap();
        assert!(
            hub_log.contains("from=sandbox") && hub_log.contains("seat-a"),
            "reply {raw_seq:?}: {hub_log}"
        );
        assert!(
            hub_log.contains("re=1"),
            "reply {raw_seq:?} must carry re=1: {hub_log}"
        );
        // ...and the ask is closed in the holder's (sandbox's) own log.
        let holder_log =
            fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
        assert!(holder_log.contains("event=close"), "{holder_log}");
    }
}

/// `20261116-builder-9a50a2`'s negative case: a project that is neither the
/// ask's recipient nor its sender must not be able to claim it just by
/// naming the sender in the qualifier either — `recipient` was never
/// addressed by the hub's ask to `sandbox`, so `reply multiverse#1` from
/// `recipient`'s own directory must refuse and write nothing anywhere: not
/// into its own log, not into the hub's, and the ask held by `sandbox`
/// must remain open.
#[test]
fn activity_reply_refuses_sender_hash_seq_for_a_project_the_ask_never_reached() {
    let sandbox = Sandbox::new();
    let hub = enable_hub_project(&sandbox);
    assert_code(
        &sandbox.cli_in(
            &hub,
            &[
                "activity",
                "send",
                "sandbox",
                "which seat are you on?",
                "--ask",
                "--id",
                "ask-1",
            ],
        ),
        0,
    );

    let output = sandbox.cli_in(
        &sandbox.recipient,
        &["activity", "reply", "multiverse#1", "seat-a"],
    );
    // The hub's own log holds no ask #1 (asks live in their recipient's
    // log), so the qualified lookup misses: exit 3, `AskNotFound`'s text.
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.starts_with("no ask #1 found in this project's own routing log"),
        "{diagnostic}"
    );
    assert!(
        !sandbox.recipient.join(".multiverse/routing.log").exists(),
        "nothing must be written into the uninvolved caller's own log"
    );
    assert!(
        !hub.join(".multiverse/mail/routing.log").exists()
            && !hub.join(".multiverse/routing.log").exists(),
        "nothing must be written into the asker's log"
    );
    let holder_log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(
        !holder_log.contains("event=close"),
        "the real holder's ask must remain open: {holder_log}"
    );
}

/// Backlog `20261206-b-696f73`: `activity send`'s own refusals each exit
/// with an exact code — 1 for a usage/operational refusal of `--re`, 3 for a
/// lookup or an `[activity.pairs]` question — and write nothing.
#[test]
fn activity_send_refusals_exit_with_their_exact_codes() {
    let sandbox = Sandbox::new();
    for (args, code, prefix) in [
        (
            vec!["activity", "send", "recipient", "hi", "--re", "1", "--ask"],
            1,
            "--re cannot be combined with --ask or --not-a-reply.",
        ),
        (
            vec!["activity", "send", "recipient", "hi", "--re", "sandbox#1"],
            1,
            "--re sandbox#1 does not name an ask from recipient.",
        ),
        (
            vec!["activity", "send", "recipient", "hi", "--re", "7"],
            1,
            "no open ask #7 from recipient is available to answer.",
        ),
        (
            vec!["activity", "send", "recipient", "hi", "--re", "x#"],
            3,
            "\"x#\" is not a SEQ or Project#SEQ",
        ),
        (
            vec!["activity", "send", "ghost", "hi"],
            3,
            "unknown project \"ghost\"",
        ),
    ] {
        let output = sandbox.cli(&args);
        assert_code(&output, code);
        let diagnostic = stderr(&output);
        assert!(diagnostic.starts_with(prefix), "{args:?}: {diagnostic}");
    }

    // Revoke `sandbox -> recipient` (the hub project is implicitly paired
    // with everyone, so it cannot stand in for an unpaired recipient).
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    let config = config.replace("sandbox = [\"recipient\"]", "sandbox = []");
    fs::write(&config_path, &config).unwrap();
    let output = sandbox.cli(&["activity", "send", "recipient", "hi"]);
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.starts_with(
            "sending from \"sandbox\" to \"recipient\" is not permitted by [activity.pairs]"
        ),
        "{diagnostic}"
    );

    for root in [&sandbox.project, &sandbox.recipient] {
        assert!(
            !root.join(".multiverse/routing.log").exists(),
            "a refused send must write no log: {}",
            root.display()
        );
    }
}

/// `activity show`/`close`'s lookups exit 3 with their own leading text.
#[test]
fn activity_show_and_close_lookups_exit_three() {
    let sandbox = Sandbox::new();
    for (args, prefix) in [
        (
            vec!["activity", "show", "9"],
            "no message #9 found in sandbox's log",
        ),
        (
            vec!["activity", "show", "ghost#1"],
            "unknown project \"ghost\"",
        ),
        (
            vec!["activity", "close", "9", "--reason", "withdrawn"],
            "no ask #9 in sandbox's log; nothing to reply to or close",
        ),
        (
            vec!["activity", "close", "recipient#9", "--reason", "withdrawn"],
            "no ask #9 in recipient's log; nothing to reply to or close",
        ),
        (
            vec!["activity", "reply", "9", "an answer"],
            "no ask #9 in sandbox's log; nothing to reply to or close",
        ),
    ] {
        let output = sandbox.cli(&args);
        assert_code(&output, 3);
        let diagnostic = stderr(&output);
        assert!(diagnostic.starts_with(prefix), "{args:?}: {diagnostic}");
    }
}

/// `activity nudge` refuses before reaching Herdr: a halted fleet is an
/// operational refusal (1); a non-hub caller or an unknown project is a
/// config question (3, `config error:` prefix).
#[test]
fn activity_nudge_refusals_exit_with_their_exact_codes() {
    let sandbox = Sandbox::new();
    let hub = enable_hub_project(&sandbox);

    let output = sandbox.cli(&["activity", "nudge"]);
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic
            .starts_with("config error: only multiverse may nudge; caller project was \"sandbox\""),
        "{diagnostic}"
    );

    let output = sandbox.cli_in(&hub, &["activity", "nudge", "ghost"]);
    assert_code(&output, 3);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.starts_with("config error: no such project: ghost; configured: "),
        "{diagnostic}"
    );

    fs::write(
        sandbox.root.join("runtime/halt"),
        "{\"reason\": \"exit-code test\", \"since\": \"2026-12-01T00:00:00+00:00\"}\n",
    )
    .unwrap();
    let output = sandbox.cli_in(&hub, &["activity", "nudge"]);
    assert_code(&output, 1);
    let diagnostic = stderr(&output);
    assert!(
        diagnostic.starts_with("activity nudge refused: "),
        "{diagnostic}"
    );
}

/// Card `20261115-b-d4cf40`: `activity broadcast --ask` carries the same
/// per-recipient semantics as `activity send --ask` — each recipient gets
/// its own `ask=1` message, so each sees its own open ask, either one may
/// resolve it with an ordinary `reply`, and a recipient nobody has answered
/// stays open. This must fail if `broadcast`'s handler (or
/// `mv_state::activity::broadcast`) ever goes back to passing `ask=false`
/// regardless of the flag: neither inbox would show `ASK #`, and the reply
/// below would have nothing open to resolve.
#[test]
fn activity_broadcast_ask_reaches_every_recipient_as_its_own_open_ask() {
    let sandbox = Sandbox::new();
    let hub = enable_hub_project(&sandbox);
    assert_code(
        &sandbox.cli_in(
            &hub,
            &[
                "activity",
                "broadcast",
                "status check — please confirm",
                "--ask",
                "--id",
                "bcast-ask-1",
            ],
        ),
        0,
    );

    // Each recipient sees its own ASK, peeked so neither read advances a
    // cursor the assertions below still depend on.
    let sandbox_inbox = sandbox.cli(&["activity", "inbox", "--peek"]);
    assert_code(&sandbox_inbox, 0);
    assert!(
        stdout(&sandbox_inbox).contains("ASK #1"),
        "{:?}",
        stdout(&sandbox_inbox)
    );
    let recipient_inbox = sandbox.cli_in(&sandbox.recipient, &["activity", "inbox", "--peek"]);
    assert_code(&recipient_inbox, 0);
    assert!(
        stdout(&recipient_inbox).contains("ASK #1"),
        "{:?}",
        stdout(&recipient_inbox)
    );

    // `sandbox` answers from its own directory with a bare SEQ.
    let reply = sandbox.cli(&["activity", "reply", "1", "all clear"]);
    assert_code(&reply, 0);
    assert!(
        stdout(&reply).contains("replied to multiverse as seq"),
        "{:?}",
        stdout(&reply)
    );
    let hub_log = fs::read_to_string(hub.join(".multiverse/mail/routing.log")).unwrap();
    assert!(
        hub_log.contains("from=sandbox")
            && hub_log.contains("re=1")
            && hub_log.contains("all clear"),
        "{hub_log}"
    );
    let sandbox_log = fs::read_to_string(sandbox.project.join(".multiverse/routing.log")).unwrap();
    assert!(
        sandbox_log.contains("event=close"),
        "sandbox's own ask must be closed by its reply: {sandbox_log}"
    );

    // `recipient` never replied: its ask stays open, both in its own log
    // and as seen on a fresh peek.
    let recipient_log =
        fs::read_to_string(sandbox.recipient.join(".multiverse/routing.log")).unwrap();
    assert!(
        !recipient_log.contains("event=close"),
        "recipient's ask must remain open: {recipient_log}"
    );
    let recipient_inbox_again =
        sandbox.cli_in(&sandbox.recipient, &["activity", "inbox", "--peek"]);
    assert_code(&recipient_inbox_again, 0);
    assert!(
        stdout(&recipient_inbox_again).contains("ASK #1"),
        "{:?}",
        stdout(&recipient_inbox_again)
    );
}

#[test]
fn activity_show_prints_one_message_in_full_without_acking() {
    let sandbox = Sandbox::new();
    assert_code(
        &sandbox.cli(&[
            "activity",
            "send",
            "recipient",
            "Ready for review",
            "--id",
            "msg-1",
        ]),
        0,
    );
    let state_dir = sandbox.recipient.join(".multiverse");
    let marker_before = fs::read_to_string(state_dir.join("activity.lastseen")).ok();

    let output = sandbox.cli_in(&sandbox.recipient, &["activity", "show", "1"]);
    assert_code(&output, 0);
    let body = stdout(&output);
    assert!(body.contains("Ready for review"), "{body}");
    assert!(body.contains("sandbox"), "{body}");
    assert!(
        !state_dir.join("activity.cursor").exists(),
        "show must never acknowledge"
    );
    assert_eq!(
        fs::read_to_string(state_dir.join("activity.lastseen")).ok(),
        marker_before,
        "show must not touch the recipient's own lastseen marker either"
    );
}

/// `show` accepts the same `Project#SEQ` qualifier `close`/`reply` do, with
/// no `[activity.pairs]` gate — it only ever reads a log already on disk.
#[test]
fn activity_show_reads_another_projects_log_via_project_hash_seq() {
    let sandbox = Sandbox::new();
    let hub = enable_hub_project(&sandbox);
    assert_code(
        &sandbox.cli_in(
            &hub,
            &[
                "activity",
                "send",
                "sandbox",
                "which seat are you on?",
                "--ask",
                "--id",
                "ask-1",
            ],
        ),
        0,
    );
    let output = sandbox.cli_in(&sandbox.recipient, &["activity", "show", "sandbox#1"]);
    assert_code(&output, 0);
    let body = stdout(&output);
    assert!(body.contains("which seat are you on?"), "{body}");
    assert!(body.contains("ask: yes"), "{body}");
}

#[test]
fn activity_show_refuses_an_unknown_seq() {
    let sandbox = Sandbox::new();
    let output = sandbox.cli(&["activity", "show", "99"]);
    assert_code(&output, 3);
    assert!(
        stderr(&output).contains("no message #99"),
        "{}",
        stderr(&output)
    );
}

/// Card `20261115-b-2a0f8f`: `--as-nexus --replay-since`/`--replay-last`
/// used to fail parsing outright ("cannot be used with"); replay is
/// read-only regardless of `--as-nexus`, so the combination must be
/// accepted and must still never advance the read cursor.
#[test]
fn activity_inbox_replay_accepts_as_nexus_and_still_never_acknowledges() {
    let sandbox = Sandbox::new();
    assert_code(
        &sandbox.cli_in(
            &sandbox.recipient,
            &["activity", "send", "sandbox", "hello", "--id", "msg-1"],
        ),
        0,
    );
    for replay in [
        ["--replay-since", "1"].as_slice(),
        ["--replay-last", "1"].as_slice(),
    ] {
        let mut args = vec!["activity", "inbox", "--as-nexus"];
        args.extend_from_slice(replay);
        let output = sandbox.cli(&args);
        assert_code(&output, 0);
        assert!(stdout(&output).contains("hello"), "{}", stdout(&output));
    }
    assert!(!sandbox.project.join(".multiverse/activity.cursor").exists());
}

/// `start sandbox sandbox` — the same project named twice in one
/// invocation (a typo, or a shell glob that expands to a repeat) — must
/// not open two competing workspaces for it. `run`'s `wanted` list used
/// to pass every requested name straight into the per-project loop
/// against one `FleetState` snapshot taken before the loop started, so
/// the snapshot never learned about the workspace the first iteration
/// had just created; the second iteration still saw "not open" and
/// created a second one.
#[test]
fn start_with_a_duplicated_project_name_opens_only_one_workspace() {
    let sandbox = Sandbox::new();
    let output = sandbox.cli(&["start", "sandbox", "sandbox"]);
    assert_code(&output, 0);

    let workspaces = stdout(&sandbox.herdr(&["workspace", "list"]));
    let workspaces: serde_json::Value = serde_json::from_str(&workspaces).unwrap();
    let sandbox_workspaces = workspaces["result"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["label"] == "sandbox")
        .count();
    assert_eq!(
        sandbox_workspaces, 1,
        "duplicate project name opened {sandbox_workspaces} workspaces for \"sandbox\": {workspaces}"
    );
}

/// Card `20261117-b-07f239`: `[projects.<name>].autostart = false` is a
/// read-only knob consulted only by `start --all`'s own project list.
fn disable_autostart_for(sandbox: &Sandbox, project: &str) {
    let config_path = sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&config_path).unwrap();
    let header = format!("[projects.{project}]\n");
    assert!(config.contains(&header), "{config}");
    let config = config.replacen(&header, &format!("{header}autostart = false\n"), 1);
    fs::write(&config_path, &config).unwrap();
    mv_config::load::load_config(&config_path)
        .expect("autostart fixture must be valid under the real config schema");
}

fn workspace_is_open(sandbox: &Sandbox, label: &str) -> bool {
    let workspaces = stdout(&sandbox.herdr(&["workspace", "list"]));
    let workspaces: serde_json::Value = serde_json::from_str(&workspaces).unwrap();
    workspaces["result"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["label"] == label)
}

#[test]
fn start_all_skips_a_project_with_autostart_false_and_names_it() {
    let sandbox = Sandbox::new();
    disable_autostart_for(&sandbox, "recipient");

    let output = sandbox.cli(&["start", "--all"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(
        text.lines().any(|line| line.contains("recipient")
            && line.contains("skipped")
            && line.contains("autostart = false")),
        "{text}"
    );

    assert!(
        workspace_is_open(&sandbox, "sandbox"),
        "autostart = false on recipient must not stop sandbox from starting"
    );
    assert!(
        !workspace_is_open(&sandbox, "recipient"),
        "recipient must not open under start --all once autostart = false"
    );
}

/// `start <name>` names the project explicitly, so `autostart = false`
/// — a flag `start --all`'s own project list consults — must not apply.
#[test]
fn start_named_project_still_starts_despite_autostart_false() {
    let sandbox = Sandbox::new();
    disable_autostart_for(&sandbox, "recipient");

    let output = sandbox.cli(&["start", "recipient"]);
    assert_code(&output, 0);
    assert!(
        workspace_is_open(&sandbox, "recipient"),
        "naming recipient explicitly must still start it despite autostart = false"
    );
}

fn worktree_git(sandbox: &Sandbox, args: &[&str]) -> String {
    let output = sandbox
        .command("git")
        .args([
            "-c",
            "user.name=Worktree Test",
            "-c",
            "user.email=worktree@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert_code(&output, 0);
    stdout(&output).trim().to_owned()
}

#[test]
fn worktrees_prune_sweeps_recorded_orphans_without_deleting_unique_work() {
    let sandbox = Sandbox::new();
    let merged = sandbox.seed_task();
    let main = worktree_git(&sandbox, &["branch", "--show-current"]);
    let merged_branch = format!("multiverse/{merged}");
    worktree_git(&sandbox, &["branch", &merged_branch]);
    worktree_git(&sandbox, &["branch", "multiverse/unrecorded"]);
    worktree_git(&sandbox, &["checkout", "-b", "multiverse/patch"]);
    fs::write(sandbox.project.join("README.md"), "patch feature\n").unwrap();
    worktree_git(&sandbox, &["commit", "-am", "patch"]);
    let patch_tip = worktree_git(&sandbox, &["rev-parse", "HEAD"]);
    worktree_git(&sandbox, &["checkout", &main]);
    fs::write(sandbox.project.join("other"), "unrelated\n").unwrap();
    worktree_git(&sandbox, &["add", "other"]);
    worktree_git(&sandbox, &["commit", "-m", "unrelated"]);
    worktree_git(&sandbox, &["cherry-pick", &patch_tip]);
    worktree_git(&sandbox, &["checkout", "-b", "multiverse/unique"]);
    fs::write(sandbox.project.join("README.md"), "unique work\n").unwrap();
    worktree_git(&sandbox, &["commit", "-am", "unique"]);
    let unique_tip = worktree_git(&sandbox, &["rev-parse", "HEAD"]);
    worktree_git(&sandbox, &["checkout", &main]);
    worktree_git(&sandbox, &["branch", "multiverse/assessed", &unique_tip]);
    let assessor = sandbox
        .project
        .join(".multiverse/tasks/20260101-seer-dddddd");
    fs::create_dir_all(&assessor).unwrap();
    fs::write(assessor.join("result.md"), "Assessment finished\n").unwrap();
    fs::write(assessor.join("retire"), format!("assessed {unique_tip}\n")).unwrap();
    fs::File::open(assessor.join("retire"))
        .unwrap()
        .set_times(
            fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2)),
        )
        .unwrap();
    let log = sandbox.project.join(".multiverse/routing.log");
    let mut records = fs::read_to_string(&log).unwrap();
    records.push_str(
        "2026-01-02T00:00:00+00:00\tevent=dispatch\ttask=20260101-seer-dddddd\trole=seer\n\
         2026-01-02T01:00:00+00:00\tevent=result\ttask=20260101-seer-dddddd\tstatus=done\n",
    );
    for task in ["patch", "unique", "assessed"] {
        records.push_str(&format!(
            "2026-01-01T00:00:00+00:00\tevent=result\ttask={task}\tstatus=done\n"
        ));
    }
    fs::write(log, records).unwrap();

    let before = sandbox.snapshot();
    let preview = sandbox.cli(&[
        "worktrees",
        sandbox.project.to_str().unwrap(),
        "--prune",
        "--dry-run",
    ]);
    assert_code(&preview, 0);
    let report = stdout(&preview);
    assert!(
        report.contains(&format!("would reclaim {merged_branch}")),
        "{report}"
    );
    for task in ["patch", "assessed"] {
        let line = format!("would archive multiverse/{task}");
        assert!(report.contains(&line), "{report}");
    }
    assert!(report.contains("kept multiverse/unique"), "{report}");
    assert!(report.contains("kept multiverse/unrecorded"), "{report}");
    assert_eq!(sandbox.snapshot(), before);

    let result = sandbox.cli(&[
        "worktrees",
        sandbox.project.to_str().unwrap(),
        "--prune",
        "--yes",
    ]);
    assert_code(&result, 0);
    assert!(!sandbox
        .project
        .join(format!(".git/refs/heads/{merged_branch}"))
        .exists());
    assert_eq!(
        worktree_git(&sandbox, &["rev-parse", "refs/multiverse/archive/patch"]),
        patch_tip
    );
    assert!(!sandbox
        .project
        .join(".git/refs/heads/multiverse/patch")
        .exists());
    assert_eq!(
        worktree_git(&sandbox, &["rev-parse", "refs/multiverse/archive/assessed"]),
        unique_tip
    );
    assert_eq!(
        worktree_git(&sandbox, &["rev-parse", "multiverse/unique"]),
        unique_tip
    );
    assert!(sandbox
        .project
        .join(".git/refs/heads/multiverse/unrecorded")
        .exists());
}

#[test]
fn worktrees_deep_requires_prune_before_any_side_effect() {
    let sandbox = Sandbox::new();
    let before = sandbox.snapshot();
    for extra in [vec![], vec!["--rescue"], vec!["--restore", "unknown"]] {
        let mut args = vec!["worktrees", sandbox.project.to_str().unwrap(), "--deep"];
        args.extend(extra);
        let output = sandbox.cli(&args);
        assert_code(&output, 1);
        assert_eq!(
            stderr(&output).trim(),
            "--deep is only meaningful together with --prune"
        );
        assert!(stdout(&output).is_empty());
        assert_eq!(sandbox.snapshot(), before);
    }
}

#[test]
fn worktrees_prune_confirmation_allows_ignored_files_but_never_tracked_changes() {
    for confirmation in [&["--yes"][..], &["--yes", "--force"]] {
        let sandbox = Sandbox::new();
        let task = sandbox.seed_task();
        fs::write(
            sandbox.project.join(".gitignore"),
            ".multiverse/\nignored/\n",
        )
        .unwrap();
        worktree_git(&sandbox, &["add", ".gitignore"]);
        worktree_git(&sandbox, &["commit", "-m", "ignore fixture state"]);
        let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.project).unwrap();
        let lane = worktrees.create(task, "HEAD").unwrap();
        fs::create_dir(lane.path.join("ignored")).unwrap();
        let ignored = lane.path.join("ignored/only-copy");
        fs::write(&ignored, "confirmed disposal\n").unwrap();
        for extra in [
            &[][..],
            &["--dry-run"],
            &["--force"],
            &["--dry-run", "--yes"],
            &["--dry-run", "--yes", "--force"],
        ] {
            let plan = prune_project(&sandbox, extra);
            assert!(
                plan.contains("    would delete 1 ignored path(s): ignored/\n    would remove\n"),
                "{extra:?}: {plan}"
            );
        }
        assert_eq!(
            fs::read_to_string(&ignored).unwrap(),
            "confirmed disposal\n"
        );
        assert!(worktrees.branch_exists(task).unwrap());

        fs::write(lane.path.join("README.md"), "uncommitted work\n").unwrap();
        let dirty = prune_project(&sandbox, confirmation);
        assert!(dirty.contains("lane has uncommitted changes"), "{dirty}");
        assert!(ignored.exists());
        worktree_git(
            &sandbox,
            &[
                "-C",
                lane.path.to_str().unwrap(),
                "checkout",
                "--",
                "README.md",
            ],
        );

        let removed = prune_project(&sandbox, confirmation);
        assert!(!lane.path.exists(), "{removed}");
        assert!(!worktrees.branch_exists(task).unwrap());
    }
}

/// Guard cleanup follows a successful removal, independent of cache confirmation.
#[test]
fn worktrees_prune_removes_only_the_removed_lanes_guard() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
    worktree_git(&sandbox, &["add", ".gitignore"]);
    worktree_git(&sandbox, &["commit", "-m", "ignore fixture state"]);
    let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.project).unwrap();
    let task = "20261220-builder-9793b3";
    let lane = worktrees.create(task, "HEAD").unwrap();
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!("2026-12-20T00:00:00+00:00\tevent=result\ttask={task}\tstatus=done\n"),
    )
    .unwrap();
    let state = sandbox.root.join("runtime");
    let guard = mv_engine::runner::lane_guard_task_dir(&state, &sandbox.project, task).unwrap();
    let sibling =
        mv_engine::runner::lane_guard_task_dir(&state, &sandbox.project, "sibling").unwrap();
    for path in [&guard, &sibling] {
        fs::create_dir_all(path.join("guard-bin")).unwrap();
        fs::write(path.join("guard-bin/wrapper"), "guard").unwrap();
    }
    let args = [
        "worktrees",
        sandbox.project.to_str().unwrap(),
        "--prune",
        "--yes",
    ];
    let preview = sandbox.cli(&[args[0], args[1], args[2], "--dry-run"]);
    assert_code(&preview, 0);
    assert!(guard.exists());
    fs::write(lane.path.join("README.md"), "dirty").unwrap();
    let kept = sandbox.cli(&args);
    assert_code(&kept, 0);
    assert!(guard.exists());
    worktree_git(
        &sandbox,
        &[
            "-C",
            lane.path.to_str().unwrap(),
            "checkout",
            "--",
            "README.md",
        ],
    );
    let removed = sandbox.cli(&args);
    assert_code(&removed, 0);
    assert!(!lane.path.exists(), "{}", stdout(&removed));
    assert!(
        stdout(&removed).contains("guard dir removed"),
        "{}",
        stdout(&removed)
    );
    assert!(!guard.exists());
    assert_eq!(
        fs::read_to_string(sibling.join("guard-bin/wrapper")).unwrap(),
        "guard"
    );
    assert!(guard.parent().unwrap().exists());
}

/// Card `20261229-b-fce3b7`: prune removes the trust entries recorded for the
/// lane it removes and for one whose dispatch died before its worktree was
/// admitted. The project root's, a live lane's and an unrecorded one stay. An
/// unreadable store is a warning, never a reason to keep the lane. Revert:
/// drop `lane_trust_lines` from `prune` and every entry stays.
#[test]
fn worktrees_prune_removes_only_the_recorded_trust_entries_of_gone_lanes() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
    worktree_git(&sandbox, &["add", ".gitignore"]);
    worktree_git(&sandbox, &["commit", "-m", "ignore fixture state"]);
    let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.project).unwrap();
    let (pruned, killed) = ("20261229-builder-aaaaaa", "20261229-builder-bbbbbb");
    let (live, unrecorded) = ("20261229-builder-cccccc", "20261229-builder-dddddd");
    let lane = worktrees.create(pruned, "HEAD").unwrap();
    let live_lane = worktrees.create(live, "HEAD").unwrap();
    fs::write(live_lane.path.join("README.md"), "uncommitted work\n").unwrap();
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!("2026-12-29T00:00:00+00:00\tevent=result\ttask={pruned}\tstatus=done\n"),
    )
    .unwrap();
    let project = sandbox.project.canonicalize().unwrap();
    let lanes = project.join(".multiverse/worktrees");
    let vendor = mv_core::test_support::private_tempdir();
    let vendor = vendor.path().canonicalize().unwrap();
    let store = vendor.join("config.toml");
    let entry = |path: &std::path::Path| {
        format!(
            "\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
            path.display()
        )
    };
    let kept = format!(
        "# mine\nmodel = \"x\"\n{}{}{}",
        entry(&project),
        entry(&lanes.join(live)),
        entry(&lanes.join(unrecorded))
    );
    let before = format!(
        "{kept}{}{}",
        entry(&lanes.join(pruned)),
        entry(&lanes.join(killed))
    );
    fs::write(&store, &before).unwrap();
    let broken = vendor.join("broken");
    fs::create_dir(&broken).unwrap();
    fs::write(broken.join("config.toml"), "not [ valid").unwrap();

    let state = sandbox.root.join("runtime");
    fs::create_dir_all(&state).unwrap();
    let state = state.canonicalize().unwrap();
    let record = |lane: &str, config_dir: &std::path::Path| {
        let guard = mv_engine::runner::lane_guard_task_dir(&state, &project, lane).unwrap();
        let dir = state
            .join("lane-trust")
            .join(guard.strip_prefix(state.join("lane-guard")).unwrap());
        fs::create_dir_all(&dir).unwrap();
        let store = config_dir.join("config.toml");
        let name = mv_core::crc32::crc32_hex(store.to_str().unwrap().as_bytes());
        let file = dir.join(format!("codex-{name}.json"));
        let record = serde_json::json!({
            "vendor": "codex",
            "config_dir": config_dir,
            "store": store,
            "lane": lanes.join(lane),
        });
        fs::write(&file, record.to_string()).unwrap();
        file
    };
    let gone = [record(pruned, &vendor), record(killed, &vendor)];
    let stay = [record(live, &vendor), record(pruned, &broken)];

    let args = [
        "worktrees",
        sandbox.project.to_str().unwrap(),
        "--prune",
        "--yes",
    ];
    let preview = sandbox.cli(&[args[0], args[1], args[2], "--dry-run"]);
    assert_code(&preview, 0);
    for lane in [pruned, killed] {
        let line = format!(
            "would remove trust entry of {lane} from {}",
            store.display()
        );
        assert!(stdout(&preview).contains(&line), "{}", stdout(&preview));
    }
    assert_eq!(fs::read_to_string(&store).unwrap(), before);
    assert!(!vendor.join(".config.toml.lock").exists());
    assert!(gone.iter().chain(&stay).all(|file| file.exists()));

    let removed = sandbox.cli(&args);
    assert_code(&removed, 0);
    let text = stdout(&removed);
    assert!(!lane.path.exists(), "{text}");
    assert!(live_lane.path.exists(), "{text}");
    for lane in [pruned, killed] {
        let line = format!("  removed trust entry of {lane} from {}", store.display());
        assert!(text.contains(&line), "{text}");
    }
    let warning = format!("warning: trust entry cleanup failed for {pruned}: ");
    assert!(text.contains(&warning), "{text}");
    assert_eq!(fs::read_to_string(&store).unwrap(), kept);
    assert!(gone.iter().all(|file| !file.exists()));
    assert!(stay.iter().all(|file| file.exists()));

    // The kept record is tried again, once its store can be read.
    fs::write(broken.join("config.toml"), entry(&lanes.join(pruned))).unwrap();
    assert_code(&sandbox.cli(&args), 0);
    let left = fs::read_to_string(broken.join("config.toml")).unwrap();
    assert!(!left.contains(pruned), "{left}");
    assert!(!stay[1].exists());
}

#[test]
fn worktrees_prune_warns_and_preserves_symlinked_guards() {
    // State is trusted; task, tasks/, project key, and lane-guard/ are protected.
    for level in ["task", "tasks", "key", "lane-guard", "state"] {
        let sandbox = Sandbox::new();
        fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
        worktree_git(&sandbox, &["add", ".gitignore"]);
        worktree_git(&sandbox, &["commit", "-m", "ignore fixture state"]);
        let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.project).unwrap();
        let task = "20261220-builder-9793b3";
        let lane = worktrees.create(task, "HEAD").unwrap();
        fs::write(
            sandbox.project.join(".multiverse/routing.log"),
            format!("2026-12-20T00:00:00+00:00\tevent=result\ttask={task}\tstatus=done\n"),
        )
        .unwrap();
        let state = sandbox.root.join("runtime");
        let guard = mv_engine::runner::lane_guard_task_dir(&state, &sandbox.project, task).unwrap();
        fs::create_dir_all(guard.join("guard-bin")).unwrap();
        fs::write(guard.join("guard-bin/wrapper"), "untouched").unwrap();
        let linked = match level {
            "task" => guard.clone(),
            "tasks" => guard.parent().unwrap().to_path_buf(),
            "key" => guard.parent().unwrap().parent().unwrap().to_path_buf(),
            "lane-guard" => state.join("lane-guard"),
            "state" => state.clone(),
            _ => unreachable!(),
        };
        let target = sandbox.root.join("guard-target");
        fs::rename(&linked, &target).unwrap();
        std::os::unix::fs::symlink(&target, &linked).unwrap();
        let removed = sandbox.cli(&[
            "worktrees",
            sandbox.project.to_str().unwrap(),
            "--prune",
            "--yes",
        ]);
        assert_code(&removed, 0);
        assert!(!lane.path.exists(), "{}", stdout(&removed));
        assert!(fs::symlink_metadata(&linked).unwrap().is_symlink());
        if level == "state" {
            assert!(
                stdout(&removed).contains("guard dir removed"),
                "{}",
                stdout(&removed)
            );
            assert!(!guard.exists());
            assert!(target.is_dir());
        } else {
            assert!(
                stdout(&removed).contains("warning: guard dir cleanup failed"),
                "{}",
                stdout(&removed)
            );
            assert_eq!(
                fs::read_to_string(guard.join("guard-bin/wrapper")).unwrap(),
                "untouched"
            );
        }
    }
}

/// Card `20261219-b-10d5f3`: a clean, merged lane can still be kept
/// because its live occupant has not written a terminal status.
#[test]
fn worktrees_prune_leads_with_the_live_occupant_refusal() {
    let sandbox = Sandbox::new();
    fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
    worktree_git(&sandbox, &["add", ".gitignore"]);
    worktree_git(&sandbox, &["commit", "-m", "ignore fixture state"]);
    let task = "20261219-builder-10d5f3";
    let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.project).unwrap();
    let lane = worktrees.create(task, "HEAD").unwrap();
    assert_eq!(
        worktrees.lane_summary(&lane, false, &[]),
        "[clean]  holds nothing"
    );
    let split = sandbox.herdr(&[
        "pane",
        "split",
        "--pane",
        "w52:p1",
        "--direction",
        "right",
        "--cwd",
        lane.path.to_str().unwrap(),
        "--no-focus",
    ]);
    let reply: serde_json::Value = serde_json::from_slice(&split.stdout).unwrap();
    let pane = reply["result"]["pane"]["pane_id"].as_str().unwrap();
    sandbox.herdr(&["pane", "run", pane, "claude --model test-model"]);
    fs::write(
        sandbox.project.join(".multiverse/routing.log"),
        format!(
            "2026-12-19T00:00:00+00:00\tevent=dispatch\ttask={task}\trole=builder\tbranch=multiverse/{task}\n\
             2026-12-19T00:00:01+00:00\tevent=started\ttask={task}\tpane={pane}\n"
        ),
    )
    .unwrap();
    for extra in [&["--dry-run"][..], &["--yes"]] {
        let mut args = vec!["worktrees", sandbox.project.to_str().unwrap(), "--prune"];
        args.extend_from_slice(extra);
        let output = sandbox.cli(&args);
        assert_code(&output, 0);
        let report = stdout(&output);
        assert!(
            report.contains(&format!(
                "  {task}  kept — {task} has no terminal status and still has a live agent pane"
            )),
            "{report}"
        );
        assert!(!report.contains("holds nothing"), "{report}");
        assert_eq!(report.matches("kept —").count(), 1, "{report}");
        assert!(lane.path.exists());
        assert!(worktrees.branch_exists(task).unwrap());
    }
}

/// Card `20261124-b-458d3f`: a clean, failed-to-start lane (0 commits, no
/// pane) whose `done` status outlived its `result.md` was kept by `--prune`
/// on a bare "No such file or directory (os error 2)", even with `--force`
/// after `--rescue`. `--prune --yes` now keeps it naming the missing file;
/// `--force` removes it, with `--yes` like any other prune.
#[test]
fn worktrees_prune_force_removes_a_rescued_lane_missing_its_result() {
    let sandbox = Sandbox::new();
    fs::write(
        sandbox.project.join(".gitignore"),
        ".multiverse/\nignored/\n",
    )
    .unwrap();
    worktree_git(&sandbox, &["add", ".gitignore"]);
    worktree_git(&sandbox, &["commit", "-m", "ignore fixture state"]);
    let task = "20261124-builder-458d3f";
    let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.project).unwrap();
    let lane = worktrees.create(task, "HEAD").unwrap();
    let task_dir = lane.path.join(".multiverse/tasks").join(task);
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("status"), "done\n").unwrap();
    let path = sandbox.project.to_str().unwrap();

    let rescue = sandbox.cli(&["worktrees", path, "--rescue", "--yes"]);
    assert_code(&rescue, 0);
    // The project's copy `--rescue` just made: that status now wins.
    let missing = format!("/.multiverse/tasks/{task}/result.md is missing");

    let kept = sandbox.cli(&["worktrees", path, "--prune", "--yes"]);
    assert_code(&kept, 0);
    let report = stdout(&kept);
    assert!(
        report.contains("kept — ") && report.contains(&missing) && !report.contains("os error"),
        "{report}"
    );
    assert!(lane.path.exists());

    let plan = prune_project(&sandbox, &["--force"]);
    assert!(plan.contains("    would remove\n"), "{plan}");
    assert!(lane.path.exists(), "--force without --yes is a plan");

    let forced = sandbox.cli(&["worktrees", path, "--prune", "--force", "--yes"]);
    assert_code(&forced, 0);
    assert!(!lane.path.exists(), "{}", stdout(&forced));
}

/// Card `20261119-b-73759c`: `worktrees --prune` without `--yes` used to
/// delete an orphaned shared-build hash dir anyway, since that sweep read
/// only `--dry-run`. Every combination short of a real `--yes` now leaves
/// it on disk and reports it as `--dry-run` would ("would free").
#[test]
fn worktrees_prune_frees_an_orphaned_build_dir_only_with_yes() {
    let sandbox = Sandbox::new();
    let cargo_home = sandbox.root.join("cargo-home");
    fs::create_dir_all(sandbox.project.join(".cargo")).unwrap();
    fs::write(
        sandbox.project.join(".cargo/config.toml"),
        "[build]\nbuild-dir = \"{cargo-cache-home}/shared-build/{workspace-path-hash}\"\n",
    )
    .unwrap();
    // A dead workspace's own dep-info, under the real two-level
    // `<bucket>/<leaf>` hash-dir shape, naming only a path now gone.
    let vanished = sandbox.root.join("vanished-workspace");
    let orphan = cargo_home.join("shared-build/2a/00000000000009");
    fs::create_dir_all(orphan.join("debug/deps")).unwrap();
    fs::write(
        orphan.join("debug/deps/fixture.d"),
        format!("{}/src/lib.rs\n", vanished.display()),
    )
    .unwrap();
    fs::write(orphan.join("debug/deps/artifact"), vec![0u8; 4096]).unwrap();
    let path = sandbox.project.to_str().unwrap();
    let prune = |extra: &[&str]| {
        sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("CARGO_HOME", &cargo_home)
            .args(["worktrees", path, "--prune"])
            .args(extra)
            .output()
            .expect("run built multiverse binary")
    };

    for extra in [
        &[][..],
        &["--dry-run"],
        &["--dry-run", "--yes"],
        &["--force"],
    ] {
        let output = prune(extra);
        assert_code(&output, 0);
        let out = stdout(&output);
        assert!(out.contains("would free build-dir ("), "{extra:?}: {out}");
        assert!(!out.contains("    freed "), "{extra:?}: {out}");
        assert!(orphan.exists(), "{extra:?} must not delete the build-dir");
    }

    let confirmed = prune(&["--yes"]);
    assert_code(&confirmed, 0);
    let out = stdout(&confirmed);
    assert!(out.contains("    freed build-dir ("), "{out}");
    assert!(!orphan.exists(), "--prune --yes must delete the build-dir");
}

/// A sandbox whose one merged, finished lane has its own shared-build hash
/// dir under `<root>/cargo-home`; returns that hash dir.
fn lane_with_build_dir(sandbox: &Sandbox) -> PathBuf {
    let task = sandbox.seed_task();
    fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
    fs::create_dir_all(sandbox.project.join(".cargo")).unwrap();
    fs::write(
        sandbox.project.join(".cargo/config.toml"),
        "[build]\nbuild-dir = \"{cargo-cache-home}/shared-build/{workspace-path-hash}\"\n",
    )
    .unwrap();
    worktree_git(sandbox, &["add", ".gitignore", ".cargo/config.toml"]);
    worktree_git(sandbox, &["commit", "-m", "shared build-dir fixture"]);
    let lane = mv_state::worktrees::Worktrees::new(&sandbox.project)
        .unwrap()
        .create(task, "HEAD")
        .unwrap();
    let build_dir = sandbox
        .root
        .join("cargo-home/shared-build/3b/00000000000013");
    fs::create_dir_all(build_dir.join("debug/deps")).unwrap();
    // rustc's dep-info escapes each space in a path as `\ `; the sandbox
    // project path has spaces (card `20261119-b-087c6c`).
    fs::write(
        build_dir.join("debug/deps/fixture.d"),
        format!(
            "{}/src/lib.rs\n",
            lane.path.display().to_string().replace(' ', "\\ ")
        ),
    )
    .unwrap();
    fs::write(build_dir.join("debug/deps/artifact"), vec![0u8; 4096]).unwrap();
    build_dir
}

/// Card `20261119-b-c3f9f5`: the orphaned shared-build sweep used to report a
/// lane's hash dir a second time in the same run. Each hash dir is now
/// reported once, in the plan and in the run that frees it.
#[test]
fn worktrees_prune_reports_a_removed_lanes_build_dir_once_per_run() {
    let prune = |sandbox: &Sandbox, extra: &[&str]| {
        let output = sandbox
            .command(env!("CARGO_BIN_EXE_multiverse"))
            .env("CARGO_HOME", sandbox.root.join("cargo-home"))
            .args(["worktrees", sandbox.project.to_str().unwrap(), "--prune"])
            .args(extra)
            .output()
            .expect("run built multiverse binary");
        assert_code(&output, 0);
        stdout(&output)
    };

    let sandbox = Sandbox::new();
    let build_dir = lane_with_build_dir(&sandbox);
    let out = prune(&sandbox, &[]);
    assert!(out.contains("    would remove\n"), "{out}");
    assert_eq!(out.matches("build-dir (").count(), 1, "{out}");
    assert!(out.contains("    would free build-dir ("), "{out}");
    assert!(!out.contains("cargo shared-build"), "{out}");
    assert!(build_dir.exists(), "a plan must not delete it");

    let out = prune(&sandbox, &["--yes"]);
    assert!(out.contains("    removed"), "{out}");
    assert_eq!(out.matches("build-dir (").count(), 1, "{out}");
    assert!(out.contains("    freed build-dir ("), "{out}");
    assert!(!out.contains("cargo shared-build"), "{out}");
    assert!(!build_dir.exists(), "--prune --yes must delete it");
}

/// `worktrees --prune` for `sandbox`'s project with `CARGO_HOME` pinned
/// inside it; returns stdout after asserting exit 0.
fn prune_with_cargo_home(sandbox: &Sandbox, extra: &[&str]) -> String {
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("CARGO_HOME", sandbox.root.join("cargo-home"))
        .args(["worktrees", sandbox.project.to_str().unwrap(), "--prune"])
        .args(extra)
        .output()
        .expect("run built multiverse binary");
    assert_code(&output, 0);
    stdout(&output)
}

/// Card `20261119-b-a9f95f`, item 5: a lane whose build-dir no hash dir
/// names prints `build-dir unresolved —`, never `kept build-dir —`, and
/// neither line names the shared root (card `20261119-b-087c6c`).
#[test]
fn worktrees_prune_says_a_lanes_build_dir_is_unresolved_without_naming_the_shared_root() {
    let sandbox = Sandbox::new();
    let build_dir = lane_with_build_dir(&sandbox);
    fs::remove_dir_all(&build_dir).unwrap();
    let shared_root = sandbox.root.join("cargo-home/shared-build");

    let out = prune_with_cargo_home(&sandbox, &["--yes"]);

    assert!(out.contains("    removed"), "{out}");
    assert!(
        out.contains(
            "    build-dir unresolved — no shared-build hash dir names this lane in its dep-info"
        ),
        "{out}"
    );
    assert!(!out.contains("kept build-dir"), "{out}");
    assert!(!out.contains(&shared_root.display().to_string()), "{out}");
}

/// Card `20261119-b-a9f95f`, item 5: a lane whose build-dir resolves to a
/// hash dir it may not delete — here the main checkout's own, since its
/// dep-info names both — prints `kept build-dir —`, never `build-dir
/// unresolved —`, without naming the shared root, and keeps the dir.
#[test]
fn worktrees_prune_says_it_kept_a_lanes_resolved_build_dir_without_naming_the_shared_root() {
    let sandbox = Sandbox::new();
    let build_dir = lane_with_build_dir(&sandbox);
    let project = fs::canonicalize(&sandbox.project).unwrap();
    fs::write(
        build_dir.join("debug/deps/main.d"),
        format!(
            "{}/src/lib.rs\n",
            project.display().to_string().replace(' ', "\\ ")
        ),
    )
    .unwrap();
    let shared_root = sandbox.root.join("cargo-home/shared-build");

    let out = prune_with_cargo_home(&sandbox, &["--yes"]);

    assert!(out.contains("    removed"), "{out}");
    assert!(
        out.contains(
            "    kept build-dir — its hash dir is the shared root itself or the main \
             checkout's own build-dir"
        ),
        "{out}"
    );
    assert!(!out.contains("build-dir unresolved"), "{out}");
    assert!(!out.contains(&shared_root.display().to_string()), "{out}");
    assert!(build_dir.exists(), "a kept build-dir stays on disk");
}

/// Restores `0o755` on a dir on drop, so a test that made it read-only
/// still lets `Sandbox` remove everything when it fails.
struct ReadOnlyDir(PathBuf);
impl ReadOnlyDir {
    fn new(dir: PathBuf) -> Self {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        Self(dir)
    }
}
impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

/// Card `20261119-b-a9f95f`, item 4: an orphaned shared-build hash dir
/// that `--prune --yes` fails to delete is printed as kept with the
/// reason, never as freed bytes that are still on disk.
#[test]
fn worktrees_prune_reports_an_orphaned_build_dir_it_failed_to_delete_as_kept() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.project.join(".cargo")).unwrap();
    fs::write(
        sandbox.project.join(".cargo/config.toml"),
        "[build]\nbuild-dir = \"{cargo-cache-home}/shared-build/{workspace-path-hash}\"\n",
    )
    .unwrap();
    let vanished = sandbox.root.join("vanished-workspace");
    let orphan = sandbox
        .root
        .join("cargo-home/shared-build/2a/00000000000009");
    fs::create_dir_all(orphan.join("debug/deps")).unwrap();
    fs::write(
        orphan.join("debug/deps/fixture.d"),
        format!(
            "{}/src/lib.rs\n",
            vanished.display().to_string().replace(' ', "\\ ")
        ),
    )
    .unwrap();
    let deps = orphan.join("debug/deps");
    let _read_only = ReadOnlyDir::new(deps.clone());
    let probe = deps.join(".mode-probe");
    if fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok()
    {
        let _ = fs::remove_file(&probe);
        eprintln!(
            "skipping worktrees_prune_reports_an_orphaned_build_dir_it_failed_to_delete_as_kept: \
             this process can still create a file in a 0o555 directory \
             (permission bits not enforced, e.g. uid 0)"
        );
        return;
    }

    let out = prune_with_cargo_home(&sandbox, &["--yes"]);

    assert!(
        out.contains("    kept build-dir — removing its hash dir failed: "),
        "{out}"
    );
    assert!(!out.contains("freed build-dir"), "{out}");
    assert!(orphan.join("debug/deps/fixture.d").exists());
}

/// Card `20261119-b-73759c`'s `--deep` half: a redundant
/// `.multiverse/worktree-state/` quarantine copy is only previewed
/// ("would remove") by `--prune --deep` without `--yes`.
#[test]
fn worktrees_prune_deep_removes_a_quarantine_copy_only_with_yes() {
    let sandbox = Sandbox::new();
    let state = sandbox.project.join(".multiverse");
    let copy = state.join("worktree-state/20260101-builder-aaaaaa");
    for root in [&state, &copy] {
        fs::create_dir_all(root.join("tasks/20260101-builder-aaaaaa")).unwrap();
        fs::write(root.join("tasks/20260101-builder-aaaaaa/status"), "done\n").unwrap();
    }
    let path = sandbox.project.to_str().unwrap();

    let unconfirmed = sandbox.cli(&["worktrees", path, "--prune", "--deep"]);
    assert_code(&unconfirmed, 0);
    let out = stdout(&unconfirmed);
    assert!(
        out.contains("deep would remove .multiverse/worktree-state/20260101-builder-aaaaaa"),
        "{out}"
    );
    assert!(out.contains("quarantine cleanup: would free"), "{out}");
    assert!(copy.exists(), "--deep without --yes must keep the copy");

    let confirmed = sandbox.cli(&["worktrees", path, "--prune", "--deep", "--yes"]);
    assert_code(&confirmed, 0);
    let out = stdout(&confirmed);
    assert!(out.contains("quarantine cleanup: freed"), "{out}");
    assert!(!copy.exists(), "--deep --yes must remove the copy");
}

/// Finding B24: `--prune --deep` drops an expired failed-to-start capture
/// only with `--yes`, and only once the breaker state could be read.
#[test]
fn worktrees_prune_deep_removes_expired_start_evidence_only_with_yes_and_breaker_state() {
    let sandbox = Sandbox::new();
    let state = sandbox.project.join(".multiverse");
    let file = state.join("evidence/20260101-builder-aaaaaa-failed-to-start.txt");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "reason: start-error\n").unwrap();
    fs::File::open(&file)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 86400))
        .unwrap();
    fs::write(
        state.join("routing.log"),
        "2026-01-01T00:00:00Z\tevent=result\ttask=20260101-builder-aaaaaa\tstatus=failed\n",
    )
    .unwrap();
    let path = sandbox.project.to_str().unwrap();

    let unconfirmed = sandbox.cli(&["worktrees", path, "--prune", "--deep"]);
    assert_code(&unconfirmed, 0);
    let out = stdout(&unconfirmed);
    assert!(
        out.contains("evidence cleanup: would free 20 bytes in 1 path(s)"),
        "{out}"
    );
    assert!(file.exists(), "--deep without --yes must keep the file");

    let runtime = sandbox.root.join("runtime");
    fs::create_dir_all(&runtime).unwrap();
    let breakers = runtime.join("breaker-state.json");
    fs::write(&breakers, "{damaged").unwrap();
    let unreadable = sandbox.cli(&["worktrees", path, "--prune", "--deep", "--yes"]);
    assert_code(&unreadable, 0);
    let out = stdout(&unreadable);
    assert!(
        out.contains("deep kept failed-to-start evidence — "),
        "{out}"
    );
    assert!(file.exists(), "unknown breaker entries must keep the file");

    fs::remove_file(&breakers).unwrap();
    let confirmed = sandbox.cli(&["worktrees", path, "--prune", "--deep", "--yes"]);
    assert_code(&confirmed, 0);
    let out = stdout(&confirmed);
    assert!(
        out.contains("evidence cleanup: freed 20 bytes in 1 path(s)"),
        "{out}"
    );
    assert!(!file.exists(), "--deep --yes must remove the file");
}

/// One clean, merged and finished lane per task, each eligible for prune.
fn finished_lanes(sandbox: &Sandbox, tasks: &[&str]) -> Vec<PathBuf> {
    fs::write(sandbox.project.join(".gitignore"), ".multiverse/\n").unwrap();
    worktree_git(sandbox, &["add", ".gitignore"]);
    worktree_git(sandbox, &["commit", "-m", "ignore fixture state"]);
    let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.project).unwrap();
    let lanes = tasks
        .iter()
        .map(|task| worktrees.create(task, "HEAD").unwrap().path)
        .collect();
    let results: String = tasks
        .iter()
        .map(|task| format!("2026-12-30T00:00:00+00:00\tevent=result\ttask={task}\tstatus=done\n"))
        .collect();
    fs::write(sandbox.project.join(".multiverse/routing.log"), results).unwrap();
    lanes
}

/// `worktrees <project> --prune` with `extra`; stdout after asserting exit 0.
fn prune_project(sandbox: &Sandbox, extra: &[&str]) -> String {
    let mut args = vec!["worktrees", sandbox.project.to_str().unwrap(), "--prune"];
    args.extend_from_slice(extra);
    let output = sandbox.cli(&args);
    assert_code(&output, 0);
    stdout(&output)
}

const LANE_A: &str = "20261230-builder-aaaaaa";
const LANE_B: &str = "20261230-builder-bbbbbb";
const LANE_C: &str = "20261230-builder-cccccc";

/// What the report says about `task`: a kept lane's whole line, else which of
/// the two ways it goes, in the words of a plan or of a run.
fn verdict(out: &str, task: &str) -> String {
    let start = format!("  {task}  ");
    let mut lines = out.lines().skip_while(|line| !line.starts_with(&start));
    let first = lines.next().unwrap_or_else(|| panic!("{task}: {out}"));
    if first.contains("  kept — ") {
        return first.to_owned();
    }
    lines
        .take_while(|line| line.starts_with("    "))
        .find_map(|line| match line.trim_start() {
            "would remove" | "removed (held nothing)" => Some("remove"),
            "would archive" => Some("archive"),
            line if line.starts_with("archived at ") => Some("archive"),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{task}: {out}"))
        .to_owned()
}

/// Card `20261230-b-048b2d`: a coordinator ran `--prune` to see what it would
/// do, and it removed every finished lane. Fails when anything goes, or is
/// written, before `--yes`; when a plan says that something happened; or when
/// the run treats a lane differently from the plan. `LANE_A` is removable,
/// `LANE_B` has landed under another sha, `LANE_C` is dirty. Git's index files
/// are not compared: reading a status may refresh them.
#[test]
fn worktrees_prune_is_a_plan_until_yes() {
    let sandbox = Sandbox::new();
    let lanes = finished_lanes(&sandbox, &[LANE_A, LANE_B, LANE_C]);
    let project = sandbox.project.canonicalize().unwrap();
    fs::create_dir_all(project.join(".git/info")).unwrap();
    fs::write(project.join(".git/info/exclude"), "local.env\nprivate/\n").unwrap();

    let report = Path::new(".multiverse/tasks")
        .join(LANE_A)
        .join("result.md");
    fs::create_dir_all(lanes[0].join(&report).parent().unwrap()).unwrap();
    fs::write(lanes[0].join(&report), "finding\n").unwrap();
    fs::create_dir(lanes[0].join("private")).unwrap();
    for file in ["local.env", "private/one", "private/two"] {
        fs::write(lanes[0].join(file), "only here\n").unwrap();
    }

    let landed = lanes[1].to_str().unwrap();
    fs::write(lanes[1].join("landed"), "landed\n").unwrap();
    worktree_git(&sandbox, &["-C", landed, "add", "landed"]);
    worktree_git(&sandbox, &["-C", landed, "commit", "-m", "landed"]);
    let landed_tip = worktree_git(&sandbox, &["-C", landed, "rev-parse", "HEAD"]);
    fs::write(sandbox.project.join("other"), "unrelated\n").unwrap();
    worktree_git(&sandbox, &["add", "other"]);
    worktree_git(&sandbox, &["commit", "-m", "unrelated"]);
    worktree_git(&sandbox, &["cherry-pick", &landed_tip]);

    fs::write(lanes[2].join("README.md"), "uncommitted\n").unwrap();

    worktree_git(&sandbox, &["branch", "multiverse/orphan"]);
    let log = sandbox.project.join(".multiverse/routing.log");
    let mut records = fs::read_to_string(&log).unwrap();
    records.push_str("2026-12-30T00:00:00+00:00\tevent=result\ttask=orphan\tstatus=done\n");
    fs::write(&log, records).unwrap();

    let state = sandbox.root.join("runtime");
    fs::create_dir_all(&state).unwrap();
    let state = state.canonicalize().unwrap();
    let guard = mv_engine::runner::lane_guard_task_dir(&state, &project, LANE_A).unwrap();
    fs::create_dir_all(guard.join("guard-bin")).unwrap();
    fs::write(guard.join("guard-bin/wrapper"), "guard").unwrap();
    let vendor = mv_core::test_support::private_tempdir();
    let vendor = vendor.path().canonicalize().unwrap();
    let store = vendor.join("config.toml");
    let trusted = project.join(".multiverse/worktrees").join(LANE_A);
    let entry = format!(
        "[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
        trusted.display()
    );
    fs::write(&store, &entry).unwrap();
    let trust = state
        .join("lane-trust")
        .join(guard.strip_prefix(state.join("lane-guard")).unwrap());
    fs::create_dir_all(&trust).unwrap();
    let name = mv_core::crc32::crc32_hex(store.to_str().unwrap().as_bytes());
    let record = serde_json::json!({
        "vendor": "codex",
        "config_dir": vendor,
        "store": store,
        "lane": trusted,
    });
    fs::write(trust.join(format!("codex-{name}.json")), record.to_string()).unwrap();

    let snapshot = || {
        let mut files = sandbox.snapshot();
        files.retain(|path, _| {
            (path.starts_with(sandbox.project.file_name().unwrap())
                && path.file_name().is_none_or(|name| name != "index"))
                || path.starts_with("runtime/lane-guard")
                || path.starts_with("runtime/lane-trust")
        });
        files
    };
    let before = snapshot();
    let command = format!(
        "nothing was removed; to do it: multiverse worktrees '{}' --prune",
        sandbox.project.display()
    );
    let plan = prune_project(&sandbox, &[]);
    for (extra, options) in [
        (&[][..], ""),
        (&["--dry-run"][..], ""),
        (&["--dry-run", "--yes"][..], ""),
        (&["--force"][..], " --force"),
        (&["--deep"][..], " --deep"),
        (
            &["--dry-run", "--yes", "--force", "--deep"][..],
            " --deep --force",
        ),
    ] {
        let out = prune_project(&sandbox, extra);
        assert!(snapshot() == before, "{extra:?} changed something: {out}");
        assert_eq!(fs::read_to_string(&store).unwrap(), entry, "{extra:?}");
        let (body, last) = out.trim_end().rsplit_once('\n').unwrap();
        assert_eq!(last, format!("{command}{options} --yes"), "{extra:?}");
        for word in ["removed", "rescued", "reclaimed", "archived", "freed"] {
            assert!(!body.contains(word), "{extra:?} says {word}: {out}");
        }
        for task in [LANE_A, LANE_B, LANE_C] {
            assert_eq!(verdict(&out, task), verdict(&plan, task), "{extra:?}");
        }
        if options.is_empty() {
            assert_eq!(out, plan, "{extra:?}");
        }
    }
    for line in [
        "    would delete 2 ignored path(s): local.env, private/",
        "  would reclaim multiverse/orphan",
        "would remove 1 of 3",
    ] {
        assert!(plan.lines().any(|found| found == line), "{line}: {plan}");
    }
    assert_eq!(verdict(&plan, LANE_A), "remove");
    assert_eq!(verdict(&plan, LANE_B), "archive");

    let out = prune_project(&sandbox, &["--yes"]);
    for task in [LANE_A, LANE_B, LANE_C] {
        assert_eq!(verdict(&out, task), verdict(&plan, task), "{out}");
    }
    assert!(!out.contains("nothing was removed"), "{out}");
    assert!(!lanes[0].exists() && !lanes[1].exists(), "{out}");
    assert!(lanes[2].exists(), "{out}");
    let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.project).unwrap();
    for (task, stays) in [
        (LANE_A, false),
        (LANE_B, false),
        (LANE_C, true),
        ("orphan", false),
    ] {
        assert_eq!(worktrees.branch_exists(task).unwrap(), stays, "{task}");
    }
    assert_eq!(
        worktree_git(
            &sandbox,
            &["rev-parse", &format!("refs/multiverse/archive/{LANE_B}")]
        ),
        landed_tip
    );
    assert_eq!(
        fs::read_to_string(sandbox.project.join(&report)).unwrap(),
        "finding\n"
    );
    assert!(!guard.exists(), "{out}");
    assert!(!fs::read_to_string(&store).unwrap().contains(LANE_A));
}

/// Fails when `--lane` does not reach the lane pass (the neighbour goes too)
/// or when the orphaned branch sweep still runs. The full prune at the end
/// takes both, so neither stayed for a reason of its own.
#[test]
fn worktrees_prune_lane_removes_only_the_named_lane() {
    let sandbox = Sandbox::new();
    let lanes = finished_lanes(&sandbox, &[LANE_A, LANE_B]);
    worktree_git(&sandbox, &["branch", "multiverse/orphan"]);
    let log = sandbox.project.join(".multiverse/routing.log");
    let mut records = fs::read_to_string(&log).unwrap();
    records.push_str("2026-12-30T00:00:00+00:00\tevent=result\ttask=orphan\tstatus=done\n");
    fs::write(&log, records).unwrap();
    let worktrees = mv_state::worktrees::Worktrees::new(&sandbox.project).unwrap();

    let out = prune_project(&sandbox, &["--yes", "--lane", LANE_A]);
    assert!(!lanes[0].exists(), "{out}");
    assert!(!worktrees.branch_exists(LANE_A).unwrap(), "{out}");
    assert!(out.contains("removed 1 of 1"), "{out}");
    assert!(lanes[1].exists(), "{out}");
    assert!(worktrees.branch_exists(LANE_B).unwrap(), "{out}");
    assert!(worktrees.branch_exists("orphan").unwrap(), "{out}");
    assert!(!out.contains(LANE_B) && !out.contains("orphan"), "{out}");

    let out = prune_project(&sandbox, &["--yes"]);
    assert!(!lanes[1].exists(), "{out}");
    assert!(!worktrees.branch_exists("orphan").unwrap(), "{out}");
}

/// Fails when only the first or the last `--lane` counts.
#[test]
fn worktrees_prune_lane_takes_two_names() {
    let sandbox = Sandbox::new();
    let lanes = finished_lanes(&sandbox, &[LANE_A, LANE_B, LANE_C]);
    let out = prune_project(&sandbox, &["--yes", "--lane", LANE_C, "--lane", LANE_A]);
    assert!(out.contains("removed 2 of 2"), "{out}");
    assert!(!lanes[0].exists() && !lanes[2].exists(), "{out}");
    assert!(lanes[1].exists(), "{out}");
}

/// Fails when a wrong name is skipped, or is found only after the good name
/// beside it was pruned. `LANE_B` is a recorded task with no worktree.
#[test]
fn worktrees_prune_lane_removes_nothing_when_one_name_is_wrong() {
    let sandbox = Sandbox::new();
    finished_lanes(&sandbox, &[LANE_A]);
    let log = sandbox.project.join(".multiverse/routing.log");
    let mut records = fs::read_to_string(&log).unwrap();
    records.push_str(&format!(
        "2026-12-30T00:00:00+00:00\tevent=result\ttask={LANE_B}\tstatus=done\n"
    ));
    fs::write(&log, records).unwrap();
    let before = sandbox.snapshot();
    let path = sandbox.project.to_str().unwrap();
    for wrong in [LANE_B, "unknown-lane", "../escape", ""] {
        let output = sandbox.cli(&[
            "worktrees",
            path,
            "--prune",
            "--yes",
            "--force",
            "--lane",
            LANE_A,
            "--lane",
            wrong,
        ]);
        assert_code(&output, 1);
        assert_eq!(
            stderr(&output).trim(),
            format!("no worktree here for {wrong:?}; nothing was removed")
        );
        assert!(stdout(&output).is_empty(), "{}", stdout(&output));
        assert_eq!(sandbox.snapshot(), before, "{wrong:?}");
    }
}

/// Fails when a name counts as an authorization, or when the reason differs
/// from the one a prune of every lane gives. A kept lane is still exit 0.
#[test]
fn worktrees_prune_lane_keeps_an_unmerged_or_dirty_lane_for_the_same_reason() {
    let sandbox = Sandbox::new();
    let lanes = finished_lanes(&sandbox, &[LANE_A, LANE_B]);
    for lane in &lanes {
        fs::write(lane.join("README.md"), "only here\n").unwrap();
    }
    let unmerged = lanes[0].to_str().unwrap();
    worktree_git(&sandbox, &["-C", unmerged, "commit", "-am", "unmerged"]);
    let full = prune_project(&sandbox, &["--dry-run"]);
    for (task, lane, reason) in [
        (LANE_A, &lanes[0], "branch is not merged into HEAD"),
        (LANE_B, &lanes[1], "lane has uncommitted changes"),
    ] {
        let kept = full
            .lines()
            .find(|line| line.starts_with(&format!("  {task}  kept — {reason}")))
            .unwrap_or_else(|| panic!("{full}"));
        for (extra, total) in [
            (&[][..], "would remove 0 of 1"),
            (&["--force"][..], "would remove 0 of 1"),
            (&["--dry-run"][..], "would remove 0 of 1"),
            (&["--yes"][..], "removed 0 of 1"),
            (&["--yes", "--force"][..], "removed 0 of 1"),
        ] {
            let mut args = vec!["--lane", task];
            args.extend_from_slice(extra);
            let out = prune_project(&sandbox, &args);
            assert!(out.lines().any(|line| line == kept), "{extra:?}: {out}");
            assert!(out.lines().any(|line| line == total), "{extra:?}: {out}");
            assert!(lane.exists(), "{extra:?}: {out}");
        }
    }
}

/// Fails when `--lane` parses without `--prune`, or beside another mode, which
/// would then run over the whole project.
#[test]
fn worktrees_lane_without_prune_is_a_usage_error() {
    let sandbox = Sandbox::new();
    finished_lanes(&sandbox, &[LANE_A]);
    let before = sandbox.snapshot();
    let path = sandbox.project.to_str().unwrap();
    for mode in [
        &[][..],
        &["--rescue"],
        &["--restore", LANE_B],
        &["--merge", LANE_B],
    ] {
        let mut args = vec!["worktrees", path, "--lane", LANE_A];
        args.extend_from_slice(mode);
        let output = sandbox.cli(&args);
        assert_code(&output, 2);
        assert!(
            stderr(&output).contains(if mode.is_empty() { "--prune" } else { "--lane" }),
            "{}",
            stderr(&output)
        );
        assert_eq!(sandbox.snapshot(), before, "{mode:?}");
    }
}

/// Fails when `--dry-run` stops applying to a named lane, or when the preview
/// covers another one. The project is compared without Git's index files,
/// which reading a status may refresh.
#[test]
fn worktrees_prune_lane_dry_run_changes_nothing() {
    let sandbox = Sandbox::new();
    finished_lanes(&sandbox, &[LANE_A, LANE_B]);
    let state = || {
        let mut files = sandbox.snapshot();
        files.retain(|path, _| {
            path.starts_with(sandbox.project.file_name().unwrap())
                && path.file_name().is_none_or(|name| name != "index")
        });
        files
    };
    let before = state();
    let out = prune_project(
        &sandbox,
        &["--dry-run", "--yes", "--deep", "--lane", LANE_A],
    );
    assert!(out.contains("would remove"), "{out}");
    assert!(
        out.contains("(1 lane(s), orphaned branches not checked) — nothing was changed"),
        "{out}"
    );
    assert!(!out.contains(LANE_B), "{out}");
    assert!(state() == before, "{out}");
}

/// Fails when `--deep --lane` reads the copies of a lane it was not given
/// (one of them only starts with the named id), or runs the scratch or
/// evidence sweep. The full `--deep` at the end takes all of them, so none
/// stayed for a reason of its own.
#[test]
fn worktrees_prune_deep_lane_leaves_another_lanes_copy_alone() {
    let sandbox = Sandbox::new();
    finished_lanes(&sandbox, &[LANE_A, LANE_B]);
    let state = sandbox.project.join(".multiverse");
    let copy = |task: &str| {
        let copy = state.join(format!("worktree-state/{task}-1767052800000000000-0"));
        for root in [&state, &copy] {
            fs::create_dir_all(root.join("notes")).unwrap();
            fs::write(root.join("notes/saved.md"), "saved\n").unwrap();
        }
        copy
    };
    let named = copy(LANE_A);
    let longer = copy(&format!("{LANE_A}-2"));
    let other = copy(LANE_B);
    let old = |path: PathBuf, days: u64| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "old\n").unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86400),
            )
            .unwrap();
        path
    };
    let scratch = old(state.join("scratch/tmp/old.txt"), 3);
    let evidence = old(
        state.join(format!("evidence/{LANE_B}-failed-to-start.txt")),
        31,
    );
    let others = [&longer, &other, &scratch, &evidence];

    let out = prune_project(&sandbox, &["--deep", "--yes", "--lane", LANE_A]);
    assert!(!named.exists(), "{out}");
    assert!(others.iter().all(|path| path.exists()), "{out}");
    assert!(!out.contains(LANE_B), "{out}");
    assert!(!out.contains(&format!("{LANE_A}-2-")), "{out}");

    let out = prune_project(&sandbox, &["--deep", "--yes"]);
    assert!(others.iter().all(|path| !path.exists()), "{out}");
}

/// Fails when the shared-build sweep still runs with `--lane`, or when the
/// named lane no longer frees its own build-dir.
#[test]
fn worktrees_prune_lane_frees_its_own_build_dir_and_no_orphaned_one() {
    let sandbox = Sandbox::new();
    let own = lane_with_build_dir(&sandbox);
    let orphan = sandbox
        .root
        .join("cargo-home/shared-build/2a/00000000000009");
    fs::create_dir_all(orphan.join("debug/deps")).unwrap();
    fs::write(
        orphan.join("debug/deps/fixture.d"),
        format!(
            "{}/src/lib.rs\n",
            sandbox
                .root
                .join("vanished-workspace")
                .display()
                .to_string()
                .replace(' ', "\\ ")
        ),
    )
    .unwrap();

    let out = prune_with_cargo_home(&sandbox, &["--yes", "--lane", "20250101-fixer-abcdef"]);
    assert!(!own.exists(), "{out}");
    assert!(orphan.exists(), "{out}");
    assert!(!out.contains("cargo shared-build"), "{out}");

    let out = prune_with_cargo_home(&sandbox, &["--yes"]);
    assert!(!orphan.exists(), "{out}");
}

/// `LANE_A` is removed, `LANE_B`'s dispatch died before it had a worktree, and
/// `LANE_C` is dirty. Fails when `--lane` takes the trust entry of a lane it
/// was not given or of a named lane it kept, or leaves the removed lane's. The
/// next full prune takes `LANE_B`'s.
#[test]
fn worktrees_prune_lane_removes_the_trust_entries_of_the_lanes_it_removed() {
    let sandbox = Sandbox::new();
    let lanes = finished_lanes(&sandbox, &[LANE_A, LANE_C]);
    fs::write(lanes[1].join("README.md"), "uncommitted\n").unwrap();
    let project = sandbox.project.canonicalize().unwrap();
    let vendor = mv_core::test_support::private_tempdir();
    let vendor = vendor.path().canonicalize().unwrap();
    let store = vendor.join("config.toml");
    let state = sandbox.root.join("runtime").canonicalize().unwrap();
    let mut entries = String::new();
    for task in [LANE_A, LANE_B, LANE_C] {
        let lane = project.join(".multiverse/worktrees").join(task);
        entries.push_str(&format!(
            "\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
            lane.display()
        ));
        let guard = mv_engine::runner::lane_guard_task_dir(&state, &project, task).unwrap();
        let dir = state
            .join("lane-trust")
            .join(guard.strip_prefix(state.join("lane-guard")).unwrap());
        fs::create_dir_all(&dir).unwrap();
        let name = mv_core::crc32::crc32_hex(store.to_str().unwrap().as_bytes());
        let record = serde_json::json!({
            "vendor": "codex",
            "config_dir": vendor,
            "store": store,
            "lane": lane,
        });
        fs::write(dir.join(format!("codex-{name}.json")), record.to_string()).unwrap();
    }
    fs::write(&store, &entries).unwrap();

    let named = ["--lane", LANE_A, "--lane", LANE_C];
    let line =
        |verb: &str, task: &str| format!("  {verb} trust entry of {task} from {}", store.display());
    let trusted = || {
        let text = fs::read_to_string(&store).unwrap();
        [LANE_A, LANE_B, LANE_C].map(|task| text.contains(task))
    };

    let out = prune_project(&sandbox, &[&named[..], &["--dry-run"]].concat());
    assert!(out.contains(&line("would remove", LANE_A)), "{out}");
    assert_eq!(out.matches("trust entry of").count(), 1, "{out}");
    assert_eq!(fs::read_to_string(&store).unwrap(), entries);

    let out = prune_project(&sandbox, &[&named[..], &["--yes"]].concat());
    assert!(out.contains(&line("removed", LANE_A)), "{out}");
    assert_eq!(out.matches("trust entry of").count(), 1, "{out}");
    assert_eq!(trusted(), [false, true, true], "{out}");

    let out = prune_project(&sandbox, &["--yes"]);
    assert!(out.contains(&line("removed", LANE_B)), "{out}");
    assert_eq!(trusted(), [false, false, true], "{out}");
}

/// A merged lane's report exists only in the lane. Fails when the preview
/// still says the lane holds work, or says the report is saved and prune does
/// not save it.
#[test]
fn worktrees_prune_says_that_artifacts_are_saved_first() {
    let sandbox = Sandbox::new();
    let lanes = finished_lanes(&sandbox, &[LANE_A]);
    let report = Path::new(".multiverse/tasks")
        .join(LANE_A)
        .join("result.md");
    fs::create_dir_all(lanes[0].join(&report).parent().unwrap()).unwrap();
    fs::write(lanes[0].join(&report), "finding\n").unwrap();
    let summary = format!(
        "  {LANE_A}  [clean, 1 artifact(s) are saved to .multiverse first]  holds nothing else\n"
    );

    let out = prune_project(&sandbox, &["--dry-run"]);
    assert!(
        out.contains(&format!("{summary}    would remove\n")),
        "{out}"
    );
    assert!(!sandbox.project.join(&report).exists());

    let out = prune_project(&sandbox, &["--yes"]);
    assert!(out.contains(&summary), "{out}");
    assert!(out.contains("    rescued result.md -> "), "{out}");
    assert!(!lanes[0].exists(), "{out}");
    assert_eq!(
        fs::read_to_string(sandbox.project.join(&report)).unwrap(),
        "finding\n"
    );
}

/// Fails when the command drops the reason a nested repository keeps its lane
/// for, when a flag overrides it, or when `--deep` deletes the repository or
/// the quarantine copy that has one.
#[test]
fn worktrees_prune_names_the_nested_repository_that_keeps_a_lane() {
    let sandbox = Sandbox::new();
    let lanes = finished_lanes(&sandbox, &[LANE_A]);
    let old_copy = sandbox
        .project
        .canonicalize()
        .unwrap()
        .join(format!(".multiverse/worktree-state/{LANE_B}-1-0"));
    let mut clones = Vec::new();
    for root in [lanes[0].join(".multiverse"), old_copy.clone()] {
        let clone = root.join("notes/clone");
        fs::create_dir_all(&clone).unwrap();
        let path = clone.to_str().unwrap();
        worktree_git(&sandbox, &["init", path]);
        worktree_git(
            &sandbox,
            &["-C", path, "commit", "--allow-empty", "-m", "only here"],
        );
        clones.push(clone);
    }
    let age = std::time::SystemTime::now() - std::time::Duration::from_secs(30 * 86400);
    let mut folders = vec![old_copy];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                let file = fs::File::open(entry.path()).unwrap();
                file.set_modified(age).unwrap();
            }
        }
        fs::File::open(&folder).unwrap().set_modified(age).unwrap();
    }
    let holds = |clone: &Path| {
        format!(
            "git repository {} holds 1 commit(s) and no remote; push or move it first\n",
            clone.display()
        )
    };

    for extra in [
        &["--dry-run"][..],
        &[],
        &["--yes"],
        &["--yes", "--force", "--deep", "--dry-run"],
        &["--yes", "--force", "--deep"],
    ] {
        let out = prune_project(&sandbox, extra);
        let kept = format!("  {LANE_A}  kept — {}", holds(&clones[0]));
        assert!(out.contains(&kept), "{extra:?}: {out}");
        let runs = extra.contains(&"--yes") && !extra.contains(&"--dry-run");
        let total = if runs { "removed" } else { "would remove" };
        assert!(
            out.contains(&format!("\n{total} 0 of 1\n")),
            "{extra:?}: {out}"
        );
        if extra.contains(&"--deep") {
            let kept = format!("bytes) — {}", holds(&clones[1]));
            assert!(out.contains(&kept), "{extra:?}: {out}");
        }
        assert!(
            clones.iter().all(|clone| clone.join(".git").is_dir()),
            "{extra:?}: {out}"
        );
    }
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
fn accounts_usage_read_only_returns_codex_gauge_without_writing_it() {
    let sandbox = Sandbox::new();
    let sessions = sandbox.root.join("codex-home/sessions");
    fs::create_dir(&sessions).unwrap();
    fs::write(
        sessions.join("rollout.jsonl"),
        r#"{"type":"token_count","payload":{"rate_limits":{"primary":{"used_percent":40}}}}"#,
    )
    .unwrap();
    let output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("MULTIVERSE_READ_ONLY", "1")
        .args(["accounts", "usage"])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert!(stdout(&output).contains("60% left"));
    assert!(!sandbox.root.join("runtime/gauge-state.json").exists());
    assert!(!sandbox.root.join("runtime/gauge-state.lock").exists());
}

/// Card `20261203-b-fb7134`, end to end with no pane (fake Herdr, nothing
/// launched): `accounts statusline --install` writes the seat's
/// `settings.json`; running the command it wrote, the way Claude Code does
/// (statusLine JSON on stdin, none of the fleet's environment), writes the
/// pool's sidecar and prints one line; `accounts usage` then shows the
/// weekly `% used` from it and records it with the reset clock in UTC.
#[test]
fn a_claude_statusline_install_feeds_accounts_usage_without_a_pane() {
    use std::io::Write;
    let sandbox = Sandbox::new();
    let claude_home = sandbox.root.join("claude-home");
    fs::create_dir(&claude_home).unwrap();
    let settings = claude_home.join("settings.json");
    let original = "{\n  \"theme\": \"dark\",\n  \"model\": \"synthetic\"\n}\n";
    fs::write(&settings, original).unwrap();
    let config = format!(
        r#"[accounts.claude-seat]
kind = "claude"
short = "cs"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = '{home}'
pool = "claude:seat"

[projects.sandbox]
path = '{project}'
"#,
        home = claude_home.display(),
        project = sandbox.project.display(),
    );
    fs::write(sandbox.root.join("config/config.toml"), config).unwrap();

    let dry_run = sandbox.cli(&["accounts", "statusline", "--install", "cs", "--dry-run"]);
    assert_code(&dry_run, 0);
    assert!(
        stdout(&dry_run).contains("+  \"statusLine\": {"),
        "{}",
        stdout(&dry_run)
    );
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);

    let install = sandbox.cli(&["accounts", "statusline", "--install", "cs"]);
    assert_code(&install, 0);
    let installed: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
    assert_eq!(installed["theme"], "dark");
    assert_eq!(installed["model"], "synthetic");
    assert_eq!(installed["statusLine"]["type"], "command");
    let command = installed["statusLine"]["command"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        command.contains(" accounts statusline --emit 'claude:seat' --state-dir '"),
        "{command}"
    );

    let resets_at = mv_core::time::now_utc() + time::Duration::days(2);
    let run_statusline = |stdin: &str| {
        let mut shell = sandbox.command("sh");
        shell
            .args(["-c", &command])
            .env_remove("MULTIVERSE_STATE_DIR")
            .env_remove("MULTIVERSE_CONFIG")
            .env_remove("HERDR_PLUGIN_STATE_DIR")
            .env_remove("HERDR_PLUGIN_CONFIG_DIR")
            .env("TZ", "UTC")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = shell.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let payload = serde_json::json!({
        "session_id": "synthetic-session",
        "cwd": sandbox.project,
        "rate_limits": {
            "seven_day": {"used_percentage": 42, "resets_at": resets_at.unix_timestamp()},
            "five_hour": {"used_percentage": 12.5, "resets_at": resets_at.unix_timestamp()},
        },
    });
    let output = run_statusline(&payload.to_string());
    assert_code(&output, 0);
    let line = stdout(&output);
    assert!(
        line.starts_with("wk 42% · resets ") && line.ends_with(" · 5h 12%\n"),
        "{line:?}"
    );
    let sidecar = sandbox.root.join("runtime/claude-usage/claude_seat.json");
    assert!(!fs::read_to_string(&sidecar)
        .unwrap()
        .contains("synthetic-session"));

    // Malformed stdin: a fallback line, exit 0, and the reading stays.
    let before = fs::read(&sidecar).unwrap();
    let malformed = run_statusline("{ not json");
    assert_code(&malformed, 0);
    assert_eq!(stdout(&malformed), "usage n/a\n");
    assert_eq!(fs::read(&sidecar).unwrap(), before);

    assert!(!sandbox.root.join("runtime/gauge-state.json").exists());
    let usage = sandbox.cli(&["accounts", "usage"]);
    assert_code(&usage, 0);
    let text = stdout(&usage);
    assert!(
        text.lines().any(|line| line.starts_with("claude-seat")
            && line.contains("42% used · resets ")
            && line.ends_with(" · weekly limit")),
        "{text}"
    );
    assert!(
        !sandbox.root.join("runtime/gauge-state.json").exists(),
        "accounts usage must never write gauge-state.json"
    );

    let listing = sandbox.cli(&["accounts"]);
    assert_code(&listing, 0);
    assert!(
        stdout(&listing).contains("weekly limit: 58% left"),
        "{}",
        stdout(&listing)
    );
    assert!(
        !sandbox.root.join("runtime/gauge-state.json").exists(),
        "accounts must never write gauge-state.json"
    );

    let uninstall = sandbox.cli(&["accounts", "statusline", "--uninstall", "claude-seat"]);
    assert_code(&uninstall, 0);
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
}

#[test]
fn check_reports_oversized_logs_docker_context_and_idle_sleep_without_writes() {
    use std::os::unix::fs::PermissionsExt;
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
    let fake_pmset = sandbox.root.join("fake-pmset");
    fs::write(
        &fake_pmset,
        "#!/bin/sh\nprintf '%s\\n' 'System-wide power settings:' 'Currently in use:' ' sleep 10'\n",
    )
    .unwrap();
    fs::set_permissions(&fake_pmset, fs::Permissions::from_mode(0o700)).unwrap();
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
config_dir = "{home}"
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
    assert!(!text.to_lowercase().contains("orchestrator"), "{text}");
}
