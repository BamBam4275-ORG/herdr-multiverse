//! Port of Python's `tasks.nudge_idle_lanes_to_finish`, `tasks.
//! resume_stuck_lanes`, and `tasks.cap_long_running_lanes` (`multiverse/
//! tasks.py`) — one canned, claim-then-act prompt for three distinct
//! RUNNING-lane shapes `multiverse sweep` already has the task/pane
//! evidence for. Tracked as backlog `20261102-b-b4ede0`.
//!
//! [`run`] is the one entry point `commands::sweep` calls per project: it
//! computes every candidate from [`mv_state::tasks::SweepTask`] and
//! `mv_config::load::Config` alone (no Herdr call at all) and returns
//! immediately, paying for neither an `agent list` nor a pane read, when
//! none exist — the same "candidates first, Herdr second" discipline
//! `commands::sweep::reviewer_over_timeout_line` already uses, required
//! here for the same reason: every pinned `sweep-*` conformance transcript
//! scripts an exact Herdr call count, and the common case (nothing
//! RUNNING/STALLED with a recorded pane and agent) must add none.
//!
//! `apply=false` (`sweep --dry-run`'s own posture) computes and returns
//! every candidate without claiming a slot or sending anything, the same
//! contract every claim-then-act helper in this fleet already uses
//! (`mv_state::tasks::close_stranded`/`expire_awaiting`). `apply=true`
//! claims each candidate's one-time slot in [`mv_state::nudge_memory`]
//! before sending; a task whose slot is already claimed is skipped
//! outright, never retried — "never sent twice" holds even across two
//! sweeps started moments apart. Every send goes through the shared input-box
//! check ([`crate::input_line::send_prompt`], card `20261229-b-39a0c4`): a
//! box that holds text or cannot be recognised gets nothing, the claim is
//! given back, no failed send is counted, and the next pass tries again
//! ([`NudgeOutcome::held_notes`]). For the finish nudge, a send that fails
//! still keeps the claim: the one nudge this task gets is spent either
//! way, the same trade Python's own `_claim_finish_nudge` docstring
//! explains. [`resume_stuck_lanes`] and [`cap_long_running_lanes`] both
//! release their own claim on a failed send instead (card
//! `20261117-b-437eeb`/Scout `20261117-scout-342332` rank 6) — up to
//! `MAX_STUCK_RESUME_SEND_ATTEMPTS`/`MAX_RUNTIME_CAP_SEND_ATTEMPTS`
//! consecutive failures apiece (critic `3c0098` finding 4, task
//! `20261118-builder-6b9075`): past that bound, a send outage stops
//! retrying and the claim is left armed/spent instead, so the existing
//! escalate-to-`failed` safety net on each — which can only recognize
//! "this exact pane/text already got its resume/cap" once a send actually
//! went out, or (for cap) once the claim exists at all — gets a chance to
//! fire instead of retrying forever. [`resume_stuck_lanes`]'s own arming
//! (critic `3c0098` finding 3) now happens on every successful send, not
//! only a still-`Working` one — see
//! [`mv_state::nudge_memory::release_stuck_resume_claim`] and
//! [`mv_state::nudge_memory::record_stuck_resume_send_failure`].
//!
//! Reuses, rather than re-deriving: `crate::runner::visible` (newly
//! `pub(crate)`, card `20261102-b-b4ede0`) for the identical dialog-or-
//! unreadable guard `crate::runner::deliver_prompt_to`/`deliver_heartbeat`
//! already pay before any send into a pane this process did not just
//! dispatch into — never a second copy of [`crate::runner::
//! attention_reason`]'s trust/approval vocabulary; and
//! [`mv_state::tasks::has_usable_result`] (newly `pub`) for the identical
//! "did this task leave a result behind" question Python's own
//! `result_written` answers for `finish_nudge_eligible`.
//!
//! Narrowed from Python, named here rather than silently dropped (see this
//! task's `result.md` for the backlog cards filed for each):
//! - No `TaskState::STALLED` exists in this crate's `SweepTask` model.
//!   "RUNNING or STALLED" is read as `base_running_candidate`: not yet
//!   recorded, no status file written yet, with a recorded pane and agent
//!   — the same narrowing `reviewer_over_timeout_line` already uses for
//!   the identical Python state pair, one door down in this same crate.
//! - `dialog_or_menu_reason`'s vendor money/credits/model-switch dialog
//!   classification (`limits.classify_prompt`) is now ported, as
//!   [`crate::blocking_prompt::classify_prompt`] (cards `20261102-b-bdf745`/
//!   `20261102-b-5b1325`, task `20261102-fixer-39a24c`), and every
//!   `safe_pane_text` read below refuses a pane it flags, the same as
//!   Python's `fail_closed=True`. That port is itself narrowed to the
//!   detectors this checkout's `tests/fixtures/rate-limit/` actually backs
//!   (codex's model-switch offer, codex/grok's billing dialogs) — no
//!   `sandbox-dialog`/`stall-cause` fixtures exist here, and no full
//!   `limits.classify`/`Verdict` port exists either — see that module's own
//!   doc comment. [`crate::runner::attention_reason`]'s trust/approval
//!   vocabulary, plus `menu_reason`'s `AskUserQuestion` menu-tail-line
//!   scan (card `20261102-b-5b1325`, task `20261102-fixer-c628da`), still
//!   guard every send alongside it; a vendor-specific dialog none of the
//!   three recognize can still receive a nudge.
//! - `find_stuck_signal`'s own pane read and `resume_stuck_lanes`'s later,
//!   separate dialog-guard read are collapsed into one `crate::runner::visible`
//!   call apiece: a dialog is detected (and the candidate
//!   skipped) at whichever of the two reads sees it first, rather than
//!   always at the second. The board-facing `"stuck: <id> (<account>)"`
//!   line Python prints on every confirmed-stuck pass (`cli.py:12730-12740`)
//!   is now [`stuck_notes`], called from [`run`] independently of whether
//!   the one-shot resume still has a claim left. Only an applying pass
//!   records the read as one of the two a confirmed signal needs (card
//!   `20261225-b-461e71`). The board itself calls
//!   [`confirmed_stuck_notes`], which writes nothing.
//! - `resume_stuck_lanes`'s "already resumed once, connection loss
//!   persisted" escalation (card `20261102-b-943ed3`, task
//!   `20261102-fixer-c628da`) now records the task `failed` via
//!   [`mv_state::tasks::record_stranded_closure`] — the same "append a
//!   terminal result line" primitive `close_stranded`/`expire_awaiting`
//!   already use, reused here in place of a second copy, standing in for
//!   Python's `accounts.append_outcome_if_absent` (no accounts.rs port of
//!   that exists, and this task could not take on one). The breaker
//!   evidence file is written best-effort through [`crate::breaker::
//!   write_evidence`], using the account's pool and the complete guarded
//!   pane text. The project-local evidence path is linked from the
//!   outcome's existing `state=` text; a failed evidence write still
//!   records the failed outcome without a link. Dry runs write neither.
//! - `cap_long_running_lanes`'s one-shot runtime-cap prompt now gets the
//!   same escalation follow-up (Scout `20261117-scout-342332` rank 6, task
//!   `20261117-builder-66c21a`, reworked by task `20261117-builder-f4e16e`):
//!   a lane still running `STUCK_AFTER_MINUTES` after its one cap prompt
//!   was claimed records `failed` through the same
//!   [`mv_state::tasks::record_stranded_closure`]/[`crate::breaker::
//!   write_evidence`] pair `resume_stuck_lanes`'s escalation uses, rather
//!   than leaving the lane with one spent, unconsumed prompt and zero
//!   further automated signal forever. Time past the cap plus grace is
//!   never enough by itself, though (the rework): real configs set caps as
//!   low as 40 minutes, and healthy agents routinely run longer, so a lane
//!   still `Working` escalates only once the pane also shows the same
//!   connection-loss banner `resume_stuck_lanes`'s own `find_stuck_signal`
//!   requires in that state; one no longer `Working` at all (idle/done,
//!   no terminal status file) needs no further text match. And breaker
//!   evidence is now written, and linked into the recorded `state=` text,
//!   only when that same pane text also classifies as a vendor/account
//!   error per [`crate::limits::classify`] (the same classifier
//!   `commands::tasks`'s own limit-detection already reuses) — never for a
//!   plain timeout, which proves nothing about the account and must not
//!   feed its breaker. And, mirroring card `20261117-b-437eeb` above: a
//!   cap-prompt send that never actually goes out now releases
//!   [`mv_state::nudge_memory::release_runtime_cap_claim`] instead of
//!   spending the one-shot claim on nothing, so a later pass can claim and
//!   retry it.
//! - `sleep_intervals` (Scout `20261117-scout-342332` rank 1, task
//!   `20261117-builder-c53953`; re-threaded per-task, card
//!   `20261118-b-3d717d`) is `commands::sweep`'s own durable,
//!   multi-pass [`crate::hostsleep::known_intervals`] record, threaded
//!   through unsummarized from `commands::sweep` down to `elapsed_since`
//!   itself. Every `elapsed_since` comparison below (startup grace, stuck
//!   detection, the runtime cap) discounts only the slice of it that
//!   overlaps *that task's own* `started_at`/`dispatched_at`-to-`now`
//!   window (via [`crate::hostsleep::sleep_minutes_overlapping`]), floored
//!   at zero, so a lane the host slept through is never resumed, capped, or
//!   escalated to `failed` because of the sleep gap alone. Originally this
//!   was simply this pass's own newly reported sleep (`hostsleep::
//!   report()`'s own `SleepReport::lines`), which undercounted the moment
//!   the hostsleep watermark advanced past an interval a still-running
//!   task's own window still covered (critic `3c0098` finding 1, task
//!   `20261118-builder-6b9075`: a lane asleep through most of an 8-hour
//!   gap was fine on the pass that discovered the sleep, then capped on
//!   the very next pass, whose own `report()` call found nothing new). That
//!   fix then computed one flat number per pass from the *oldest* live
//!   candidate's own window and applied it to every task in the pass
//!   (card `20261118-b-3d717d`'s own finding): a task dispatched after the
//!   sleep had already ended could still be over-discounted by the whole
//!   gap, delaying a legitimate stuck/cap detection for it by however long
//!   the older lane's own sleep lasted. Passing the raw intervals all the
//!   way down and letting `elapsed_since` compute its own task-scoped
//!   overlap removes that cross-task leakage entirely. A caller with no
//!   sleep record of its own (`board_data`'s [`confirmed_stuck_notes`]
//!   call) passes `&[]`, the same "nothing to discount" default
//!   [`crate::hostsleep::sleep_minutes_overlapping`] already returns `0`
//!   for.
//! - [`run`] drops every task id [`resume_stuck_lanes`] returned anything
//!   about this pass — previewed, sent, or escalated — from
//!   [`cap_long_running_lanes`]'s own input (critic `3c0098` finding 2,
//!   task `20261118-builder-6b9075`): the two otherwise read the same
//!   pre-pass snapshot and do not see each other's claims or writes, so a
//!   lane resume just claimed could still look cap-eligible to a cap call
//!   that never re-reads anything. The skipped lane stays eligible for cap
//!   on a later pass, once resume no longer has anything to say about it.
//!
//! Python has no analogue for `submit_unsubmitted_composers` (card
//! `20261114-b-4d8baf`, design `20261115-seer-c2c967`): a lane idle with
//! its own reconstructed dispatch brief still sitting, unsubmitted, in its
//! composer gets exactly one `send-keys … Enter`. One of this module's own
//! canned nudges, stuck in a Claude box below a done banner, also qualifies
//! after two unchanged idle passes (card `20261122-b-c43f1f`, narrowed from
//! any text by card `20261229-b-39a0c4`), with its own pane/text claim so a
//! spent dispatch claim cannot suppress it. Both run from [`run`] before
//! the three senders above so none of them types a competing canned prompt
//! over it. Its own one-shot claim lives in a dedicated
//! `composer-enter-memory.json`, kept local to this module rather than
//! folded into [`mv_state::nudge_memory`] — this task's own write scope
//! permits `mv-engine/src/sweep_nudges.rs` and a visibility-only change to
//! `mv-engine/src/runner.rs`, not a new `mv-state` claim file or the
//! `commands::sweep` print wiring a full board-facing rollout would also
//! need; both are filed as follow-ups rather than attempted here.
//!
//! Python has no analogue for [`wake_stalled_lanes`] either (card
//! `20261122-b-3acaeb`, Scout `20261122-scout-daeed4`): a Claude lane that
//! ended its turn to wait on its own background shell reads idle to Herdr,
//! exactly like a finished one, so its one finish nudge can be spent while
//! the job is still running — and once the job's completion notification
//! fails to wake it, nothing else ever addresses it. The stall wake is a
//! separate one-shot prompt ([`STALL_WAKE_PROMPT`], claim in
//! `stall-wake-memory.json`, kept on a failed send like the finish nudge's)
//! for exactly that shape: idle, no result, finish nudge already spent, a
//! `⏺ Background command "…" completed (exit code N)` line below the last
//! turn-end line with nothing after it but an empty composer, no footer
//! still showing a running shell or monitor ([`waiting_on_shell`], card
//! `20261122-b-e98304` — that job has not finished), and that same
//! pane text unchanged for `STALL_WAKE_AFTER_MINUTES` (15) (measured through
//! [`mv_state::nudge_memory::idle_pane_since`], host sleep discounted).
//! That clock is seeded only on an applying pass (card `20261122-b-7378a4`);
//! `--dry-run`, a halt, and `MULTIVERSE_READ_ONLY=1` read an existing clock
//! and never write `.multiverse/idle-pane-memory.json`.
//! Claude only: no Codex background-terminal pane text has been captured
//! to match against. [`run`] runs it last, skipping any task the finish,
//! resume or cap senders already touched this pass.
//!
//! Hardened past Python, not narrowed from it: every `send()` below — the
//! finish nudge, the stuck resume, and the runtime cap — is now gated on
//! `pane_still_hosts_task_agent`, a fresh `agent list` taken right before
//! that send, never the one `live` snapshot [`run`] took at the top of its
//! own pass. Without it, a pane whose original agent finished or closed
//! between the snapshot and the send could be recycled onto an unrelated,
//! actively-working agent, and Herdr resolves a prompt target by pane id
//! alone with no identity check of its own — the canned prompt would type
//! directly into that live agent's pane. Mirrors `mv_state::tasks::
//! sweep_project`'s own same-agent-name reclaim guard; Python carries the
//! identical gap (`herdr.agent_prompt(task.pane, ...)` with no re-check),
//! so there is no Python targeting to match here (card `20261103-b-695405`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration as StdDuration;

use mv_config::load::{Account, Config};
use mv_herdr::argv;
use mv_herdr::envelope::AgentState;
use mv_state::tasks::{AgentPanes, LiveAgentStatus, SweepTask, TaskStatus};
use regex::Regex;
use time::OffsetDateTime;

use crate::input_line::{self, InputLine, Sending, Target};
use crate::runner::{checked, composer_marker, visible, Herdr, RunnerError};

/// Prefix for a finish nudge; `nudge_prompt` adds absolute output paths.
pub const FINISH_NUDGE_PROMPT: &str = "finish:";
/// Prefix for a dropped-connection resume nudge.
pub const STUCK_RESUME_PROMPT: &str = "resume: the connection dropped mid-turn — continue";
/// Prefix for a runtime-cap nudge.
pub const RUNTIME_CAP_PROMPT: &str = "wrap up now with what you have:";
/// Prefix for [`wake_stalled_lanes`]'s background-job wake nudge.
pub const STALL_WAKE_PROMPT: &str =
    "wake: your background job has finished — check its output, continue, then finish:";

/// Address the task's actual lane, including an adopted `--into` lane. A
/// pane's cwd may have changed since dispatch, so never send relative paths.
fn nudge_prompt(project_root: &Path, task: &SweepTask, prefix: &str) -> String {
    let project_root = std::path::absolute(project_root).expect("resolve nudge project root");
    let root = if task.branch.starts_with("multiverse/") {
        mv_state::tasks::safe_lane_root(&project_root, mv_state::tasks::lane_task_id(task))
            .unwrap_or(project_root)
    } else {
        project_root
    };
    let task_dir = root.join(".multiverse").join("tasks").join(&task.task_id);
    format!(
        "{prefix} Write findings to `{}` and then write `done`, `blocked`, or `failed` to `{}`.",
        task_dir.join("result.md").display(),
        task_dir.join("status").display(),
    )
}

/// Python's `STUCK_AFTER_MINUTES`.
const STUCK_AFTER_MINUTES: i64 = 30;

/// How long [`wake_stalled_lanes`] requires a lane's pane text to have sat
/// unchanged (host sleep discounted) before it may wake it. Comfortably
/// longer than a sweep interval, so one pass alone can never qualify.
const STALL_WAKE_AFTER_MINUTES: i64 = 15;

const SEND_TIMEOUT: StdDuration = StdDuration::from_secs(120);

/// Finding 4 (critic `3c0098`): how many consecutive failed sends
/// [`resume_stuck_lanes`] retries (claim released, reclaimed next pass)
/// before giving up on retrying and arming the escalation safety net
/// instead (see [`mv_state::nudge_memory::record_stuck_resume_send_failure`]).
/// The "backoff" this bound buys is total, not timed: once spent, the
/// claim is never released again, so no further send is ever attempted
/// for this task's one-shot slot — only the existing escalate-to-`failed`
/// path (which needs no send at all) can still act on it.
const MAX_STUCK_RESUME_SEND_ATTEMPTS: u32 = 3;

/// Mirrors [`MAX_STUCK_RESUME_SEND_ATTEMPTS`] for [`cap_long_running_lanes`]:
/// how many consecutive failed sends it retries before leaving the claim
/// spent so the existing cap-escalation leg (gated on [`mv_state::
/// nudge_memory::runtime_cap_already_sent`] alone, no pane/fingerprint of
/// its own to arm) can fire on a later pass instead of retrying forever.
const MAX_RUNTIME_CAP_SEND_ATTEMPTS: u32 = 3;

/// Python's `_STUCK_PANE_RE`: the broader vocabulary, matched against a
/// pane Herdr does not report `Working`.
fn stuck_pane_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)reconnecting|idle timeout|connection lost|ENOTFOUND|stopped arriving\
             |network error|transport error|api error",
        )
        .expect("static pattern")
    })
}

/// Python's `_CONNECTION_LOSS_RE`: the narrower vocabulary required while
/// Herdr still reports the pane `Working` (a reconnect spinner can keep it
/// there; only explicit connection loss is evidence against that state).
/// Rust-only (card `20261122-b-1049ab`): also Claude's own API-retry park
/// (`✻ Waiting for API response · will retry in 3m 50s · check your
/// network`), whose footer still reads `esc to interrupt`, so Herdr can
/// keep reporting the pane `Working` throughout — the
/// `stall-cause/claude-waiting-for-api-response-retry.txt` fixture. Deliberately absent from [`stuck_pane_re`], so finish-nudge
/// and stall-wake eligibility are unchanged.
fn connection_loss_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)reconnecting|idle timeout|connection lost|ENOTFOUND|stopped arriving\
             |stream disconnected|network error|transport error\
             |waiting for api response\W+will retry",
        )
        .expect("static pattern")
    })
}

/// Claude's own background-shell completion notification, the positive
/// signal [`background_job_finished_unwoken`] requires. Only the
/// `completed (exit code N)` form has been observed (Scout
/// `20261122-scout-daeed4`), so no other verb is matched.
fn background_completed_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^\s*⏺ Background command ".*" completed \(exit code \d+\)"#)
            .expect("static pattern")
    })
}

/// Claude's turn-end line (`✻ Worked for 50s · done 7:42 PM`).
fn turn_done_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*✻ .*· done\b").expect("static pattern"))
}

/// Whether a Claude pane shows a background job that finished without
/// waking its agent: the last completion notification comes after the last
/// turn-end line, no assistant (`⏺`) or status (`✻`) line follows it, and
/// an empty `❯` composer sits below it. Any later activity means the
/// notification did wake the agent (the 7abd49 capture's own shape).
fn background_job_finished_unwoken(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    let Some(completed) = lines
        .iter()
        .rposition(|line| background_completed_re().is_match(line))
    else {
        return false;
    };
    if lines
        .iter()
        .rposition(|line| turn_done_re().is_match(line))
        .is_some_and(|done| done > completed)
    {
        return false;
    }
    let after = &lines[completed + 1..];
    if after.iter().any(|line| {
        let line = line.trim_start();
        line.starts_with('⏺') || line.starts_with('✻')
    }) {
        return false;
    }
    let marker = composer_marker("claude");
    after
        .iter()
        .any(|line| line.trim_start().starts_with(marker))
        && composer_inner_text(text, "claude").is_some_and(|inner| inner.is_empty())
}

/// One footer segment Claude Code shows below its composer while a
/// background shell or monitor it started is still running: `1 shell`,
/// `2 shells`, `1 monitor`, optionally followed by `still running`, set off
/// by the footer's own ` · ` separators (`⏵⏵ bypass permissions on · 1
/// shell · ← 1 agent`).
fn running_shell_footer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|·)\s*\d+ (?:shells?|monitors?)(?: still running)?\s*(?:·|$)")
            .expect("static pattern")
    })
}

/// Whether a Claude pane is parked at its prompt while a background shell
/// or monitor it started is still running — `waiting-on-shell` (card
/// `20261122-b-e98304`). Herdr reports such a pane idle/done exactly like
/// a finished one, but the lane is legitimately waiting on its own job.
/// Only the lines below the pane's last `❯` composer line are read, so the
/// same words in the transcript above it never count; a pane with no
/// composer at all is not at its prompt and never qualifies. The caller
/// supplies the ready-for-input check (Herdr's own `agent_status`); this
/// reads pane text only. Shared by the stall wake below and by
/// `multiverse workers`/`board`'s display, which read the same pane text.
pub fn waiting_on_shell(text: &str) -> bool {
    let marker = composer_marker("claude");
    let lines: Vec<&str> = text.lines().collect();
    let Some(composer) = lines
        .iter()
        .rposition(|line| line.trim_start().starts_with(marker))
    else {
        return false;
    };
    lines[composer + 1..]
        .iter()
        .any(|line| running_shell_footer_re().is_match(line.trim()))
}

/// How many trailing non-blank lines [`waiting_on_agy_task`] scans for a
/// footer `N task(s)` segment. The footer sits at the bottom of the
/// visible pane; a quoted `1 task(s)` in the transcript above it must not
/// count.
const AGY_TASK_FOOTER_TAIL_LINES: usize = 8;

