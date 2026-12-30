//! Concurrent status snapshot writers must never let an older collection
//! replace a newer published snapshot (card `20261207-b-cfc859`).
//!
//! Every test runs inside `support::Sandbox` with an isolated fake Herdr
//! (`HERDR_BIN_PATH`) and temporary HOME/config/state directories.

// Unix only: its fake programs are shell scripts.
#![cfg(unix)]

#[allow(dead_code)]
mod support;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use support::{assert_code, stderr, stdout, KillOnDrop, Sandbox, HANG_GUARD};
use time::OffsetDateTime;

const EMPTY_AGENTS_JSON: &str = r#"{"result":{"agents":[]}}"#;
const PROBE_AGENT_JSON: &str = r#"{"result":{"agents":[{"pane_id":"w1:p9","name":"neutral-probe-pane","agent_status":"idle"}]}}"#;

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
}

fn write_herdr_script(path: &Path, agents_json: &str, park: Option<(&Path, &Path, &Path)>) {
    let body = match park {
        Some((started, release, root)) => format!(
            "#!/bin/sh\nif [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n  : > \"{started}\"\n  while [ ! -f \"{release}\" ]; do\n    [ -d \"{root}\" ] || exit 1\n    sleep 0.05\n  done\n  printf '%s\\n' '{agents_json}'\n  exit 0\nfi\nexit 1\n",
            started = started.display(),
            release = release.display(),
            root = root.display(),
        ),
        None => format!(
            "#!/bin/sh\nif [ \"$1\" = agent ] && [ \"$2\" = list ]; then\n  printf '%s\\n' '{agents_json}'\n  exit 0\nfi\nexit 1\n",
        ),
    };
    write_executable(path, &body);
}

struct ParkedWriter {
    child: Option<KillOnDrop>,
    started: PathBuf,
    release: PathBuf,
}

