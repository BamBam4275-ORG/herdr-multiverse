//! Cards `20261229-b-d0ff99` and `20261229-b-c7d521`: `notify` proves what
//! ntfy accepted, names each failure, empties its queue from `sweep --tick`,
//! and follows the fleet to the Herdr plugin folders.
//!
//! `curl` is always a fake first on `PATH`, `MULTIVERSE_NTFY_URL` always
//! names a loopback port nothing listens on, and config, state and HOME are
//! the sandbox's own, so nothing here can reach a real ntfy server.

#[allow(dead_code)]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use mv_state::notify::{load_outbox, save_outbox, QueuedNotification};
use support::{assert_code, stderr, stdout, Sandbox};
use time::{Duration, OffsetDateTime};

const TOPIC: &str = "private-topic-6f1c";
const TOKEN: &str = "private-token-6f1c";
const BODY: &str = "private body text";
const ACCEPTED: &str =
    r#"{"id":"hwQ2YpKdmg","time":1798578000,"event":"message","topic":"private-topic-6f1c"}"#;
const SENT: &str = "sent id=hwQ2YpKdmg time=2026-12-29T21:00:00+00:00 status=200";

/// A sandbox with a topic, a token, and a `curl` that logs what it was asked
/// and answers what [`FakeNtfy::answer`] last set.
struct FakeNtfy {
    sandbox: Sandbox,
    dir: PathBuf,
}

impl FakeNtfy {
    fn new() -> Self {
        let sandbox = Sandbox::new();
        fs::write(sandbox.root.join("config/ntfy-topic"), TOPIC).unwrap();
        fs::write(sandbox.root.join("config/ntfy-token"), TOKEN).unwrap();
        let dir = sandbox.root.join("fake-curl");
        fs::create_dir(&dir).unwrap();
        let curl = dir.join("curl");
        fs::write(
            &curl,
            format!(
                "#!/bin/sh\ncd '{}' || exit 99\n{{ echo request; cat; }} >> requests\n\
                 cat reply\nexit \"$(cat exit)\"\n",
                dir.display()
            ),
        )
        .unwrap();
        // The fake must be executable to be found on PATH.
        fs::set_permissions(&curl, fs::Permissions::from_mode(0o700)).unwrap();
        let fake = Self { sandbox, dir };
        fake.answer(ACCEPTED, "200", 0);
        fake
    }

    /// What `curl --write-out '\n%{http_code}'` prints, and its exit code.
    fn answer(&self, body: &str, status: &str, exit: i32) {
        fs::write(self.dir.join("reply"), format!("{body}\n{status}")).unwrap();
        fs::write(self.dir.join("exit"), exit.to_string()).unwrap();
    }

