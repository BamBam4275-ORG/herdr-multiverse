//! Cards `20261229-b-d0ff99` and `20261229-b-c7d521`: `notify` proves what
//! ntfy accepted, names each failure, empties its queue from `sweep --tick`
//! without ringing for an old alert, and uses one place when both the old
//! default folder and the Herdr plugin's exist (card `20261229-b-65bafd`).
//!
//! `curl` is always a fake that is found first, `MULTIVERSE_NTFY_URL` always
//! names a loopback port nothing listens on, and config, state and HOME are
//! the sandbox's own, so nothing here can reach a real ntfy server.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use mv_core::path::join;
use mv_state::notify::{load_outbox, save_outbox, QueuedNotification};
use support::{assert_code, stand_in, stderr, stdout, Sandbox};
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
    program: PathBuf,
}

impl FakeNtfy {
    fn new() -> Self {
        let sandbox = Sandbox::new();
        fs::write(sandbox.root.join("config/ntfy-topic"), TOPIC).unwrap();
        fs::write(sandbox.root.join("config/ntfy-token"), TOKEN).unwrap();
        let dir = sandbox.root.join("fake-curl");
        fs::create_dir(&dir).unwrap();
        #[cfg(unix)]
        let program = PathBuf::from(env!("CARGO_BIN_EXE_multiverse"));
        // Windows looks for `curl` beside the program that starts it, then in
        // its system folder, which has one, and only then on `PATH`.
        #[cfg(windows)]
        let program = dir.join("multiverse.exe");
        #[cfg(windows)]
        fs::copy(env!("CARGO_BIN_EXE_multiverse"), &program).unwrap();
        let fake = Self {
            sandbox,
            dir,
            program,
        };
        fake.answer(ACCEPTED, "200", 0);
        fake
    }

    /// What `curl --write-out '\n%{http_code}'` prints, and its exit code.
    fn answer(&self, body: &str, status: &str, exit: u8) {
        let requests = self.dir.join("requests");
        let rule = serde_json::json!({
            "append": {"path": requests, "text": "request\n"},
            "append_stdin": requests,
            "stdout": format!("{body}\n{status}"),
            "code": exit,
        });
        stand_in(&self.dir, "curl", serde_json::json!([rule]));
    }

