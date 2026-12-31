//! Activity mail, worktree maintenance and account readings against the built
//! CLI in an isolated sandbox. No test here starts an agent. Unix-only cases
//! below need mode bits, symlinks or shared-build cleanup refused on Windows.
//!
//! Run with `cargo test -p mv-cli --test activity_worktrees_accounts --locked`.

#[allow(dead_code)]
mod support;

use std::fs;
use std::path::{Path, PathBuf};

use mv_core::path::join;
use support::{assert_code, stderr, stdout, Sandbox};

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
    let log_path = sandbox.recipient.join(".multiverse").join("routing.log");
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
    assert!(!sandbox
        .project
        .join(".multiverse")
        .join("routing.log")
        .exists());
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
    let marker_path = sandbox
        .project
        .join(".multiverse")
        .join("activity.lastseen");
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
    let log =
        fs::read_to_string(sandbox.recipient.join(".multiverse").join("routing.log")).unwrap();
    assert!(log.contains("Ready for review"), "{log}");
}

// Reuse the recipient directory as the configured hub, keeping all paths
// canonical through Sandbox and all commands on its isolated HOME/state.
fn activity_recipient_is_hub(sandbox: &Sandbox) {
    let path = sandbox.root.join("config").join("config.toml");
    let config = fs::read_to_string(&path)
        .unwrap()
        .replace("[projects.recipient]", "[projects.multiverse]")
        .replace("sandbox = [\"recipient\"]", "sandbox = [\"multiverse\"]")
        .replace("recipient = [\"sandbox\"]", "multiverse = [\"sandbox\"]");
    fs::write(&path, config).unwrap();
    assert_code(&sandbox.cli(&["projects"]), 0);
}

/// Card `20261115-b-51cb75`: `send --ask` must still land the post when the
/// notify hook (`curl`) cannot be found on `PATH` — a warning names what
/// failed, the post is unaffected, and the command still exits 0.
#[test]
fn activity_send_ask_delivers_and_warns_when_the_notify_hook_binary_is_missing() {
    let sandbox = Sandbox::new();
    activity_recipient_is_hub(&sandbox);
    fs::write(
        sandbox.root.join("config").join("ntfy-topic"),
        "ask-alerts\n",
    )
    .unwrap();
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
        mv_state::notify::load_outbox(&sandbox.root.join("runtime").join("notify-outbox.jsonl"))
            .unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued[0].message,
        "sandbox has an ask waiting in the hub's mail."
    );
    assert!(!queued[0].message.contains("is anyone around to help?"));
    let log = fs::read_to_string(
        sandbox
            .recipient
            .join(".multiverse")
            .join("mail")
            .join("routing.log"),
    )
    .unwrap();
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
        mv_state::notify::load_outbox(&sandbox.root.join("runtime").join("notify-outbox.jsonl"))
            .unwrap();
    assert_eq!(queued.len(), 1);
    assert!(!queued[0].message.contains("can you take a look?"));
}

#[test]
fn activity_send_ask_between_projects_never_attempts_a_phone_alert() {
    let sandbox = Sandbox::new();
    fs::write(
        sandbox.root.join("config").join("ntfy-topic"),
        "ask-alerts\n",
    )
    .unwrap();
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
    assert!(!sandbox
        .root
        .join("runtime")
        .join("notify-state.json")
        .exists());
    assert!(!sandbox
        .root
        .join("runtime")
        .join("notify-outbox.jsonl")
        .exists());
    let log =
        fs::read_to_string(sandbox.recipient.join(".multiverse").join("routing.log")).unwrap();
    assert!(log.contains("please review the card"));
    assert!(log.contains("ask=1"));
}

#[test]
fn activity_hub_ask_survives_notification_state_failure() {
    let sandbox = Sandbox::new();
    activity_recipient_is_hub(&sandbox);
    fs::write(
        sandbox.root.join("config").join("ntfy-topic"),
        "ask-alerts\n",
    )
    .unwrap();
    // A directory is unreadable as a state file even when tests run as root.
    fs::create_dir(sandbox.root.join("runtime").join("notify-state.json")).unwrap();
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
    let log = fs::read_to_string(
        sandbox
            .recipient
            .join(".multiverse")
            .join("mail")
            .join("routing.log"),
    )
    .unwrap();
    assert!(log.contains("please check the failed alert"));
    assert!(log.contains("ask=1"));
}