impl ParkedWriter {
    fn wait_until_collecting(&mut self) {
        let guard = Instant::now() + HANG_GUARD;
        while !self.started.exists() {
            if self.child.as_mut().expect("child present").has_exited() {
                let output = self
                    .child
                    .take()
                    .expect("child present")
                    .wait_with_output()
                    .expect("wait for early writer exit");
                panic!(
                    "writer exited before parking inside collection\nstdout:\n{}\nstderr:\n{}",
                    stdout(&output),
                    stderr(&output),
                );
            }
            assert!(
                Instant::now() < guard,
                "hang guard: writer neither reached collection nor exited within {HANG_GUARD:?}",
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn release_and_wait(mut self) -> Output {
        fs::write(&self.release, b"").unwrap();
        self.child
            .take()
            .expect("child present")
            .wait_with_output()
            .expect("writer must exit")
    }
}

impl Drop for ParkedWriter {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = fs::write(&self.release, b"");
        }
    }
}

fn spawn_parked_status_writer(
    sandbox: &Sandbox,
    herdr_script: &Path,
    started: PathBuf,
    release: PathBuf,
    trigger: &str,
) -> ParkedWriter {
    let child = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", herdr_script)
        .args(["status", "--json", "--write", "--trigger", trigger])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn parked status writer");
    ParkedWriter {
        child: Some(KillOnDrop::new(child)),
        started,
        release,
    }
}

fn wait_for_next_utc_second(since_unix_sec: i64) {
    let guard = Instant::now() + HANG_GUARD;
    while OffsetDateTime::now_utc().unix_timestamp() <= since_unix_sec {
        assert!(
            Instant::now() < guard,
            "wall clock did not advance past {since_unix_sec}",
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Interleaving test (card `20261207-b-cfc859`): writer A begins collecting
/// first and parks inside Herdr `agent list`; writer B starts later, completes
/// collection without blocking on A, and publishes first; then A resumes and
/// finishes with exit 0 while skipping the replace so `status.json` ends with
/// B's exact content and `generated_at`.
///
/// Revert mutation falsifier: removing `if state.published > generation { return Ok(()); }`
/// in `crates/mv-cli/src/commands/status.rs` (`write_snapshot`) lets writer A
/// overwrite `status.json` with A's older content and `generated_at`, failing
/// the final snapshot assertions below.
#[test]
fn older_writer_that_finishes_last_does_not_overwrite_newer_snapshot() {
    let sandbox = Sandbox::new();
    let snapshot_path = sandbox.root.join("runtime/status/status.json");
    let started = sandbox.root.join("writer-a.started");
    let release = sandbox.root.join("writer-a.release");
    let herdr_a = sandbox.root.join("fake-herdr-a.sh");
    let herdr_b = sandbox.root.join("fake-herdr-b.sh");

    write_herdr_script(
        &herdr_a,
        EMPTY_AGENTS_JSON,
        Some((&started, &release, &sandbox.root)),
    );
    write_herdr_script(&herdr_b, PROBE_AGENT_JSON, None);

    let mut writer_a = spawn_parked_status_writer(&sandbox, &herdr_a, started, release, "command");
    writer_a.wait_until_collecting();
    let a_started_sec = OffsetDateTime::now_utc().unix_timestamp();

    // Advance into the next UTC second so writer B has a strictly newer
    // `generated_at` timestamp than writer A.
    wait_for_next_utc_second(a_started_sec);

    // Writer B starts after A and publishes while A is still parked inside
    // collection (also proving the status-writer lock is not held around
    // collection).
    let output_b = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &herdr_b)
        .args(["status", "--json", "--write", "--trigger", "event"])
        .output()
        .expect("run writer B");
    assert_code(&output_b, 0);
    assert_eq!(fs::read(&snapshot_path).unwrap(), output_b.stdout);
    #[cfg(unix)]
    let inode_after_b = fs::metadata(&snapshot_path).unwrap().ino();

    let output_a = writer_a.release_and_wait();
    assert_code(&output_a, 0);

    let doc_a: Value = serde_json::from_slice(&output_a.stdout).unwrap();
    let doc_b: Value = serde_json::from_slice(&output_b.stdout).unwrap();
    assert_eq!(doc_a["producer"]["trigger"], "command");
    assert_eq!(doc_a["fleet"]["unrecognized"], 0);
    assert_eq!(doc_b["producer"]["trigger"], "event");
    assert_eq!(doc_b["fleet"]["unrecognized"], 1);
    assert_ne!(doc_a["generated_at"], doc_b["generated_at"]);

    let final_bytes = fs::read(&snapshot_path).unwrap();
    let final_doc: Value = serde_json::from_slice(&final_bytes).unwrap();
    assert_eq!(
        final_bytes, output_b.stdout,
        "status.json must retain writer B's snapshot after older writer A finishes",
    );
    assert_eq!(final_doc["generated_at"], doc_b["generated_at"]);
    assert_eq!(final_doc["producer"]["trigger"], "event");
    assert_eq!(final_doc["fleet"]["unrecognized"], 1);
    assert_ne!(final_doc["generated_at"], doc_a["generated_at"]);
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&snapshot_path).unwrap().ino(),
        inode_after_b,
        "skipped older writer must not replace the snapshot inode",
    );
}

/// Positive control: a writer whose collection begins after an earlier
/// snapshot was published still replaces `status.json` with its newer content
/// and `generated_at`.
#[test]
fn newer_writer_replaces_older_snapshot() {
    let sandbox = Sandbox::new();
    let snapshot_path = sandbox.root.join("runtime/status/status.json");
    let herdr_first = sandbox.root.join("fake-herdr-first.sh");
    let herdr_second = sandbox.root.join("fake-herdr-second.sh");

    write_herdr_script(&herdr_first, EMPTY_AGENTS_JSON, None);
    write_herdr_script(&herdr_second, PROBE_AGENT_JSON, None);

    let first = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &herdr_first)
        .args(["status", "--json", "--write", "--trigger", "command"])
        .output()
        .expect("run first writer");
    assert_code(&first, 0);
    assert_eq!(fs::read(&snapshot_path).unwrap(), first.stdout);
    #[cfg(unix)]
    let first_inode = fs::metadata(&snapshot_path).unwrap().ino();
    let first_sec = OffsetDateTime::now_utc().unix_timestamp();

    wait_for_next_utc_second(first_sec);

    let second = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("HERDR_BIN_PATH", &herdr_second)
        .args([
            "status",
            "--json",
            "--write",
            "--trigger",
            "timer",
            "--interval-seconds",
            "30",
        ])
        .output()
        .expect("run second writer");
    assert_code(&second, 0);

