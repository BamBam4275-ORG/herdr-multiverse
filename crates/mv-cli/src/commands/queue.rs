//! `multiverse queue` (default list), `queue list`, `queue cancel <task>`,
//! and `--json`. Clap lives in `args.rs`; wait, ETA, skip reason, and the
//! JSON roll-up live in [`mv_engine::queue`]. This module loads config,
//! snapshots the store, formats the view, and takes `dispatch.lock` then
//! `queue.lock` only for cancel.

use std::path::Path;

use clap::ArgMatches;
use mv_engine::queue::{
    list_view, routing_log_names_start, wait_seconds_since, ListInputs, QueueList,
};
use mv_state::queue_store::{CancelOutcome, QueueStore, StoreError, TelemetryEvent, TelemetryKind};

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
    let telemetry = match store.read_telemetry_checked() {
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
    let _fleet = mv_core::lock::acquire(
        &mv_state::grant_store::lock_path(&state_dir),
        "fleet",
        mv_core::lock::LOCK_ACQUIRE_TIMEOUT,
    )
    .map_err(|error| Failure::Operation(format!("dispatch queue: {error}")))?;
    if already_started(&config, task_id) {
        return Err(Failure::Operation(format!(
            "task {task_id} already started; the queue cannot cancel a running dispatch"
        )));
    }
    // Snapshot is only for cancel telemetry. A corrupt sibling ticket
    // must not block removal: `QueueStore::cancel` matches the file name.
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
    match store.cancel(task_id).map_err(store_failure)? {
        CancelOutcome::NotFound => {
            return Err(Failure::ItemLookup(format!("unknown task id {task_id}")));
        }
        CancelOutcome::Removed => {}
    }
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
    println!("cancelled {task_id}");
    Ok(())
}

fn already_started(config: &mv_config::load::Config, task_id: &str) -> bool {
    config.projects.values().any(|project| {
        let Some(root) = project_path(project) else {
            return false;
        };
        routing_log_names_start(&read_routing_log(root), task_id)
    })
}

fn read_routing_log(project_root: &Path) -> String {
    let Ok(path) = mv_state::log::routing_log_path_for_root(project_root) else {
        return String::new();
    };
    std::fs::read_to_string(path).unwrap_or_default()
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
