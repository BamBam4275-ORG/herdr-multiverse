//! Historical spellings and damaged final records through the storage APIs.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use mv_config::roles::Role;
use mv_state::backlog;
use mv_state::log;
use mv_state::queue_store::{self, QueueStore, StoreError, Ticket};
use mv_state::tasks::{self, TaskStatus};
use mv_state::worktrees;

const WHEN: &str = "2026-12-20T12:00:00+00:00";
const RETIRED_ROLES: [(&str, &str); 8] = [
    ("explorer", "scout"),
    ("fixer", "builder"),
    ("reviewer", "critic"),
    ("librarian", "archivist"),
    ("designer", "artisan"),
    ("observer", "watcher"),
    ("oracle", "seer"),
    ("orchestrator", "nexus"),
];

fn ticket(task_id: &str, role: &str) -> Ticket {
    Ticket {
        schema_version: queue_store::SCHEMA_VERSION,
        task_id: task_id.into(),
        project: "example".into(),
        card: String::new(),
        role: role.into(),
        priority: 0,
        enqueued_at: WHEN.into(),
        seat_chain: vec!["test-seat".into()],
        prefer: Vec::new(),
        pin: "unpinned".into(),
        pool: "fleet".into(),
        reviewing: Vec::new(),
        into: None,
        exclude_vendor: Vec::new(),
        commits: Vec::new(),
        scope: Vec::new(),
        input: vec!["/home/op/project/input.md".into()],
        title: None,
        column: None,
        full: false,
        from_revise: None,
    }
}

fn ticket_path(state: &Path, seq: usize, task: &str) -> PathBuf {
    queue_store::tickets_dir(state).join(format!("{seq:012}-{task}.json"))
}

fn backlog_line(seq: u64, item: &str, role: &str) -> String {
    log::encode_versioned(
        WHEN,
        seq,
        "backlog",
        &[
            ("item", item),
            ("state", "open"),
            ("priority", "P3"),
            ("title", "\"Historical card\""),
            ("role", role),
            ("by", "example"),
        ],
    )
    .unwrap()
}

#[test]
fn status_tokens_round_trip_through_the_lane_writer_with_exact_bytes_and_mode() {
    let project = tempfile::tempdir().unwrap();
    let task = "20261220-builder-abcdef";
    let task_dir = project
        .path()
        .join(".multiverse/worktrees")
        .join(task)
        .join(".multiverse/tasks")
        .join(task);
    fs::create_dir_all(&task_dir).unwrap();
    let path = task_dir.join("status");
    for (status, token) in [
        (TaskStatus::Done, "done"),
        (TaskStatus::Blocked, "blocked"),
        (TaskStatus::Failed, "failed"),
    ] {
        assert_eq!(status.as_str(), token);
        assert_eq!(TaskStatus::parse(status.as_str()), Some(status));
        // Replacing a permissive existing file must restore the private mode.
        let _ = fs::remove_file(&path);
        fs::write(&path, "stale\n").unwrap();
        // On Windows this one takes over the access list of its folder.
        #[cfg(unix)]
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        #[cfg(windows)]
        assert!(!mv_core::test_support::is_private(&path));
        assert_eq!(
            worktrees::rewrite_lane_status(project.path(), task, status.as_str()).unwrap(),
            Some(path.clone())
        );
        assert_eq!(fs::read(&path).unwrap(), format!("{token}\n").as_bytes());
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        #[cfg(windows)]
        assert!(mv_core::test_support::is_private(&path));
        assert_eq!(tasks::read_status(&path), Some(status));
    }
}

#[test]
fn queue_snapshots_preserve_every_retired_role_and_resolve_its_current_name() {
    let state = tempfile::tempdir().unwrap();
    let store = QueueStore::new(state.path());
    fs::create_dir_all(queue_store::tickets_dir(state.path())).unwrap();
    let mut fixtures = Vec::new();
    for (i, (legacy, _)) in RETIRED_ROLES.iter().enumerate() {
        let original = ticket(&format!("historical-{i}"), legacy);
        let bytes = serde_json::to_vec_pretty(&original).unwrap();
        let path = ticket_path(state.path(), i + 1, &original.task_id);
        fs::write(&path, &bytes).unwrap();
        fixtures.push((original, path, bytes));
    }
    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.waiting.len(), RETIRED_ROLES.len());
    for (i, queued) in snapshot.waiting.iter().enumerate() {
        let (original, path, bytes) = &fixtures[i];
        assert_eq!(queued.position, i + 1);
        assert_eq!(queued.seq, (i + 1) as u64);
        assert_eq!(&queued.ticket, original);
        assert_eq!(
            Role::from_any_config_key(&queued.ticket.role)
                .unwrap()
                .config_key(),
            RETIRED_ROLES[i].1
        );
        assert_eq!(fs::read(path).unwrap(), *bytes);
    }
}

#[test]
fn queue_writes_reject_retired_roles_and_emit_current_names() {
    let state = tempfile::tempdir().unwrap();
    let store = QueueStore::new(state.path());
    for (legacy, _) in RETIRED_ROLES {
        assert!(matches!(
            store.enqueue(&ticket("rejected", legacy), "brief", &serde_json::json!({})),
            Err(StoreError::Invalid(_))
        ));
        assert!(!queue_store::queue_dir(state.path()).exists());
    }
    for (i, role) in Role::ALL.into_iter().enumerate() {
        let original = ticket(&format!("current-{i}"), role.config_key());
        assert_eq!(
            store
                .enqueue(&original, "brief", &serde_json::json!({}))
                .unwrap(),
            i + 1
        );
        let bytes = fs::read(ticket_path(state.path(), i + 1, &original.task_id)).unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(stored["role"], role.config_key());
        assert_eq!(store.snapshot().unwrap().waiting[i].ticket, original);
    }
}