#[test]
fn activity_hub_ask_burst_lands_every_ask_and_queues_only_one_alert() {
    let sandbox = Sandbox::new();
    activity_recipient_is_hub(&sandbox);
    fs::write(
        sandbox.root.join("config").join("ntfy-topic"),
        "ask-alerts\n",
    )
    .unwrap();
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
        mv_state::notify::load_outbox(&sandbox.root.join("runtime").join("notify-outbox.jsonl"))
            .unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(
        queued[0].message,
        "sandbox has an ask waiting in the hub's mail."
    );
    assert_eq!(queued[0].dedup_key.as_deref(), Some("hub-ask:sandbox"));
    let log = fs::read_to_string(
        sandbox
            .recipient
            .join(".multiverse")
            .join("mail")
            .join("routing.log"),
    )
    .unwrap();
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
    let holder =
        fs::read_to_string(sandbox.project.join(".multiverse").join("routing.log")).unwrap();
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
    let log_path = sandbox.recipient.join(".multiverse").join("routing.log");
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
    assert!(!sandbox
        .project
        .join(".multiverse")
        .join("routing.log")
        .exists());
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
    let holder =
        fs::read_to_string(sandbox.project.join(".multiverse").join("routing.log")).unwrap();
    assert!(holder.contains("event=close"), "{holder}");
    let asker =
        fs::read_to_string(sandbox.recipient.join(".multiverse").join("routing.log")).unwrap();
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
    let config_path = sandbox.root.join("config").join("config.toml");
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
        sandbox
            .root
            .join("home")
            .join(".config")
            .join("multiverse")
            .join("config.toml"),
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
    assert!(!hub
        .join(".multiverse")
        .join("mail")
        .join("routing.log")
        .exists());
    assert!(!hub.join(".multiverse").join("routing.log").exists());

    let qualified = sandbox.cli_in(&hub, &["activity", "reply", "sandbox#1", "seat-a"]);
    assert_code(&qualified, 0);
    assert!(
        stdout(&qualified).contains("replied to multiverse as seq 1, relayed on behalf of sandbox"),
        "the hub composed this reply itself, on sandbox's behalf — its own \
         stdout must say so: {:?}",
        stdout(&qualified)
    );
    let hub_log =
        fs::read_to_string(hub.join(".multiverse").join("mail").join("routing.log")).unwrap();
    assert!(
        hub_log.contains("from=sandbox") && hub_log.contains("seat-a"),
        "the reply must land where the asker (the hub) reads it: {hub_log}"
    );
    assert!(
        hub_log.contains("relayed_by=multiverse"),
        "the hub, not sandbox, actually wrote this reply's words — the stored \
         line must say so (card `20261116-b-57998b` finding 2): {hub_log}"
    );
    let holder_log =
        fs::read_to_string(sandbox.project.join(".multiverse").join("routing.log")).unwrap();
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
    let config_path = sandbox.root.join("config").join("config.toml");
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
        !sandbox
            .recipient
            .join(".multiverse")
            .join("routing.log")
            .exists(),
        "a refused relay must write nothing into the asker's own log"
    );
    let holder_log =
        fs::read_to_string(sandbox.project.join(".multiverse").join("routing.log")).unwrap();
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
        let hub_log =
            fs::read_to_string(hub.join(".multiverse").join("mail").join("routing.log")).unwrap();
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
            fs::read_to_string(sandbox.project.join(".multiverse").join("routing.log")).unwrap();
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
        !sandbox
            .recipient
            .join(".multiverse")
            .join("routing.log")
            .exists(),
        "nothing must be written into the uninvolved caller's own log"
    );
    assert!(
        !hub.join(".multiverse")
            .join("mail")
            .join("routing.log")
            .exists()
            && !hub.join(".multiverse").join("routing.log").exists(),
        "nothing must be written into the asker's log"
    );
    let holder_log =
        fs::read_to_string(sandbox.project.join(".multiverse").join("routing.log")).unwrap();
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
    let config_path = sandbox.root.join("config").join("config.toml");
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
            !root.join(".multiverse").join("routing.log").exists(),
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
        sandbox.root.join("runtime").join("halt"),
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
    let hub_log =
        fs::read_to_string(hub.join(".multiverse").join("mail").join("routing.log")).unwrap();
    assert!(
        hub_log.contains("from=sandbox")
            && hub_log.contains("re=1")
            && hub_log.contains("all clear"),
        "{hub_log}"
    );
    let sandbox_log =
        fs::read_to_string(sandbox.project.join(".multiverse").join("routing.log")).unwrap();
    assert!(
        sandbox_log.contains("event=close"),
        "sandbox's own ask must be closed by its reply: {sandbox_log}"
    );

    // `recipient` never replied: its ask stays open, both in its own log
    // and as seen on a fresh peek.
    let recipient_log =
        fs::read_to_string(sandbox.recipient.join(".multiverse").join("routing.log")).unwrap();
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
    assert!(!sandbox
        .project
        .join(".multiverse")
        .join("activity.cursor")
        .exists());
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
        .join(".multiverse")
        .join("tasks")
        .join("20260101-seer-dddddd");
    fs::create_dir_all(&assessor).unwrap();
    fs::write(assessor.join("result.md"), "Assessment finished\n").unwrap();
    fs::write(assessor.join("retire"), format!("assessed {unique_tip}\n")).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(assessor.join("retire"))
        .unwrap()
        .set_times(
            fs::FileTimes::new()
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2)),
        )
        .unwrap();
    let log = sandbox.project.join(".multiverse").join("routing.log");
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
        .join(".git")
        .join("refs")
        .join("heads")
        .join(merged_branch)
        .exists());
    assert_eq!(
        worktree_git(&sandbox, &["rev-parse", "refs/multiverse/archive/patch"]),
        patch_tip
    );
    assert!(!sandbox
        .project
        .join(".git")
        .join("refs")
        .join("heads")
        .join("multiverse")
        .join("patch")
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
        .join(".git")
        .join("refs")
        .join("heads")
        .join("multiverse")
        .join("unrecorded")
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
        let ignored = lane.path.join("ignored").join("only-copy");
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
        sandbox.project.join(".multiverse").join("routing.log"),
        format!("2026-12-20T00:00:00+00:00\tevent=result\ttask={task}\tstatus=done\n"),
    )
    .unwrap();
    let state = sandbox.root.join("runtime");
    let guard = mv_engine::runner::lane_guard_task_dir(&state, &sandbox.project, task).unwrap();
    let sibling =
        mv_engine::runner::lane_guard_task_dir(&state, &sandbox.project, "sibling").unwrap();
    for path in [&guard, &sibling] {
        fs::create_dir_all(path.join("guard-bin")).unwrap();
        fs::write(path.join("guard-bin").join("wrapper"), "guard").unwrap();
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
        fs::read_to_string(sibling.join("guard-bin").join("wrapper")).unwrap(),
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
        sandbox.project.join(".multiverse").join("routing.log"),
        format!("2026-12-29T00:00:00+00:00\tevent=result\ttask={pruned}\tstatus=done\n"),
    )
    .unwrap();
    let project = sandbox.project.canonicalize().unwrap();
    let lanes = project.join(".multiverse").join("worktrees");
    let vendor = mv_core::test_support::private_tempdir();
    let vendor = vendor.path().canonicalize().unwrap();
    let store = vendor.join("config.toml");
    let entry = |path: &std::path::Path| {
        format!(
            "\n[projects.{}]\ntrust_level = \"trusted\"\n",
            serde_json::to_string(&path.display().to_string()).unwrap()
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
    // Windows replaces only a store that is private.
    mv_core::atomic::create_owner_read_write_only(&store, before.as_bytes()).unwrap();
    let broken = vendor.join("broken");
    fs::create_dir(&broken).unwrap();
    mv_core::atomic::create_owner_read_write_only(&broken.join("config.toml"), b"not [ valid")
        .unwrap();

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

// Unix only: Unix symlink fixture; Windows junction guards have mv-state coverage.
#[cfg(unix)]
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
            sandbox.project.join(".multiverse").join("routing.log"),
            format!("2026-12-20T00:00:00+00:00\tevent=result\ttask={task}\tstatus=done\n"),
        )
        .unwrap();
        let state = sandbox.root.join("runtime");
        let guard = mv_engine::runner::lane_guard_task_dir(&state, &sandbox.project, task).unwrap();
        fs::create_dir_all(guard.join("guard-bin")).unwrap();
        fs::write(guard.join("guard-bin").join("wrapper"), "untouched").unwrap();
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
                fs::read_to_string(guard.join("guard-bin").join("wrapper")).unwrap(),
                "untouched"
            );
        }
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
    let task_dir = lane.path.join(".multiverse").join("tasks").join(task);
    fs::create_dir_all(&task_dir).unwrap();
    fs::write(task_dir.join("status"), "done\n").unwrap();
    let path = sandbox.project.to_str().unwrap();

    let rescue = sandbox.cli(&["worktrees", path, "--rescue", "--yes"]);
    assert_code(&rescue, 0);
    // The project's copy `--rescue` just made: that status now wins.
    let missing = format!(
        "{}{} is missing",
        std::path::MAIN_SEPARATOR,
        join(Path::new(".multiverse"), "tasks")
            .join(task)
            .join("result.md")
            .display()
    );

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
// Unix only: Windows deliberately keeps shared build directories outside a lane.
#[cfg(unix)]
#[test]
fn worktrees_prune_frees_an_orphaned_build_dir_only_with_yes() {
    let sandbox = Sandbox::new();
    let cargo_home = sandbox.root.join("cargo-home");
    fs::create_dir_all(sandbox.project.join(".cargo")).unwrap();
    fs::write(
        sandbox.project.join(".cargo").join("config.toml"),
        "[build]\nbuild-dir = \"{cargo-cache-home}/shared-build/{workspace-path-hash}\"\n",
    )
    .unwrap();
    // A dead workspace's own dep-info, under the real two-level
    // `<bucket>/<leaf>` hash-dir shape, naming only a path now gone.
    let vanished = sandbox.root.join("vanished-workspace");
    let orphan = cargo_home
        .join("shared-build")
        .join("2a")
        .join("00000000000009");
    fs::create_dir_all(orphan.join("debug").join("deps")).unwrap();
    fs::write(
        orphan.join("debug").join("deps").join("fixture.d"),
        format!("{}/src/lib.rs\n", vanished.display()),
    )
    .unwrap();
    fs::write(
        orphan.join("debug").join("deps").join("artifact"),
        vec![0u8; 4096],
    )
    .unwrap();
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
        sandbox.project.join(".cargo").join("config.toml"),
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
        .join("cargo-home")
        .join("shared-build")
        .join("3b")
        .join("00000000000013");
    fs::create_dir_all(build_dir.join("debug").join("deps")).unwrap();
    // rustc's dep-info escapes each space in a path as `\ `; the sandbox
    // project path has spaces (card `20261119-b-087c6c`).
    fs::write(
        build_dir.join("debug").join("deps").join("fixture.d"),
        format!(
            "{}\n",
            join(&lane.path, "src/lib.rs")
                .display()
                .to_string()
                .replace(' ', "\\ ")
        ),
    )
    .unwrap();
    fs::write(
        build_dir.join("debug").join("deps").join("artifact"),
        vec![0u8; 4096],
    )
    .unwrap();
    build_dir
}