    fn command(&self) -> Command {
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path = std::iter::once(self.dir.clone()).chain(std::env::split_paths(&inherited));
        let mut command = self.sandbox.command(&self.program);
        command
            .env("PATH", std::env::join_paths(path).unwrap())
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
    // Windows still finds the curl of its system folder, which fails to connect.
    let named = if cfg!(windows) {
        "no network connection to ntfy"
    } else {
        "curl was not found on PATH"
    };
    assert!(stderr(&output).contains(named), "{}", stderr(&output));
}

/// Make the sandbox's second project the hub, and return its folder.
fn with_hub(ntfy: &FakeNtfy) -> PathBuf {
    let path = ntfy.sandbox.root.join("config/config.toml");
    let config = fs::read_to_string(&path)
        .unwrap()
        .replace("[projects.recipient]", "[projects.multiverse]")
        .replace("sandbox = [\"recipient\"]", "sandbox = [\"multiverse\"]")
        .replace("recipient = [\"sandbox\"]", "multiverse = [\"sandbox\"]");
    fs::write(&path, config).unwrap();
    ntfy.sandbox.recipient.clone()
}

/// The hub's mail about expired alerts. A sweep can mail it other things.
fn expired_mail(hub: &Path) -> Vec<String> {
    mv_state::activity::ProjectLog::open("multiverse", hub)
        .inbox_messages()
        .unwrap()
        .into_iter()
        .map(|message| message.body)
        .filter(|body| body.starts_with("Phone alerts:"))
        .collect()
}

/// Revert that fails it: drop the replay from `sweep --tick`, its limit, its
/// stop after a 429, or the expiry of old alerts.
#[test]
fn a_sweep_tick_empties_the_queue_a_few_at_a_time_and_never_sends_an_old_alert() {
    let ntfy = FakeNtfy::new();
    let hub = with_hub(&ntfy);
    let mut records = vec![queued("old-1", 30), queued("old-2", 40)];
    records.extend((0..7).map(|i| queued(&format!("fresh-{i}"), 2)));
    save_outbox(&ntfy.state().join("notify-outbox.jsonl"), &records).unwrap();

    for idle in [&["sweep"][..], &["sweep", "--tick", "--dry-run"]] {
        assert_code(&ntfy.cli(idle), 0);
        assert_eq!(ntfy.request_count(), 0, "{idle:?} must send nothing");
        assert_eq!(ntfy.waiting().len(), 9, "{idle:?} must expire nothing");
    }

    let output = ntfy.cli(&["sweep", "--tick"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert_eq!(ntfy.request_count(), 5, "{text}");
    for line in [
        "notify queue: 2 older than 24 hours expired, not sent; the hub has one mail about them\n"
            .to_string(),
        format!("notify queue: demo: fresh-0: {SENT}\n"),
        "notify queue: 2 waiting for a later tick\n".to_string(),
    ] {
        assert!(text.contains(&line), "{line:?} not in {text}");
    }
    let requests = ntfy.requests();
    assert!(!requests.contains("old") && !requests.contains("expired"));
    assert_eq!(ntfy.waiting(), ["fresh-5", "fresh-6"]);
    let log = send_log(&ntfy.state());
    assert_eq!(log.lines().count(), 7);
    assert_eq!(log.matches("\"status\": \"expired\"").count(), 2);
    let mail = expired_mail(&hub);
    assert_eq!(mail.len(), 1);
    assert!(mail[0].contains("2 alerts") && mail[0].contains("From: demo."));
    assert!(!mail[0].contains("old-1"), "{}", mail[0]);
    assert_private(&mail[0]);

    ntfy.answer("{}", "429", 0);
    let output = ntfy.cli(&["sweep", "--tick"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert_eq!(ntfy.request_count(), 6, "stop at the first 429: {text}");
    assert!(
        text.contains("fresh-5: queued (ntfy rate limit reached (HTTP 429))"),
        "{text}"
    );
    assert!(!text.contains("expired"), "once is enough: {text}");
    assert_eq!(expired_mail(&hub), mail);
    assert_eq!(ntfy.waiting(), ["fresh-5", "fresh-6"]);
    assert_private(&text);
}

/// Card `20261230-b-af83a3`: a fleet without a topic pushes nothing, but its
/// old alerts expire as with one. Revert that fails it: return from
/// `replay_on_tick` when there is no topic, or replay the young ones too.
#[test]
fn a_tick_without_a_topic_lets_old_alerts_expire_and_pushes_nothing() {
    let ntfy = FakeNtfy::new();
    let hub = with_hub(&ntfy);
    fs::remove_file(ntfy.sandbox.root.join("config/ntfy-topic")).unwrap();
    let outbox = ntfy.state().join("notify-outbox.jsonl");

    // Young alerts only: every tick leaves them alone and says nothing.
    save_outbox(&outbox, &[queued("fresh", 2)]).unwrap();
    let output = ntfy.cli(&["sweep", "--tick"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    assert!(!text.contains("notify queue:"), "{text}");
    assert_eq!(ntfy.waiting(), ["fresh"]);

    let records = [queued("old-1", 30), queued("old-2", 40), queued("fresh", 2)];
    save_outbox(&outbox, &records).unwrap();
    assert_code(&ntfy.cli(&["sweep", "--tick", "--dry-run"]), 0);
    assert_eq!(ntfy.waiting().len(), 3, "a dry run must expire nothing");

    let output = ntfy.cli(&["sweep", "--tick"]);
    assert_code(&output, 0);
    let text = stdout(&output);
    for line in [
        "notify queue: 2 older than 24 hours expired, not sent; the hub has one mail about them\n",
        "notify queue: 1 waiting for an ntfy topic\n",
    ] {
        assert!(text.contains(line), "{line:?} not in {text}");
    }
    assert_private(&text);
    assert_eq!(ntfy.waiting(), ["fresh"]);
    let log = send_log(&ntfy.state());
    assert_eq!(log.lines().count(), 2);
    assert_eq!(log.matches("\"status\": \"expired\"").count(), 2);
    let mail = expired_mail(&hub);
    assert_eq!(mail.len(), 1);
    assert!(mail[0].contains("2 alerts"), "{}", mail[0]);

    // Once is enough.
    let output = ntfy.cli(&["sweep", "--tick"]);
    assert_code(&output, 0);
    assert!(!stdout(&output).contains("notify queue:"));
    assert_eq!(expired_mail(&hub), mail);
    assert_eq!(send_log(&ntfy.state()), log);
    assert_eq!(ntfy.request_count(), 0, "nothing may be pushed");
}

/// Without a hub nobody would hear of an expired alert, so it stays queued and
/// still does not ring. Revert that fails it: expire it anyway, or push it.
#[test]
fn an_old_alert_without_a_hub_to_tell_stays_queued() {
    let ntfy = FakeNtfy::new();
    let records = [queued("old", 30), queued("fresh", 2)];
    save_outbox(&ntfy.state().join("notify-outbox.jsonl"), &records).unwrap();
    let output = ntfy.cli(&["notify", "--flush"]);
    assert_code(&output, 0);
    assert_eq!(
        stdout(&output),
        format!("demo: old: queued\ndemo: fresh: {SENT}\n")
    );
    assert!(stderr(&output).contains("no hub project is configured"));
    assert_eq!(ntfy.waiting(), ["old"]);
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

/// The old default folders and the Herdr plugin's, under the sandbox's HOME.
struct Places {
    old: PathBuf,
    plugin: PathBuf,
    plugin_state: PathBuf,
}

impl Places {
    fn new(ntfy: &FakeNtfy) -> Self {
        let home = ntfy.sandbox.root.join("home");
        Self {
            old: join(&home, ".config/multiverse"),
            plugin: join(&home, ".config/herdr/plugins/config/multiverse"),
            plugin_state: join(&home, ".local/state/herdr/plugins/multiverse"),
        }
    }

    /// Take the old folder's config file away, as the plugin's import does.
    fn retire_old_config(&self) {
        fs::rename(
            self.old.join("config.toml"),
            self.old.join("config.toml.legacy-20261226"),
        )
        .unwrap();
    }
}

/// Run `notify` with nothing in the environment that names a folder.
fn unnamed(ntfy: &FakeNtfy, args: &[&str]) -> Output {
    let output = ntfy
        .command()
        .env_remove("MULTIVERSE_CONFIG")
        .env_remove("MULTIVERSE_STATE_DIR")
        .env_remove("HERDR_PLUGIN_CONFIG_DIR")
        .env_remove("HERDR_PLUGIN_STATE_DIR")
        .args(args)
        .output()
        .unwrap();
    assert_code(&output, 0);
    output
}

const SEND: [&str; 7] = [
    "notify",
    "--project",
    "demo",
    "--title",
    "disk low",
    "--message",
    BODY,
];

/// Cards `20261229-b-c7d521` and `20261229-b-65bafd`: in every combination of
/// the two folders an alert is sent, with one folder's topic and that same
/// place's state. Revert that fails it: refuse to choose while both exist, or
/// resolve the old folder although its `config.toml` is gone.
#[test]
fn an_alert_is_sent_from_one_place_in_every_combination_of_the_folders() {
    // Old config.toml, plugin folder, plugin config.toml; the plugin wins.
    for (old_config, plugin_folder, plugin_config, plugin_wins) in [
        (false, false, false, false),
        (true, false, false, false),
        (false, true, false, true),
        (false, true, true, true),
        (true, true, false, false),
        (true, true, true, true),
    ] {
        let case = format!("{old_config} {plugin_folder} {plugin_config}");
        let ntfy = FakeNtfy::new();
        let places = Places::new(&ntfy);
        if !old_config {
            places.retire_old_config();
        }
        fs::write(places.old.join("ntfy-topic"), "old-topic").unwrap();
        if plugin_folder {
            fs::create_dir_all(&places.plugin).unwrap();
            fs::write(places.plugin.join("ntfy-topic"), "plugin-topic").unwrap();
        }
        if plugin_config {
            fs::write(places.plugin.join("config.toml"), "").unwrap();
        }
        let (topic, config, state, other_state) = if plugin_wins {
            let state = &places.plugin_state;
            ("plugin-topic", &places.plugin, state, &places.old)
        } else {
            let state = &places.old;
            ("old-topic", &places.old, state, &places.plugin_state)
        };

        let output = unnamed(&ntfy, &SEND);
        assert_eq!(stdout(&output), format!("notify: {SENT}\n"), "{case}");
        assert_eq!(ntfy.request_count(), 1, "{case}");
        assert!(ntfy.requests().contains(topic), "{case}");
        assert_eq!(send_log(state).lines().count(), 1, "{case}");
        assert!(state.join("notify-state.json").is_file(), "{case}");
        assert!(!other_state.join("notify-state.json").exists(), "{case}");
        let error = stderr(&output);
        if plugin_folder {
            for folder in [config, state] {
                assert!(error.contains(&folder.display().to_string()), "{error}");
            }
        }
        assert!(!error.contains(topic), "{case}: the topic leaked");
    }
}

/// Card `20261229-b-65bafd`: when the chosen folder has no usable topic the
/// alert is queued there with the reason named, and the flush that comes once
/// there is a topic finds it. Revert that fails it: drop `unusable_topic`, or
/// give send and flush different folders.
#[test]
fn an_alert_without_a_usable_topic_is_named_and_waits_where_the_flush_looks() {
    let ntfy = FakeNtfy::new();
    let places = Places::new(&ntfy);
    fs::create_dir_all(&places.plugin).unwrap();
    fs::write(places.plugin.join("config.toml"), "").unwrap();
    // The place that lost is never asked, although it has a topic.
    fs::write(places.old.join("ntfy-topic"), "old-topic").unwrap();
    let topic = places.plugin.join("ntfy-topic");

    for (index, (content, reason)) in [
        (None, "there is no such file"),
        (Some(" \n"), "the file is empty"),
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(content) = content {
            fs::write(&topic, content).unwrap();
        }
        let project = format!("demo-{index}");
        let mut args = SEND;
        args[2] = &project;
        let output = unnamed(&ntfy, &args);
        assert_eq!(stdout(&output), "notify: queued\n");
        let named = format!("no usable ntfy topic in {}: {reason}", topic.display());
        assert!(stderr(&output).contains(&named), "{}", stderr(&output));
        assert_eq!(ntfy.request_count(), 0);
        let queue = places.plugin_state.join("notify-outbox.jsonl");
        assert_eq!(load_outbox(&queue).unwrap().len(), index + 1);
    }

    fs::write(&topic, TOPIC).unwrap();
    let output = unnamed(&ntfy, &["notify", "--flush"]);
    assert_eq!(stdout(&output).matches(SENT).count(), 2);
    assert_eq!(ntfy.request_count(), 2);
    assert_private(&stderr(&output));
}

/// A hub without a `path` lives in the state folder, so the mail about expired
/// alerts must go to the one the alerts came from. Revert that fails it: use
/// the path the config loader gives the hub.
#[test]
fn expired_alerts_in_the_plugin_folder_are_mailed_to_the_hub_there() {
    let ntfy = FakeNtfy::new();
    let places = Places::new(&ntfy);
    let hub = places.plugin_state.join("home");
    fs::create_dir_all(&places.plugin).unwrap();
    fs::create_dir_all(&hub).unwrap();
    fs::write(
        places.plugin.join("config.toml"),
        "[projects.multiverse]\nshort = \"mv\"\n",
    )
    .unwrap();
    fs::write(places.plugin.join("ntfy-topic"), TOPIC).unwrap();
    let queue = places.plugin_state.join("notify-outbox.jsonl");
    save_outbox(&queue, &[queued("old", 30)]).unwrap();

    let output = unnamed(&ntfy, &["notify", "--flush"]);
    assert_eq!(stdout(&output), "demo: old: expired, not sent\n");
    assert_eq!(ntfy.request_count(), 0);
    assert_eq!(expired_mail(&hub).len(), 1);
    assert!(!queue.exists());
}
