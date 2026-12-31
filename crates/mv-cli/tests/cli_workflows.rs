//! Public-process contracts, independent of the CLI's private command traits.
//! Run with `cargo test -p mv-cli --test cli_workflows --locked`.
//! Ignored cases contain the intended acceptance assertions, not stub success
//! checks; remove each ignore when its production CLI adapter is bound.
//!
//! The tests of `add`, `onboard`, `backlog`, `check` and `doctor` are in
//! `setup_and_records.rs`, which Windows runs too. Activity, worktree
//! maintenance and account readings are in `activity_worktrees_accounts.rs`.

// Unix only: most of these start agents, which is not supported on Windows yet.
#![cfg(unix)]

#[allow(dead_code)]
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