/// Antigravity (`agy`) footer segment while a background task it started
/// is still running: `1 task(s)`, `2 task(s)`, set off by the footer's
/// own ` · ` separators (`1 task(s) · /tasks`). Zero is idle, not busy.
fn running_agy_task_footer_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|·|\s)[1-9]\d*\s+task\(s\)(?:\s*·|\s|$)").expect("static pattern")
    })
}

/// Antigravity (`agy`) running-command line: `● [04:22:15] cargo test …
/// running` (card `20261204-b-967102`).
fn running_agy_command_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*●\s*\[\d{1,2}:\d{2}(?::\d{2})?\]\s+\S.*\brunning\s*$")
            .expect("static pattern")
    })
}

/// Whether an Antigravity (`agy`) pane shows a background task still
/// running — `waiting-on-task` (card `20261204-b-967102`). Herdr reports
/// such a pane idle/done exactly like a finished one, but the lane is
/// waiting on its own job. The caller supplies the ready-for-input check
/// (Herdr's own `agent_status`); this reads pane text only.
///
/// Either signal is sufficient, matching the card:
/// * a footer `N task(s)` with N ≥ 1 in the last few non-blank lines
/// * a `● [HH:MM:SS] … running` status line on the visible screen
///
/// Shared by `multiverse tasks` / the board's stall classification.
pub fn waiting_on_agy_task(text: &str) -> bool {
    text.lines()
        .any(|line| running_agy_command_re().is_match(line))
        || {
            let tail: Vec<&str> = text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect();
            let start = tail.len().saturating_sub(AGY_TASK_FOOTER_TAIL_LINES);
            tail[start..]
                .iter()
                .any(|line| running_agy_task_footer_re().is_match(line.trim()))
        }
}

/// One task's outcome from [`nudge_idle_lanes_to_finish`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishNudge {
    pub task_id: String,
    pub pane: String,
    pub sent: bool,
    /// Why a prompt that was due was held back at the last moment, with
    /// nothing sent and the claim given back for the next pass.
    pub held: Option<String>,
}

/// One task's outcome from [`resume_stuck_lanes`]. `failed` (card
/// `20261102-b-943ed3`) is `true` only for the escalation leg: a lane still
/// showing the identical connection-loss banner, on the same pane, after
/// its one resume nudge was already sent — recorded `failed` instead of
/// nudged again, `sent` staying `false` on that outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StuckResume {
    pub task_id: String,
    pub pane: String,
    pub sent: bool,
    pub failed: bool,
    /// Why a prompt that was due was held back at the last moment, with
    /// nothing sent and the claim given back for the next pass.
    pub held: Option<String>,
}

/// One task's outcome from [`cap_long_running_lanes`]. `failed` (Scout
/// `20261117-scout-342332` rank 6) is `true` only for the escalation leg,
/// mirroring [`StuckResume::failed`]: a lane still running
/// `STUCK_AFTER_MINUTES` after its one-shot cap prompt was sent, recorded
/// `failed` instead of prompted again, `sent` staying `false` on that
/// outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCap {
    pub task_id: String,
    pub pane: String,
    pub sent: bool,
    pub failed: bool,
    /// Why a prompt that was due was held back at the last moment, with
    /// nothing sent and the claim given back for the next pass.
    pub held: Option<String>,
}

/// One task's outcome from [`wake_stalled_lanes`]: `sent` is `true` only
/// once the one stall wake has actually gone out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StallWake {
    pub task_id: String,
    pub pane: String,
    pub sent: bool,
    /// Why a prompt that was due was held back at the last moment, with
    /// nothing sent and the claim given back for the next pass.
    pub held: Option<String>,
}

/// One task's outcome from `submit_unsubmitted_composers`: `sent` is
/// `true` only once the one Enter for a positively matched, reconstructed
/// dispatch brief has actually gone out (card `20261114-b-4d8baf`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposerHold {
    pub task_id: String,
    pub pane: String,
    pub sent: bool,
}

/// Every nudge/resume/cap outcome from one [`run`] pass, plus the
/// report-only `"stuck: …"` notes Python prints on every confirmed-stuck
/// pass even after the one-shot resume has already fired.
#[derive(Debug, Clone, Default)]
pub struct NudgeOutcome {
    pub finish: Vec<FinishNudge>,
    pub resume: Vec<StuckResume>,
    pub cap: Vec<RuntimeCap>,
    pub stuck: Vec<String>,
    /// `submit_unsubmitted_composers`'s own Enter-or-would-Enter
    /// outcomes, one per task whose composer positively matched its own
    /// reconstructed dispatch brief.
    pub composer: Vec<ComposerHold>,
    /// `"unsubmitted composer: <id>"`, one per task whose composer held
    /// non-empty text that matched none of this task's own reconstructed
    /// dispatch prompts — reported, never acted on.
    pub unsubmitted_composer: Vec<String>,
    /// [`wake_stalled_lanes`]'s own wake-or-would-wake outcomes.
    pub stall_wake: Vec<StallWake>,
}

impl NudgeOutcome {
    /// `"not nudged: <id> (<reason>)"`, one per prompt that was due and was
    /// held back at the last moment (card `20261229-b-39a0c4`).
    pub fn held_notes(&self) -> Vec<String> {
        let finish = self.finish.iter().map(|n| (&n.task_id, &n.held));
        let resume = self.resume.iter().map(|n| (&n.task_id, &n.held));
        let cap = self.cap.iter().map(|n| (&n.task_id, &n.held));
        let wake = self.stall_wake.iter().map(|n| (&n.task_id, &n.held));
        finish
            .chain(resume)
            .chain(cap)
            .chain(wake)
            .filter_map(|(id, held)| Some(format!("not nudged: {id} ({})", held.as_deref()?)))
            .collect()
    }
}

/// The "RUNNING or STALLED" proxy every function below starts from: not
/// yet recorded in the routing log, no status file written yet (a written
/// terminal status means `reconcile`'s own territory, not a live nudge),
/// no garbled/unrecognized status token written either (`tasks`'s own
/// `garbled` classification and `--close-stranded`'s doc comment both
/// treat that as "a human must look", never as a live task to nudge,
/// probe, resume or cap — Scout `20261118-scout-075fc0` item 1), and a
/// recorded pane/agent to address. See the module doc comment for why
/// this, not a ported `TaskState::STALLED`, stands in for Python's
/// `task.state in (RUNNING, STALLED)`.
fn base_running_candidate(task: &SweepTask) -> bool {
    !task.recorded
        && task.file_status.is_none()
        && task.unrecognized_status.is_none()
        && task.pane.is_some()
        && task.agent.is_some()
}

/// Every task id in `tasks` with a recorded terminal outcome — `tasks` is
/// this project's whole routing-log history (`mv_state::tasks::sweep_
/// tasks`'s own unfiltered return, minus at most a few composer-held ids
/// this pass set aside, which are never themselves recorded), so this one
/// pass over it is the entire "recorded set" [`mv_state::nudge_memory`]'s
/// claim-pruning needs — read here once per nudge/resume/cap pass, never
/// re-derived per claim entry.
fn recorded_task_ids(tasks: &[SweepTask]) -> BTreeSet<&str> {
    tasks
        .iter()
        .filter(|task| task.recorded)
        .map(|task| task.task_id.as_str())
        .collect()
}

/// The state of `task`'s own agent, never of whoever has its old pane id now.
fn pane_status(live: &[LiveAgentStatus], task: &SweepTask) -> Option<AgentState> {
    task.own_agent(live)?.status
}

fn is_live(live: &[LiveAgentStatus], task: &SweepTask) -> bool {
    task.own_agent(live).is_some()
}

/// Re-verifies, from a listing taken right now — never the `live` snapshot
/// [`run`] took at the top of its own pass — that `pane` still hosts
/// `task`'s own dispatched agent (`task.agent`) before a nudge/resume/cap
/// prompt actually reaches it. Mirrors `mv_state::tasks::sweep_project`'s
/// own same-agent-name reclaim guard: a pane whose original agent finished
/// or closed between the snapshot and this send can be recycled onto an
/// unrelated, actively-working agent, and Herdr targets a prompt by pane id
/// alone with no identity check of its own (card `20261103-b-695405`). A
/// failed re-list, or no live entry left at `pane`, refuses the send the
/// same as a name mismatch — "not provably still this task's agent" either
/// way.
fn pane_still_hosts_task_agent(agents: &mut impl AgentPanes, task: &SweepTask, pane: &str) -> bool {
    let Some(fresh) = agents.list_checked() else {
        return false;
    };
    fresh
        .iter()
        .find(|agent| agent.pane_id == pane)
        .is_some_and(|agent| agent.name.as_deref() == task.agent.as_deref())
}

/// `sleep_intervals` (Scout `20261117-scout-342332` rank 1, re-threaded
/// per-task by card `20261118-b-3d717d`) is every host-sleep interval this
/// sweep still has a durable record of — [`crate::hostsleep::known_intervals`]'s
/// own return. Only the slice of it that overlaps `[last_seen, now]` is
/// subtracted from the raw wall-clock gap before any stuck/cap/grace
/// comparison sees it, floored at zero the same way [`mv_state::tasks::
/// expire_awaiting`] already floors its own lease-vs-sleep subtraction: a
/// host that slept through most of the gap between `last_seen` and `now`
/// must never, by itself, make a healthy lane look stuck, capped, or still
/// inside its startup grace when it is not. Computing the overlap per task
/// here, rather than once per pass against the oldest candidate's own
/// window, is the fix for card `20261118-b-3d717d`: a flat number computed
/// from one lane's window and threaded into every other lane's own
/// `elapsed_since` call over-discounted a younger lane dispatched after a
/// sleep had already ended.
fn elapsed_since(
    task: &SweepTask,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
) -> Option<time::Duration> {
    let last_seen = task.started_at.or(task.dispatched_at)?;
    let elapsed = now - last_seen;
    let sleep_minutes =
        crate::hostsleep::sleep_minutes_overlapping(sleep_intervals, last_seen, now);
    Some((elapsed - time::Duration::minutes(sleep_minutes)).max(time::Duration::ZERO))
}

/// Python's `_startup_grace_active`: whether a just-started task still
/// gets its account's configured missing-pane/not-yet-working grace.
fn startup_grace_active(
    task: &SweepTask,
    account: &Account,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
) -> bool {
    let Some(grace) = account.startup_grace_seconds else {
        return false;
    };
    if grace == 0 {
        return false;
    }
    let Some(elapsed) = elapsed_since(task, now, sleep_intervals) else {
        return false;
    };
    elapsed < time::Duration::seconds(i64::from(grace))
}

fn account_for<'a>(task: &SweepTask, config: &'a Config) -> Option<&'a Account> {
    config.accounts.get(task.account.as_deref()?)
}

/// Fleet state directory the heavy store lives in — the same
/// `config_state_dir_from_env(&config.source_path)` resolution every CLI
/// command already uses. Unit tests never resolve process env: cargo's
/// sentinel panics, and an inherited live `MULTIVERSE_STATE_DIR` would be
/// the real fleet. They inject a temp dir through a thread-local instead.
fn fleet_state_dir(config: &Config) -> Option<PathBuf> {
    #[cfg(test)]
    {
        let _ = config;
        TEST_FLEET_STATE_DIR.with(|slot| slot.borrow().clone())
    }
    #[cfg(not(test))]
    {
        let raw = std::env::var_os("MULTIVERSE_STATE_DIR");
        if raw.as_deref()
            == Some(std::ffi::OsStr::new(
                mv_config::load::FORBIDDEN_LIVE_STATE_DIR_SENTINEL,
            ))
        {
            return None;
        }
        Some(mv_config::load::config_state_dir_from_env(
            &config.source_path,
        ))
    }
}

/// Live holder and waiter `task_id`s across every pool. `None` when the
/// snapshot cannot be read — callers then keep today's behaviour rather
/// than skipping. One read per sweep call, never per lane.
fn live_heavy_task_ids(config: &Config) -> Option<HashSet<String>> {
    let state_dir = fleet_state_dir(config)?;
    let snapshot = mv_state::heavy_store::snapshot(&state_dir).ok()?;
    let mut ids = HashSet::new();
    for pool in &snapshot.pools {
        for holder in &pool.holders {
            if let Some(task_id) = &holder.ticket.task_id {
                ids.insert(task_id.clone());
            }
        }
        for waiter in &pool.waiting {
            if let Some(task_id) = &waiter.ticket.task_id {
                ids.insert(task_id.clone());
            }
        }
    }
    Some(ids)
}

