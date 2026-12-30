//! `multiverse queue` (default list), `queue list`, `queue cancel <task>`,
//! and `--json`. Clap lives in `args.rs`; wait, ETA, skip reason, and the
//! JSON roll-up live in [`mv_engine::queue`]. This module loads config,
//! snapshots the store, formats the view, and takes `dispatch.lock` then
//! `queue.lock` only for cancel.

use std::path::Path;

use clap::ArgMatches;
use mv_engine::queue::{list_view, wait_seconds_since, ListInputs, QueueList};
use mv_state::queue_store::{
    CancelOutcome, QueueSnapshot, QueueStore, StoreError, TelemetryEvent, TelemetryKind,
};

use super::doctor::{project_path, state_dir_from_config};
use super::load_config;
use crate::exit::Failure;

/// `commands::run`'s `queue` arm: default and `list` print; `cancel` writes.
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    match args.subcommand() {
        None => list(args, args.get_flag("json")),
        Some(("list", sub)) => list(args, args.get_flag("json") || sub.get_flag("json")),
        Some(("cancel", sub)) => cancel(args, sub),
        _ => unreachable!("clap validates queue verbs"),
    }
}

fn list(args: &ArgMatches, json: bool) -> Result<(), Failure> {
    let config = load_config(args)?;
    let state_dir = state_dir_from_config(&config.source_path);
    let store = QueueStore::new(&state_dir);
    // Tickets fail closed (exit 1 naming the file); telemetry only feeds
    // wait/ETA display, so it fails open with a one-line warning.
    let snapshot = store.snapshot().map_err(store_failure)?;
    let telemetry = list_telemetry(&store, &snapshot);
    let start_waits: Vec<u64> = telemetry
        .iter()
        .filter(|event| event.event == TelemetryKind::Start)
        .map(|event| event.wait_seconds)
        .collect();
    // Occupancy is only for ETA, and ETA is "?" with fewer than 3 starts,
    // so a live Herdr listing is skipped unless those starts exist.
    let free_slots = if start_waits.len() >= 3 {
        match super::dispatch::live_agent_statuses() {
            None => None,
            Some(live) => match super::dispatch::fleet_worker_occupancy(&config, Some(&live)) {
                Ok(occupied) => Some(config.max_concurrent.saturating_sub(occupied.total())),
                Err(error) => {
                    eprintln!("warning: {error}");
                    None
                }
            },
        }
    } else {
        None
    };
    let view = list_view(ListInputs {
        snapshot: &snapshot,
        telemetry: &telemetry,
        now: mv_core::time::now_utc(),
        free_slots,
    });
    if json {
        println!("{}", serde_json::to_string(&view).map_err(json_failure)?);
        return Ok(());
    }
    if view.waiting.is_empty() {
        println!("queue empty");
        return Ok(());
    }
    print_table(&view);
    Ok(())
}

fn list_telemetry(store: &QueueStore, snapshot: &QueueSnapshot) -> Vec<TelemetryEvent> {
    let mut telemetry = match store.read_telemetry_checked() {
        Ok(read) => {
            if let Some(warning) = read.warning() {
                eprintln!("{warning}");
            }
            read.events
        }
        Err(error) => {
            eprintln!("{}", telemetry_unreadable_warning(&error));
            Vec::new()
        }
    };
    match store.read_waiting_skips_checked(snapshot, &telemetry) {
        Ok(read) => {
            if let Some(warning) = read.warning() {
                eprintln!("{warning}");
            }
            telemetry.extend(read.events);
        }
        Err(error) => eprintln!("{}", telemetry_unreadable_warning(&error)),
    }
    telemetry
}