    fn command(&self) -> Command {
        let mut path = self.dir.clone().into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let mut command = self.sandbox.command(env!("CARGO_BIN_EXE_multiverse"));
        command
            .env("PATH", path)
            .env("MULTIVERSE_NTFY_URL", "http://127.0.0.1:1");
        command
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn send(&self, project: &str) -> Output {
        let output = self.cli(&[
            "notify",
            "--project",
            project,
            "--title",
            "disk low",
            "--message",
            BODY,
        ]);
        assert_code(&output, 0);
        output
    }

    fn requests(&self) -> String {
        fs::read_to_string(self.dir.join("requests")).unwrap_or_default()
    }

    fn request_count(&self) -> usize {
        self.requests()
            .lines()
            .filter(|line| *line == "request")
            .count()
    }

    fn state(&self) -> PathBuf {
        self.sandbox.root.join("runtime")
    }

    fn waiting(&self) -> Vec<String> {
        load_outbox(&self.state().join("notify-outbox.jsonl"))
            .unwrap()
            .into_iter()
            .map(|record| record.title)
            .collect()
    }
}

fn assert_private(text: &str) {
    for private in [TOPIC, TOKEN, BODY] {
        assert!(!text.contains(private), "{private:?} leaked: {text}");
    }
}

fn queued(title: &str, hours: i64) -> QueuedNotification {
    QueuedNotification {
        project: "demo".to_string(),
        title: title.to_string(),
        message: BODY.to_string(),
        priority: "urgent".to_string(),
        dedup_key: None,
        queued_at: mv_core::time::format_seconds_utc(
            OffsetDateTime::now_utc() - Duration::hours(hours),
        ),
        kind: None,
        subject: None,
        tags: Vec::new(),
        episode_key: None,
        episode_state: None,
        extra: Default::default(),
    }
}

fn send_log(state: &Path) -> String {
    fs::read_to_string(state.join("notify-sent.jsonl")).unwrap_or_default()
}

/// Revert that fails it: discard `curl`'s output, as before.
#[test]
fn a_send_prints_and_keeps_the_servers_proof_and_nothing_private() {
    let ntfy = FakeNtfy::new();
    let output = ntfy.send("demo");
    assert_eq!(stdout(&output), format!("notify: {SENT}\n"));
    assert!(ntfy.requests().contains(TOPIC), "the fake was asked");

    let log = send_log(&ntfy.state());
    assert_eq!(
        log,
        "{\"id\": \"hwQ2YpKdmg\", \"project\": \"demo\", \"status\": 200, \
         \"time\": \"2026-12-29T21:00:00+00:00\", \"title\": \"disk low\"}\n"
    );
    assert_private(&log);
    assert_private(&stdout(&output));
    assert_private(&stderr(&output));
}

/// Revert that fails it: queue a 2xx that has no id.
#[test]
fn an_accepted_alert_without_an_id_is_never_sent_twice() {
    let ntfy = FakeNtfy::new();
    ntfy.answer("<html>ok</html>", "200", 0);
    let output = ntfy.send("demo");
    let text = stdout(&output);
    assert!(text.starts_with("notify: accepted, no id "), "{text}");
    assert!(ntfy.waiting().is_empty());
    assert_code(&ntfy.cli(&["notify", "--flush"]), 0);
    assert_eq!(ntfy.request_count(), 1);
    assert!(send_log(&ntfy.state()).contains("\"id\": null"));
}

/// Revert that fails it: one message for every failure.
#[test]
fn each_failure_is_named_and_the_alert_is_queued() {
    let ntfy = FakeNtfy::new();
    let daily = r#"{"code":42908,"http":429,"error":"limit reached"}"#;
    let cases = [
        (daily, "429", 0, "daily message limit reached"),
        ("{}", "429", 0, "rate limit reached"),
        ("{}", "401", 0, "refused the request (HTTP 401)"),
        ("{}", "403", 0, "refused the request (HTTP 403)"),
        ("", "502", 0, "server error (HTTP 502)"),
        ("", "000", 28, "timed out"),
        ("", "000", 6, "no network connection"),
    ];
    for (index, (body, status, exit, named)) in cases.into_iter().enumerate() {
        ntfy.answer(body, status, exit);
        let output = ntfy.send(&format!("demo-{index}"));
        assert_eq!(stdout(&output), "notify: queued\n");
        let error = stderr(&output);
        assert!(error.contains(named), "{named:?} not in {error}");
        assert!(error.contains("queued to outbox"), "{error}");
        assert_eq!(ntfy.waiting().len(), index + 1);
    }
    assert!(send_log(&ntfy.state()).is_empty());

    let output = ntfy.sandbox.cli_without_curl(&[
        "notify",
        "--project",
        "no-curl",
        "--title",
        "disk low",
        "--message",
        BODY,
    ]);
    assert_code(&output, 0);
    assert!(stderr(&output).contains("curl was not found on PATH"));
}

/// Revert that fails it: drop the replay from `sweep --tick`, its limit, or
/// its stop after a 429.
#[test]
fn a_sweep_tick_empties_the_queue_a_few_at_a_time() {
    let ntfy = FakeNtfy::new();
    let mut records = vec![queued("old-1", 30), queued("old-2", 40)];
    records.extend((0..6).map(|i| queued(&format!("fresh-{i}"), 2)));
    save_outbox(&ntfy.state().join("notify-outbox.jsonl"), &records).unwrap();

    for idle in [&["sweep"][..], &["sweep", "--tick", "--dry-run"]] {
        assert_code(&ntfy.cli(idle), 0);
        assert_eq!(ntfy.request_count(), 0, "{idle:?} must send nothing");
    }

    let output = ntfy.cli(&["sweep", "--tick"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert_eq!(ntfy.request_count(), 5, "{text}");
    for line in [
        format!("notify queue: fleet: 2 older notices not sent individually: {SENT}\n"),
        format!("notify queue: demo: fresh-0: {SENT}\n"),
        "notify queue: 2 waiting for a later tick\n".to_string(),
    ] {
        assert!(text.contains(&line), "{line:?} not in {text}");
    }
    assert!(!ntfy.requests().contains("old-1"), "old alerts ring once");
    assert_eq!(ntfy.waiting(), ["fresh-4", "fresh-5"]);
    assert_eq!(send_log(&ntfy.state()).lines().count(), 5);

    ntfy.answer("{}", "429", 0);
    let output = ntfy.cli(&["sweep", "--tick"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert_eq!(ntfy.request_count(), 6, "stop at the first 429: {text}");
    assert!(
        text.contains("fresh-4: queued (ntfy rate limit reached (HTTP 429))"),
        "{text}"
    );
    assert_eq!(ntfy.waiting(), ["fresh-4", "fresh-5"]);
    assert_private(&text);
}

/// Revert that fails it: remove `--check`, or let it send or write.
#[test]
fn check_reads_what_ntfy_holds_and_changes_nothing() {
    let ntfy = FakeNtfy::new();
    // One answer serves both questions: it is a message and an account.
    ntfy.answer(
        r#"{"id":"a1","time":1798578000,"event":"message","topic":"private-topic-6f1c","title":"disk low","message":"private body text","priority":4,"stats":{"messages_remaining":17},"limits":{"messages":250}}"#,
        "200",
        0,
    );
    let state = ntfy.state();
    let before = fs::read_dir(&state).unwrap().count();
    let output = ntfy.cli(&["notify", "--check"]);
    assert_code(&output, 0);
    assert_eq!(
        stdout(&output),
        "messages ntfy holds for this topic: 1\n  \
         2026-12-29T21:00:00+00:00  high     disk low\n\
         messages left today: 17 of 250\n"
    );
    assert_private(&stderr(&output));
    assert!(!ntfy.requests().contains("data-binary"), "nothing is sent");
    assert_eq!(fs::read_dir(&state).unwrap().count(), before);

    assert_code(&ntfy.cli(&["notify", "--check", "--flush"]), 2);
}

/// Card `20261229-b-c7d521`. Revert that fails it: resolve the old folder
/// although its `config.toml` is gone.
#[test]
fn a_missing_default_config_moves_notify_to_the_plugin_folders() {
    let ntfy = FakeNtfy::new();
    let home = ntfy.sandbox.root.join("home");
    let old = home.join(".config/multiverse");
    let plugin = home.join(".config/herdr/plugins/config/multiverse");
    let plugin_state = home.join(".local/state/herdr/plugins/multiverse");
    fs::rename(
        old.join("config.toml"),
        old.join("config.toml.legacy-20261226"),
    )
    .unwrap();
    fs::write(old.join("ntfy-topic"), "old-topic").unwrap();
    fs::create_dir_all(&plugin).unwrap();
    fs::write(plugin.join("ntfy-topic"), TOPIC).unwrap();

    let output = ntfy
        .command()
        .env_remove("MULTIVERSE_CONFIG")
        .env_remove("MULTIVERSE_STATE_DIR")
        .env_remove("HERDR_PLUGIN_CONFIG_DIR")
        .env_remove("HERDR_PLUGIN_STATE_DIR")
        .args([
            "notify",
            "--project",
            "demo",
            "--title",
            "disk low",
            "--message",
            BODY,
        ])
        .output()
        .unwrap();
    assert_code(&output, 0);
    assert_eq!(stdout(&output), format!("notify: {SENT}\n"));
    let error = stderr(&output);
    for folder in [&plugin, &plugin_state] {
        assert!(error.contains(&folder.display().to_string()), "{error}");
    }
    assert_private(&error);
    let requests = ntfy.requests();
    assert!(requests.contains(TOPIC) && !requests.contains("old-topic"));
    assert_eq!(send_log(&plugin_state).lines().count(), 1);
    assert!(plugin_state.join("notify-state.json").is_file());
    assert!(!old.join("notify-state.json").exists());
}