#[cfg(test)]
std::thread_local! {
    static TEST_FLEET_STATE_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Read `pane`'s visible text and classify it the same way every send in
/// this module does: `Some(text)` only when the pane is safe to act on
/// (readable, non-empty, no trust/approval/menu per [`crate::runner::
/// dialog_or_menu_reason`], which already restricts itself to
/// [`crate::blocking_prompt::dialog_region`]); `None` for a dialog, a
/// parked menu, an unreadable pane, or any Herdr error — "not safe to act
/// on" either way, the same fail-closed posture Python's own
/// `fail_closed=True` reads use for this exact decision. `kind` is the
/// account's vendor kind (`"codex"`, `"grok"`, ...), the same string
/// Python's own `classify_prompt(text, kind)` callers pass.
fn safe_pane_text(
    herdr: &mut impl Herdr,
    task: &SweepTask,
    pane: &str,
    kind: &str,
) -> Option<String> {
    let name = task.agent.as_deref().unwrap_or(pane);
    let text = visible(herdr, name, pane, kind).ok()?;
    if crate::runner::dialog_or_menu_reason(&text, kind).is_some() {
        return None;
    }
    Some(text)
}

/// How one canned prompt ended.
enum Delivery {
    Sent,
    /// Herdr refused the send, or the pane no longer hosts the task's agent.
    Failed,
    /// Nothing was sent, for this reason.
    Held(String),
}

impl Delivery {
    fn sent(&self) -> bool {
        matches!(self, Self::Sent)
    }

    fn held(self) -> Option<String> {
        match self {
            Self::Held(reason) => Some(reason),
            Self::Sent | Self::Failed => None,
        }
    }
}

/// Send one canned prompt to `task`'s own pane through the shared input-box
/// check ([`input_line::send_prompt`]), the last call before the prompt.
fn send(
    agents: &mut impl AgentPanes,
    herdr: &mut impl Herdr,
    task: &SweepTask,
    pane: &str,
    kind: &str,
    prompt: &str,
) -> Delivery {
    if !pane_still_hosts_task_agent(agents, task, pane) {
        return Delivery::Failed;
    }
    let target = Target {
        name: pane,
        pane,
        kind,
    };
    match input_line::send_prompt(herdr, target, prompt, Sending::Advisory, SEND_TIMEOUT) {
        Ok(sent) if sent.reply.as_ref().is_ok_and(|reply| reply.ok()) => Delivery::Sent,
        Ok(_) => Delivery::Failed,
        Err(RunnerError::NeedsAttention { reason, .. }) => Delivery::Held(reason),
        Err(error) => Delivery::Held(error.to_string()),
    }
}

/// [`safe_pane_text`] with the styling kept, for a reader of the input box.
fn safe_pane_screen(herdr: &mut impl Herdr, pane: &str, kind: &str) -> Option<String> {
    let read = checked(herdr, argv::pane_read_styled(pane), SEND_TIMEOUT).ok()?;
    let text = input_line::plain(&read.stdout);
    if text.trim().is_empty() || crate::runner::dialog_or_menu_reason(&text, kind).is_some() {
        return None;
    }
    Some(read.stdout)
}

/// Whether `task` is a live local/codex/claude-kind lane, idle or done at
/// its own prompt, with no status file and no `result.md` — Python's
/// `finish_nudge_eligible`, split here into the part answerable with no
/// Herdr call ([`base_running_candidate`], account kind/vendor, startup
/// grace, `has_usable_result`) so [`run`]'s own fast path can skip the
/// listing call entirely when nothing qualifies. Card `20261109-b-946582`:
/// claude-kind accounts are eligible under exactly the same conditions as
/// codex; every other kind (grok, ...) stays excluded.
fn finish_nudge_base_eligible(
    task: &SweepTask,
    config: &Config,
    project_root: &Path,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
) -> bool {
    if !base_running_candidate(task) {
        return false;
    }
    let Some(account) = account_for(task, config) else {
        return false;
    };
    if account.vendor != "local" && account.kind != "codex" && account.kind != "claude" {
        return false;
    }
    if startup_grace_active(task, account, now, sleep_intervals) {
        return false;
    }
    if mv_state::tasks::has_usable_result(project_root, &task.task_id) {
        return false;
    }
    true
}

/// Send [`FINISH_NUDGE_PROMPT`] to every eligible task in `tasks`. See the
/// module doc comment for the claim-then-act/`apply` contract.
#[allow(clippy::too_many_arguments)]
pub fn nudge_idle_lanes_to_finish(
    project_root: &Path,
    tasks: &[SweepTask],
    live: &[LiveAgentStatus],
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    agents: &mut impl AgentPanes,
    herdr: &mut impl Herdr,
) -> Vec<FinishNudge> {
    let recorded = recorded_task_ids(tasks);
    let heavy_busy = live_heavy_task_ids(config);
    let mut results = Vec::new();
    for task in tasks {
        if !finish_nudge_base_eligible(task, config, project_root, now, sleep_intervals) {
            continue;
        }
        let pane = task.pane.as_deref().expect("base_eligible checked pane");
        if !pane_status(live, task).is_some_and(AgentState::is_ready_for_input) {
            continue;
        }
        if mv_state::nudge_memory::finish_nudge_already_sent(project_root, &task.task_id, &recorded)
        {
            continue;
        }
        let Some(account) = account_for(task, config) else {
            continue;
        };
        let Some(text) = safe_pane_text(herdr, task, pane, &account.kind) else {
            continue;
        };
        // A pane showing the connection-drop vocabulary gets
        // `resume_stuck_lanes`'s own resume prompt instead, never this
        // generic finish prompt (Python card `20261022-b-ad011c`).
        if stuck_pane_re().is_match(&text) {
            continue;
        }
        // A pane whose footer still shows a running background shell or
        // task is waiting on its own job (card `20261211-b-1be5d0`). Herdr
        // reports it ready-for-input the same as a finished lane; skip
        // before the dry-run push and the one-shot claim so a later sweep
        // can still finish-nudge once the job ends.
        if crate::dispatch::pane_busy_with_background_work(&account.kind, &text) {
            continue;
        }
        // A live heavy holder or waiter for this task is still using a
        // slot (card `20261211-b-776889`). Skip the same way as a busy
        // pane: before the dry-run list and the one-shot claim.
        if heavy_busy
            .as_ref()
            .is_some_and(|ids| ids.contains(task.task_id.as_str()))
        {
            continue;
        }
        if !apply {
            results.push(FinishNudge {
                task_id: task.task_id.clone(),
                pane: pane.to_string(),
                sent: false,
                held: None,
            });
            continue;
        }
        if !mv_state::nudge_memory::claim_finish_nudge(project_root, &task.task_id, &recorded, now)
        {
            continue;
        }
        let prompt = nudge_prompt(project_root, task, FINISH_NUDGE_PROMPT);
        let delivery = send(agents, herdr, task, pane, &account.kind, &prompt);
        if matches!(delivery, Delivery::Held(_)) {
            // Nothing was sent, so the one-time slot is not spent.
            mv_state::nudge_memory::release_finish_nudge_claim(
                project_root,
                &task.task_id,
                &recorded,
            );
        }
        results.push(FinishNudge {
            task_id: task.task_id.clone(),
            pane: pane.to_string(),
            sent: delivery.sent(),
            held: delivery.held(),
        });
    }
    results
}

/// Decides whether one pane read is a confirmed stuck signal:
/// [`sweep_verdict`] for a sweep, which records the read on an applying
/// pass, or
/// [`mv_state::nudge_memory::stuck_signal_already_confirmed`] for a
/// renderer, which does not.
type StuckVerdict = fn(&Path, &str, &str, &[String], OffsetDateTime) -> bool;

/// [`mv_state::nudge_memory::stuck_signal_confirmed`] with this sweep's own
/// `apply` bound in.
fn sweep_verdict(apply: bool) -> StuckVerdict {
    if apply {
        |root, pane, text, live_panes, now| {
            mv_state::nudge_memory::stuck_signal_confirmed(root, pane, text, live_panes, now, true)
        }
    } else {
        |root, pane, text, live_panes, now| {
            mv_state::nudge_memory::stuck_signal_confirmed(root, pane, text, live_panes, now, false)
        }
    }
}

/// Python's `find_stuck_signal`, narrowed to exactly what [`resume_stuck_lanes`]
/// needs (see the module doc comment for the merged-read narrowing): `Some`
/// once a confirmed-stuck pane/task is found, `None` otherwise.
#[allow(clippy::too_many_arguments)]
fn find_stuck_signal(
    project_root: &Path,
    task: &SweepTask,
    account: &Account,
    live: &[LiveAgentStatus],
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    herdr: &mut impl Herdr,
    verdict: StuckVerdict,
) -> bool {
    if !base_running_candidate(task) {
        return false;
    }
    if startup_grace_active(task, account, now, sleep_intervals) {
        return false;
    }
    let Some(elapsed) = elapsed_since(task, now, sleep_intervals) else {
        return false;
    };
    if elapsed <= time::Duration::minutes(STUCK_AFTER_MINUTES) {
        return false;
    }
    let pane = task
        .pane
        .as_deref()
        .expect("base_running_candidate checked pane");
    if !is_live(live, task) {
        return false;
    }
    let working = pane_status(live, task) == Some(AgentState::Working);
    let Some(text) = safe_pane_text(herdr, task, pane, &account.kind) else {
        return false;
    };
    let matched = if working {
        connection_loss_re().is_match(&text)
    } else {
        stuck_pane_re().is_match(&text)
    };
    if !matched {
        return false;
    }
    let live_panes: Vec<String> = live.iter().map(|agent| agent.pane_id.clone()).collect();
    verdict(project_root, pane, &text, &live_panes, now)
}

/// Python's standalone stuck visibility line (`cli.py:12730-12740`):
/// `"stuck: <task_id> (<account>)"` for every task `find_stuck_signal`
/// confirms this pass, whether or not [`resume_stuck_lanes`] still has a
/// claim left to spend. Sorted by task id, matching Python's `sorted(found)`.
/// Under `apply=false` the lines are a preview: nothing is recorded, so the
/// pass does not count toward confirming a signal.
#[allow(clippy::too_many_arguments)]
pub fn stuck_notes(
    project_root: &Path,
    tasks: &[SweepTask],
    live: &[LiveAgentStatus],
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    herdr: &mut impl Herdr,
) -> Vec<String> {
    stuck_notes_with(
        project_root,
        tasks,
        live,
        config,
        now,
        sleep_intervals,
        herdr,
        sweep_verdict(apply),
    )
}

/// [`stuck_notes`] for a renderer: the same lines, but only for a signal
/// sweeps have already confirmed on two passes. Writes nothing, so a board
/// polling every second neither counts as a pass nor breaks read-only mode.
pub fn confirmed_stuck_notes(
    project_root: &Path,
    tasks: &[SweepTask],
    live: &[LiveAgentStatus],
    config: &Config,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    herdr: &mut impl Herdr,
) -> Vec<String> {
    stuck_notes_with(
        project_root,
        tasks,
        live,
        config,
        now,
        sleep_intervals,
        herdr,
        mv_state::nudge_memory::stuck_signal_already_confirmed,
    )
}

#[allow(clippy::too_many_arguments)]
fn stuck_notes_with(
    project_root: &Path,
    tasks: &[SweepTask],
    live: &[LiveAgentStatus],
    config: &Config,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    herdr: &mut impl Herdr,
    verdict: StuckVerdict,
) -> Vec<String> {
    let mut tasks: Vec<&SweepTask> = tasks.iter().collect();
    tasks.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    let mut notes = Vec::new();
    for task in tasks {
        let Some(account) = account_for(task, config) else {
            continue;
        };
        if find_stuck_signal(
            project_root,
            task,
            account,
            live,
            now,
            sleep_intervals,
            herdr,
            verdict,
        ) {
            notes.push(format!(
                "stuck: {} ({})",
                task.task_id,
                task.account.as_deref().unwrap_or("-")
            ));
        }
    }
    notes
}

/// Send [`STUCK_RESUME_PROMPT`] to every task `find_stuck_signal`
/// confirms is a dead-mid-response lane — or, for one already sent its one
/// resume nudge and still showing the identical connection-loss banner on
/// the same pane, escalate to a recorded `failed` outcome instead of a
/// second send (card `20261102-b-943ed3`; see the module doc comment for
/// the claim-then-act/`apply` contract and what this escalation narrows
/// from Python's own).
#[allow(clippy::too_many_arguments)]
pub fn resume_stuck_lanes(
    project_root: &Path,
    tasks: &[SweepTask],
    live: &[LiveAgentStatus],
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    agents: &mut impl AgentPanes,
    herdr: &mut impl Herdr,
) -> Vec<StuckResume> {
    let recorded = recorded_task_ids(tasks);
    let mut results = Vec::new();
    for task in tasks {
        let Some(account) = account_for(task, config) else {
            continue;
        };
        if !find_stuck_signal(
            project_root,
            task,
            account,
            live,
            now,
            sleep_intervals,
            herdr,
            sweep_verdict(apply),
        ) {
            continue;
        }
        let pane = task
            .pane
            .as_deref()
            .expect("find_stuck_signal confirmed a pane");
        let Some(text) = safe_pane_text(herdr, task, pane, &account.kind) else {
            continue;
        };

        if let Some(previous) =
            mv_state::nudge_memory::stuck_resume_claim(project_root, &task.task_id, &recorded)
        {
            let Some(signal) = connection_loss_re().find(&text) else {
                continue;
            };
            let fingerprint = mv_state::nudge_memory::fingerprint(&text);
            if previous.pane.as_deref() != Some(pane)
                || previous.fingerprint.as_deref() != Some(fingerprint.as_str())
            {
                continue;
            }
            let Ok(sent_at) = mv_core::time::parse_flexible(&previous.sent_at) else {
                continue;
            };
            if now <= sent_at {
                continue;
            }
            let mut failed = false;
            if apply {
                let mut state = format!(
                    "connection lost: {} persisted after resume",
                    mv_core::redact::redact(signal.as_str()),
                );
                if let Some(path) = crate::breaker::write_evidence(
                    project_root,
                    &account.pool,
                    &task.task_id,
                    now,
                    &text,
                ) {
                    state.push_str(&format!(" (evidence: {})", path.display()));
                }
                failed = mv_state::tasks::record_stranded_closure(
                    project_root,
                    &task.task_id,
                    TaskStatus::Failed,
                    &state,
                    Some(pane),
                );
            }
            results.push(StuckResume {
                task_id: task.task_id.clone(),
                pane: pane.to_string(),
                sent: false,
                failed,
                held: None,
            });
            continue;
        }

        if !apply {
            results.push(StuckResume {
                task_id: task.task_id.clone(),
                pane: pane.to_string(),
                sent: false,
                failed: false,
                held: None,
            });
            continue;
        }
        if !mv_state::nudge_memory::claim_stuck_resume(project_root, &task.task_id, &recorded, now)
        {
            continue;
        }
        let prompt = nudge_prompt(project_root, task, STUCK_RESUME_PROMPT);
        let delivery = send(agents, herdr, task, pane, &account.kind, &prompt);
        if matches!(delivery, Delivery::Held(_)) {
            // Nothing was sent: the claim goes back, and this does not count
            // as one of the failed sends bounded below.
            mv_state::nudge_memory::release_stuck_resume_claim(
                project_root,
                &task.task_id,
                &recorded,
            );
        } else if delivery.sent() {
            // Finding 3 (critic `3c0098`): arm the escalation safety net on
            // every successful send, not only one into a still-`Working`
            // pane. An idle/done pane matching `stuck_pane_re` is the usual
            // post-drop shape, and a claim left at `pane: None` can never
            // satisfy the escalation branch's own pane/fingerprint match
            // above, so a truly frozen idle lane got one resume and then
            // nothing, forever.
            mv_state::nudge_memory::remember_stuck_resume_signal(
                project_root,
                &task.task_id,
                pane,
                &text,
                &recorded,
            );
        } else {
            // Finding 4 (critic `3c0098`): during a send outage this
            // claim/fail/release cycle would otherwise repeat every pass
            // forever, and the escalation branch above never arms (it
            // needs a confirmed `pane`/`fingerprint`, which only a
            // successful send ever sets). Release for a fresh retry up to
            // `MAX_STUCK_RESUME_SEND_ATTEMPTS` consecutive failures; once
            // that bound is spent, arm the escalation on the text this
            // attempt tried to send instead of releasing again, so a
            // persisting outage's own banner is watched for rather than
            // retried without end. Short of that bound, this claim must
            // still survive a failed send the way `nudge_idle_lanes_to_
            // finish`'s one-shot claim does not (module doc comment): it
            // is also the escalate-to-`failed` safety net's only way to
            // recognize "this exact pane/text already got its resume,"
            // which a claim stuck at `pane: None` can never satisfy again
            // (card `20261117-b-437eeb`).
            let attempts = mv_state::nudge_memory::record_stuck_resume_send_failure(
                project_root,
                &task.task_id,
            );
            if attempts < MAX_STUCK_RESUME_SEND_ATTEMPTS {
                mv_state::nudge_memory::release_stuck_resume_claim(
                    project_root,
                    &task.task_id,
                    &recorded,
                );
            } else {
                mv_state::nudge_memory::remember_stuck_resume_signal(
                    project_root,
                    &task.task_id,
                    pane,
                    &text,
                    &recorded,
                );
            }
        }
        results.push(StuckResume {
            task_id: task.task_id.clone(),
            pane: pane.to_string(),
            sent: delivery.sent(),
            failed: false,
            held: delivery.held(),
        });
    }
    results
}

/// Send [`RUNTIME_CAP_PROMPT`] to every RUNNING/STALLED task whose
/// account's `max_runtime_minutes` it has exceeded — or, for one already
/// sent its one cap prompt, still running `STUCK_AFTER_MINUTES` past that
/// prompt (however late it went out), AND corroborated per the module doc
/// comment's rework note, escalate to a recorded `failed` outcome instead of leaving it with no
/// further automated signal (Scout `20261117-scout-342332` rank 6, reworked
/// task `20261117-builder-f4e16e`; see the module doc comment for the
/// claim-then-act/`apply` contract and what this escalation mirrors from
/// [`resume_stuck_lanes`]'s own). Time past that grace, alone, is
/// never enough: a healthy lane still `Working` with ordinary pane text
/// gets no further action beyond the one cap prompt already sent — real
/// configs set caps as low as 40 minutes, and healthy agents routinely run
/// longer than that.
#[allow(clippy::too_many_arguments)]
pub fn cap_long_running_lanes(
    project_root: &Path,
    tasks: &[SweepTask],
    live: &[LiveAgentStatus],
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    agents: &mut impl AgentPanes,
    herdr: &mut impl Herdr,
) -> Vec<RuntimeCap> {
    let recorded = recorded_task_ids(tasks);
    let heavy_busy = live_heavy_task_ids(config);
    let mut results = Vec::new();
    for task in tasks {
        if !base_running_candidate(task) {
            continue;
        }
        let pane = task
            .pane
            .as_deref()
            .expect("base_running_candidate checked pane");
        if !is_live(live, task) {
            continue;
        }
        let Some(account) = account_for(task, config) else {
            continue;
        };
        let Some(cap_minutes) = account.max_runtime_minutes else {
            continue;
        };
        let Some(elapsed) = elapsed_since(task, now, sleep_intervals) else {
            continue;
        };
        if elapsed < time::Duration::minutes(i64::from(cap_minutes)) {
            continue;
        }
        if startup_grace_active(task, account, now, sleep_intervals) {
            continue;
        }
        if let Some(prompted_at) =
            mv_state::nudge_memory::runtime_cap_sent_at(project_root, &task.task_id, &recorded)
        {
            let since_prompt = idle_elapsed(prompted_at, now, sleep_intervals);
            if !apply || since_prompt < time::Duration::minutes(STUCK_AFTER_MINUTES) {
                continue;
            }
            let Some(text) = safe_pane_text(herdr, task, pane, &account.kind) else {
                continue;
            };
            let working = pane_status(live, task) == Some(AgentState::Working);
            // A healthy lane still `Working` past its cap gets no further
            // action beyond the one cap prompt already sent: time alone is
            // not a corroborating signal (real configs set caps as low as
            // 40 minutes, and healthy agents routinely run longer). This
            // escalation fires only once a second, independent signal also
            // holds: the agent is no longer `Working` at all (idle/done,
            // with no terminal status file — already guaranteed by
            // `base_running_candidate` above, so "idle" here means exactly
            // "not actually running anymore"), or, while still `Working`,
            // the pane shows the same connection-loss banner
            // `resume_stuck_lanes`'s own `find_stuck_signal` requires in
            // that state.
            if working && !connection_loss_re().is_match(&text) {
                continue;
            }
            let mut state = format!(
                "runtime cap exceeded: {} {} minutes after the cap prompt ({}m cap)",
                if working {
                    "connection lost, persisted"
                } else {
                    "agent idle with no result"
                },
                since_prompt.whole_minutes(),
                cap_minutes,
            );
            // Evidence (and the breaker lookup it feeds) is written only
            // when the pane text itself proves a vendor/account error the
            // breaker already classifies — never for a plain timeout, which
            // proves nothing about the account and must not trip its pool.
            if let Some(verdict) = crate::limits::classify(&text, &account.kind, Some(now)) {
                if let Some(path) = crate::breaker::write_evidence(
                    project_root,
                    &account.pool,
                    &task.task_id,
                    now,
                    &text,
                ) {
                    state.push_str(&format!(
                        " (evidence: {}, rule: {})",
                        path.display(),
                        verdict.rule
                    ));
                }
            }
            let failed = mv_state::tasks::record_stranded_closure(
                project_root,
                &task.task_id,
                TaskStatus::Failed,
                &state,
                Some(pane),
            );
            results.push(RuntimeCap {
                task_id: task.task_id.clone(),
                pane: pane.to_string(),
                sent: false,
                failed,
                held: None,
            });
            continue;
        }
        let Some(text) = safe_pane_text(herdr, task, pane, &account.kind) else {
            continue;
        };
        // A runtime cap is a deliberate limit, so it MAY still fire on a
        // busy pane. Telling a lane to wrap up mid-suite causes the same
        // harm as a finish nudge, though, and this path has no existing
        // "past the cap by a large margin" notion — skip while the pane
        // is busy with background work and let the next sweep retry once
        // the shell finishes.
        if crate::dispatch::pane_busy_with_background_work(&account.kind, &text) {
            continue;
        }
        // A live heavy holder or waiter for this task is still using a
        // slot (card `20261211-b-776889`). Skip the same way as a busy
        // pane: before the dry-run list and the one-shot claim.
        if heavy_busy
            .as_ref()
            .is_some_and(|ids| ids.contains(task.task_id.as_str()))
        {
            continue;
        }
        if !apply {
            results.push(RuntimeCap {
                task_id: task.task_id.clone(),
                pane: pane.to_string(),
                sent: false,
                failed: false,
                held: None,
            });
            continue;
        }
        if !mv_state::nudge_memory::claim_runtime_cap(project_root, &task.task_id, &recorded, now) {
            continue;
        }
        let prompt = nudge_prompt(project_root, task, RUNTIME_CAP_PROMPT);
        let delivery = send(agents, herdr, task, pane, &account.kind, &prompt);
        if matches!(delivery, Delivery::Held(_)) {
            // Nothing was sent: the claim goes back, and this does not count
            // as one of the failed sends bounded below.
            mv_state::nudge_memory::release_runtime_cap_claim(
                project_root,
                &task.task_id,
                &recorded,
            );
        } else if !delivery.sent() {
            // Mirrors `resume_stuck_lanes`'s own `release_stuck_resume_claim`
            // (card `20261117-b-437eeb`): a claim reserved but never
            // actually sent must not be left permanently spent, or this
            // task gets neither a retried cap prompt nor the escalation
            // above ever again. Finding 4 (critic `3c0098`) bounds that
            // retry: past `MAX_RUNTIME_CAP_SEND_ATTEMPTS` consecutive
            // failures, stop releasing and leave the claim spent instead —
            // unlike resume's own claim, the cap escalation leg above
            // needs no pane/fingerprint of its own to arm, only
            // `runtime_cap_already_sent`, so a claim left spent is already
            // everything that escalation needs to fire on a later pass.
            let attempts = mv_state::nudge_memory::record_runtime_cap_send_failure(
                project_root,
                &task.task_id,
            );
            if attempts < MAX_RUNTIME_CAP_SEND_ATTEMPTS {
                mv_state::nudge_memory::release_runtime_cap_claim(
                    project_root,
                    &task.task_id,
                    &recorded,
                );
            }
        }
        results.push(RuntimeCap {
            task_id: task.task_id.clone(),
            pane: pane.to_string(),
            sent: delivery.sent(),
            failed: false,
            held: delivery.held(),
        });
    }
    results
}

/// The prompt a dispatch types to hand over `brief`: exactly the format
/// string of `runner::deliver_prompt`, duplicated here rather than exposed
/// from `runner/delivery.rs`: this task's own write scope (card `20261114-b-4d8baf`)
/// permits a visibility-only change there, not a new function.
pub fn dispatch_brief_prompt(brief: &Path) -> String {
    format!(
        "Read `{}` and execute it. Follow its write scope exactly. Write your findings to `{}` and then write `done`, `blocked`, or `failed` to `{}`.",
        brief.display(),
        brief.with_file_name("result.md").display(),
        brief.with_file_name("status").display(),
    )
}

/// Both brief roots a writing lane can actually hold its own reconstructed
/// dispatch prompt under: the project's own task directory
/// ([`mv_state::paths::TaskPaths`]), and the worktree lane's own copy of
/// the same path — a worktree-only lane (design `20261115-seer-c2c967`'s
/// own example, `20261115-builder-7abd49`) keeps its brief solely under
/// the worktree path, so a project-only reconstruction would miss it.
/// Neither path needs to exist on disk: only the string this task's own
/// dispatch would have typed matters for the composer-text match below.
fn reconstructed_dispatch_prompts(project_root: &Path, task_id: &str) -> Vec<String> {
    let mut prompts = Vec::new();
    if let Ok(paths) = mv_state::paths::TaskPaths::for_task(project_root, task_id) {
        prompts.push(dispatch_brief_prompt(&paths.brief()));
    }
    let worktree_brief = project_root
        .join(".multiverse")
        .join("worktrees")
        .join(task_id)
        .join(".multiverse")
        .join("tasks")
        .join(task_id)
        .join("brief.md");
    prompts.push(dispatch_brief_prompt(&worktree_brief));
    prompts
}

/// The composer's own inner line — `kind`'s own marker up to the next of
/// `│`, `╰`, or a newline — trimmed, and read as empty when what remains
/// is only a `─` rule. Deliberately narrower than
/// `runner::screens::prompt_still_in_composer`'s own whitespace-and-
/// border-stripped region: that region still reads as non-empty once a
/// *known* composer's own footer chrome is in it (the grok empty-composer
/// fixture, `tests/fixtures/rate-limit/grok-weekly-quota-remaining.txt`,
/// keeps "Weekly limit left …" there), and this function exists
/// specifically to tell that apart from genuinely unknown typed text.
/// `None` when no marker is found at all — the same "not a recognisable
/// composer" refusal `runner::screens::prompt_still_in_composer` gives.
fn composer_inner_text(text: &str, kind: &str) -> Option<String> {
    let marker = composer_marker(kind);
    let start = text.rfind(marker)?;
    let after = &text[start + marker.len()..];
    let mut inner = String::new();
    for ch in after.chars() {
        if matches!(ch, '│' | '╰' | '\n') {
            break;
        }
        inner.push(ch);
    }
    let trimmed = inner.trim();
    if trimmed.chars().all(|c| c == '─') {
        return Some(String::new());
    }
    Some(trimmed.to_string())
}

const COMPOSER_ENTER_MEMORY_FILENAME: &str = "composer-enter-memory.json";

/// This module's own one-shot claim file for [`submit_unsubmitted_composers`]
/// — not [`mv_state::nudge_memory`] (see the module doc comment for why).
fn composer_enter_memory_path(project_root: &Path) -> PathBuf {
    project_root
        .join(".multiverse")
        .join(COMPOSER_ENTER_MEMORY_FILENAME)
}

fn composer_enter_lock_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".lock");
    PathBuf::from(p)
}