    let first_doc: Value = serde_json::from_slice(&first.stdout).unwrap();
    let second_doc: Value = serde_json::from_slice(&second.stdout).unwrap();
    let final_bytes = fs::read(&snapshot_path).unwrap();
    let final_doc: Value = serde_json::from_slice(&final_bytes).unwrap();

    assert_eq!(final_bytes, second.stdout);
    assert_eq!(final_doc["generated_at"], second_doc["generated_at"]);
    assert_ne!(final_doc["generated_at"], first_doc["generated_at"]);
    assert_eq!(final_doc["producer"]["trigger"], "timer");
    assert_eq!(final_doc["producer"]["interval_s"], 30);
    assert_eq!(final_doc["fleet"]["unrecognized"], 1);
    #[cfg(unix)]
    assert_ne!(
        fs::metadata(&snapshot_path).unwrap().ino(),
        first_inode,
        "newer writer must atomically replace the snapshot inode",
    );
}

/// Cross-entrypoint interleaving: a slower `status --write` that began before
/// `sweep --tick` must not overwrite the newer snapshot published by
/// `sweep --tick`.
#[test]
fn older_status_write_does_not_overwrite_newer_sweep_tick_snapshot() {
    let sandbox = Sandbox::new();
    let state_dir = sandbox.root.join("runtime");
    let snapshot_path = state_dir.join("status/status.json");

    // Halt the sandbox fleet so `sweep --tick` skips vendor probes and
    // heartbeats while still refreshing the status snapshot.
    mv_state::halt::write_halt_state(
        &state_dir,
        &mv_state::halt::HaltState {
            halted: true,
            reason: Some("test pause".to_owned()),
            at: Some("2026-12-07T00:00:00+00:00".to_owned()),
        },
    )
    .unwrap();

    let tools = sandbox.root.join("fake-tools");
    fs::create_dir(&tools).unwrap();
    for name in ["docker", "df", "pmset", "ioreg", "lsof"] {
        write_executable(&tools.join(name), "#!/bin/sh\nexit 1\n");
    }
    let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());

    let started = sandbox.root.join("status-a.started");
    let release = sandbox.root.join("status-a.release");
    let herdr_a = sandbox.root.join("fake-herdr-status.sh");
    let herdr_tick = sandbox.root.join("fake-herdr-tick.sh");
    write_herdr_script(
        &herdr_a,
        EMPTY_AGENTS_JSON,
        Some((&started, &release, &sandbox.root)),
    );
    write_herdr_script(&herdr_tick, PROBE_AGENT_JSON, None);

    let mut writer_a = spawn_parked_status_writer(&sandbox, &herdr_a, started, release, "command");
    writer_a.wait_until_collecting();
    let a_started_sec = OffsetDateTime::now_utc().unix_timestamp();

    wait_for_next_utc_second(a_started_sec);

    let tick_output = sandbox
        .command(env!("CARGO_BIN_EXE_multiverse"))
        .env("PATH", &path)
        .env("HERDR_BIN_PATH", &herdr_tick)
        .args(["sweep", "--tick"])
        .output()
        .expect("run sweep --tick");
    assert_code(&tick_output, 0);

    let tick_bytes = fs::read(&snapshot_path).unwrap();
    let tick_doc: Value = serde_json::from_slice(&tick_bytes).unwrap();
    assert_eq!(tick_doc["producer"]["trigger"], "tick");
    assert_eq!(tick_doc["fleet"]["unrecognized"], 1);

    let output_a = writer_a.release_and_wait();
    assert_code(&output_a, 0);

    let doc_a: Value = serde_json::from_slice(&output_a.stdout).unwrap();
    assert_ne!(doc_a["generated_at"], tick_doc["generated_at"]);

    let final_bytes = fs::read(&snapshot_path).unwrap();
    let final_doc: Value = serde_json::from_slice(&final_bytes).unwrap();
    assert_eq!(final_bytes, tick_bytes);
    assert_eq!(final_doc["generated_at"], tick_doc["generated_at"]);
    assert_eq!(final_doc["producer"]["trigger"], "tick");
    assert_eq!(final_doc["fleet"]["unrecognized"], 1);
}