#[test]
fn backlog_reads_preserve_every_retired_role_and_resolve_its_current_name() {
    let project = tempfile::tempdir().unwrap();
    fs::create_dir_all(project.path().join(".multiverse")).unwrap();
    let path = project.path().join(".multiverse/routing.log");
    let mut bytes = String::new();
    for (i, (legacy, _)) in RETIRED_ROLES.iter().enumerate() {
        bytes.push_str(&backlog_line((i + 1) as u64, &format!("card-{i}"), legacy));
        bytes.push('\n');
    }
    fs::write(&path, &bytes).unwrap();
    for open_only in [false, true] {
        let items = backlog::read_items(project.path(), open_only);
        assert_eq!(items.len(), RETIRED_ROLES.len());
        for (i, (item, (legacy, current))) in items.iter().zip(RETIRED_ROLES).enumerate() {
            assert_eq!(item.item, format!("card-{i}"));
            assert_eq!(item.title, "Historical card");
            assert_eq!(item.role, legacy);
            assert_eq!(
                Role::from_any_config_key(&item.role).unwrap().config_key(),
                current
            );
        }
    }
    assert_eq!(fs::read_to_string(path).unwrap(), bytes);
}

#[test]
fn backlog_writes_reject_retired_roles_and_emit_current_names() {
    let project = tempfile::tempdir().unwrap();
    let options = vec!["First".into(), "Second".into()];
    for (legacy, _) in RETIRED_ROLES {
        assert!(
            backlog::add(
                project.path(),
                "Card",
                "example",
                "",
                None,
                None,
                Some(legacy),
                "P3",
                None,
            )
            .is_err(),
            "add accepted {legacy}"
        );
        assert!(
            backlog::ask(
                project.path(),
                "Question",
                &options,
                1,
                false,
                "example",
                "",
                None,
                Some(legacy),
                "P3",
                None,
            )
            .is_err(),
            "ask accepted {legacy}"
        );
        assert!(!project.path().join(".multiverse/routing.log").exists());
    }
    for role in Role::ALL {
        let added = backlog::add(
            project.path(),
            "Card",
            "example",
            "",
            None,
            None,
            Some(role.config_key()),
            "P3",
            None,
        )
        .unwrap();
        let asked = backlog::ask(
            project.path(),
            "Question",
            &options,
            1,
            false,
            "example",
            "",
            None,
            Some(role.config_key()),
            "P3",
            None,
        )
        .unwrap();
        let items = backlog::read_items(project.path(), false);
        assert_eq!(&items[items.len() - 2..], &[added, asked]);
        let text = fs::read_to_string(project.path().join(".multiverse/routing.log")).unwrap();
        for line in text.lines().rev().take(2) {
            let record = log::parse(line).unwrap();
            assert_eq!(record.fields["role"], role.config_key());
        }
    }
}

#[test]
fn backlog_keeps_earlier_cards_when_the_final_line_is_truncated() {
    let good = format!("{}\n", backlog_line(1, "earlier", "fixer"));
    let later = backlog_line(2, "later", "oracle");
    for cut in [later.len() / 2, later.len() - 4] {
        let project = tempfile::tempdir().unwrap();
        fs::create_dir_all(project.path().join(".multiverse")).unwrap();
        let path = project.path().join(".multiverse/routing.log");
        fs::write(&path, &good).unwrap();
        let earlier = backlog::read_items(project.path(), false);
        assert_eq!(earlier.len(), 1);
        let damaged = format!("{good}{}", &later[..cut]);
        assert!(!damaged.ends_with('\n'));
        fs::write(&path, &damaged).unwrap();
        assert_eq!(backlog::read_items(project.path(), false), earlier);
        assert_eq!(backlog::read_items(project.path(), true), earlier);
        assert_eq!(fs::read_to_string(path).unwrap(), damaged);
    }
}

#[test]
fn a_truncated_later_ticket_names_the_corrupt_file_and_preserves_the_earlier_ticket() {
    let state = tempfile::tempdir().unwrap();
    let store = QueueStore::new(state.path());
    let earlier = ticket("earlier", "builder");
    let later = ticket("later", "seer");
    for original in [&earlier, &later] {
        store
            .enqueue(original, "brief", &serde_json::json!({}))
            .unwrap();
    }
    let earlier_path = ticket_path(state.path(), 1, &earlier.task_id);
    let earlier_bytes = fs::read(&earlier_path).unwrap();
    let later_path = ticket_path(state.path(), 2, &later.task_id);
    let mut truncated = fs::read(&later_path).unwrap();
    truncated.truncate(truncated.len() / 2);
    fs::write(&later_path, &truncated).unwrap();
    match store.snapshot().unwrap_err() {
        StoreError::CorruptTicket { path, reason } => {
            assert_eq!(path, later_path);
            assert!(!reason.is_empty());
        }
        error => panic!("expected a named corrupt ticket, got {error}"),
    }
    assert_eq!(fs::read(&earlier_path).unwrap(), earlier_bytes);
    assert_eq!(fs::read(&later_path).unwrap(), truncated);
    fs::remove_file(later_path).unwrap();
    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.waiting.len(), 1);
    assert_eq!(snapshot.waiting[0].ticket, earlier);
    assert_eq!(snapshot.waiting[0].seq, 1);
    assert_eq!(snapshot.waiting[0].position, 1);
}