fn load_composer_enter_map(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn composer_enter_already_sent(project_root: &Path, task_id: &str) -> bool {
    load_composer_enter_map(&composer_enter_memory_path(project_root)).contains_key(task_id)
}

/// Atomically reserve `key`'s one composer Enter, the same
/// claim-then-act contract every map in this module's companion
/// [`mv_state::nudge_memory`] already uses: `true` only for the call that
/// wins the reservation. `key` is a task id or a [`followup_composer_key`].
/// Like those maps, a claim also drops every entry of a task in `recorded`:
/// [`base_running_candidate`] never looks at such a task again, and one
/// lane can leave a follow-up key per composer text it ever showed.
fn claim_composer_enter(
    project_root: &Path,
    key: &str,
    recorded: &BTreeSet<&str>,
    now: OffsetDateTime,
) -> bool {
    let path = composer_enter_memory_path(project_root);
    let Ok(_guard) = mv_core::lock::acquire_default(
        &composer_enter_lock_path(&path),
        COMPOSER_ENTER_MEMORY_FILENAME,
    ) else {
        return false;
    };
    let mut map = load_composer_enter_map(&path);
    if map.contains_key(key) {
        return false;
    }
    map.retain(|key, _| !recorded.contains(composer_key_task(key)));
    map.insert(key.to_string(), mv_core::time::format_seconds_utc(now));
    let bytes = serde_json::to_vec(&map).expect("claim map always serializes");
    mv_core::atomic::write_atomic(&path, &bytes).is_ok()
}

/// Give back a [`claim_composer_enter`] whose Enter was never pressed because
/// the box had changed. Best effort: on an error the claim stays spent.
fn release_composer_enter(project_root: &Path, key: &str) {
    let path = composer_enter_memory_path(project_root);
    let Ok(_guard) = mv_core::lock::acquire_default(
        &composer_enter_lock_path(&path),
        COMPOSER_ENTER_MEMORY_FILENAME,
    ) else {
        return;
    };
    let mut map = load_composer_enter_map(&path);
    if map.remove(key).is_some() {
        let bytes = serde_json::to_vec(&map).expect("claim map always serializes");
        let _ = mv_core::atomic::write_atomic(&path, &bytes);
    }
}

/// The task a composer-memory key belongs to: a bare task id,
/// `followup:<task>:…` ([`followup_composer_key`]) or `pending:<task>:…`
/// ([`observe_followup_composer`]).
fn composer_key_task(key: &str) -> &str {
    key.strip_prefix("followup:")
        .or_else(|| key.strip_prefix("pending:"))
        .and_then(|rest| rest.split(':').next())
        .unwrap_or(key)
}

/// The canned nudge a Claude lane's box still holds below its last done
/// banner, exactly as this module would type it and with nothing else in the
/// box. Any other text there may be a person's half-typed line, which must
/// never be submitted for them (card `20261229-b-39a0c4`).
fn unsubmitted_nudge(
    project_root: &Path,
    task: &SweepTask,
    screen: &str,
    text: &str,
    kind: &str,
) -> Option<String> {
    if kind != "claude" {
        return None;
    }
    let composer = text.rfind(composer_marker(kind))?;
    if !text[..composer]
        .lines()
        .any(|line| turn_done_re().is_match(line))
    {
        return None;
    }
    [
        FINISH_NUDGE_PROMPT,
        STUCK_RESUME_PROMPT,
        RUNTIME_CAP_PROMPT,
        STALL_WAKE_PROMPT,
    ]
    .into_iter()
    .map(|prefix| nudge_prompt(project_root, task, prefix))
    .find(|prompt| input_line::holds_only(screen, prompt, kind, false))
}

/// The claim key of an [`unsubmitted_nudge`]; observation across two idle
/// passes supplies the evidence that it is stuck.
fn followup_composer_key(task: &SweepTask, text: &str) -> Option<String> {
    Some(format!(
        "followup:{}:{}:{}",
        task.task_id,
        task.pane.as_deref()?,
        mv_state::nudge_memory::fingerprint(text),
    ))
}

/// Keep the existing string-to-timestamp memory format. Pending keys are
/// observations, not spent Enter claims. A changed pane, busy agent or
/// failed/dialog read clears the observation; dry runs never seed it.
fn observe_followup_composer(
    project_root: &Path,
    task_id: &str,
    key: Option<&str>,
    apply: bool,
    now: OffsetDateTime,
) -> bool {
    let path = composer_enter_memory_path(project_root);
    let prefix = format!("pending:{task_id}:");
    let pending = key.map(|key| format!("{prefix}{key}"));
    let previous = load_composer_enter_map(&path);
    if !apply {
        return pending
            .as_ref()
            .is_some_and(|key| previous.contains_key(key));
    }
    if pending.is_none() && !previous.keys().any(|key| key.starts_with(&prefix)) {
        return false;
    }
    let Ok(_guard) = mv_core::lock::acquire_default(
        &composer_enter_lock_path(&path),
        COMPOSER_ENTER_MEMORY_FILENAME,
    ) else {
        return false;
    };
    let mut map = load_composer_enter_map(&path);
    let seen = pending.as_ref().is_some_and(|key| map.contains_key(key));
    let before = map.clone();
    map.retain(|key, _| !key.starts_with(&prefix) || Some(key) == pending.as_ref());
    if let Some(pending) = pending {
        map.entry(pending)
            .or_insert_with(|| mv_core::time::format_seconds_utc(now));
    }
    if map != before {
        let bytes = serde_json::to_vec(&map).expect("claim map always serializes");
        if mv_core::atomic::write_atomic(&path, &bytes).is_err() {
            return false;
        }
    }
    seen
}

fn send_enter(herdr: &mut impl Herdr, name: &str) -> bool {
    herdr
        .call(&argv::agent_send_keys(name, &["Enter"]), SEND_TIMEOUT)
        .map(|result| result.ok())
        .unwrap_or(false)
}

/// [`submit_unsubmitted_composers`]'s own result: the Enter-or-would-Enter
/// outcomes, the report-only unsubmitted-composer notes, and the set of
/// task ids held out of the three canned-prompt senders this pass —
/// whether because their own Enter already claimed this task, or because
/// their composer holds unknown text no sender may type over.
#[derive(Debug, Default)]
struct ComposerCheck {
    holds: Vec<ComposerHold>,
    unsubmitted: Vec<String>,
    held: HashSet<String>,
}

/// Card `20261114-b-4d8baf`'s safety net, design `20261115-seer-c2c967`:
/// press the one Enter a lane's own composer needs when it still holds
/// this task's own reconstructed dispatch brief, unsubmitted — before any
/// of the three canned-prompt senders below can type a competing prompt
/// over it. Reuses [`finish_nudge_base_eligible`]'s own candidate set
/// (not yet recorded, no status file, a recognised local/codex/claude
/// account past its own startup grace, no result on disk) and
/// [`safe_pane_text`]'s own dialog/menu/vendor-dialog refusal, so this
/// never acts on any of the same five dialog shapes those already screen.
///
/// Three outcomes per eligible task:
/// - the composer holds exactly one of [`reconstructed_dispatch_prompts`]
///   and nothing else: one `send-keys … Enter`, no second Enter once
///   [`composer_enter_already_sent`] is already true. The box is read again
///   right before the key; if it changed, nothing is pressed and
///   [`release_composer_enter`] gives the claim back.
/// - the composer holds other text: a canned nudge of this module's own,
///   alone in a Claude box below a done banner ([`unsubmitted_nudge`]), gets
///   its own Enter after two unchanged idle passes. Any other text may be a
///   person's half-typed line and gets no Enter, however long it sits there
///   (card `20261229-b-39a0c4`). It is reported as `"unsubmitted composer:
///   <id>"` and always held out of the three senders below.
/// - the composer is empty, or shows only a grey suggestion: no hold at
///   all — the three senders below see this task exactly as before.
#[allow(clippy::too_many_arguments)]
fn submit_unsubmitted_composers(
    project_root: &Path,
    tasks: &[SweepTask],
    live: &[LiveAgentStatus],
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    agents: &mut impl AgentPanes,
    herdr: &mut impl Herdr,
) -> ComposerCheck {
    let mut check = ComposerCheck::default();
    let recorded = recorded_task_ids(tasks);
    for task in tasks {
        if !finish_nudge_base_eligible(task, config, project_root, now, sleep_intervals) {
            observe_followup_composer(project_root, &task.task_id, None, apply, now);
            continue;
        }
        let pane = task.pane.as_deref().expect("base_eligible checked pane");
        if !pane_status(live, task).is_some_and(AgentState::is_ready_for_input) {
            observe_followup_composer(project_root, &task.task_id, None, apply, now);
            continue;
        }
        let Some(account) = account_for(task, config) else {
            continue;
        };
        let kind = account.kind.as_str();
        let Some(screen) = safe_pane_screen(herdr, pane, kind) else {
            observe_followup_composer(project_root, &task.task_id, None, apply, now);
            continue;
        };
        let text = input_line::plain(&screen);
        // Sweep has no before-send observation. A placeholder may belong to a
        // human, so a collapsed paste never earns an Enter here.
        let brief = reconstructed_dispatch_prompts(project_root, &task.task_id)
            .into_iter()
            .find(|prompt| input_line::holds_only(&screen, prompt, kind, false));
        let nudge = match brief {
            Some(_) => None,
            None => unsubmitted_nudge(project_root, task, &screen, &text, kind),
        };
        let followup = nudge
            .as_ref()
            .and_then(|_| followup_composer_key(task, &text));
        let followup_ready =
            observe_followup_composer(project_root, &task.task_id, followup.as_deref(), apply, now);
        let matched = brief.is_some();
        if let Some(prompt) = brief.or(nudge).filter(|_| matched || followup_ready) {
            // Held out of the three senders below regardless of claim
            // state: a brief still positively matched in the composer
            // must never receive a competing canned prompt on top of it,
            // whether this is the first pass to see it or a later one
            // whose own Enter already claimed this task's one-time slot.
            check.held.insert(task.task_id.clone());
            let claim_key = if matched {
                task.task_id.as_str()
            } else {
                followup.as_deref().expect("ready follow-up has a key")
            };
            if composer_enter_already_sent(project_root, claim_key) {
                continue;
            }
            if !apply {
                check.holds.push(ComposerHold {
                    task_id: task.task_id.clone(),
                    pane: pane.to_string(),
                    sent: false,
                });
                continue;
            }
            if !claim_composer_enter(project_root, claim_key, &recorded, now) {
                continue;
            }
            let name = task.agent.as_deref().expect("base_eligible checked agent");
            let safe = if matched {
                pane_still_hosts_task_agent(agents, task, pane)
            } else {
                agents.list_checked().is_some_and(|fresh| {
                    fresh.iter().any(|agent| {
                        agent.pane_id == pane
                            && agent.name.as_deref() == Some(name)
                            && agent.status.is_some_and(AgentState::is_ready_for_input)
                    })
                })
            };
            // Read last: nothing may sit between this look at the box and the
            // Enter. A person who typed on behind the prompt meanwhile gets
            // no Enter, and the slot is not spent.
            if safe
                && !safe_pane_screen(herdr, pane, kind)
                    .is_some_and(|screen| input_line::holds_only(&screen, &prompt, kind, false))
            {
                release_composer_enter(project_root, claim_key);
                check
                    .unsubmitted
                    .push(format!("unsubmitted composer: {}", task.task_id));
                continue;
            }
            let sent = safe && send_enter(herdr, name);
            check.holds.push(ComposerHold {
                task_id: task.task_id.clone(),
                pane: pane.to_string(),
                sent,
            });
            continue;
        }
        let holds_text = match input_line::input_line(&screen, kind) {
            InputLine::Empty => false,
            InputLine::Typed => true,
            InputLine::Unknown => {
                composer_inner_text(&text, kind).is_some_and(|inner| !inner.is_empty())
            }
        };
        if holds_text {
            check.held.insert(task.task_id.clone());
            check
                .unsubmitted
                .push(format!("unsubmitted composer: {}", task.task_id));
        }
    }
    check
}

/// Time since `first_seen` (an unchanged pane, or a sent cap prompt),
/// discounting the slice of `sleep_intervals` that overlaps it — the same
/// floor-at-zero arithmetic [`elapsed_since`] applies to a task's own window.
fn idle_elapsed(
    first_seen: OffsetDateTime,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
) -> time::Duration {
    let sleep_minutes =
        crate::hostsleep::sleep_minutes_overlapping(sleep_intervals, first_seen, now);
    ((now - first_seen) - time::Duration::minutes(sleep_minutes)).max(time::Duration::ZERO)
}

/// Send [`STALL_WAKE_PROMPT`] to every Claude lane whose background job
/// finished without waking it (card `20261122-b-3acaeb`; see the module
/// doc comment). Every check that needs no pane read runs first, so a lane
/// whose finish nudge is still unspent, or whose wake is already spent,
/// costs no Herdr call here. A pane read that passes every text check is
/// recorded in idle-pane memory only on an applying pass. Under
/// `apply=false` (`sweep --dry-run` or a halt) or `MULTIVERSE_READ_ONLY=1`
/// [`mv_state::nudge_memory::idle_pane_since`] still returns the stored
/// first-seen so a preview can fire, but never creates or rewrites
/// `.multiverse/idle-pane-memory.json` (card `20261122-b-7378a4`).
#[allow(clippy::too_many_arguments)]
pub fn wake_stalled_lanes(
    project_root: &Path,
    tasks: &[SweepTask],
    live: &[LiveAgentStatus],
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    agents: &mut impl AgentPanes,
    herdr: &mut impl Herdr,
) -> Vec<StallWake> {
    let recorded = recorded_task_ids(tasks);
    let live_panes: Vec<String> = live.iter().map(|agent| agent.pane_id.clone()).collect();
    let mut results = Vec::new();
    for task in tasks {
        if !finish_nudge_base_eligible(task, config, project_root, now, sleep_intervals) {
            continue;
        }
        let Some(account) = account_for(task, config) else {
            continue;
        };
        if account.kind != "claude" {
            continue;
        }
        let pane = task.pane.as_deref().expect("base_eligible checked pane");
        if !pane_status(live, task).is_some_and(AgentState::is_ready_for_input) {
            continue;
        }
        if !mv_state::nudge_memory::finish_nudge_already_sent(
            project_root,
            &task.task_id,
            &recorded,
        ) {
            continue;
        }
        if mv_state::nudge_memory::stall_wake_already_sent(project_root, &task.task_id, &recorded) {
            continue;
        }
        let Some(text) = safe_pane_text(herdr, task, pane, &account.kind) else {
            continue;
        };
        // A footer still showing a running shell or monitor means the job
        // the lane is waiting on has not finished (card
        // `20261122-b-e98304`): never wake it, even when an earlier
        // background command's completion line reads as unwoken.
        if stuck_pane_re().is_match(&text)
            || waiting_on_shell(&text)
            || !background_job_finished_unwoken(&text)
        {
            continue;
        }
        let Some(first_seen) = mv_state::nudge_memory::idle_pane_since(
            project_root,
            pane,
            &text,
            &live_panes,
            now,
            apply,
        ) else {
            continue;
        };
        if idle_elapsed(first_seen, now, sleep_intervals)
            < time::Duration::minutes(STALL_WAKE_AFTER_MINUTES)
        {
            continue;
        }
        if !apply {
            results.push(StallWake {
                task_id: task.task_id.clone(),
                pane: pane.to_string(),
                sent: false,
                held: None,
            });
            continue;
        }
        if !mv_state::nudge_memory::claim_stall_wake(project_root, &task.task_id, &recorded, now) {
            continue;
        }
        let prompt = nudge_prompt(project_root, task, STALL_WAKE_PROMPT);
        let delivery = send(agents, herdr, task, pane, &account.kind, &prompt);
        if matches!(delivery, Delivery::Held(_)) {
            // Nothing was sent, so the one-time slot is not spent.
            mv_state::nudge_memory::release_stall_wake_claim(
                project_root,
                &task.task_id,
                &recorded,
            );
        }
        results.push(StallWake {
            task_id: task.task_id.clone(),
            pane: pane.to_string(),
            sent: delivery.sent(),
            held: delivery.held(),
        });
    }
    results
}

/// Run all three nudges for one project's already-fetched `tasks`. Calls
/// [`mv_state::tasks::AgentPanes::list_checked`] — the one Herdr `agent
/// list` round trip every function above shares — only when at least one
/// task could plausibly qualify for any of them
/// (`base_running_candidate`); a failed listing (`None`) is read the
/// same way, "nothing live enough to act on," so a Herdr outage never
/// looks like zero candidates found by exhaustive search.
#[allow(clippy::too_many_arguments)]
pub fn run(
    project_root: &Path,
    tasks: &[SweepTask],
    config: &Config,
    apply: bool,
    now: OffsetDateTime,
    sleep_intervals: &[crate::hostsleep::SleepInterval],
    agents: &mut impl AgentPanes,
    herdr: &mut impl Herdr,
) -> NudgeOutcome {
    if !tasks.iter().any(base_running_candidate) {
        return NudgeOutcome::default();
    }
    let Some(live) = agents.list_checked() else {
        return NudgeOutcome::default();
    };
    let composer_check = submit_unsubmitted_composers(
        project_root,
        tasks,
        &live,
        config,
        apply,
        now,
        sleep_intervals,
        agents,
        herdr,
    );
    let remaining: Vec<SweepTask> = tasks
        .iter()
        .filter(|task| !composer_check.held.contains(&task.task_id))
        .cloned()
        .collect();
    let stuck = stuck_notes(
        project_root,
        tasks,
        &live,
        config,
        apply,
        now,
        sleep_intervals,
        herdr,
    );
    let finish = nudge_idle_lanes_to_finish(
        project_root,
        &remaining,
        &live,
        config,
        apply,
        now,
        sleep_intervals,
        agents,
        herdr,
    );
    let resume = resume_stuck_lanes(
        project_root,
        &remaining,
        &live,
        config,
        apply,
        now,
        sleep_intervals,
        agents,
        herdr,
    );
    // Finding 2 (critic `3c0098`): at most one canned prompt per lane per
    // pass. `resume` and `cap` both read the same pre-pass `remaining`
    // snapshot and neither sees the other's claims or writes, so a lane
    // `resume_stuck_lanes` just sent a resume to (or escalated to
    // `failed`) could still look cap-eligible to a `cap_long_running_lanes`
    // call that never re-reads anything. Drop every task id `resume`
    // touched at all this pass — previewed, sent, or escalated — from
    // cap's own input; the skipped one stays eligible next pass, once
    // resume no longer has anything to say about it (its stuck signal no
    // longer confirms, or its claim already resolved).
    let resumed_ids: HashSet<&str> = resume.iter().map(|r| r.task_id.as_str()).collect();
    let cap_candidates: Vec<SweepTask> = remaining
        .iter()
        .filter(|task| !resumed_ids.contains(task.task_id.as_str()))
        .cloned()
        .collect();
    let cap = cap_long_running_lanes(
        project_root,
        &cap_candidates,
        &live,
        config,
        apply,
        now,
        sleep_intervals,
        agents,
        herdr,
    );
    // Card `20261122-b-3acaeb`: the stall wake runs last and, keeping
    // finding 2's one-canned-prompt-per-lane-per-pass rule, never sees a
    // task finish, resume or cap touched this pass. Finish matters most:
    // a finish nudge claimed moments ago already reads as spent, so
    // without this filter the same pass could wake the lane it just
    // nudged.
    let touched: HashSet<&str> = finish
        .iter()
        .map(|n| n.task_id.as_str())
        .chain(resume.iter().map(|r| r.task_id.as_str()))
        .chain(cap.iter().map(|c| c.task_id.as_str()))
        .collect();
    let wake_candidates: Vec<SweepTask> = remaining
        .iter()
        .filter(|task| !touched.contains(task.task_id.as_str()))
        .cloned()
        .collect();
    let stall_wake = wake_stalled_lanes(
        project_root,
        &wake_candidates,
        &live,
        config,
        apply,
        now,
        sleep_intervals,
        agents,
        herdr,
    );
    NudgeOutcome {
        stuck,
        finish,
        resume,
        composer: composer_check.holds,
        unsubmitted_composer: composer_check.unsubmitted,
        cap,
        stall_wake,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_config::load::Config;
    use mv_herdr::argv::HerdrCommand;
    use mv_herdr::envelope::CommandResult;
    use mv_state::tasks::TaskStatus;
    use serde_json::json;
    use std::time::Duration;

    /// A config with one named codex-kind account, the shape every
    /// `finish_nudge`/`cap`-eligible fixture below starts from, plus
    /// whatever extra `[accounts.codex-main]` keys (`max_runtime_minutes`,
    /// `startup_grace_seconds`, ...) the test needs. Built from real TOML
    /// through [`mv_config::load::load_config_str`], the same fixture
    /// style `commands::sweep`'s own tests and `health.rs`'s already use,
    /// rather than a hand-built [`mv_config::load::Config`] literal —
    /// `Config` carries many fields unrelated to this module that a
    /// literal would have to fake.
    fn config_with_codex_account(extra: &str) -> Config {
        let content = format!(
            "[accounts.codex-main]\n\
             kind = \"codex\"\n\
             config_dir_var = \"CODEX_HOME\"\n\
             config_dir = \"<<PLACEHOLDER: x>>\"\n\
             {extra}\n"
        );
        mv_config::load::load_config_str(&content, Path::new("config.toml")).unwrap()
    }

    /// A config with one named claude-kind account — never local vendor,
    /// but [`finish_nudge_base_eligible`] now treats claude kind the same
    /// as codex (card `20261109-b-946582`), so this account is eligible
    /// once its own startup grace has elapsed.
    fn config_with_claude_account(extra: &str) -> Config {
        let content = format!(
            "[accounts.claude-main]\n\
             kind = \"claude\"\n\
             config_dir_var = \"CLAUDE_CONFIG_DIR\"\n\
             config_dir = \"<<PLACEHOLDER: x>>\"\n\
             command = \"claude\"\n\
             {extra}\n"
        );
        mv_config::load::load_config_str(&content, Path::new("config.toml")).unwrap()
    }

    /// A config with one named grok-kind account — never local vendor,
    /// never codex or claude kind, so [`finish_nudge_base_eligible`] always
    /// refuses it (card `20261109-b-946582`: grok and any other kind stay
    /// excluded from the finish nudge).
    fn config_with_grok_account(extra: &str) -> Config {
        let content = format!(
            "[accounts.grok-main]\n\
             kind = \"grok\"\n\
             config_dir_var = \"GROK_HOME\"\n\
             config_dir = \"<<PLACEHOLDER: x>>\"\n\
             command = \"grok\"\n\
             {extra}\n"
        );
        mv_config::load::load_config_str(&content, Path::new("config.toml")).unwrap()
    }

    fn task(task_id: &str, account: &str, pane: &str, age_minutes: i64) -> SweepTask {
        SweepTask {
            task_id: task_id.to_string(),
            branch: "main".to_string(),
            role: "fixer".to_string(),
            pane: Some(pane.to_string()),
            file_status: None,
            unrecognized_status: None,
            recorded: false,
            agent: Some(format!("{task_id}-agent")),
            account: Some(account.to_string()),
            launch_id: None,
            dispatched_at: Some(mv_core::time::now_utc() - time::Duration::minutes(age_minutes)),
            started_at: Some(mv_core::time::now_utc() - time::Duration::minutes(age_minutes)),
            dispatch_ordinal: 0,
            status: None,
            outcome_state: None,
            outcome_ordinal: None,
            revisions: 0,
            brief_held: false,
            pane_reused: false,
        }
    }

    /// Removed on drop, including on panic (card `20261115-b-3e0fde`: the
    /// plain `PathBuf` this replaced only cleaned up on each test's own
    /// trailing `remove_dir_all` call, so an earlier assertion failure left
    /// it behind in `TMPDIR`). `Deref`s to `Path` so every existing call
    /// site keeps reading `&root`/`root.join(...)` unchanged.
    struct TempProject(std::path::PathBuf);
    impl std::ops::Deref for TempProject {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl AsRef<std::path::Path> for TempProject {
        fn as_ref(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempProject {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn temp_project() -> TempProject {
        let project = TempProject(mv_core::test_support::private_tempdir().keep());
        std::fs::create_dir(project.join(".multiverse")).unwrap();
        project
    }

    /// The brief of the lane `t1`, spelled as the sweep spells it.
    fn lane_brief(root: &Path) -> PathBuf {
        root.join(".multiverse")
            .join("worktrees")
            .join("t1")
            .join(".multiverse")
            .join("tasks")
            .join("t1")
            .join("brief.md")
    }

    struct FakeAgents {
        live: Vec<LiveAgentStatus>,
    }

    impl AgentPanes for FakeAgents {
        fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
            self.live
                .iter()
                .map(|agent| mv_state::tasks::LiveAgent {
                    pane_id: agent.pane_id.clone(),
                })
                .collect()
        }
        fn close(&mut self, _pane_id: &str) -> bool {
            true
        }
        fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
            Some(self.live.clone())
        }
    }

    struct FakeHerdr {
        pane_text: &'static str,
        prompts: Vec<String>,
    }

    /// `pane_text` as a styled read returns it. A real agent draws its input
    /// box; most screens here leave it out, so an empty one (Claude's, then
    /// Codex's) is added under any screen without a marker of its own.
    fn styled_screen(pane_text: &str) -> String {
        if pane_text.contains(['❯', '›']) {
            return pane_text.to_string();
        }
        format!("{pane_text}\n❯ \n────\n› \n")
    }

    impl Herdr for FakeHerdr {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, crate::runner::RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("pane", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: if command.argv.iter().any(|arg| arg == "--ansi") {
                        styled_screen(self.pane_text)
                    } else {
                        self.pane_text.to_string()
                    },
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                ("agent", "prompt") => {
                    self.prompts.push(command.argv[4].clone());
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: Some(json!({"result": {}})),
                        protocol_error: None,
                    })
                }
                ("agent", "send-keys") => {
                    // Recorded as `"Enter:<name>"` in the same `prompts`
                    // vec every canned-prompt assertion already reads —
                    // no existing test's own pane text matches a
                    // reconstructed dispatch brief, so no existing
                    // assertion sees this new arm fire.
                    self.prompts.push(format!("Enter:{}", command.argv[3]));
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: Some(json!({"result": {}})),
                        protocol_error: None,
                    })
                }
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    #[test]
    fn zero_candidates_never_touches_agent_panes_or_herdr() {
        struct PanicAgents;
        impl AgentPanes for PanicAgents {
            fn list(&mut self) -> Vec<mv_state::tasks::LiveAgent> {
                panic!("list should never be called")
            }
            fn close(&mut self, _pane_id: &str) -> bool {
                panic!("close should never be called")
            }
            fn list_checked(&mut self) -> Option<Vec<LiveAgentStatus>> {
                panic!("list_checked should never be called")
            }
        }
        struct PanicHerdr;
        impl Herdr for PanicHerdr {
            fn call(
                &mut self,
                _command: &HerdrCommand,
                _timeout: Duration,
            ) -> Result<CommandResult, crate::runner::RunnerError> {
                panic!("herdr should never be called")
            }
        }

        let root = temp_project();
        let config = config_with_codex_account("");
        let recorded_task = SweepTask {
            recorded: true,
            ..task("t1", "codex-main", "w1:p1", 5)
        };
        let outcome = run(
            &root,
            std::slice::from_ref(&recorded_task),
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut PanicAgents,
            &mut PanicHerdr,
        );
        assert!(outcome.finish.is_empty());
        assert!(outcome.resume.is_empty());
        assert!(outcome.cap.is_empty());
    }

    #[test]
    fn every_canned_nudge_addresses_absolute_paths_in_the_actual_lane() {
        // Revert mutation: make nudge_prompt use the project root for multiverse branches.
        // On Windows this adds the drive, without which no path is absolute.
        let root = &std::path::absolute("/project with spaces").unwrap();
        let mut t = task("child", "codex-main", "w1:p1", 1);
        for (branch, expected_root) in [
            ("main", root.clone()),
            ("multiverse/owner", root.join(".multiverse/worktrees/owner")),
        ] {
            t.branch = branch.to_string();
            for prefix in [
                FINISH_NUDGE_PROMPT,
                STUCK_RESUME_PROMPT,
                RUNTIME_CAP_PROMPT,
                STALL_WAKE_PROMPT,
            ] {
                let prompt = nudge_prompt(root, &t, prefix);
                let paths: Vec<_> = prompt.split('`').skip(1).step_by(2).collect();
                assert_eq!(paths.len(), 5);
                for (text, filename) in [(paths[0], "result.md"), (paths[4], "status")] {
                    let path = Path::new(text);
                    assert!(path.is_absolute());
                    assert!(path.starts_with(&expected_root));
                    assert_eq!(
                        path,
                        expected_root.join(".multiverse/tasks/child").join(filename)
                    );
                }
            }
        }
    }

    #[test]
    fn an_idle_codex_lane_with_no_result_gets_nudged_once() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(results[0].sent);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, FINISH_NUDGE_PROMPT)]
        );
        assert!(mv_state::nudge_memory::finish_nudge_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));

        // A second pass must not claim (or send) again.
        let again = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(again.is_empty());
        assert_eq!(herdr.prompts.len(), 1, "no second send");
    }

    /// Card `20261103-b-695405`: `t1`'s pane looked idle and unclaimed in
    /// the snapshot `live` represents, but by the time this send would
    /// fire, Herdr's own fresh listing shows that same pane id now hosts
    /// `other-agent` — `t1`'s own agent finished and the pane was recycled
    /// in between. The finish nudge must never reach that live agent's
    /// pane, and `t1`'s own one-time slot must not read as "sent".
    #[test]
    fn a_pane_recycled_between_snapshot_and_send_is_never_finish_nudged() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let mut recycled = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some("other-agent".to_string()),
                status: Some(AgentState::Idle),
            }],
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut recycled,
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(!results[0].sent, "never send into the recycled pane");
        assert!(
            herdr.prompts.is_empty(),
            "the finish nudge must never reach other-agent's pane"
        );
    }

    /// Card `20261230-b-f84818`. Revert: let `pane_status` and `is_live` ask
    /// by pane id alone, and the pane of an agent that was never `t1`'s is
    /// read, and `t1` reported as nudged and capped.
    #[test]
    fn a_pane_that_is_another_agents_now_is_neither_nudged_nor_capped() {
        let config = config_with_codex_account("max_runtime_minutes = 1");
        let own = task("t1", "codex-main", "w1:p1", 600);
        let mut reused = own.clone();
        reused.pane_reused = true;
        for (t, name) in [(own, "other-agent"), (reused, "t1-agent")] {
            let root = temp_project();
            let live = vec![LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some(name.to_string()),
                status: Some(AgentState::Idle),
            }];
            let mut herdr = FakeHerdr {
                pane_text: "ready for next instruction",
                prompts: Vec::new(),
            };
            let mut agents = FakeAgents { live: live.clone() };
            let tasks = std::slice::from_ref(&t);
            let now = mv_core::time::now_utc();
            let nudged = nudge_idle_lanes_to_finish(
                &root,
                tasks,
                &live,
                &config,
                true,
                now,
                &[],
                &mut agents,
                &mut herdr,
            );
            assert!(nudged.is_empty(), "{name}");
            let capped = cap_long_running_lanes(
                &root,
                tasks,
                &live,
                &config,
                true,
                now,
                &[],
                &mut agents,
                &mut herdr,
            );
            assert!(capped.is_empty(), "{name}");
            assert!(herdr.prompts.is_empty(), "{name}");
        }
    }

    #[test]
    fn a_working_pane_is_never_finish_nudged() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(results.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    #[test]
    fn a_trust_dialog_blocks_the_finish_nudge_without_claiming_the_slot() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "do you trust this folder?",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(results.is_empty());
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::finish_nudge_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn trust_prose_in_scrollback_does_not_block_the_finish_nudge() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let t = task("t1", "claude-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: include_str!(
                "../../../tests/fixtures/sandbox-dialog/claude-idle-with-trust-prose-in-scrollback.txt"
            ),
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(results[0].sent);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, FINISH_NUDGE_PROMPT)]
        );
    }

    #[test]
    fn a_codex_billing_dialog_blocks_the_finish_nudge_without_claiming_the_slot() {
        // Card `20261102-b-bdf745`/`20261102-b-5b1325`: a pane parked on
        // codex's own out-of-credits dialog reports `done`/`idle`, not
        // `blocked` — `classify_prompt` is what catches it here, same as
        // Python's `fail_closed=True` posture.
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: include_str!("../../../tests/fixtures/rate-limit/codex-out-of-credits.txt"),
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(results.is_empty());
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::finish_nudge_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn a_pane_already_showing_the_connection_drop_banner_is_left_for_resume() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(results.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    #[test]
    fn dry_run_previews_without_claiming_or_sending() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            false,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(!results[0].sent);
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::finish_nudge_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn a_grok_account_is_never_finish_nudged() {
        let root = temp_project();
        let config = config_with_grok_account("");
        let t = task("t1", "grok-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let outcome = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live },
            &mut FakeHerdr {
                pane_text: "ready",
                prompts: Vec::new(),
            },
        );
        assert!(outcome.finish.is_empty());
    }

    /// Card `20261109-b-946582`: a running claude-kind lane past its own
    /// startup grace, with no status file, is finish-nudge eligible under
    /// exactly the same conditions as codex.
    #[test]
    fn a_claude_lane_past_startup_grace_with_no_status_is_finish_nudge_eligible() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(results[0].sent);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, FINISH_NUDGE_PROMPT)]
        );
    }

    /// Same shape as the claude case above — past its own startup grace,
    /// no status file — but grok stays excluded (card `20261109-b-946582`:
    /// only claude joins codex; every other kind does not).
    #[test]
    fn a_grok_lane_in_the_same_state_is_not_finish_nudge_eligible() {
        let root = temp_project();
        let config = config_with_grok_account("startup_grace_seconds = 30");
        let t = task("t1", "grok-main", "w1:p1", 5);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(results.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    /// A claude lane still inside its own startup grace never gets the
    /// finish nudge, the same grace codex already honors.
    #[test]
    fn a_claude_lane_inside_startup_grace_is_not_finish_nudge_eligible() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 600");
        let t = task("t1", "claude-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(results.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    #[test]
    fn a_result_md_already_on_disk_skips_the_finish_nudge() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let task_dir = root.join(".multiverse/tasks/t1");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("result.md"), "some findings\n").unwrap();
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut FakeHerdr {
                pane_text: "ready",
                prompts: Vec::new(),
            },
        );
        assert!(results.is_empty());
    }

    #[test]
    fn a_fresh_connection_drop_is_reported_stuck_only_on_the_second_pass() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 45);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        let first = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(first.is_empty(), "a single read never confirms stuck");
        assert!(herdr.prompts.is_empty());

        let second = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(5),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(second.len(), 1);
        assert!(second[0].sent);
        assert!(!second[0].failed);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, STUCK_RESUME_PROMPT)]
        );
    }

    /// Scout `20261117-scout-342332` rank 1: `t1`'s raw wall-clock gap
    /// (45 minutes) alone is past [`STUCK_AFTER_MINUTES`] (30), the same
    /// shape as the fresh-connection-drop test above — but 40 of those 45
    /// minutes were host sleep. With that discounted, the effective gap is
    /// only 5 minutes, so even the identical connection-loss banner on a
    /// second pass must never confirm this lane stuck, and the one-shot
    /// resume must never fire. Revert [`elapsed_since`]'s sleep-minutes
    /// subtraction and this fails the same way the pre-fix code did: the
    /// second pass sends [`STUCK_RESUME_PROMPT`].
    #[test]
    fn a_lane_asleep_through_most_of_the_gap_is_never_marked_stuck() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 45);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let now = mv_core::time::now_utc();
        // The last 40 of `t`'s own 45-minute window were host sleep.
        let sleep_intervals = vec![crate::hostsleep::SleepInterval {
            start: Some(now - time::Duration::minutes(40)),
            end: now,
            lower_bound: false,
            power: "AC".to_string(),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        let first = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &sleep_intervals,
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(first.is_empty());
        assert!(herdr.prompts.is_empty());

        let second = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(5),
            &sleep_intervals,
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(
            second.is_empty(),
            "a lane the host slept through must never be confirmed stuck"
        );
        assert!(herdr.prompts.is_empty(), "no resume prompt was ever sent");
    }

    /// Card `20261118-b-3d717d`: in the same pass, lane A was dispatched
    /// before an 8-hour host sleep and lane B was dispatched 2 hours after
    /// it ended. The fix this test is for computed one flat discount from
    /// the OLDEST live candidate's own window (A's 8 hours) and applied it
    /// to every task in the pass, so B's own 35-minute raw gap was wrongly
    /// discounted by A's whole 8 hours too — flooring B's elapsed to zero
    /// at [`elapsed_since`] and leaving a frozen B unresumed for hours.
    /// Per-task overlap must discount A by its own 8 hours and B by none,
    /// so B still crosses [`STUCK_AFTER_MINUTES`] and gets resumed on
    /// schedule regardless of what A's own window looked like. Revert this
    /// by computing one `sleep_minutes_overlapping` total from whichever
    /// task in `tasks` started earliest and threading that flat number into
    /// every `elapsed_since` call instead (the shape this task's own
    /// `result.md` traces back to card `20261118-b-3d717d`'s finding), and
    /// `second` below comes back without `"lane-b"` in it.
    #[test]
    fn a_younger_lane_in_the_same_pass_is_not_over_discounted_by_an_older_lanes_sleep_card_3d717d()
    {
        let root = temp_project();
        let config = config_with_codex_account("");
        let sleep_start = mv_core::time::now_utc();
        let sleep_end = sleep_start + time::Duration::hours(8);

        let lane_a = SweepTask {
            started_at: Some(sleep_start - time::Duration::hours(1)),
            dispatched_at: Some(sleep_start - time::Duration::hours(1)),
            ..task("lane-a", "codex-main", "w1:p1", 0)
        };
        let lane_b = SweepTask {
            started_at: Some(sleep_end + time::Duration::hours(2)),
            dispatched_at: Some(sleep_end + time::Duration::hours(2)),
            ..task("lane-b", "codex-main", "w2:p2", 0)
        };
        let tasks = vec![lane_a, lane_b];
        let sleep_intervals = vec![crate::hostsleep::SleepInterval {
            start: Some(sleep_start),
            end: sleep_end,
            lower_bound: false,
            power: "AC".to_string(),
        }];
        let live = vec![
            LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some("lane-a-agent".to_string()),
                status: Some(AgentState::Idle),
            },
            LiveAgentStatus {
                pane_id: "w2:p2".to_string(),
                name: Some("lane-b-agent".to_string()),
                status: Some(AgentState::Idle),
            },
        ];
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        // 35 minutes past lane B's own dispatch: past `STUCK_AFTER_MINUTES`
        // (30) on B's own un-discounted window; A's own window is past it
        // too even after its full 8-hour discount (raw ~9h35m - 8h).
        let pass_now = sleep_end + time::Duration::hours(2) + time::Duration::minutes(35);

        let first = resume_stuck_lanes(
            &root,
            &tasks,
            &live,
            &config,
            true,
            pass_now,
            &sleep_intervals,
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(first.is_empty(), "a single read never confirms stuck");

        let second = resume_stuck_lanes(
            &root,
            &tasks,
            &live,
            &config,
            true,
            pass_now + time::Duration::minutes(5),
            &sleep_intervals,
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        let resumed: Vec<&str> = second.iter().map(|r| r.task_id.as_str()).collect();
        assert!(
            resumed.contains(&"lane-b"),
            "lane B, started after the sleep ended, must be resumed on its own schedule: {resumed:?}"
        );
        assert!(
            second
                .iter()
                .find(|r| r.task_id == "lane-b")
                .expect("lane-b present")
                .sent,
            "lane B's resume prompt must actually be sent"
        );
    }

    /// Card `20261118-b-3d717d`: a lane whose own window spans two separate
    /// host sleeps must be discounted by both, not only the one
    /// [`sleep_minutes_overlapping`] would find if only a single interval
    /// were ever passed through.
    #[test]
    fn a_lane_spanning_two_sleeps_is_discounted_by_both_card_3d717d() {
        let base = mv_core::time::now_utc();
        let sleep_one = crate::hostsleep::SleepInterval {
            start: Some(base),
            end: base + time::Duration::hours(2),
            lower_bound: false,
            power: "AC".to_string(),
        };
        let sleep_two = crate::hostsleep::SleepInterval {
            start: Some(base + time::Duration::hours(4)),
            end: base + time::Duration::hours(5),
            lower_bound: false,
            power: "AC".to_string(),
        };
        let lane = SweepTask {
            started_at: Some(base - time::Duration::hours(1)),
            dispatched_at: Some(base - time::Duration::hours(1)),
            ..task("lane-spans-two-sleeps", "codex-main", "w1:p1", 0)
        };
        // Raw gap from `lane`'s own start to `now`: 1h before the first
        // sleep, plus 2h (sleep one) + 2h (awake in between) + 1h (sleep
        // two) + 1h (awake after) = 7 hours. The two sleeps total 3 hours
        // (2h + 1h), so the discounted gap must be 4 hours.
        let now = base + time::Duration::hours(6);
        let elapsed =
            elapsed_since(&lane, now, &[sleep_one, sleep_two]).expect("lane has a started_at");
        assert_eq!(elapsed, time::Duration::hours(4));
    }

    /// Critic `3c0098` finding 3: an idle/done pane's resume send must arm
    /// the escalation safety net exactly as a still-`Working` pane's
    /// already does. Revert [`remember_stuck_resume_signal`]'s own call
    /// back to its old `if working` gate and this fails: the third pass
    /// finds no armed claim to escalate (`previous.pane` stuck at `None`
    /// can never match `Some(pane)`), so it is skipped outright instead of
    /// recording `failed`.
    #[test]
    fn an_idle_resume_send_arms_escalation_critic_3c0098_finding_3() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 45);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        let first = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(first.is_empty(), "a single read never confirms stuck");

        let second = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(5),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(second.len(), 1);
        assert!(second[0].sent, "the idle lane's one resume must still send");
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, STUCK_RESUME_PROMPT)]
        );

        let third = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(10),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(third.len(), 1);
        assert!(
            third[0].failed,
            "a still-frozen idle lane must escalate once its resume already armed"
        );
        assert!(!third[0].sent);
        // No second prompt was ever sent — escalation needs no send of its
        // own.
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, STUCK_RESUME_PROMPT)]
        );
    }

    /// Critic `3c0098` finding 4: a send that keeps failing (a Herdr
    /// listing/send outage, simulated here the same way the existing
    /// "never send into the recycled pane" test does — an `agents` re-check
    /// that never matches the task's own agent) must stop retrying once
    /// [`MAX_STUCK_RESUME_SEND_ATTEMPTS`] is spent, and that exhaustion
    /// must let the existing escalate-to-`failed` path run instead of
    /// leaving the lane with no further signal forever. Revert the bound
    /// (always release on failure, the pre-fix behavior) and this fails:
    /// the claim keeps releasing every pass, so the final pass finds no
    /// armed claim and sends a fresh resume instead of escalating.
    #[test]
    fn a_send_outage_stops_retrying_and_lets_escalation_run_critic_3c0098_finding_4() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 45);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        let mut recycled = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some("other-agent".to_string()),
                status: Some(AgentState::Idle),
            }],
        };

        let first = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(first.is_empty(), "a single read never confirms stuck");

        // Three confirmed-stuck passes in a row, each failing to send
        // because the pane keeps getting recycled out from under it.
        for minute in [5, 10, 15] {
            let pass = resume_stuck_lanes(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                true,
                now + time::Duration::minutes(minute),
                &[],
                &mut recycled,
                &mut herdr,
            );
            assert_eq!(pass.len(), 1);
            assert!(
                !pass[0].sent,
                "the recycled pane must never receive the send"
            );
        }
        assert!(
            herdr.prompts.is_empty(),
            "no resume prompt ever reached the recycled pane"
        );

        // The bound is now spent: the claim must stay armed (a recorded
        // `pane`) rather than releasing a fourth time.
        let claim = mv_state::nudge_memory::stuck_resume_claim(&root, "t1", &BTreeSet::new());
        assert!(
            claim.is_some_and(|c| c.pane.is_some()),
            "once the retry bound is spent the claim must arm escalation \
             instead of releasing again"
        );

        // A later pass, with the task's own agent back in its pane, must
        // escalate on the still-persisting banner rather than attempt yet
        // another send.
        let escalated = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(20),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(escalated.len(), 1);
        assert!(
            escalated[0].failed,
            "the exhausted retry bound must let escalation run"
        );
        assert!(!escalated[0].sent);
        assert!(
            herdr.prompts.is_empty(),
            "the exhausted retry bound must never attempt another send"
        );
    }

    /// Critic `3c0098` finding 2: `resume_stuck_lanes` and
    /// `cap_long_running_lanes` share one `run` pass and do not see each
    /// other's claims. Revert [`run`]'s own `cap_candidates` filter and
    /// this fails: the second pass's `herdr.prompts` gains a second entry
    /// (`RUNTIME_CAP_PROMPT`), sent into the same pane the resume prompt
    /// just reached.
    #[test]
    fn at_most_one_prompt_per_lane_per_pass_critic_3c0098_finding_2() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 40");
        let t = task("t1", "codex-main", "w1:p1", 31);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        let first = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(
            first.resume.is_empty(),
            "a single read never confirms stuck"
        );
        assert!(
            first.cap.is_empty(),
            "elapsed is still under the 40-minute cap"
        );
        assert!(herdr.prompts.is_empty());

        let second = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            now + time::Duration::minutes(9),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(
            second.resume.len(),
            1,
            "the now-confirmed stuck signal must claim its resume"
        );
        assert!(second.resume[0].sent);
        assert!(
            second.cap.is_empty(),
            "cap must not also act on a lane resume already claimed this same pass"
        );
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, STUCK_RESUME_PROMPT)]
        );
    }

    #[test]
    fn stuck_notes_keep_printing_after_the_one_shot_resume_has_fired() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 45);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        let first = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(first.stuck.is_empty(), "a single read never confirms stuck");
        assert!(first.resume.is_empty());

        let second = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            now + time::Duration::minutes(5),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(second.stuck, ["stuck: t1 (codex-main)"]);
        assert_eq!(second.resume.len(), 1);
        assert!(second.resume[0].sent);

        let third = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            now + time::Duration::minutes(10),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(
            third.stuck,
            ["stuck: t1 (codex-main)"],
            "the visibility line is independent of the spent resume claim"
        );
        // Critic `3c0098` finding 3: an idle pane's successful resume now
        // arms escalation the same as a `Working` pane's already did, so a
        // persisting banner on this third pass escalates to `failed`
        // rather than going quiet forever — not a second resume prompt,
        // never a second canned text.
        assert_eq!(third.resume.len(), 1);
        assert!(
            !third.resume[0].sent,
            "the one-shot resume must not fire again"
        );
        assert!(third.resume[0].failed);
        assert_eq!(herdr.prompts.len(), 1);
    }

    /// Card `20261225-b-461e71`. `commands::sweep` maps both `--dry-run` and
    /// a halt onto `apply=false`. Revert the persist gate on
    /// [`mv_state::nudge_memory::stuck_signal_confirmed`] and the first
    /// applying pass below already sends the resume.
    #[test]
    fn a_dry_run_or_halted_sweep_never_counts_toward_confirming_stuck() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 45);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        let mut pass = |minute: i64, apply: bool| {
            run(
                &root,
                std::slice::from_ref(&t),
                &config,
                apply,
                now + time::Duration::minutes(minute),
                &[],
                &mut FakeAgents { live: live.clone() },
                &mut herdr,
            )
        };
        let memory = root.join(".multiverse/stuck-signal-memory.json");
        for minute in 0..2 {
            let preview = pass(minute, false);
            assert!(preview.stuck.is_empty());
            assert!(preview.resume.is_empty());
            assert!(!memory.exists(), "apply=false must not write the memory");
        }

        let first = pass(2, true);
        assert!(first.stuck.is_empty(), "a preview must not count as a pass");
        assert!(first.resume.is_empty());

        let before = std::fs::read(&memory).unwrap();
        let preview = pass(3, false);
        assert_eq!(preview.stuck, ["stuck: t1 (codex-main)"]);
        assert_eq!(preview.resume.len(), 1);
        assert!(!preview.resume[0].sent);
        assert_eq!(std::fs::read(&memory).unwrap(), before);

        let second = pass(4, true);
        assert_eq!(second.resume.len(), 1);
        assert!(second.resume[0].sent);
        assert_eq!(herdr.prompts.len(), 1);
    }

    /// Card `20261103-b-695405`: the same confirmed-stuck pane as above, but
    /// by the time the resume prompt would actually send, a fresh `agent
    /// list` shows `w1:p1` now hosts `other-agent` — `t1`'s own agent
    /// dropped the connection, Herdr reclaimed it, and an unrelated agent
    /// was started in the same pane. The resume prompt must never reach it.
    #[test]
    fn a_pane_recycled_between_the_stuck_confirmation_and_the_resume_send_is_never_resumed() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 45);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...",
            prompts: Vec::new(),
        };
        let first = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(first.is_empty(), "a single read never confirms stuck");

        let mut recycled = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some("other-agent".to_string()),
                status: Some(AgentState::Idle),
            }],
        };
        let second = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(5),
            &[],
            &mut recycled,
            &mut herdr,
        );
        assert_eq!(second.len(), 1);
        assert!(!second[0].sent, "never send into the recycled pane");
        assert!(!second[0].failed);
        assert!(
            herdr.prompts.is_empty(),
            "the resume prompt must never reach other-agent's pane"
        );

        // Card `20261117-b-437eeb`: the second pass's send never went out
        // (the pane was recycled), so the one-shot claim it reserved must
        // not be left spent. Once the task's own agent is back in the
        // pane, a later pass must still be able to claim and send the
        // resume — not find a `pane: None` claim it can never match.
        let third = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(10),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(
            third.len(),
            1,
            "a failed send must leave the claim retryable"
        );
        assert!(third[0].sent, "the retried resume must actually send");
        assert!(!third[0].failed);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, STUCK_RESUME_PROMPT)]
        );
    }

    #[test]
    fn safe_pane_text_is_vendor_aware_for_agy_generating_vs_real_menus() {
        let t = task("t1", "agy-main", "w1:p1", 1);
        let agy_generating = "● Ran (git status) (ctrl+o to expand)\n\
             ⣾  Checking diff... 4s\n\
             ─────────────────────────────────────────────────────────────────────────────\n\
             >\n\
             ─────────────────────────────────────────────────────────────────────────────\n\
             esc to cancel                                  auto · Gemini 4 Neon · high · AI Credits: 2000\n";
        let mut agy_herdr = FakeHerdr {
            pane_text: agy_generating,
            prompts: Vec::new(),
        };
        assert!(
            safe_pane_text(&mut agy_herdr, &t, "w1:p1", "antigravity").is_some(),
            "generating agy footer must not be rejected as a menu"
        );
        assert!(
            safe_pane_text(&mut agy_herdr, &t, "w1:p1", "agy").is_some(),
            "generating agy footer must not be rejected as a menu for kind=agy"
        );
        assert!(
            safe_pane_text(&mut agy_herdr, &t, "w1:p1", "codex").is_none(),
            "non-agy kind still rejects esc to cancel as a menu"
        );

        let agy_real_menu = "? Pick one\n> option a\n  option b\n\nEsc to cancel\n";
        let mut menu_herdr = FakeHerdr {
            pane_text: agy_real_menu,
            prompts: Vec::new(),
        };
        assert!(
            safe_pane_text(&mut menu_herdr, &t, "w1:p1", "antigravity").is_none(),
            "real agy menu must still be rejected"
        );
        assert!(
            safe_pane_text(&mut menu_herdr, &t, "w1:p1", "claude").is_none(),
            "claude esc-to-cancel menu must still be rejected"
        );
    }

    #[test]
    fn a_pane_parked_on_an_open_question_menu_is_never_finish_nudged() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "? Which should I do\n> a\n  b\nEnter to select · Esc to cancel",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(results.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    #[test]
    fn a_lane_still_showing_the_same_connection_loss_banner_after_its_resume_escalates_to_failed() {
        assert_stuck_escalation(true);
    }

    #[test]
    fn failed_evidence_write_does_not_prevent_stuck_escalation() {
        assert_stuck_escalation(false);
    }

    fn assert_stuck_escalation(evidence_writable: bool) {
        let root = temp_project();
        let config = config_with_codex_account("pool = \"shared/pool\"");
        let t = task("t1", "codex-main", "w1:p1", 45);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "Connection lost, reconnecting...\nBearer test-credential",
            prompts: Vec::new(),
        };

        let first = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(first.is_empty(), "a single read never confirms stuck");

        let second = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(5),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(second.len(), 1);
        assert!(second[0].sent);
        assert!(!second[0].failed);

        let evidence_dir = root.join(".multiverse/evidence");
        let dry_run = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            false,
            now + time::Duration::minutes(10),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(dry_run.len(), 1);
        assert!(!dry_run[0].failed);
        assert!(!evidence_dir.exists(), "dry run must not write evidence");
        assert!(!root.join(".multiverse/routing.log").exists());
        if !evidence_writable {
            std::fs::write(&evidence_dir, "block directory creation").unwrap();
        }

        let third = resume_stuck_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(10),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(third.len(), 1);
        assert!(!third[0].sent);
        assert!(third[0].failed);
        // Only ever the one resume prompt — the escalation never resends.
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, STUCK_RESUME_PROMPT)]
        );

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains("event=result\ttask=t1\tstatus=failed"));
        assert!(log.contains("connection lost: Connection lost persisted after resume"));
        assert!(!log.contains("test-credential"));
        if evidence_writable {
            let files: Vec<_> = std::fs::read_dir(&evidence_dir).unwrap().collect();
            assert_eq!(files.len(), 1);
            let path = files[0].as_ref().unwrap().path();
            assert!(path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with("-shared_pool+t1+1.txt"));
            // Windows takes both separators, and the log shows them as built.
            let shown = |text: &str| {
                if cfg!(windows) {
                    text.replace('/', "\\")
                } else {
                    text.to_owned()
                }
            };
            let evidence = format!("evidence: {}", path.display());
            assert!(shown(&log).contains(&shown(&evidence)));
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(text, mv_core::redact::redact(herdr.pane_text));
            assert!(!text.contains("test-credential"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                assert_eq!(
                    std::fs::metadata(&evidence_dir)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
            }
            #[cfg(windows)]
            for private in [&path, &evidence_dir] {
                assert!(mv_core::test_support::is_private(private));
            }
        } else {
            assert!(!log.contains("evidence:"), "do not link missing evidence");
        }
    }

    #[test]
    fn a_task_under_the_runtime_cap_is_not_capped() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60");
        let t = task("t1", "codex-main", "w1:p1", 10);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let results = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut FakeHerdr {
                pane_text: "still going",
                prompts: Vec::new(),
            },
        );
        assert!(results.is_empty());
    }

    #[test]
    fn a_task_past_its_runtime_cap_gets_capped_even_while_working() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60");
        let t = task("t1", "codex-main", "w1:p1", 90);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "still going",
            prompts: Vec::new(),
        };
        let results = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(results[0].sent);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, RUNTIME_CAP_PROMPT)]
        );
    }

    /// Scout `20261117-scout-342332` rank 1: `t1`'s raw wall-clock gap (90
    /// minutes) alone is past its 60-minute cap, the same shape as the test
    /// above — but 50 of those 90 minutes were host sleep. With that
    /// discounted, the effective gap is only 40 minutes, under the cap, so
    /// the runtime-cap prompt must never fire. Revert [`elapsed_since`]'s
    /// sleep-minutes subtraction and this fails the same way the pre-fix
    /// code did: `t1` gets capped anyway.
    #[test]
    fn a_lane_asleep_through_most_of_the_cap_gap_is_never_capped() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60");
        let t = task("t1", "codex-main", "w1:p1", 90);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "still going",
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        // The last 50 of `t`'s own 90-minute window were host sleep.
        let sleep_intervals = vec![crate::hostsleep::SleepInterval {
            start: Some(now - time::Duration::minutes(50)),
            end: now,
            lower_bound: false,
            power: "AC".to_string(),
        }];
        let results = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &sleep_intervals,
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(
            results.is_empty(),
            "a lane the host slept through must never be capped"
        );
        assert!(herdr.prompts.is_empty());
    }

    /// Card `20261103-b-695405`: `t1` is well past its runtime cap in the
    /// snapshot `live` represents, but Herdr's own fresh listing right
    /// before the send shows `w1:p1` now hosts `other-agent` — `t1`'s own
    /// agent finished and the pane was recycled. The cap prompt must never
    /// interrupt that live agent's own, unrelated work.
    #[test]
    fn a_pane_recycled_between_snapshot_and_send_is_never_capped() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60");
        let t = task("t1", "codex-main", "w1:p1", 90);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "still going",
            prompts: Vec::new(),
        };
        let mut recycled = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some("other-agent".to_string()),
                status: Some(AgentState::Working),
            }],
        };
        let results = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut recycled,
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(!results[0].sent, "never send into the recycled pane");
        assert!(
            herdr.prompts.is_empty(),
            "the runtime cap prompt must never reach other-agent's pane"
        );
    }

    /// Task `20261117-builder-f4e16e` (rework of Scout
    /// `20261117-scout-342332` rank 6, task `20261117-builder-66c21a`): a
    /// lane still `Working`, past its cap plus the `STUCK_AFTER_MINUTES`
    /// grace, with the one cap prompt already sent, gets no further
    /// automated action when the pane shows nothing but ordinary text —
    /// time alone is never a corroborating signal (real configs set caps
    /// as low as 40 minutes, and healthy agents routinely run longer than
    /// that). Revert check: drop the `working && !connection_loss_re()...`
    /// gate in `cap_long_running_lanes` and this test fails — the
    /// escalation branch would again record this healthy lane `failed` on
    /// a plain timeout.
    #[test]
    fn a_working_lane_past_the_cap_plus_grace_with_plain_text_is_never_escalated() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60\npool = \"shared/pool\"");
        let t = task("t1", "codex-main", "w1:p1", 60);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "still going",
            prompts: Vec::new(),
        };

        let first = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(first.len(), 1);
        assert!(first[0].sent);
        assert!(!first[0].failed);

        // STUCK_AFTER_MINUTES (30) later than the cap was already crossed:
        // still `Working`, still showing the same plain pane text, one
        // spent claim — no corroborating signal, so no further action at
        // all beyond the one cap prompt already sent.
        let second = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(31),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(
            second.is_empty(),
            "a healthy, still-Working lane must never be escalated on time alone"
        );
        // Only ever the one cap prompt — never a second send, never an
        // escalation.
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, RUNTIME_CAP_PROMPT)]
        );
        assert!(!root.join(".multiverse/routing.log").exists());
        assert!(!root.join(".multiverse/evidence").exists());
    }

    /// Brief test (2): an agent Herdr reports idle/done (not `Working`),
    /// still with no terminal status file, past the cap plus grace, is its
    /// own corroborating signal — no pane-text match required. The pane
    /// text here is ordinary, so no breaker evidence is written: this
    /// escalation proves the lane stopped making progress, not that the
    /// account is impaired.
    #[test]
    fn an_idle_lane_past_the_cap_plus_grace_escalates_without_breaker_evidence() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60\npool = \"shared/pool\"");
        let t = task("t1", "codex-main", "w1:p1", 60);
        let working_live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let idle_live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Done),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "still going",
            prompts: Vec::new(),
        };

        let first = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &working_live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents {
                live: working_live.clone(),
            },
            &mut herdr,
        );
        assert_eq!(first.len(), 1);
        assert!(first[0].sent);

        let second = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &idle_live,
            &config,
            true,
            now + time::Duration::minutes(31),
            &[],
            &mut FakeAgents {
                live: idle_live.clone(),
            },
            &mut herdr,
        );
        assert_eq!(second.len(), 1);
        assert!(!second[0].sent, "the escalation never resends the prompt");
        assert!(second[0].failed);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, RUNTIME_CAP_PROMPT)]
        );

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains("event=result\ttask=t1\tstatus=failed"));
        assert!(log.contains("runtime cap exceeded"));
        assert!(
            !root.join(".multiverse/evidence").exists(),
            "a plain idle pane classifies as no vendor error, so no evidence is written"
        );
    }

    /// Brief test (3), first half: a lane still `Working` past the cap plus
    /// grace, whose pane shows the same connection-loss vocabulary
    /// `resume_stuck_lanes`'s own `find_stuck_signal` requires in that
    /// state, escalates — but writes no breaker evidence, because this
    /// particular banner is not one [`crate::limits::classify`] recognises
    /// as a vendor/account error.
    #[test]
    fn a_working_lane_with_an_unclassified_connection_loss_banner_escalates_without_evidence() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60\npool = \"shared/pool\"");
        let t = task("t1", "codex-main", "w1:p1", 60);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "reconnecting to session...",
            prompts: Vec::new(),
        };
        assert!(crate::limits::classify(herdr.pane_text, "codex", Some(now)).is_none());

        let first = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(first.len(), 1);
        assert!(first[0].sent);

        let second = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(31),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(second.len(), 1);
        assert!(!second[0].sent);
        assert!(second[0].failed);
        assert!(!root.join(".multiverse/evidence").exists());
    }

    /// Brief test (3), second half: the same still-`Working`, connection-
    /// loss-banner shape, but this time the banner text is also one
    /// [`crate::limits::classify`] recognises as a vendor/account error —
    /// breaker evidence is now written, and the recorded `state=` text
    /// links it.
    #[test]
    fn a_working_lane_with_a_classified_vendor_error_banner_escalates_with_evidence() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60\npool = \"shared/pool\"");
        let t = task("t1", "codex-main", "w1:p1", 60);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            // Matches `connection_loss_re` ("network error") — the
            // corroborating signal — and also `codex`'s own
            // `codex_retry_limit_exceeded` classifier, so this is the one
            // case where both the escalation and the evidence write fire.
            pane_text: "network error: exceeded retry limit, last status: 429 Too Many Requests",
            prompts: Vec::new(),
        };
        let verdict = crate::limits::classify(herdr.pane_text, "codex", Some(now)).unwrap();
        assert_eq!(verdict.rule, "codex_retry_limit_exceeded");

        let first = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(first.len(), 1);
        assert!(first[0].sent);

        let second = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(31),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(second.len(), 1);
        assert!(!second[0].sent);
        assert!(second[0].failed);

        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(log.contains("event=result\ttask=t1\tstatus=failed"));
        assert!(log.contains("rule: codex_retry_limit_exceeded"));
        let evidence_dir = root.join(".multiverse/evidence");
        assert!(evidence_dir.is_dir());
        assert_eq!(std::fs::read_dir(&evidence_dir).unwrap().count(), 1);
    }

    /// A task that finished (its `status` file landed, or `sweep_project`
    /// already recorded it) between the cap prompt and the next sweep pass
    /// is no longer a [`base_running_candidate`] at all, so the escalation
    /// never fires for it even though its claim is still on disk.
    #[test]
    fn a_lane_that_finished_after_its_cap_prompt_is_never_escalated() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60");
        let t = task("t1", "codex-main", "w1:p1", 60);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "still going",
            prompts: Vec::new(),
        };

        let first = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(first.len(), 1);
        assert!(first[0].sent);

        let finished = SweepTask {
            recorded: true,
            ..t.clone()
        };
        let second = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&finished),
            &live,
            &config,
            true,
            now + time::Duration::minutes(31),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(second.is_empty(), "a finished lane is never escalated");
        assert!(!root.join(".multiverse/routing.log").exists());
    }

    /// Card `20261117-b-66c21a` (this task, mirroring `20261117-b-437eeb`):
    /// a cap-prompt send that never actually went out (the pane's agent
    /// was no longer there to receive it) must not spend the one-shot
    /// claim — a later pass, once the agent is back, can still claim and
    /// send it.
    #[test]
    fn a_failed_cap_send_leaves_the_claim_retryable() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60");
        let t = task("t1", "codex-main", "w1:p1", 90);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "still going",
            prompts: Vec::new(),
        };
        let mut recycled = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some("other-agent".to_string()),
                status: Some(AgentState::Working),
            }],
        };

        let first = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut recycled,
            &mut herdr,
        );
        assert_eq!(first.len(), 1);
        assert!(!first[0].sent, "never send into the recycled pane");
        assert!(
            !mv_state::nudge_memory::runtime_cap_already_sent(&root, "t1", &BTreeSet::new()),
            "a failed send must leave the claim retryable"
        );

        let second = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(second.len(), 1);
        assert!(second[0].sent, "the retried cap prompt must actually send");
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, RUNTIME_CAP_PROMPT)]
        );
    }

    /// Finding B9. Revert: measure the grace from the lane's own start and
    /// the pass five minutes after a delayed prompt records `failed`.
    #[test]
    fn a_delayed_cap_prompt_still_gets_its_whole_grace_period() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60");
        // Already 140 minutes past its cap when the prompt goes out.
        let t = task("t1", "codex-main", "w1:p1", 200);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "still going",
            prompts: Vec::new(),
        };
        let mut pass = |at: OffsetDateTime| {
            cap_long_running_lanes(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                true,
                at,
                &[],
                &mut FakeAgents { live: live.clone() },
                &mut herdr,
            )
        };

        let first = pass(now);
        assert_eq!(first.len(), 1);
        assert!(first[0].sent);
        assert!(pass(now + time::Duration::minutes(5)).is_empty());
        assert!(!root.join(".multiverse/routing.log").exists());

        let last = pass(now + time::Duration::minutes(31));
        assert_eq!(last.len(), 1);
        assert!(last[0].failed);
        let log = std::fs::read_to_string(root.join(".multiverse/routing.log")).unwrap();
        assert!(
            log.contains("31 minutes after the cap prompt (60m cap)"),
            "{log}"
        );
    }

    /// Scout `20261117-scout-342332` rank 1's own sleep discount applies to
    /// the escalation grace too: the raw wall-clock gap since `t1`'s cap
    /// prompt (61 minutes) is well past the 30-minute grace, but 40 of
    /// those minutes were host sleep. With that discounted, the effective
    /// gap (21 minutes) stays under the grace, so the lane
    /// must not be recorded `failed` just because the host was briefly
    /// asleep.
    #[test]
    fn a_lane_asleep_through_the_escalation_grace_is_never_escalated() {
        let root = temp_project();
        let config = config_with_codex_account("max_runtime_minutes = 60");
        let t = task("t1", "codex-main", "w1:p1", 60);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text: "still going",
            prompts: Vec::new(),
        };

        let first = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now,
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(first.len(), 1);
        assert!(first[0].sent);

        // Raw gap since the prompt is 61 minutes (past the 30-minute
        // grace), but 40 of those were host sleep: the effective gap (21)
        // stays under it.
        let sleep_intervals = vec![crate::hostsleep::SleepInterval {
            start: Some(now),
            end: now + time::Duration::minutes(40),
            lower_bound: false,
            power: "AC".to_string(),
        }];
        let second = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            now + time::Duration::minutes(61),
            &sleep_intervals,
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert!(
            second.is_empty(),
            "a lane the host slept through must never be escalated"
        );
        assert!(!root.join(".multiverse/routing.log").exists());
    }

    #[test]
    fn a_task_with_a_terminal_status_file_is_never_a_candidate() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = SweepTask {
            file_status: Some(TaskStatus::Done),
            ..task("t1", "codex-main", "w1:p1", 90)
        };
        assert!(!base_running_candidate(&t));
        let outcome = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: Vec::new() },
            &mut FakeHerdr {
                pane_text: "",
                prompts: Vec::new(),
            },
        );
        assert!(outcome.finish.is_empty());
        assert!(outcome.resume.is_empty());
        assert!(outcome.cap.is_empty());
    }

    #[test]
    fn a_task_with_an_unrecognized_status_token_is_never_a_candidate() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = SweepTask {
            unrecognized_status: Some("donedone".to_string()),
            ..task("t1", "codex-main", "w1:p1", 90)
        };
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: t.agent.clone(),
            status: Some(AgentState::Idle),
        }];
        assert!(!base_running_candidate(&t));
        let outcome = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut FakeHerdr {
                pane_text: "",
                prompts: Vec::new(),
            },
        );
        assert!(outcome.finish.is_empty());
        assert!(outcome.resume.is_empty());
        assert!(outcome.cap.is_empty());
        assert!(outcome.stuck.is_empty());
    }

    // --- `submit_unsubmitted_composers` (card `20261114-b-4d8baf`, design
    // `20261115-seer-c2c967`). ---

    /// A Claude lane below its done banner with a person's text in the box.
    const DONE_FOLLOWUP: &str =
        include_str!("../../../tests/fixtures/composer/claude-done-followup.txt");

    /// [`DONE_FOLLOWUP`] with one of this module's own nudges for `t` in the
    /// box instead, then `extra`.
    fn stuck_nudge(root: &Path, t: &SweepTask, prefix: &str, extra: &str) -> &'static str {
        let (above, _) = DONE_FOLLOWUP.split_once('╭').unwrap();
        let held = nudge_prompt(root, t, prefix) + extra;
        let composer = boxed_composer(&held, "claude", 60);
        Box::leak(format!("{above}{composer}\n  ? for shortcuts\n").into_boxed_str())
    }

    #[test]
    fn an_unknown_placeholder_never_gets_a_sweep_enter_after_repeated_idle_passes() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let mut agents = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("t1-agent".into()),
                status: Some(AgentState::Idle),
            }],
        };
        let mut herdr = FakeHerdr {
            pane_text: Box::leak(
                DONE_FOLLOWUP
                    .replace("sample EndToEnd the same way too", "[Pasted text #1]")
                    .into_boxed_str(),
            ),
            prompts: Vec::new(),
        };
        for _ in 0..3 {
            let outcome = run(
                &root,
                std::slice::from_ref(&t),
                &config,
                true,
                mv_core::time::now_utc(),
                &[],
                &mut agents,
                &mut herdr,
            );
            assert!(outcome.composer.is_empty());
        }
        assert!(herdr.prompts.is_empty());
        assert!(!composer_enter_memory_path(&root).exists());
    }

    #[test]
    fn a_stuck_canned_nudge_gets_one_enter_after_two_idle_passes_even_after_dispatch_enter() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let now = mv_core::time::now_utc();
        assert!(claim_composer_enter(&root, "t1", &BTreeSet::new(), now));
        let mut agents = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("t1-agent".into()),
                status: Some(AgentState::Done),
            }],
        };
        let mut herdr = FakeHerdr {
            pane_text: stuck_nudge(&root, &t, FINISH_NUDGE_PROMPT, ""),
            prompts: Vec::new(),
        };
        for pass in 0..3 {
            let outcome = run(
                &root,
                std::slice::from_ref(&t),
                &config,
                true,
                now + time::Duration::minutes(pass),
                &[],
                &mut agents,
                &mut herdr,
            );
            assert_eq!(outcome.composer.len(), usize::from(pass == 1));
            assert!(outcome.composer.iter().all(|hold| hold.sent));
            assert!(outcome.finish.is_empty());
            assert!(outcome.resume.is_empty());
            assert!(outcome.cap.is_empty());
            assert_eq!(herdr.prompts.len(), usize::from(pass >= 1));
        }
        assert_eq!(herdr.prompts, ["Enter:t1-agent"]);
        let memory = load_composer_enter_map(&composer_enter_memory_path(&root));
        assert_eq!(
            memory
                .keys()
                .filter(|key| !key.starts_with("pending:"))
                .count(),
            2
        );
    }

    #[test]
    fn a_composer_claim_drops_the_keys_of_recorded_tasks_only() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let finished = SweepTask {
            recorded: true,
            ..task("t2", "claude-main", "w1:p2", 5)
        };
        let still_running = task("t20", "claude-main", "w1:p3", 5);
        let now = mv_core::time::now_utc();
        let none = BTreeSet::new();
        for key in [
            "t2",
            "followup:t2:w1:p2:aaaa",
            "followup:t2:w1:p2:bbbb",
            "t20",
            "followup:t20:w1:p3:cccc",
        ] {
            assert!(claim_composer_enter(&root, key, &none, now));
        }
        let mut agents = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("t1-agent".into()),
                status: Some(AgentState::Idle),
            }],
        };
        let mut herdr = FakeHerdr {
            pane_text: stuck_nudge(&root, &t, FINISH_NUDGE_PROMPT, ""),
            prompts: Vec::new(),
        };
        let tasks = [t, finished, still_running];
        for pass in 0..3 {
            run(
                &root,
                &tasks,
                &config,
                true,
                now + time::Duration::minutes(pass),
                &[],
                &mut agents,
                &mut herdr,
            );
        }
        // The running task's own claim still holds: one Enter in three passes.
        assert_eq!(herdr.prompts, ["Enter:t1-agent"]);
        let memory = load_composer_enter_map(&composer_enter_memory_path(&root));
        let count = |task: &str| {
            memory
                .keys()
                .filter(|key| !key.starts_with("pending:") && composer_key_task(key) == task)
                .count()
        };
        assert_eq!(count("t1"), 1);
        assert_eq!(count("t2"), 0, "{memory:?}");
        assert_eq!(count("t20"), 2, "{memory:?}");
    }

    #[test]
    fn a_done_followup_dialog_never_gets_enter_even_on_repeated_passes() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let mut agents = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("t1-agent".into()),
                status: Some(AgentState::Idle),
            }],
        };
        let mut herdr = FakeHerdr {
            pane_text: Box::leak(
                format!(
                    "{}\nDo you trust this folder?\n",
                    stuck_nudge(&root, &t, FINISH_NUDGE_PROMPT, "")
                )
                .into_boxed_str(),
            ),
            prompts: Vec::new(),
        };
        for _ in 0..3 {
            let outcome = run(
                &root,
                std::slice::from_ref(&t),
                &config,
                true,
                mv_core::time::now_utc(),
                &[],
                &mut agents,
                &mut herdr,
            );
            assert!(outcome.composer.is_empty());
        }
        assert!(herdr.prompts.is_empty());
        assert!(!composer_enter_memory_path(&root).exists());
    }

    #[test]
    fn a_followup_needs_two_new_idle_passes_after_busy_dialog_or_text_change() {
        for interruption in ["busy", "dialog", "text"] {
            let root = temp_project();
            let config = config_with_claude_account("startup_grace_seconds = 30");
            let t = task("t1", "claude-main", "w1:p1", 5);
            let live = vec![LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("t1-agent".into()),
                status: Some(AgentState::Idle),
            }];
            let mut agents = FakeAgents { live: live.clone() };
            let mut herdr = FakeHerdr {
                pane_text: stuck_nudge(&root, &t, FINISH_NUDGE_PROMPT, ""),
                prompts: Vec::new(),
            };
            for pass in 0..4 {
                agents.live = live.clone();
                herdr.pane_text = stuck_nudge(&root, &t, FINISH_NUDGE_PROMPT, "");
                if pass == 1 {
                    match interruption {
                        "busy" => agents.live[0].status = Some(AgentState::Working),
                        "dialog" => herdr.pane_text = "Do you trust this folder?",
                        "text" => {
                            herdr.pane_text = stuck_nudge(&root, &t, RUNTIME_CAP_PROMPT, "");
                        }
                        _ => unreachable!(),
                    }
                }
                run(
                    &root,
                    std::slice::from_ref(&t),
                    &config,
                    true,
                    mv_core::time::now_utc(),
                    &[],
                    &mut agents,
                    &mut herdr,
                );
                assert_eq!(
                    herdr.prompts.len(),
                    usize::from(pass == 3),
                    "{interruption}, pass {pass}"
                );
            }
        }
    }

    #[test]
    fn a_followup_dry_run_never_seeds_an_idle_observation_or_claim() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let mut agents = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("t1-agent".into()),
                status: Some(AgentState::Idle),
            }],
        };
        let mut herdr = FakeHerdr {
            pane_text: stuck_nudge(&root, &t, FINISH_NUDGE_PROMPT, ""),
            prompts: Vec::new(),
        };
        for apply in [false, false, true] {
            run(
                &root,
                std::slice::from_ref(&t),
                &config,
                apply,
                mv_core::time::now_utc(),
                &[],
                &mut agents,
                &mut herdr,
            );
            assert!(herdr.prompts.is_empty());
            if !apply {
                assert!(!composer_enter_memory_path(&root).exists());
                assert!(!composer_enter_lock_path(&composer_enter_memory_path(&root)).exists());
            }
        }
        let before = std::fs::read(composer_enter_memory_path(&root)).unwrap();
        let preview = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            false,
            mv_core::time::now_utc(),
            &[],
            &mut agents,
            &mut herdr,
        );
        assert_eq!(preview.composer.len(), 1);
        assert!(!preview.composer[0].sent);
        assert!(herdr.prompts.is_empty());
        assert_eq!(
            std::fs::read(composer_enter_memory_path(&root)).unwrap(),
            before
        );
    }

    #[test]
    fn a_followup_enter_rechecks_agent_identity_and_idle_state() {
        for recycled in [false, true] {
            let root = temp_project();
            let config = config_with_claude_account("startup_grace_seconds = 30");
            let t = task("t1", "claude-main", "w1:p1", 5);
            let live = vec![LiveAgentStatus {
                pane_id: "w1:p1".into(),
                name: Some("t1-agent".into()),
                status: Some(AgentState::Idle),
            }];
            let mut agents = FakeAgents { live: live.clone() };
            let mut herdr = FakeHerdr {
                pane_text: stuck_nudge(&root, &t, FINISH_NUDGE_PROMPT, ""),
                prompts: Vec::new(),
            };
            run(
                &root,
                std::slice::from_ref(&t),
                &config,
                true,
                mv_core::time::now_utc(),
                &[],
                &mut agents,
                &mut herdr,
            );
            if recycled {
                agents.live[0].name = Some("other-agent".into());
            } else {
                agents.live[0].status = Some(AgentState::Working);
            }
            let checked = submit_unsubmitted_composers(
                &root,
                &[t],
                &live,
                &config,
                true,
                mv_core::time::now_utc(),
                &[],
                &mut agents,
                &mut herdr,
            );
            assert_eq!(checked.holds.len(), 1);
            assert!(!checked.holds[0].sent);
            assert!(herdr.prompts.is_empty());
        }
    }

    /// Fixed-width character wrap, oblivious to word boundaries — the same
    /// bordered-composer shape `runner/test_support.rs`'s own `boxed_composer` test
    /// helper builds (card `20261109-b-620eeb`), duplicated here rather
    /// than exposed from `runner/test_support.rs`'s own test module: this task's write
    /// scope permits only a visibility change there.
    fn boxed_composer(prompt: &str, kind: &str, width: usize) -> String {
        let marked: Vec<char> = format!("{} {prompt}", crate::runner::composer_marker(kind))
            .chars()
            .collect();
        let border = "─".repeat(width + 2);
        let mut out = format!("╭{border}╮\n");
        let mut i = 0;
        while i < marked.len() {
            let end = (i + width).min(marked.len());
            let row: String = marked[i..end].iter().collect();
            out.push_str(&format!("│ {row:<width$} │\n"));
            i = end;
        }
        out.push_str(&format!("╰{border}╯"));
        out
    }

    #[test]
    fn a_claude_lane_holding_its_own_reconstructed_worktree_brief_gets_exactly_one_enter_and_no_finish_nudge(
    ) {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let worktree_brief = lane_brief(&root);
        let prompt = dispatch_brief_prompt(&worktree_brief);
        let pane_text = boxed_composer(&prompt, "claude", 30);
        let mut herdr = FakeHerdr {
            pane_text: Box::leak(pane_text.into_boxed_str()),
            prompts: Vec::new(),
        };
        let outcome = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(outcome.composer.len(), 1);
        assert!(outcome.composer[0].sent);
        assert!(outcome.finish.is_empty(), "no competing finish nudge");
        assert!(outcome.unsubmitted_composer.is_empty());
        assert_eq!(herdr.prompts, vec!["Enter:t1-agent".to_string()]);
        assert!(composer_enter_already_sent(&root, "t1"));

        // A second pass over the same still-matching pane text must not
        // press a second Enter, and must still refuse the competing
        // finish nudge (the composer is still, as far as this pass can
        // tell, holding the brief).
        let second = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            mv_core::time::now_utc() + time::Duration::minutes(1),
            &[],
            &mut FakeAgents { live },
            &mut herdr,
        );
        assert!(second.composer.is_empty());
        assert!(second.finish.is_empty(), "still no competing finish nudge");
        assert_eq!(herdr.prompts.len(), 1, "no second Enter");
    }

    #[test]
    fn a_composer_holding_unrecognised_text_gets_no_enter_and_no_competing_finish_nudge() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "❯ check the log",
            prompts: Vec::new(),
        };
        let outcome = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live },
            &mut herdr,
        );
        assert!(outcome.composer.is_empty());
        assert!(outcome.finish.is_empty(), "no competing finish nudge");
        assert_eq!(outcome.unsubmitted_composer, ["unsubmitted composer: t1"]);
        assert!(herdr.prompts.is_empty(), "no Enter, no canned prompt");
        assert!(!composer_enter_already_sent(&root, "t1"));
    }

    #[test]
    fn an_empty_composer_keeps_todays_finish_nudge_behaviour() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let outcome = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live },
            &mut herdr,
        );
        assert!(outcome.composer.is_empty());
        assert!(outcome.unsubmitted_composer.is_empty());
        assert_eq!(outcome.finish.len(), 1);
        assert!(outcome.finish[0].sent);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, FINISH_NUDGE_PROMPT)]
        );
    }

    /// Card `20261229-b-39a0c4`: text below a done banner may be a person's
    /// half-typed line. It is reported on every pass and never submitted.
    #[test]
    fn a_persons_text_below_a_done_banner_is_never_submitted() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let (_, live) = idle_claude_lane();
        for pane_text in [
            DONE_FOLLOWUP,
            stuck_nudge(&root, &t, FINISH_NUDGE_PROMPT, " and also"),
        ] {
            let mut herdr = FakeHerdr {
                pane_text,
                prompts: Vec::new(),
            };
            for _ in 0..4 {
                let now = mv_core::time::now_utc();
                let outcome = stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
                assert!(outcome.composer.is_empty());
                assert!(outcome.finish.is_empty());
                assert_eq!(outcome.unsubmitted_composer, ["unsubmitted composer: t1"]);
            }
            assert!(herdr.prompts.is_empty(), "{:?}", herdr.prompts);
        }
        assert!(!composer_enter_memory_path(&root).exists());
    }

    /// A Claude or Codex suggestion in an empty box used to read as an
    /// unsubmitted composer and kept every nudge from the lane.
    #[test]
    fn a_grey_suggestion_does_not_keep_the_finish_nudge_from_a_lane() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let (_, live) = idle_claude_lane();
        let mut herdr = FakeHerdr {
            pane_text: "────\n❯ \u{1b}[2mtry the sample task\u{1b}[0m\n────\n",
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        let outcome = stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
        assert!(outcome.unsubmitted_composer.is_empty());
        assert!(outcome.finish[0].sent);
        assert_eq!(herdr.prompts.len(), 1);
    }

    /// Shows each screen in `screens` once, then repeats the last; the reads
    /// before a send see an idle lane, the last read before it a draft.
    struct ScreensHerdr {
        screens: Vec<String>,
        reads: usize,
        sent: Vec<String>,
    }

    impl Herdr for ScreensHerdr {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, crate::runner::RunnerError> {
            let mut stdout = String::new();
            if command.argv[2] == "read" {
                stdout = self.screens[self.reads.min(self.screens.len() - 1)].clone();
                self.reads += 1;
            } else {
                self.sent.push(command.argv[2].clone());
            }
            Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout,
                stderr: String::new(),
                payload: None,
                protocol_error: None,
            })
        }
    }

    /// Card `20261229-b-39a0c4`: a person starts typing between a sweep's
    /// checks and its Enter. Nothing is pressed and the slot is not spent, so
    /// the brief still gets its Enter once their text is gone again.
    #[test]
    fn a_brief_someone_typed_behind_meanwhile_gets_no_enter_and_keeps_its_slot() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let (_, live) = idle_claude_lane();
        let brief = lane_brief(&root);
        let prompt = dispatch_brief_prompt(&brief);
        let alone = boxed_composer(&prompt, "claude", 60);
        let mut herdr = ScreensHerdr {
            screens: vec![
                alone.clone(),
                boxed_composer(&format!("{prompt} and also"), "claude", 60),
            ],
            reads: 0,
            sent: Vec::new(),
        };
        let pass = |herdr: &mut ScreensHerdr| {
            submit_unsubmitted_composers(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                true,
                mv_core::time::now_utc(),
                &[],
                &mut FakeAgents { live: live.clone() },
                herdr,
            )
        };
        let first = pass(&mut herdr);
        assert!(first.holds.is_empty());
        assert_eq!(first.unsubmitted, ["unsubmitted composer: t1"]);
        assert!(herdr.sent.is_empty());
        assert!(!composer_enter_already_sent(&root, "t1"));

        herdr.screens = vec![alone];
        let second = pass(&mut herdr);
        assert!(second.holds[0].sent);
        assert_eq!(herdr.sent, ["send-keys"]);
    }

    /// Card `20261229-b-39a0c4`, for all four canned prompts: the box holds
    /// text (or is not recognised) at the moment of sending. Nothing is sent,
    /// the reason is reported, and the next pass over a free box still sends.
    #[test]
    fn a_held_nudge_keeps_its_claim_and_goes_out_on_the_next_pass() {
        const TAKEN: &str = "────\n❯ please also\n────\n";
        const UNSEEN: &str = "❯ ./start\nstill going\n";
        const FREE: &str = "still going\n────\n❯ \n────\n";
        let now = mv_core::time::now_utc();
        for (screen, reason) in [
            (TAKEN, input_line::TYPING),
            (UNSEEN, input_line::UNREADABLE),
        ] {
            for sender in ["finish", "resume", "cap", "wake"] {
                let root = temp_project();
                let config = config_with_claude_account("max_runtime_minutes = 30");
                let t = task("t1", "claude-main", "w1:p1", 60);
                let (_, live) = idle_claude_lane();
                // What makes the lane due, with a box that is free.
                let due = match sender {
                    "resume" => format!("Connection lost, reconnecting...\n{FREE}"),
                    "wake" => BACKGROUND_COMPLETED_IDLE.to_string(),
                    _ => FREE.to_string(),
                };
                if sender == "wake" {
                    assert!(mv_state::nudge_memory::claim_finish_nudge(
                        &root,
                        "t1",
                        &BTreeSet::new(),
                        now
                    ));
                }
                let mut at = now;
                // One pass: `reads` looks see the lane as due, the one right
                // before the prompt sees `last`. Returns (sent, held).
                let mut pass = |last: &str| {
                    let reads = match sender {
                        "resume" => 2,
                        _ => 1,
                    };
                    let mut screens = vec![due.clone(); reads];
                    screens.push(last.to_string());
                    let mut herdr = ScreensHerdr {
                        screens,
                        reads: 0,
                        sent: Vec::new(),
                    };
                    let tasks = std::slice::from_ref(&t);
                    let mut agents = FakeAgents { live: live.clone() };
                    at += time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
                    let mut outcome = NudgeOutcome::default();
                    match sender {
                        "finish" => {
                            outcome.finish = nudge_idle_lanes_to_finish(
                                &root,
                                tasks,
                                &live,
                                &config,
                                true,
                                at,
                                &[],
                                &mut agents,
                                &mut herdr,
                            );
                        }
                        "resume" => {
                            outcome.resume = resume_stuck_lanes(
                                &root,
                                tasks,
                                &live,
                                &config,
                                true,
                                at,
                                &[],
                                &mut agents,
                                &mut herdr,
                            );
                        }
                        "cap" => {
                            outcome.cap = cap_long_running_lanes(
                                &root,
                                tasks,
                                &live,
                                &config,
                                true,
                                at,
                                &[],
                                &mut agents,
                                &mut herdr,
                            );
                        }
                        _ => {
                            outcome.stall_wake = wake_stalled_lanes(
                                &root,
                                tasks,
                                &live,
                                &config,
                                true,
                                at,
                                &[],
                                &mut agents,
                                &mut herdr,
                            );
                        }
                    }
                    (herdr.sent, outcome.held_notes())
                };
                // The stuck signal and the stall clock need a first look.
                if matches!(sender, "resume" | "wake") {
                    let (sent, held) = pass(FREE);
                    assert!(sent.is_empty() && held.is_empty(), "{sender}");
                }
                // More often than either bounded sender may fail.
                for _ in 0..4 {
                    let (sent, held) = pass(screen);
                    assert!(sent.is_empty(), "{sender}: {sent:?}");
                    assert_eq!(held, [format!("not nudged: t1 ({reason})")], "{sender}");
                }
                let (sent, held) = pass(FREE);
                assert_eq!(sent, ["prompt"], "{sender}");
                assert!(held.is_empty(), "{sender}");
                let (sent, _) = pass(FREE);
                assert!(sent.is_empty(), "{sender}: now the one-time slot is spent");
            }
        }
    }

    #[test]
    fn composer_inner_text_reads_the_grok_empty_box_as_empty() {
        // The grok fixture's own footer chrome ("Weekly limit left …")
        // sits in the same region once the box border is gone; only this
        // narrower, un-stripped line (ending at the first `│`) tells that
        // apart from genuinely typed text.
        let text =
            include_str!("../../../tests/fixtures/rate-limit/grok-weekly-quota-remaining.txt");
        assert_eq!(composer_inner_text(text, "grok"), Some(String::new()));
    }

    #[test]
    fn composer_inner_text_reads_typed_text_as_non_empty() {
        assert_eq!(
            composer_inner_text("❯ check the log", "claude").as_deref(),
            Some("check the log")
        );
    }

    #[test]
    fn composer_inner_text_is_none_with_no_marker_at_all() {
        assert_eq!(composer_inner_text("no marker here", "claude"), None);
    }

    #[test]
    fn a_trust_dialog_never_gets_a_composer_enter_or_an_unsubmitted_report() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "do you trust this folder?",
            prompts: Vec::new(),
        };
        let outcome = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live },
            &mut herdr,
        );
        assert!(outcome.composer.is_empty());
        assert!(outcome.unsubmitted_composer.is_empty());
        assert!(outcome.finish.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    #[test]
    fn dry_run_previews_the_composer_hold_without_sending_or_claiming() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let worktree_brief = lane_brief(&root);
        let prompt = dispatch_brief_prompt(&worktree_brief);
        let pane_text = boxed_composer(&prompt, "claude", 30);
        let mut herdr = FakeHerdr {
            pane_text: Box::leak(pane_text.into_boxed_str()),
            prompts: Vec::new(),
        };
        let outcome = run(
            &root,
            std::slice::from_ref(&t),
            &config,
            false,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live },
            &mut herdr,
        );
        assert_eq!(outcome.composer.len(), 1);
        assert!(!outcome.composer[0].sent);
        assert!(outcome.finish.is_empty(), "preview never nudges either");
        assert!(herdr.prompts.is_empty());
        assert!(!composer_enter_already_sent(&root, "t1"));
    }

    /// Card `20261103-b-695405`'s own reclaim guard, re-checked here for
    /// the composer Enter: `t1`'s own agent looked idle and unclaimed in
    /// the snapshot `live` represents, but a fresh `agent list` taken
    /// right before the send shows the same pane now hosts `other-agent`
    /// — the Enter must never reach that live agent's own pane.
    #[test]
    fn a_pane_recycled_between_snapshot_and_send_is_never_composer_entered() {
        let root = temp_project();
        let config = config_with_claude_account("startup_grace_seconds = 30");
        let t = task("t1", "claude-main", "w1:p1", 5);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let worktree_brief = lane_brief(&root);
        let prompt = dispatch_brief_prompt(&worktree_brief);
        let pane_text = boxed_composer(&prompt, "claude", 30);
        let mut herdr = FakeHerdr {
            pane_text: Box::leak(pane_text.into_boxed_str()),
            prompts: Vec::new(),
        };
        let mut recycled = FakeAgents {
            live: vec![LiveAgentStatus {
                pane_id: "w1:p1".to_string(),
                name: Some("other-agent".to_string()),
                status: Some(AgentState::Idle),
            }],
        };
        let check = submit_unsubmitted_composers(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut recycled,
            &mut herdr,
        );
        assert_eq!(check.holds.len(), 1);
        assert!(!check.holds[0].sent, "never send into the recycled pane");
        assert!(
            herdr.prompts.is_empty(),
            "the composer Enter must never reach other-agent's pane"
        );
    }

    // --- stall wake (card 20261122-b-3acaeb) -------------------------------

    const BACKGROUND_COMPLETED_IDLE: &str = include_str!(
        "../../../tests/fixtures/stall-cause/claude-background-command-completed-idle.txt"
    );

    fn idle_claude_lane() -> (SweepTask, Vec<LiveAgentStatus>) {
        let t = task("t1", "claude-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        (t, live)
    }

    fn stall_pass(
        root: &Path,
        t: &SweepTask,
        live: &[LiveAgentStatus],
        config: &Config,
        apply: bool,
        at: OffsetDateTime,
        herdr: &mut FakeHerdr,
    ) -> NudgeOutcome {
        run(
            root,
            std::slice::from_ref(t),
            config,
            apply,
            at,
            &[],
            &mut FakeAgents {
                live: live.to_vec(),
            },
            herdr,
        )
    }

    #[test]
    fn the_fixture_reads_as_a_background_job_that_finished_unwoken() {
        assert!(background_job_finished_unwoken(BACKGROUND_COMPLETED_IDLE));
        // The 7abd49 capture's own shape: the notification did wake the
        // agent, which went straight on to new tool activity.
        let woken = BACKGROUND_COMPLETED_IDLE
            .replace("(exit code 0)\n", "(exit code 0)\n\n⏺ Bash(cargo test)\n");
        assert!(!background_job_finished_unwoken(&woken));
        // A turn that ended after the notification was handled.
        let handled = BACKGROUND_COMPLETED_IDLE.replace(
            "(exit code 0)\n",
            "(exit code 0)\n\n✻ Worked for 3s · done 7:45 PM\n",
        );
        assert!(!background_job_finished_unwoken(&handled));
        // Typed text left in the composer is not an idle composer.
        let typed = BACKGROUND_COMPLETED_IDLE.replace("❯ \n", "❯ half a thought\n");
        assert!(!background_job_finished_unwoken(&typed));
    }

    #[test]
    fn a_claude_lane_whose_background_job_finished_is_woken_once_after_15_unchanged_minutes() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            "t1",
            &BTreeSet::new(),
            mv_core::time::now_utc()
        ));
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();

        // Pass 1 seeds idle-pane memory and sends nothing.
        let first = stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
        assert!(first.stall_wake.is_empty());
        assert!(herdr.prompts.is_empty());

        // Pass 2, the same text 16 minutes later: exactly one wake.
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let second = stall_pass(&root, &t, &live, &config, true, later, &mut herdr);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, STALL_WAKE_PROMPT)]
        );
        assert_eq!(
            second.stall_wake,
            vec![StallWake {
                task_id: "t1".to_string(),
                pane: "w1:p1".to_string(),
                sent: true,
                held: None,
            }]
        );
        assert!(second.finish.is_empty());
        assert!(mv_state::nudge_memory::stall_wake_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));

        // Pass 3: the one-shot claim is spent.
        let latest = later + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let third = stall_pass(&root, &t, &live, &config, true, latest, &mut herdr);
        assert!(third.stall_wake.is_empty());
        assert_eq!(herdr.prompts.len(), 1, "no second wake");
    }

    #[test]
    fn a_lane_still_waiting_with_no_completion_line_is_never_woken() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            "t1",
            &BTreeSet::new(),
            mv_core::time::now_utc()
        ));
        let waiting: String = BACKGROUND_COMPLETED_IDLE
            .lines()
            .filter(|line| !line.contains("Background command"))
            .map(|line| format!("{line}\n"))
            .collect();
        let mut herdr = FakeHerdr {
            pane_text: Box::leak(waiting.into_boxed_str()),
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let second = stall_pass(&root, &t, &live, &config, true, later, &mut herdr);
        assert!(second.stall_wake.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    #[test]
    fn a_pane_whose_text_changed_between_passes_restarts_the_stall_clock() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            "t1",
            &BTreeSet::new(),
            mv_core::time::now_utc()
        ));
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
        herdr.pane_text = Box::leak(
            BACKGROUND_COMPLETED_IDLE
                .replace("exit code 0", "exit code 1")
                .into_boxed_str(),
        );
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let second = stall_pass(&root, &t, &live, &config, true, later, &mut herdr);
        assert!(
            second.stall_wake.is_empty(),
            "the clock restarted at pass 2"
        );
        assert!(herdr.prompts.is_empty());
    }

    #[test]
    fn a_working_claude_lane_is_never_stall_woken() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, mut live) = idle_claude_lane();
        live[0].status = Some(AgentState::Working);
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            "t1",
            &BTreeSet::new(),
            mv_core::time::now_utc()
        ));
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let second = stall_pass(&root, &t, &live, &config, true, later, &mut herdr);
        assert!(second.stall_wake.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    #[test]
    fn a_lane_with_result_md_on_disk_is_never_stall_woken() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        let task_dir = root.join(".multiverse/tasks/t1");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(task_dir.join("result.md"), "some findings\n").unwrap();
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            "t1",
            &BTreeSet::new(),
            mv_core::time::now_utc()
        ));
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let second = stall_pass(&root, &t, &live, &config, true, later, &mut herdr);
        assert!(second.stall_wake.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    /// The finish nudge keeps precedence: an unspent finish claim means the
    /// lane gets [`FINISH_NUDGE_PROMPT`] and nothing else, even once its
    /// pane has sat unchanged long enough — and the finish claim that pass
    /// just made must not let the same pass wake it too.
    #[test]
    fn an_unspent_finish_claim_gets_the_finish_nudge_only_never_a_wake() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        let now = mv_core::time::now_utc();
        let live_panes = vec!["w1:p1".to_string()];
        assert_eq!(
            mv_state::nudge_memory::idle_pane_since(
                &root,
                "w1:p1",
                BACKGROUND_COMPLETED_IDLE,
                &live_panes,
                now,
                true
            ),
            Some(now.replace_nanosecond(0).unwrap())
        );
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let outcome = stall_pass(&root, &t, &live, &config, true, later, &mut herdr);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, FINISH_NUDGE_PROMPT)]
        );
        assert_eq!(outcome.finish.len(), 1);
        assert!(outcome.stall_wake.is_empty());
        assert!(!mv_state::nudge_memory::stall_wake_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn a_dry_run_previews_the_stall_wake_without_claiming_or_sending() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            "t1",
            &BTreeSet::new(),
            mv_core::time::now_utc()
        ));
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        // A real pass seeds the pane-unchanged clock without sending (not
        // yet 15 minutes). `commands::sweep` maps both `--dry-run` and a
        // halt onto `apply=false`; that path must read the clock and leave
        // the file byte-identical.
        stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
        let memory = root.join(".multiverse/idle-pane-memory.json");
        let before = std::fs::read(&memory).expect("applying pass seeds idle-pane memory");
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let preview = stall_pass(&root, &t, &live, &config, false, later, &mut herdr);
        assert_eq!(
            preview.stall_wake,
            vec![StallWake {
                task_id: "t1".to_string(),
                pane: "w1:p1".to_string(),
                sent: false,
                held: None,
            }]
        );
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::stall_wake_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
        assert_eq!(
            std::fs::read(&memory).unwrap(),
            before,
            "dry-run/halt must not rewrite idle-pane-memory.json"
        );
    }

    /// `commands::sweep` sets `nudges_apply = !dry_run && !halted`, so a
    /// dry-run and a halted sweep share this `apply=false` path. Revert
    /// the persist gate on [`idle_pane_since`] and this creates the file
    /// and previews a wake after the second pass.
    #[test]
    fn a_dry_run_or_halted_sweep_does_not_create_idle_pane_memory() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            "t1",
            &BTreeSet::new(),
            mv_core::time::now_utc()
        ));
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        stall_pass(&root, &t, &live, &config, false, now, &mut herdr);
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let preview = stall_pass(&root, &t, &live, &config, false, later, &mut herdr);
        assert!(
            preview.stall_wake.is_empty(),
            "apply=false must not seed the clock, so two dry-run/halt passes cannot qualify"
        );
        assert!(herdr.prompts.is_empty());
        assert!(!root.join(".multiverse/idle-pane-memory.json").exists());
    }

    #[test]
    fn a_codex_lane_is_never_stall_woken() {
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            "t1",
            &BTreeSet::new(),
            mv_core::time::now_utc()
        ));
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let second = stall_pass(&root, &t, &live, &config, true, later, &mut herdr);
        assert!(second.stall_wake.is_empty());
        assert!(herdr.prompts.is_empty());
    }

    // --- Claude API-retry park (card 20261122-b-1049ab) ---------------------

    const WAITING_FOR_API_RESPONSE_RETRY: &str = include_str!(
        "../../../tests/fixtures/stall-cause/claude-waiting-for-api-response-retry.txt"
    );

    /// Two `resume_stuck_lanes` passes five minutes apart over a still-
    /// `Working` Claude lane 45 minutes in, showing `pane_text` both times;
    /// returns the prompts sent.
    fn resume_two_passes_over_working_claude_lane(pane_text: &'static str) -> Vec<String> {
        let root = temp_project();
        let config = config_with_claude_account("");
        let t = task("t1", "claude-main", "w1:p1", 45);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Working),
        }];
        let now = mv_core::time::now_utc();
        let mut herdr = FakeHerdr {
            pane_text,
            prompts: Vec::new(),
        };
        for at in [now, now + time::Duration::minutes(5)] {
            resume_stuck_lanes(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                true,
                at,
                &[],
                &mut FakeAgents { live: live.clone() },
                &mut herdr,
            );
        }
        let task_dir = root.join(".multiverse").join("tasks").join("t1");
        for prompt in &herdr.prompts {
            for name in ["result.md", "status"] {
                assert!(prompt.contains(&format!("`{}`", task_dir.join(name).display())));
            }
        }
        herdr.prompts
    }

    /// A Claude lane parked on `✻ Waiting for API response · will retry in
    /// … · check your network` (the 7abd49 capture) gets the resume prompt.
    /// Revert check: drop the `waiting for api response` alternative from
    /// `connection_loss_re` and the first assertion fails — the control
    /// below shows nothing else in the capture matches, so the lane would
    /// again get no prompt at all.
    #[test]
    fn a_claude_lane_parked_waiting_for_an_api_response_retry_is_resumed() {
        let prompts = resume_two_passes_over_working_claude_lane(WAITING_FOR_API_RESPONSE_RETRY);
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].starts_with(STUCK_RESUME_PROMPT));

        let without_park: &'static str = Box::leak(
            WAITING_FOR_API_RESPONSE_RETRY
                .replace(
                    "✻ Waiting for API response · will retry in 3m 50s · check your network\n",
                    "",
                )
                .into_boxed_str(),
        );
        assert_ne!(without_park, WAITING_FOR_API_RESPONSE_RETRY);
        assert!(resume_two_passes_over_working_claude_lane(without_park).is_empty());

        // Finish-nudge and stall-wake read `stuck_pane_re`, which stays
        // unchanged: this park is not in its vocabulary.
        assert!(!stuck_pane_re().is_match(WAITING_FOR_API_RESPONSE_RETRY));
    }

    // --- waiting-on-shell (card 20261122-b-e98304) --------------------------

    const SHELL_STILL_RUNNING_IDLE: &str =
        include_str!("../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");

    #[test]
    fn the_shell_footer_fixture_reads_as_waiting_on_shell() {
        assert!(waiting_on_shell(SHELL_STILL_RUNNING_IDLE));
        // The `N shell(s) still running` and monitor forms.
        for footer in [
            "  ⏵⏵ bypass permissions on · 2 shells still running",
            "  1 monitor still running · ← 1 agent",
        ] {
            let text = SHELL_STILL_RUNNING_IDLE
                .replace("  ⏵⏵ bypass permissions on · 1 shell · ← 1 agent", footer);
            assert!(waiting_on_shell(&text), "{footer}");
        }
        // No running-shell segment in the footer: not waiting.
        let finished = SHELL_STILL_RUNNING_IDLE.replace(" · 1 shell", "");
        assert!(!waiting_on_shell(&finished));
        assert!(!waiting_on_shell(BACKGROUND_COMPLETED_IDLE));
        // The same words in the transcript above the composer never count.
        let quoted = format!("⏺ The footer said · 1 shell still running ·\n{finished}");
        assert!(!waiting_on_shell(&quoted));
        // No composer at all: not at its prompt.
        assert!(!waiting_on_shell("  ⏵⏵ bypass permissions on · 1 shell"));
    }

    /// Revert check: drop `waiting_on_shell` from `wake_stalled_lanes`'s
    /// skip condition and this lane is woken on the second pass — the
    /// fixture's earlier `Background command … completed` line alone reads
    /// as a finished-but-unwoken job (asserted below).
    #[test]
    fn a_claude_lane_whose_footer_still_shows_a_running_shell_is_never_stall_woken() {
        assert!(background_job_finished_unwoken(SHELL_STILL_RUNNING_IDLE));
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        assert!(mv_state::nudge_memory::claim_finish_nudge(
            &root,
            "t1",
            &BTreeSet::new(),
            mv_core::time::now_utc()
        ));
        let mut herdr = FakeHerdr {
            pane_text: SHELL_STILL_RUNNING_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        stall_pass(&root, &t, &live, &config, true, now, &mut herdr);
        let later = now + time::Duration::minutes(STALL_WAKE_AFTER_MINUTES + 1);
        let second = stall_pass(&root, &t, &live, &config, true, later, &mut herdr);
        assert!(second.stall_wake.is_empty());
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::stall_wake_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    /// Card `20261211-b-1be5d0`: Herdr reports a lane waiting on its own
    /// background shell ready-for-input, the same as a finished one. The
    /// finish nudge must skip it before the dry-run push and the one-shot
    /// claim, so a later sweep can still nudge once the shell ends.
    #[test]
    fn a_claude_lane_waiting_on_its_own_shell_is_never_finish_nudged() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        let mut herdr = FakeHerdr {
            pane_text: SHELL_STILL_RUNNING_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        for apply in [false, true] {
            let results = nudge_idle_lanes_to_finish(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                apply,
                now,
                &[],
                &mut FakeAgents { live: live.clone() },
                &mut herdr,
            );
            assert!(results.is_empty(), "apply={apply}");
        }
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::finish_nudge_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn a_claude_lane_with_a_plain_idle_pane_still_gets_the_finish_nudge() {
        let root = temp_project();
        let config = config_with_claude_account("");
        let (t, live) = idle_claude_lane();
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(results[0].sent);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, FINISH_NUDGE_PROMPT)]
        );
    }

    /// Card `20261211-b-1be5d0`: skip the runtime-cap wrap-up while the
    /// pane is busy with background work; there is no existing "past the
    /// cap by a large margin" notion, so the next sweep retries once the
    /// shell finishes.
    #[test]
    fn a_claude_lane_waiting_on_its_own_shell_is_never_runtime_capped() {
        let root = temp_project();
        let config = config_with_claude_account("max_runtime_minutes = 60");
        let t = task("t1", "claude-main", "w1:p1", 90);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: SHELL_STILL_RUNNING_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        for apply in [false, true] {
            let results = cap_long_running_lanes(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                apply,
                now,
                &[],
                &mut FakeAgents { live: live.clone() },
                &mut herdr,
            );
            assert!(results.is_empty(), "apply={apply}");
        }
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::runtime_cap_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn a_claude_lane_past_its_runtime_cap_with_a_plain_idle_pane_still_gets_capped() {
        let root = temp_project();
        let config = config_with_claude_account("max_runtime_minutes = 60");
        let t = task("t1", "claude-main", "w1:p1", 90);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let results = cap_long_running_lanes(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(results[0].sent);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, RUNTIME_CAP_PROMPT)]
        );
    }

    // --- heavy-slot skip (card 20261211-b-776889) ---------------------------

    struct FleetStateDirGuard(Option<PathBuf>);
    impl FleetStateDirGuard {
        fn set(dir: PathBuf) -> Self {
            let previous = TEST_FLEET_STATE_DIR.with(|slot| slot.replace(Some(dir)));
            Self(previous)
        }
    }
    impl Drop for FleetStateDirGuard {
        fn drop(&mut self) {
            TEST_FLEET_STATE_DIR.with(|slot| slot.replace(self.0.take()));
        }
    }

    /// Live heavy ticket plus the thread-local that points the skip at it.
    /// Dropping unlinks the ticket and restores the previous override.
    struct LiveHeavy {
        _dir: tempfile::TempDir,
        _ticket: mv_state::heavy_store::Ticket,
        _slot: Option<mv_state::heavy_store::SlotGuard>,
        _guard: FleetStateDirGuard,
    }

    fn live_heavy(task_id: Option<&str>, holder: bool) -> LiveHeavy {
        let dir = mv_core::test_support::private_tempdir();
        let mut ticket = mv_state::heavy_store::enqueue(
            dir.path(),
            "local",
            mv_state::heavy_store::TicketMeta {
                task_id: task_id.map(str::to_owned),
                label: "cargo test".into(),
                ..mv_state::heavy_store::TicketMeta::default()
            },
        )
        .unwrap();
        let slot = if holder {
            Some(ticket.try_admit(1).unwrap().expect("admitted"))
        } else {
            None
        };
        let guard = FleetStateDirGuard::set(dir.path().to_path_buf());
        LiveHeavy {
            _dir: dir,
            _ticket: ticket,
            _slot: slot,
            _guard: guard,
        }
    }

    fn empty_heavy_store() -> (tempfile::TempDir, FleetStateDirGuard) {
        let dir = mv_core::test_support::private_tempdir();
        let guard = FleetStateDirGuard::set(dir.path().to_path_buf());
        (dir, guard)
    }

    #[test]
    fn a_lane_waiting_on_a_heavy_slot_is_never_finish_nudged() {
        let _heavy = live_heavy(Some("t1"), false);
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        for apply in [false, true] {
            let results = nudge_idle_lanes_to_finish(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                apply,
                now,
                &[],
                &mut FakeAgents { live: live.clone() },
                &mut herdr,
            );
            assert!(results.is_empty(), "apply={apply}");
        }
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::finish_nudge_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn a_lane_holding_a_heavy_slot_is_never_finish_nudged() {
        let _heavy = live_heavy(Some("t1"), true);
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        for apply in [false, true] {
            let results = nudge_idle_lanes_to_finish(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                apply,
                now,
                &[],
                &mut FakeAgents { live: live.clone() },
                &mut herdr,
            );
            assert!(results.is_empty(), "apply={apply}");
        }
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::finish_nudge_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn a_heavy_ticket_for_another_task_does_not_block_the_finish_nudge() {
        let _heavy = live_heavy(Some("t2"), true);
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(results[0].sent);
        assert_eq!(
            herdr.prompts,
            vec![nudge_prompt(&root, &t, FINISH_NUDGE_PROMPT)]
        );
    }

    #[test]
    fn an_empty_heavy_store_does_not_change_finish_nudge_behaviour() {
        let (_dir, _guard) = empty_heavy_store();
        let root = temp_project();
        let config = config_with_codex_account("");
        let t = task("t1", "codex-main", "w1:p1", 1);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: "ready for next instruction",
            prompts: Vec::new(),
        };
        let results = nudge_idle_lanes_to_finish(
            &root,
            std::slice::from_ref(&t),
            &live,
            &config,
            true,
            mv_core::time::now_utc(),
            &[],
            &mut FakeAgents { live: live.clone() },
            &mut herdr,
        );
        assert_eq!(results.len(), 1);
        assert!(results[0].sent);
    }

    #[test]
    fn a_lane_waiting_on_a_heavy_slot_is_never_runtime_capped() {
        let _heavy = live_heavy(Some("t1"), false);
        let root = temp_project();
        let config = config_with_claude_account("max_runtime_minutes = 60");
        let t = task("t1", "claude-main", "w1:p1", 90);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        for apply in [false, true] {
            let results = cap_long_running_lanes(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                apply,
                now,
                &[],
                &mut FakeAgents { live: live.clone() },
                &mut herdr,
            );
            assert!(results.is_empty(), "apply={apply}");
        }
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::runtime_cap_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn a_lane_holding_a_heavy_slot_is_never_runtime_capped() {
        let _heavy = live_heavy(Some("t1"), true);
        let root = temp_project();
        let config = config_with_claude_account("max_runtime_minutes = 60");
        let t = task("t1", "claude-main", "w1:p1", 90);
        let live = vec![LiveAgentStatus {
            pane_id: "w1:p1".to_string(),
            name: Some("t1-agent".to_string()),
            status: Some(AgentState::Idle),
        }];
        let mut herdr = FakeHerdr {
            pane_text: BACKGROUND_COMPLETED_IDLE,
            prompts: Vec::new(),
        };
        let now = mv_core::time::now_utc();
        for apply in [false, true] {
            let results = cap_long_running_lanes(
                &root,
                std::slice::from_ref(&t),
                &live,
                &config,
                apply,
                now,
                &[],
                &mut FakeAgents { live: live.clone() },
                &mut herdr,
            );
            assert!(results.is_empty(), "apply={apply}");
        }
        assert!(herdr.prompts.is_empty());
        assert!(!mv_state::nudge_memory::runtime_cap_already_sent(
            &root,
            "t1",
            &BTreeSet::new()
        ));
    }

    // --- waiting-on-task (card 20261204-b-967102) ---------------------------

    const AGY_BACKGROUND_TASK_RUNNING: &str =
        include_str!("../../../tests/fixtures/stall-cause/agy-background-task-running.txt");
    const AGY_IDLE_DONE_NO_TASK: &str =
        include_str!("../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt");

    #[test]
    fn the_agy_background_task_fixture_reads_as_waiting_on_agy_task() {
        assert!(waiting_on_agy_task(AGY_BACKGROUND_TASK_RUNNING));
        // Footer-only and running-command-only are each sufficient.
        let footer_only = AGY_BACKGROUND_TASK_RUNNING.replace(
            "  ● [04:22:15] cargo test --workspace --all-features --locked --no-fail-fast running\n",
            "",
        );
        assert_ne!(footer_only, AGY_BACKGROUND_TASK_RUNNING);
        assert!(waiting_on_agy_task(&footer_only));
        let command_only = AGY_BACKGROUND_TASK_RUNNING.replace("1 task(s) · /tasks", "");
        assert_ne!(command_only, AGY_BACKGROUND_TASK_RUNNING);
        assert!(waiting_on_agy_task(&command_only));
        for footer in ["2 task(s) · /tasks", "10 task(s) · /tasks"] {
            let text = AGY_BACKGROUND_TASK_RUNNING.replace("1 task(s) · /tasks", footer);
            assert!(waiting_on_agy_task(&text), "{footer}");
        }
        // No background-task marker: not waiting.
        assert!(!waiting_on_agy_task(AGY_IDLE_DONE_NO_TASK));
        let zero = AGY_IDLE_DONE_NO_TASK.replace(
            "────────────────────────────────────────────────────────────────────────────────",
            "────────────────────────────────────────────────────────────────────────────────\n0 task(s) · /tasks",
        );
        assert!(!waiting_on_agy_task(&zero));
        // The same words in the transcript above the footer never count.
        let quoted = format!(
            "The footer said 1 task(s) · /tasks earlier.\n{}\n{AGY_IDLE_DONE_NO_TASK}",
            "filler\n".repeat(10)
        );
        assert!(!waiting_on_agy_task(&quoted));
    }
}