/// Card `20261119-b-c3f9f5`: the orphaned shared-build sweep used to report a
/// lane's hash dir a second time in the same run. Each hash dir is now
/// reported once, in the plan and in the run that frees it.
// Unix only: Windows deliberately keeps shared build directories outside a lane.
#[cfg(unix)]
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
    let shared_root = sandbox.root.join("cargo-home").join("shared-build");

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
// Unix only: Unix dep-info paths; Windows deliberately keeps shared build directories.
#[cfg(unix)]
#[test]
fn worktrees_prune_says_it_kept_a_lanes_resolved_build_dir_without_naming_the_shared_root() {
    let sandbox = Sandbox::new();
    let build_dir = lane_with_build_dir(&sandbox);
    let project = fs::canonicalize(&sandbox.project).unwrap();
    fs::write(
        build_dir.join("debug").join("deps").join("main.d"),
        format!(
            "{}/src/lib.rs\n",
            project.display().to_string().replace(' ', "\\ ")
        ),
    )
    .unwrap();
    let shared_root = sandbox.root.join("cargo-home").join("shared-build");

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
#[cfg(unix)]
struct ReadOnlyDir(PathBuf);
#[cfg(unix)]
impl ReadOnlyDir {
    fn new(dir: PathBuf) -> Self {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        Self(dir)
    }
}
#[cfg(unix)]
impl Drop for ReadOnlyDir {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

/// Card `20261119-b-a9f95f`, item 4: an orphaned shared-build hash dir
/// that `--prune --yes` fails to delete is printed as kept with the
/// reason, never as freed bytes that are still on disk.
// Unix only: Unix mode-bit refusal; Windows deliberately keeps shared build directories.
#[cfg(unix)]
#[test]
fn worktrees_prune_reports_an_orphaned_build_dir_it_failed_to_delete_as_kept() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(sandbox.project.join(".cargo")).unwrap();
    fs::write(
        sandbox.project.join(".cargo").join("config.toml"),
        "[build]\nbuild-dir = \"{cargo-cache-home}/shared-build/{workspace-path-hash}\"\n",
    )
    .unwrap();
    let vanished = sandbox.root.join("vanished-workspace");
    let orphan = sandbox
        .root
        .join("cargo-home")
        .join("shared-build")
        .join("2a")
        .join("00000000000009");
    fs::create_dir_all(orphan.join("debug").join("deps")).unwrap();
    fs::write(
        orphan.join("debug").join("deps").join("fixture.d"),
        format!(
            "{}/src/lib.rs\n",
            vanished.display().to_string().replace(' ', "\\ ")
        ),
    )
    .unwrap();
    let deps = orphan.join("debug").join("deps");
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
    assert!(orphan.join("debug").join("deps").join("fixture.d").exists());
}

/// Card `20261119-b-73759c`'s `--deep` half: a redundant
/// `.multiverse/worktree-state/` quarantine copy is only previewed
/// ("would remove") by `--prune --deep` without `--yes`.
#[test]
fn worktrees_prune_deep_removes_a_quarantine_copy_only_with_yes() {
    let sandbox = Sandbox::new();
    let state = sandbox.project.join(".multiverse");
    let copy = state.join("worktree-state").join("20260101-builder-aaaaaa");
    for root in [&state, &copy] {
        fs::create_dir_all(root.join("tasks").join("20260101-builder-aaaaaa")).unwrap();
        fs::write(
            root.join("tasks")
                .join("20260101-builder-aaaaaa")
                .join("status"),
            "done\n",
        )
        .unwrap();
    }
    let path = sandbox.project.to_str().unwrap();

    let unconfirmed = sandbox.cli(&["worktrees", path, "--prune", "--deep"]);
    assert_code(&unconfirmed, 0);
    let out = stdout(&unconfirmed);
    assert!(
        out.contains(&format!(
            "deep would remove {}",
            join(
                Path::new(".multiverse"),
                "worktree-state/20260101-builder-aaaaaa"
            )
            .display()
        )),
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
    let file = state
        .join("evidence")
        .join("20260101-builder-aaaaaa-failed-to-start.txt");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "reason: start-error\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&file)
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
    fs::write(
        sandbox.project.join(".multiverse").join("routing.log"),
        results,
    )
    .unwrap();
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
    fs::create_dir_all(project.join(".git").join("info")).unwrap();
    fs::write(
        project.join(".git").join("info").join("exclude"),
        "local.env\nprivate/\n",
    )
    .unwrap();

    let report = join(Path::new(".multiverse"), "tasks")
        .join(LANE_A)
        .join("result.md");
    fs::create_dir_all(lanes[0].join(&report).parent().unwrap()).unwrap();
    fs::write(lanes[0].join(&report), "finding\n").unwrap();
    fs::create_dir(lanes[0].join("private")).unwrap();
    for file in ["local.env", "private/one", "private/two"] {
        fs::write(join(&lanes[0], file), "only here\n").unwrap();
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
    let log = sandbox.project.join(".multiverse").join("routing.log");
    let mut records = fs::read_to_string(&log).unwrap();
    records.push_str("2026-12-30T00:00:00+00:00\tevent=result\ttask=orphan\tstatus=done\n");
    fs::write(&log, records).unwrap();

    let state = sandbox.root.join("runtime");
    fs::create_dir_all(&state).unwrap();
    let state = state.canonicalize().unwrap();
    // On Windows a launch names the guard after the project's path without
    // `\\?\` in front, and the trust record after the path with it.
    let folder =
        |project: &Path| mv_engine::runner::lane_guard_task_dir(&state, project, LANE_A).unwrap();
    let guard = folder(&mv_core::path::plain(&project));
    fs::create_dir_all(guard.join("guard-bin")).unwrap();
    fs::write(guard.join("guard-bin").join("wrapper"), "guard").unwrap();
    let vendor = mv_core::test_support::private_tempdir();
    let vendor = vendor.path().canonicalize().unwrap();
    let store = vendor.join("config.toml");
    let trusted = project.join(".multiverse").join("worktrees").join(LANE_A);
    let entry = format!(
        "[projects.{}]\ntrust_level = \"trusted\"\n",
        serde_json::to_string(&trusted.display().to_string()).unwrap()
    );
    // Windows replaces only a store that is private.
    mv_core::atomic::create_owner_read_write_only(&store, entry.as_bytes()).unwrap();
    let trust = state.join("lane-trust").join(
        folder(&project)
            .strip_prefix(state.join("lane-guard"))
            .unwrap(),
    );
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
                || path.starts_with(join(Path::new("runtime"), "lane-guard"))
                || path.starts_with(join(Path::new("runtime"), "lane-trust"))
        });
        files
    };
    let before = snapshot();
    let command = format!(
        "nothing was removed; to do it: multiverse worktrees {} --prune",
        if cfg!(windows) {
            format!("\"{}\"", sandbox.project.display())
        } else {
            format!("'{}'", sandbox.project.display())
        }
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
    let log = sandbox.project.join(".multiverse").join("routing.log");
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
    let log = sandbox.project.join(".multiverse").join("routing.log");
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
        let copy = state
            .join("worktree-state")
            .join(format!("{task}-1767052800000000000-0"));
        for root in [&state, &copy] {
            fs::create_dir_all(root.join("notes")).unwrap();
            fs::write(root.join("notes").join("saved.md"), "saved\n").unwrap();
        }
        copy
    };
    let named = copy(LANE_A);
    let longer = copy(&format!("{LANE_A}-2"));
    let other = copy(LANE_B);
    let old = |path: PathBuf, days: u64| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "old\n").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(days * 86400),
            )
            .unwrap();
        path
    };
    let scratch = old(state.join("scratch").join("tmp").join("old.txt"), 3);
    let evidence = old(
        state
            .join("evidence")
            .join(format!("{LANE_B}-failed-to-start.txt")),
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
// Unix only: Windows deliberately keeps shared build directories outside a lane.
#[cfg(unix)]
#[test]
fn worktrees_prune_lane_frees_its_own_build_dir_and_no_orphaned_one() {
    let sandbox = Sandbox::new();
    let own = lane_with_build_dir(&sandbox);
    let orphan = sandbox
        .root
        .join("cargo-home")
        .join("shared-build")
        .join("2a")
        .join("00000000000009");
    fs::create_dir_all(orphan.join("debug").join("deps")).unwrap();
    fs::write(
        orphan.join("debug").join("deps").join("fixture.d"),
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
        let lane = project.join(".multiverse").join("worktrees").join(task);
        entries.push_str(&format!(
            "\n[projects.{}]\ntrust_level = \"trusted\"\n",
            serde_json::to_string(&lane.display().to_string()).unwrap()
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
    // Windows replaces only a store that is private.
    mv_core::atomic::create_owner_read_write_only(&store, entries.as_bytes()).unwrap();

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
    let report = join(Path::new(".multiverse"), "tasks")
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

/// Ages files and directories. Windows needs attribute-write access and a
/// directory-capable handle, as mv-state's rescue timestamp writer does.
fn set_modified(path: &Path, time: std::time::SystemTime) {
    #[cfg(unix)]
    let file = fs::File::open(path).unwrap();
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap()
    };
    file.set_modified(time).unwrap();
}

/// Fails when the command drops the reason a nested repository keeps its lane
/// for, when a flag overrides it, or when `--deep` deletes the repository or
/// the quarantine copy that has one.
#[test]
fn worktrees_prune_names_the_nested_repository_that_keeps_a_lane() {
    let sandbox = Sandbox::new();
    let lanes = finished_lanes(&sandbox, &[LANE_A]);
    let old_copy = mv_core::path::canonical(&sandbox.project)
        .unwrap()
        .join(".multiverse")
        .join("worktree-state")
        .join(format!("{LANE_B}-1-0"));
    let mut clones = Vec::new();
    for root in [lanes[0].join(".multiverse"), old_copy.clone()] {
        let clone = root.join("notes").join("clone");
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
                set_modified(&entry.path(), age);
            }
        }
        set_modified(&folder, age);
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
fn accounts_usage_read_only_returns_codex_gauge_without_writing_it() {
    let sandbox = Sandbox::new();
    let sessions = sandbox.root.join("codex-home").join("sessions");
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
    assert!(!sandbox
        .root
        .join("runtime")
        .join("gauge-state.json")
        .exists());
    assert!(!sandbox
        .root
        .join("runtime")
        .join("gauge-state.lock")
        .exists());
}