fn print_table(view: &QueueList) {
    // The skip column is the last telemetry `skip` for the ticket, recorded
    // by whichever drain round saw it and never re-probed here, so the
    // header says it is the last observation, not the current blocker.
    let header = [
        "POSITION",
        "TASK",
        "PROJECT",
        "ROLE",
        "WAIT",
        "ETA",
        "LAST SKIP",
    ];
    let rows: Vec<[String; 7]> = view
        .waiting
        .iter()
        .map(|entry| {
            [
                entry.position.to_string(),
                entry.task_id.clone(),
                entry.project.clone(),
                entry.role.clone(),
                human_wait(entry.wait_seconds),
                entry
                    .eta_seconds
                    .map(human_wait)
                    .unwrap_or_else(|| "?".into()),
                entry.skip_reason.clone().unwrap_or_default(),
            ]
        })
        .collect();
    let mut widths = header.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let format_row = |row: [&str; 7]| {
        row.iter()
            .enumerate()
            .map(|(index, cell)| {
                if index + 1 == row.len() {
                    (*cell).to_owned()
                } else {
                    format!("{cell:width$}", width = widths[index])
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    println!("{}", format_row(header));
    for row in &rows {
        println!("{}", format_row(row.each_ref().map(String::as_str)));
    }
}

fn human_wait(seconds: u64) -> String {
    let duration = time::Duration::seconds(i64::try_from(seconds).unwrap_or(i64::MAX));
    mv_state::tasks::format_elapsed(duration)
}

fn cancel(args: &ArgMatches, sub: &ArgMatches) -> Result<(), Failure> {
    if std::env::var("MULTIVERSE_READ_ONLY").as_deref() == Ok("1") {
        return Err(Failure::Operation(
            "queue cancel refused under MULTIVERSE_READ_ONLY=1".into(),
        ));
    }
    let task_id = sub
        .get_one::<String>("task")
        .expect("clap requires the task id")
        .as_str();
    let config = load_config(args)?;
    let state_dir = state_dir_from_config(&config.source_path);
    let store = QueueStore::new(&state_dir);
    if let Some(note) = cancel_from_store(&config, task_id, &store)? {
        println!("{note}");
    }
    println!("cancelled {task_id}");
    Ok(())
}

fn cancel_from_store(
    config: &mv_config::load::Config,
    task_id: &str,
    store: &QueueStore,
) -> Result<Option<String>, Failure> {
    let _fleet = mv_core::lock::acquire(
        &mv_state::grant_store::lock_path(store.state_dir()),
        "fleet",
        mv_core::lock::LOCK_ACQUIRE_TIMEOUT,
    )
    .map_err(|error| Failure::Operation(format!("dispatch queue: {error}")))?;
    // The ticket scopes the history check to its project and supplies
    // cancel telemetry. If a corrupt ticket prevents the snapshot, keep
    // the fleet-wide guard: `QueueStore::cancel` can still remove by name.
    let ticket = match store.snapshot() {
        Ok(snapshot) => snapshot
            .waiting
            .iter()
            .find(|entry| entry.ticket.task_id == task_id)
            .map(|entry| entry.ticket.clone()),
        Err(error) => {
            eprintln!("warning: dispatch queue: {error}; no ticket details for telemetry");
            None
        }
    };
    if already_started(
        config,
        task_id,
        ticket.as_ref().map(|ticket| ticket.project.as_str()),
    )? {
        return Err(Failure::Operation(format!(
            "task {task_id} already started; the queue cannot cancel a running dispatch"
        )));
    }
    match store.cancel(task_id).map_err(store_failure)? {
        CancelOutcome::NotFound => {
            return Err(Failure::ItemLookup(format!("unknown task id {task_id}")));
        }
        CancelOutcome::Removed => {}
    }
    let note = ticket
        .as_ref()
        .filter(|ticket| !config.projects.contains_key(&ticket.project))
        .map(|ticket| {
            format!(
                "project {} is no longer configured; removed the ticket without checking its history",
                ticket.project
            )
        });
    if let Some(ticket) = ticket {
        let now = mv_core::time::now_utc();
        if let Err(error) = store.append_telemetry(&TelemetryEvent {
            at: mv_core::time::now_stamp(),
            task_id: ticket.task_id.clone(),
            project: ticket.project.clone(),
            event: TelemetryKind::Cancel,
            wait_seconds: wait_seconds_since(&ticket.enqueued_at, now),
            reason: None,
        }) {
            eprintln!("warning: dispatch queue telemetry: {error}");
        }
    }
    Ok(note)
}

fn already_started(
    config: &mv_config::load::Config,
    task_id: &str,
    ticket_project: Option<&str>,
) -> Result<bool, Failure> {
    let projects: Vec<_> = match ticket_project {
        Some(name) => config.projects.get(name).into_iter().collect(),
        None => config.projects.values().collect(),
    };
    let unreadable = |path, reason| {
        Failure::Operation(format!(
            "queue cancel refused: {}",
            mv_state::log::HistoryUnreadable { path, reason }
        ))
    };
    for project in projects {
        let root = project_path(project).ok_or_else(|| {
            unreadable(
                Path::new(project.path.as_raw()).join(".multiverse"),
                format!("project {} path is unresolved", project.name),
            )
        })?;
        let root = super::canonical(root).map_err(|error| {
            unreadable(
                root.join(".multiverse"),
                format!("cannot resolve project path: {error}"),
            )
        })?;
        if !root.is_dir() {
            return Err(unreadable(
                root.join(".multiverse"),
                "project path is not a directory".into(),
            ));
        }
        let (path, snapshot) = mv_state::log::read_history_for_root(&root)
            .map_err(|error| Failure::Operation(format!("queue cancel refused: {error}")))?;
        let records = snapshot.records(mv_state::index::Selector::All);
        for warning in mv_state::log::history_warnings(&path, &records) {
            eprintln!("{warning}");
        }
        if records
            .iter()
            .filter_map(|record| record.parse().ok())
            .any(|record| {
                matches!(record.event(), "dispatch" | "started")
                    && record.fields.get("task").is_some_and(|id| id == task_id)
            })
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn store_failure(error: StoreError) -> Failure {
    match error {
        StoreError::ReadOnly => {
            Failure::Operation("queue cancel refused under MULTIVERSE_READ_ONLY=1".into())
        }
        other => Failure::Operation(format!("dispatch queue: {other}")),
    }
}

/// Stderr line for a telemetry file that exists but cannot be read: the
/// listing still prints, with wait and ETA figures unknown.
fn telemetry_unreadable_warning(error: &StoreError) -> String {
    format!("warning: dispatch-queue telemetry: {error}; wait and ETA figures show as unknown")
}

fn json_failure(error: serde_json::Error) -> Failure {
    Failure::Operation(format!("dispatch queue: {error}"))
}

/// Width of the seq prefix in `tickets/<seq:012>-<task_id>.json`, matching
/// `mv_state::queue_store` (private there).
const TICKET_SEQ_WIDTH: usize = 12;

/// Task id from a ticket file name (`<seq:012>-<task_id>.json`), or `None`
/// when the name is not that shape.
pub(super) fn task_id_from_ticket_name(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".json")?;
    let (seq, rest) = stem.split_at_checked(TICKET_SEQ_WIDTH)?;
    let task_id = rest.strip_prefix('-')?;
    if !seq.bytes().all(|b| b.is_ascii_digit()) || !mv_core::id::is_valid_identifier(task_id) {
        return None;
    }
    Some(task_id)
}

/// [`task_id_from_ticket_name`] on a path's file name.
pub(super) fn task_id_from_ticket_path(path: &Path) -> Option<&str> {
    task_id_from_ticket_name(path.file_name()?.to_str()?)
}

fn ticket_file_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Detail after `queue:` for an unreadable store. Filename only, never a
/// directory path. Names `multiverse queue cancel <id>` when the id is in
/// the file name.
fn unreadable_queue_detail(error: &StoreError) -> String {
    match error {
        StoreError::CorruptTicket { path, .. } => {
            let file = ticket_file_label(path);
            match task_id_from_ticket_path(path) {
                Some(task_id) => {
                    format!("unreadable (corrupt ticket {file}); multiverse queue cancel {task_id}")
                }
                None => format!("unreadable (corrupt ticket {file})"),
            }
        }
        other => format!("unreadable ({other})"),
    }
}

/// Plain-status / board line for an unreadable dispatch queue.
pub(super) fn unreadable_queue_line(error: &StoreError) -> String {
    format!("queue: {}", unreadable_queue_detail(error))
}

/// Drain stderr for a snapshot failure. A corrupt ticket names
/// `multiverse queue cancel <id>` when the id is in the file name;
/// otherwise the store error already names the path.
pub(super) fn drain_snapshot_warning(error: &StoreError) -> String {
    match error {
        StoreError::CorruptTicket { path, .. } => match task_id_from_ticket_path(path) {
            Some(task_id) => format!(
                "warning: dispatch queue: {error}; recover with `multiverse queue cancel {task_id}`"
            ),
            None => format!("warning: dispatch queue: {error}"),
        },
        other => format!("warning: dispatch queue: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn corrupt(name: &str) -> StoreError {
        StoreError::CorruptTicket {
            path: PathBuf::from(format!("/state/dispatch-queue/tickets/{name}")),
            reason: "EOF while parsing an object".into(),
        }
    }

    fn config_with_project(root: &Path) -> mv_config::load::Config {
        crate::commands::load_config_str(
            &format!("[projects.sandbox]\npath = {:?}\n", root.to_str().unwrap()),
            &root.join("config.toml"),
        )
        .unwrap()
    }

    fn enqueue_ticket(store: &QueueStore, task_id: &str, project: &str) {
        let ticket = mv_state::queue_store::Ticket {
            schema_version: mv_state::queue_store::SCHEMA_VERSION,
            task_id: task_id.into(),
            project: project.into(),
            card: String::new(),
            role: "builder".into(),
            priority: 0,
            enqueued_at: "2026-12-09T00:00:00Z".into(),
            seat_chain: vec!["sandbox-seat".into()],
            prefer: Vec::new(),
            pin: "unpinned".into(),
            pool: "fleet".into(),
            reviewing: Vec::new(),
            into: None,
            exclude_vendor: Vec::new(),
            commits: Vec::new(),
            scope: Vec::new(),
            input: Vec::new(),
            title: None,
            column: None,
            full: false,
            from_revise: None,
        };
        store
            .enqueue(&ticket, "# brief\n", &serde_json::json!({}))
            .unwrap();
    }

    #[test]
    fn queue_list_preserves_archived_skip_reason_without_archived_start_samples() {
        let dir = mv_core::test_support::private_tempdir();
        let store = QueueStore::new(dir.path());
        let task = "20261222-builder-aaaaaa";
        enqueue_ticket(&store, task, "sandbox");
        let event = TelemetryEvent {
            at: "2026-12-22T00:00:00Z".into(),
            task_id: task.into(),
            project: "sandbox".into(),
            event: TelemetryKind::Skip,
            wait_seconds: 10,
            reason: Some("workers full".into()),
        };
        store.append_telemetry(&event).unwrap();
        for _ in 0..3 {
            store
                .append_telemetry(&TelemetryEvent {
                    event: TelemetryKind::Start,
                    reason: None,
                    ..event.clone()
                })
                .unwrap();
        }
        let path = mv_state::queue_store::telemetry_path(dir.path());
        let previous = mv_state::queue_store::telemetry_previous_path(dir.path());
        std::fs::rename(&path, &previous).unwrap();
        let snapshot = store.snapshot().unwrap();
        let telemetry = list_telemetry(&store, &snapshot);
        let view = list_view(ListInputs {
            snapshot: &snapshot,
            telemetry: &telemetry,
            now: mv_core::time::now_utc(),
            free_slots: Some(1),
        });
        assert_eq!(view.waiting.len(), 1);
        assert_eq!(view.waiting[0].skip_reason.as_deref(), Some("workers full"));
        assert_eq!(view.waiting[0].eta_seconds, None);
        assert_eq!(view.wait_seconds_by_project["sandbox"].count, 1);
        assert!(!path.exists(), "listing must not create current telemetry");
        // A current Skip supersedes the archive.
        store
            .append_telemetry(&TelemetryEvent {
                reason: Some("seat full".into()),
                ..event
            })
            .unwrap();
        let telemetry = list_telemetry(&store, &snapshot);
        let view = list_view(ListInputs {
            snapshot: &snapshot,
            telemetry: &telemetry,
            now: mv_core::time::now_utc(),
            free_slots: Some(1),
        });
        assert_eq!(view.waiting[0].skip_reason.as_deref(), Some("seat full"));
    }

    #[test]
    fn cancel_guard_refuses_unreadable_routing_history() {
        let _env = crate::commands::worktrees::herdr_env::lock();
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let log = root.join(".multiverse").join("routing.log");
        std::fs::create_dir_all(&log).unwrap();
        let config = config_with_project(&root);
        let store = QueueStore::new(&root.join("state"));
        let task = "20261209-builder-aaaaaa";
        enqueue_ticket(&store, task, "sandbox");
        let error = cancel_from_store(&config, task, &store).unwrap_err();
        assert_eq!(error.code(), 1);
        assert_eq!(
            error.to_string(),
            format!(
                "queue cancel refused: routing history unreadable: {}: is a directory; inspect {}; damaged lines are skipped, so an unreadable FILE needs its permissions or file type fixed (do not delete history)",
                log.display(), log.display()
            )
        );
        assert!(log.is_dir());
        let snapshot = store.snapshot().unwrap();
        assert_eq!(snapshot.waiting.len(), 1);
        assert_eq!(snapshot.waiting[0].ticket.task_id, task);
    }

    #[test]
    fn cancel_guard_refuses_unresolved_project_paths() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let mut config = config_with_project(&root);
        let missing = root.join("missing");
        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse(missing.to_str().unwrap());
        let error =
            already_started(&config, "20261209-builder-aaaaaa", Some("sandbox")).unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(
            error.to_string().contains(missing.to_str().unwrap()),
            "{error}"
        );

        config.projects.get_mut("sandbox").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse("<<PLACEHOLDER: project path>>");
        let error =
            already_started(&config, "20261209-builder-aaaaaa", Some("sandbox")).unwrap_err();
        assert_eq!(error.code(), 1);
        assert!(error.to_string().contains("<<PLACEHOLDER: project path>>"));
    }

    #[test]
    fn cancel_guard_distinguishes_missing_history_and_exact_started_task() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let config = config_with_project(&root);
        let task = "20261209-builder-aaaaaa";
        assert!(!already_started(&config, task, Some("sandbox")).unwrap());
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            format!("2026-12-09T00:00:00Z\tevent=started\ttask={task}-2\n"),
        )
        .unwrap();
        assert!(!already_started(&config, task, Some("sandbox")).unwrap());
        for event in ["started", "dispatch"] {
            std::fs::write(
                &log,
                format!("2026-12-09T00:00:00Z\tevent={event}\ttask={task}\n"),
            )
            .unwrap();
            assert!(already_started(&config, task, Some("sandbox")).unwrap());
        }
    }

    fn config_with_other_project(root: &Path, other: &Path) -> mv_config::load::Config {
        crate::commands::load_config_str(
            &format!(
                "[projects.sandbox]\npath = {:?}\n[projects.other]\npath = {:?}\n",
                root.to_str().unwrap(),
                other.to_str().unwrap(),
            ),
            &root.join("config.toml"),
        )
        .unwrap()
    }

    #[test]
    fn cancel_guard_ignores_non_utf8_in_another_project() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let other_dir = mv_core::test_support::private_tempdir();
        let other = crate::commands::canonical(other_dir.path()).unwrap();
        let log = other.join(".multiverse/routing.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let task = "20261209-builder-aaaaaa";
        let mut bytes = b"\xff\n".to_vec();
        bytes.extend_from_slice(
            format!("2026-12-09T00:00:00Z\tevent=dispatch\ttask={task}\n").as_bytes(),
        );
        std::fs::write(&log, &bytes).unwrap();
        let config = config_with_other_project(&root, &other);
        assert!(!already_started(&config, task, Some("sandbox")).unwrap());
        assert_eq!(std::fs::read(log).unwrap(), bytes);
    }

    #[test]
    fn cancel_guard_ignores_unreadable_or_unresolved_other_projects() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let other_dir = mv_core::test_support::private_tempdir();
        let other = crate::commands::canonical(other_dir.path()).unwrap();
        std::fs::create_dir_all(other.join(".multiverse/routing.log")).unwrap();
        let mut config = config_with_other_project(&root, &other);
        let task = "20261209-builder-aaaaaa";
        assert!(!already_started(&config, task, Some("sandbox")).unwrap());
        config.projects.get_mut("other").unwrap().path =
            mv_config::placeholder::MaybePlaceholder::parse("<<PLACEHOLDER: project path>>");
        assert!(!already_started(&config, task, Some("sandbox")).unwrap());
    }

    #[test]
    fn cancel_guard_skips_non_utf8_in_ticket_project_without_a_start() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let config = config_with_project(&root);
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let task = "20261209-builder-aaaaaa";
        let mut bytes = b"\xff\n".to_vec();
        bytes.extend_from_slice(
            format!("2026-12-09T00:00:00Z\tevent=started\ttask={task}-2\n").as_bytes(),
        );
        std::fs::write(&log, &bytes).unwrap();
        assert!(!already_started(&config, task, Some("sandbox")).unwrap());
        assert_eq!(std::fs::read(&log).unwrap(), bytes);
        std::fs::write(&log, b"\xff").unwrap();
        assert!(!already_started(&config, task, Some("sandbox")).unwrap());
    }

    #[test]
    fn cancel_guard_detects_start_after_non_utf8_in_ticket_project() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let config = config_with_project(&root);
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let task = "20261209-builder-aaaaaa";
        for event in ["started", "dispatch"] {
            let mut bytes = b"\xff\n".to_vec();
            bytes.extend_from_slice(
                format!("2026-12-09T00:00:00Z\tevent={event}\ttask={task}\n").as_bytes(),
            );
            std::fs::write(&log, &bytes).unwrap();
            assert!(already_started(&config, task, Some("sandbox")).unwrap());
            assert_eq!(std::fs::read(&log).unwrap(), bytes);
        }
    }

    #[test]
    fn cancel_guard_skips_invalid_and_future_start_records() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let config = config_with_project(&root);
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let task = "20261209-builder-aaaaaa";
        for version in [1, 2] {
            std::fs::write(
                &log,
                format!("2026-12-09T00:00:00Z\tv={version}\tseq=1\tevent=started\ttask={task}\n"),
            )
            .unwrap();
            assert!(!already_started(&config, task, Some("sandbox")).unwrap());
        }
    }

    #[test]
    fn cancel_guard_checks_all_projects_without_ticket_details() {
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let config = config_with_project(&root);
        let log = root.join(".multiverse/routing.log");
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let task = "20261209-builder-aaaaaa";
        std::fs::write(&log, b"\xff\n").unwrap();
        assert!(!already_started(&config, task, None).unwrap());
        std::fs::write(
            &log,
            format!("2026-12-09T00:00:00Z\tevent=started\ttask={task}\n"),
        )
        .unwrap();
        assert!(already_started(&config, task, None).unwrap());
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        assert_eq!(already_started(&config, task, None).unwrap_err().code(), 1);
    }

    #[test]
    fn cancel_removes_an_unconfigured_ticket_project_with_note_and_exit_zero() {
        let _env = crate::commands::worktrees::herdr_env::lock();
        let dir = mv_core::test_support::private_tempdir();
        let root = crate::commands::canonical(dir.path()).unwrap();
        let config = config_with_project(&root);
        // Unrelated unreadable history must not prevent removing this ticket.
        let history = root.join(".multiverse").join("routing.log");
        mv_core::test_support::private_dir_all(history).unwrap();
        let store = QueueStore::new(&root.join("state"));
        let task = "20261209-builder-aaaaaa";
        enqueue_ticket(&store, task, "unknown");
        let result = cancel_from_store(&config, task, &store);
        assert_eq!(
            result
                .as_ref()
                .map_or_else(|error| error.code(), |_| crate::exit::OK),
            0
        );
        assert_eq!(
            result.unwrap().as_deref(),
            Some("project unknown is no longer configured; removed the ticket without checking its history")
        );
        assert!(store.snapshot().unwrap().waiting.is_empty());
    }

    #[test]
    fn task_id_from_a_well_named_ticket_file() {
        assert_eq!(
            task_id_from_ticket_name("000000000003-20261209-builder-aaaaaa.json"),
            Some("20261209-builder-aaaaaa")
        );
        assert_eq!(task_id_from_ticket_name("garbage.json"), None);
        assert_eq!(
            task_id_from_ticket_path(Path::new(
                "/state/dispatch-queue/tickets/000000000003-20261209-builder-aaaaaa.json"
            )),
            Some("20261209-builder-aaaaaa")
        );
    }

    #[test]
    fn unreadable_line_names_cancel_when_the_id_is_in_the_file_name() {
        assert_eq!(
            unreadable_queue_line(&corrupt("000000000003-20261209-builder-aaaaaa.json")),
            "queue: unreadable (corrupt ticket 000000000003-20261209-builder-aaaaaa.json); \
             multiverse queue cancel 20261209-builder-aaaaaa"
        );
        assert_eq!(
            unreadable_queue_line(&corrupt("not-a-ticket.json")),
            "queue: unreadable (corrupt ticket not-a-ticket.json)"
        );
        let line = unreadable_queue_line(&corrupt("000000000003-20261209-builder-aaaaaa.json"));
        assert!(
            !line.contains("/state/"),
            "unreadable copy must not leak a directory path: {line}"
        );
    }

    #[test]
    fn drain_warning_names_queue_cancel_for_a_well_named_corrupt_ticket() {
        let error = corrupt("000000000003-20261209-builder-aaaaaa.json");
        let warning = drain_snapshot_warning(&error);
        assert!(
            warning.contains("recover with `multiverse queue cancel 20261209-builder-aaaaaa`"),
            "{warning}"
        );
        assert!(
            warning.contains("corrupt dispatch-queue ticket"),
            "{warning}"
        );
        let unnamed = drain_snapshot_warning(&corrupt("not-a-ticket.json"));
        assert!(unnamed.contains("not-a-ticket.json"), "{unnamed}");
        assert!(!unnamed.contains("multiverse queue cancel"), "{unnamed}");
    }
}
