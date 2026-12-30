//! Getting a prompt into a running agent: send it, confirm that it was submitted,
//! and press Enter once when it was not.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use mv_herdr::argv;
use mv_herdr::envelope::{AgentState, HerdrErrorCode};
use serde_json::Value;

use super::screens::{
    agy_prompt_accepted, attention, attention_reason_for, composer_has_paste_placeholder,
    composer_marker, dialog_or_menu_reason, is_antigravity_kind, is_trust_dialog,
    prompt_still_in_composer, read_for_classification, visible, ComposerState, BRIEF_NOT_DELIVERED,
    GHOST_ECHO_RISK_CHARS, TRUST_DIALOG,
};
use super::waits::{agent_snapshot, pause, snapshot, wait_for_trust_dialog_to_clear, Timing};
use super::{checked, Dispatched, Herdr, RunnerError, COMMAND_TIMEOUT};
use crate::input_line::{self, InputLine, Sending, Target};

fn submitted_composer(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    placeholder_before_send: bool,
) -> Result<ComposerState, RunnerError> {
    let text = if prompt.chars().count() < GHOST_ECHO_RISK_CHARS {
        visible(herdr, name, pane, kind)?
    } else {
        // A successful but blank read has no marker either. Keep it unknown
        // so a Working agent can exhaust the budget without a false failure.
        checked(
            herdr,
            argv::pane_read(pane, Some("visible"), None),
            COMMAND_TIMEOUT,
        )?
        .stdout
    };
    if let Some(reason) = dialog_or_menu_reason(&text, kind) {
        return Err(attention(name, pane, reason));
    }
    Ok(prompt_still_in_composer(
        &text,
        prompt,
        kind,
        placeholder_before_send,
    ))
}

/// Hand `task`'s brief to the agent Herdr just started, and verify it was
/// actually submitted — not merely that `agent prompt` returned, and not
/// merely that `state_change_seq` moved.
///
/// Card `20261106-b-19efc6`: a codex pane dispatched by the Python fleet
/// binary sat idle ~70 minutes with the brief still sitting, unsubmitted,
/// in its own input box. `agent prompt` had returned success and
/// `state_change_seq` had already moved — Python's own `_prompt_landed`
/// doc (`runner.py:3660-3680`) names exactly this shape: a composer can
/// produce a lifecycle change from the keystrokes alone and never submit.
/// No status file was ever written, and nothing here would have noticed.
///
/// A thin formatter over [`deliver_brief_to`], which carries every safety
/// rule this needs — the composer-specific landing check, the fresh-idle
/// gate before a bare Enter, the vendor-dialog refusal — so a first
/// dispatch and a later nudge/reprompt (card `20261106-b-f174b0`) share one
/// implementation instead of two that can drift.
pub(super) fn deliver_prompt(
    herdr: &mut impl Herdr,
    task: &Dispatched,
    brief: &Path,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let prompt = format!("Read `{}` and execute it. Follow its write scope exactly. Write your findings to `{}` and then write `done`, `blocked`, or `failed` to `{}`.",
        brief.display(), brief.with_file_name("result.md").display(), brief.with_file_name("status").display());
    deliver_brief_to(
        herdr,
        &task.launch.agent_name,
        &task.pane,
        &prompt,
        &task.launch.kind,
        task.baseline_seq,
        timing,
    )
}

/// How long one `agent prompt` or `agent send-keys` may take.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);

/// First-dispatch brief for Antigravity (card `20261204-b-5c4414`): send
/// via `agent prompt`, confirm the pane left idle for working *or* the
/// screen shows the brief, and retry that send once if it did not land.
/// Never presses a key — a trust dialog is reported, not answered. Two
/// failed sends become [`BRIEF_NOT_DELIVERED`].
///
/// Card `20261207-b-c5c711`: takes plain arguments rather than a
/// [`Dispatched`], so [`deliver_prompt_to`] routes every Antigravity prompt
/// here — a first dispatch and a later reseed, nudge, grant, or wrap
/// prompt alike. Before the first send it reads the agent's own pre-send
/// [`agent_snapshot`]: the confirmation baseline is the later of that
/// sequence and `baseline_seq`, so a caller's stale or zero baseline can
/// never turn an old sequence into evidence, and the pre-send state lets
/// [`confirm_agy_delivered`] refuse a `Working` that was already there.
#[allow(clippy::too_many_arguments)]
fn deliver_agy_brief(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    sending: Sending,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let before = agent_snapshot(herdr, name, pane);
    let pre_state = before.map(|(state, _)| state);
    let baseline_seq = before.map_or(baseline_seq, |(_, seq)| seq.max(baseline_seq));
    for attempt in 0..2 {
        let target = Target { name, pane, kind };
        let sent = input_line::send_prompt(herdr, target, prompt, sending, PROMPT_TIMEOUT)
            .map_err(|error| match attempt {
                0 => error,
                _ => input_line::before_resend(error),
            })?;
        match sent.reply {
            Ok(result)
                if matches!(
                    result.error_code(),
                    Some(HerdrErrorCode::AgentBlocked | HerdrErrorCode::AgentNotReady)
                ) =>
            {
                return Err(attention(name, pane, result.message()));
            }
            Ok(_) | Err(_) => {}
        }
        match confirm_agy_delivered(herdr, name, pane, prompt, pre_state, baseline_seq, timing) {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => return Err(error),
        }
    }
    Err(attention(name, pane, BRIEF_NOT_DELIVERED))
}

/// Consecutive extra reads [`confirm_agy_delivered`] gives a non-trust
/// needs-attention screen (a `menu`) before believing it, one `timing.poll`
/// apart — about 8 s at the default 2 s poll. Card `20261206-b-f80020`:
/// right after the brief lands, Antigravity's generating footer (`esc to
/// cancel`) reads as a question menu until Herdr reports the agent
/// `Working`, so the first such read alone is not grounds for
/// `failed-to-start`.
const AGY_ATTENTION_RECHECKS: u32 = 4;

/// Whether the Antigravity pane picked up `prompt`: `Working`, a sequence
/// move into idle/done, or the brief visible on the screen. `Ok(false)`
/// means the budget observed no such evidence — retry, do not press Enter.
///
/// Card `20261207-b-c5c711`: `Working` counts on its own only as a
/// transition — `pre_state` read before the send was known and not
/// `Working`. An agent that was already working, or whose pre-send state
/// could not be read, needs `state_change_seq` past `baseline_seq` or the
/// prompt on screen instead.
///
/// Card `20261207-b-5484f2`: for that same already-working (or unknown)
/// agent, a sequence move into idle/done is *not* delivery — it is the
/// previous turn finishing, not the new prompt starting. Its sequence is
/// recorded and polling continues; only a later `Working` reading whose
/// `state_change_seq` is past that recorded idle/done sequence, or the
/// prompt on screen, confirms delivery, and a budget that sees neither is
/// `Ok(false)` so the caller retries. When `pre_state` was known and not
/// `Working`, a move into idle/done still counts (a turn fast enough to
/// finish between polls).
///
/// A trust dialog is returned at once. Any other needs-attention screen is
/// re-read up to [`AGY_ATTENTION_RECHECKS`] more times, even past
/// `timing.prompt` (card `20261206-b-f80020`): the brief visible on that
/// same screen, or Herdr reporting `Working`, still confirms delivery; only
/// a screen that stays needs-attention throughout is returned as such.
fn confirm_agy_delivered(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    pre_state: Option<AgentState>,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<bool, RunnerError> {
    let start = Instant::now();
    let mut attention_reads = 0;
    let was_working = pre_state.is_none_or(|state| state == AgentState::Working);
    // The sequence of the latest idle/done reading past `baseline_seq` while
    // `was_working` — the previous turn ending, never this prompt's evidence.
    let mut finished_seq = None;
    loop {
        if let Ok(result) = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT) {
            if let Some((state, seq)) = result
                .payload
                .as_ref()
                .and_then(|p| snapshot(&p["result"]["agent"], name, pane))
            {
                let moved = seq > finished_seq.unwrap_or(baseline_seq);
                if state == AgentState::Working && (moved || !was_working) {
                    return Ok(true);
                }
                if moved && matches!(state, AgentState::Idle | AgentState::Done) {
                    if !was_working {
                        return Ok(true);
                    }
                    finished_seq = Some(seq);
                }
            }
        }
        let screen = read_for_classification(herdr, pane);
        let accepted = screen
            .as_deref()
            .is_some_and(|text| agy_prompt_accepted(text, prompt));
        match screen
            .as_deref()
            .and_then(|text| attention_reason_for(text, "antigravity"))
        {
            Some(TRUST_DIALOG) => return Err(attention(name, pane, TRUST_DIALOG)),
            _ if accepted => return Ok(true),
            Some(reason) => {
                attention_reads += 1;
                if attention_reads > AGY_ATTENTION_RECHECKS {
                    return Err(attention(name, pane, reason));
                }
                thread::sleep(timing.poll);
                continue;
            }
            None => attention_reads = 0,
        }
        if !pause(&*herdr, start, timing.prompt, timing.poll) {
            return Ok(false);
        }
    }
}

/// Whether `prompt` has actually landed with `name`/`pane`: the agent is
/// `Working` or `state_change_seq` has moved past `baseline_seq`, and
/// the composer reads clear. Whole-pane text can retain a prompt after a real
/// submission (reviewer HOLD `20261106-reviewer-731eab`). A moved sequence
/// alone is not enough — see [`deliver_prompt_to`]'s own doc comment (cards
/// `20261106-b-19efc6`, `20261106-b-f174b0`). `kind` lets a vendor-specific
/// dialog that replaced the prompt (so it no longer reads as landed) be
/// recognised as exactly that, not mistaken for a landed turn.
///
/// `Ok(false)` is a claim that the polling budget actually observed the
/// agent and saw it not yet landed — never a stand-in for "nothing could be
/// read." Second Critic HOLD `20261106-reviewer-f7aaf4`: a budget whose
/// every `agent get` failed has zero successful reads, not negative
/// evidence, and [`deliver_prompt_to`] treats `Ok(false)` as grounds to go
/// on and consider a bare Enter — so a budget that never once read the
/// agent's state returns `Err` instead of silently passing for "not
/// submitted".
/// An unknown composer keeps polling. If the last poll still shows Working
/// with an unknown composer when the budget ends, that activity confirms
/// submission. Short prompts retain the earlier no-marker behavior.
#[allow(clippy::too_many_arguments)]
fn confirm_submitted(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    placeholder_before_send: bool,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<bool, RunnerError> {
    let start = Instant::now();
    let mut read_ever_succeeded = false;
    loop {
        let mut working_unknown = false;
        if let Ok(result) = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT) {
            if let Some((state, seq)) = result
                .payload
                .as_ref()
                .and_then(|p| snapshot(&p["result"]["agent"], name, pane))
            {
                read_ever_succeeded = true;
                // A working agent whose composer no longer holds `prompt` is
                // enough even when Codex freezes seq. Working alone is not
                // (card `20261122-b-3acaeb`): under load a claude or grok
                // agent can report Working (startup, hooks, a settle) with
                // the brief still sitting, unsubmitted, in its own boxed
                // composer. Keep polling instead; if it never clears,
                // `nudge_stuck_composer` decides on Enter from its own fresh
                // read once the budget runs out.
                if state == AgentState::Working {
                    match submitted_composer(
                        herdr,
                        name,
                        pane,
                        prompt,
                        kind,
                        placeholder_before_send,
                    )? {
                        ComposerState::Clear => return Ok(true),
                        ComposerState::Unknown => {
                            if prompt.chars().count() < GHOST_ECHO_RISK_CHARS {
                                return Ok(true);
                            }
                            working_unknown = true;
                        }
                        ComposerState::HoldsPrompt => {}
                    }
                }
                if seq > baseline_seq && state.is_terminal_for_turn() {
                    // Failed reads propagate. Dialogs replacing the brief
                    // must never pass for a cleared composer either.
                    let composer = submitted_composer(
                        herdr,
                        name,
                        pane,
                        prompt,
                        kind,
                        placeholder_before_send,
                    )?;
                    if composer == ComposerState::Clear
                        || (composer == ComposerState::Unknown
                            && prompt.chars().count() < GHOST_ECHO_RISK_CHARS)
                    {
                        return Ok(true);
                    }
                    // Still sitting there, unsubmitted — the sequence moved
                    // from the keystrokes alone (card `20261106-b-19efc6`).
                }
            }
        }
        if !pause(&*herdr, start, timing.prompt / 2, timing.poll) {
            if !read_ever_succeeded {
                return Err(RunnerError::Refused(format!(
                    "prompt not submitted — could not read agent {name:?} state in pane \
                     {pane:?} at all while confirming submission; nothing further was sent.\n\
                     The pane is still open; read it to see what the agent is showing."
                )));
            }
            return Ok(working_unknown);
        }
    }
}

/// Deliver `prompt` to the already-running agent `name` in `pane` and
/// confirm it actually landed — not merely that `agent prompt` returned,
/// and not merely that `state_change_seq` moved.
///
/// The "prompt-landing confirmation primitive usable outside dispatch" card
/// `20261102-b-a01bbc` found missing — two-attempt retry, `visible`/
/// `attention` dialog-or-blocked detection before sending — plus the same
/// composer-specific submission check `deliver_prompt` itself relies on
/// (`confirm_submitted`, one bare-Enter nudge via `nudge_stuck_composer`
/// when a send is accepted but never lands). `deliver_prompt` is a formatter
/// over this function, not a second copy of it (card `20261106-b-f174b0`):
/// before this function grew `kind` and the same check, a stuck paste on
/// either of its own call sites — `commands::activity::nudge_one`'s nudge
/// and `commands::start`'s `--reseed` re-point — could sit unsubmitted
/// exactly like the codex pane card `20261106-b-19efc6` describes, with
/// nothing here to notice. `kind` (`PreparedLaunch::kind`/`Account::kind`)
/// is what makes that verification possible for a shared primitive: it lets
/// a vendor-specific (billing/model-switch) dialog be refused before ever
/// pressing Enter, the same way a first dispatch already could.
///
/// A trust dialog that opens *after* a send (card `20261122-b-1961a6`: a
/// grok pane's first-run "Do you trust the contents of this directory?
/// y/n" swallowed the brief, and once a human pressed `y` the pane came up
/// at a bare prompt with nothing in it) is never answered either. Instead
/// this waits for a later read to show it gone and the agent idle
/// (`wait_for_trust_dialog_to_clear`), re-sends `prompt` against the
/// fresh sequence that read returned, and continues the normal
/// `confirm_submitted`/`nudge_stuck_composer` path. Bounded: one such
/// re-send per call, which does not use up one of the two ordinary
/// attempts; a dialog that reappears, or never clears within
/// `timing.readiness`, is returned as needs-attention. A trust dialog
/// already up *before* anything was sent is refused at once, unchanged, so
/// a nudge/reseed caller skips a parked pane instead of blocking on it —
/// [`prompt_dispatch`](super::prompt_dispatch) does its own wait for that case.
///
/// An Antigravity `kind` goes to `deliver_agy_brief` instead (card
/// `20261207-b-c5c711`): its `>` composer has no `composer_marker` arm,
/// so the composer check above could never see a stuck prompt and a send
/// that never landed would come back `Ok`. That path needs positive
/// evidence — `Working`, a moved sequence, or the prompt on screen — and
/// reports `BRIEF_NOT_DELIVERED` after two sends without it.
///
/// Every send goes through [`input_line::send_prompt`] (card
/// `20261229-b-39a0c4`): an input box that already holds text, or that
/// cannot be recognised, gets nothing, and the error says so
/// ([`input_line::nothing_was_sent`]).
pub fn deliver_prompt_to(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let sending = Sending::Advisory;
    deliver_as(
        herdr,
        name,
        pane,
        prompt,
        kind,
        sending,
        baseline_seq,
        timing,
    )
}

/// [`deliver_prompt_to`] for the dispatcher's own first brief. The one
/// difference: an input box that cannot be recognised does not hold it back.
/// One that holds text still does.
pub fn deliver_brief_to(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let sending = Sending::FirstBrief;
    deliver_as(
        herdr,
        name,
        pane,
        prompt,
        kind,
        sending,
        baseline_seq,
        timing,
    )
}

#[allow(clippy::too_many_arguments)]
fn deliver_as(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    sending: Sending,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    if is_antigravity_kind(kind) {
        return deliver_agy_brief(
            herdr,
            name,
            pane,
            prompt,
            kind,
            sending,
            baseline_seq,
            timing,
        );
    }
    let mut last_error = "prompt did not land".to_string();
    let mut baseline_seq = baseline_seq;
    let mut trust_resend_left = true;
    let mut attempts = 0;
    let mut sent_before = false;
    while attempts < 2 {
        attempts += 1;
        let target = Target { name, pane, kind };
        let sent = input_line::send_prompt(herdr, target, prompt, sending, PROMPT_TIMEOUT)
            .map_err(|error| {
                if sent_before {
                    input_line::before_resend(error)
                } else {
                    error
                }
            })?;
        sent_before = true;
        // Without a marker, absence of a human's collapsed draft cannot be
        // established. Only a readable composer without one authorizes a
        // later placeholder as evidence for this send.
        let placeholder_before_send = sent.screen.rfind(composer_marker(kind)).is_none()
            || composer_has_paste_placeholder(&sent.screen, kind);
        let accepted = match sent.reply {
            Ok(result) => {
                if matches!(
                    result.error_code(),
                    Some(HerdrErrorCode::AgentBlocked | HerdrErrorCode::AgentNotReady)
                ) {
                    return Err(attention(name, pane, result.message()));
                }
                if result.ok() {
                    true
                } else {
                    last_error = result.message();
                    false
                }
            }
            // A transport timeout can occur after delivery. Observe
            // activity before retrying, so a landed turn is not submitted
            // twice.
            Err(error) => {
                last_error = error.to_string();
                false
            }
        };

        let outcome = match confirm_submitted(
            herdr,
            name,
            pane,
            prompt,
            kind,
            placeholder_before_send,
            baseline_seq,
            timing,
        ) {
            Ok(true) => Ok(()),
            // Herdr never even accepted this send: nothing was typed, so a
            // second full attempt (if one remains) is the right mitigation.
            Ok(false) if !accepted => continue,
            // Herdr accepted the send, yet the agent never left idle and the
            // composer never emptied within the landing window. Give it one
            // chance to submit with a bare Enter — never a second full
            // retype — and return whatever that decides; there is no further
            // outer retry once a send has actually been accepted.
            Ok(false) => nudge_stuck_composer(
                herdr,
                name,
                pane,
                prompt,
                kind,
                placeholder_before_send,
                baseline_seq,
                timing,
            ),
            Err(error) => Err(error),
        };
        match outcome {
            Err(dialog) if trust_resend_left && is_trust_dialog(&dialog) => {
                // The send landed in a trust dialog, not the composer. Wait
                // for a human to clear it, then re-send once from the top of
                // this loop against the post-dialog sequence.
                trust_resend_left = false;
                baseline_seq =
                    wait_for_trust_dialog_to_clear(herdr, name, pane, kind, timing, dialog)?;
                attempts -= 1;
            }
            other => return other,
        }
    }
    Err(RunnerError::Refused(last_error))
}

/// Give a composer that accepted `prompt`'s keystrokes but never landed one
/// chance to submit, and decide — never guess — whether it is safe to press
/// Enter into it. Shared by [`deliver_prompt`] (via [`deliver_prompt_to`])
/// so both the first dispatch and every later nudge/reprompt enforce the
/// same rules instead of risking a second, drifting copy (card
/// `20261106-b-f174b0`).
///
/// Reads the pane fresh: a trust/billing/model-switch dialog or an open menu
/// ([`dialog_or_menu_reason`]) is never answered with a key, and a composer
/// that no longer shows `prompt` in its own region
/// ([`prompt_still_in_composer`]) needs nothing further — scrollback can
/// retain a submitted prompt indefinitely (reviewer HOLD
/// `20261106-reviewer-731eab`), so only the composer's own region counts.
///
/// A composer still showing `prompt` is not, on its own, licence to press
/// Enter (Second Critic HOLD `20261106-reviewer-f7aaf4`): a *fresh*
/// `agent get`, taken just before the pane read, must show the agent
/// genuinely idle/done first, and that read, the last call before the key,
/// must show the prompt and nothing else in the box
/// ([`input_line::holds_only`]). `Working` on that fresh read is *not* landed (card
/// `20261122-b-4530a3`): this point is only reached once the composer has
/// been seen still holding `prompt`, and [`confirm_submitted`] no longer
/// trusts Working while it does (card `20261122-b-3acaeb`) — under load a
/// claude or grok agent can report Working (startup, hooks, a settle) with
/// the brief still unsubmitted. So a Working read re-polls, within
/// `timing.prompt / 2`, re-reading the pane each time: a composer that has
/// moved on needs nothing further, and an idle read with `prompt` still
/// there earns the one guarded Enter. A budget that ends still Working with
/// `prompt` in the composer fails plainly — never `Ok(())`. Any other
/// state, or a read that fails outright, refuses the Enter and fails loudly
/// instead of gambling a keystroke into whatever the agent is actually
/// doing.
///
/// Nor is a composer match licence to press Enter when `prompt` is short
/// (card `20261106-b-e08cef`, [`GHOST_ECHO_RISK_CHARS`]): a Claude Code
/// ghost suggestion that repeats a just-run short nudge verbatim, once its
/// own turn has already completed, reads in the composer's own region
/// exactly like that same nudge still sitting there unsubmitted — pane
/// text alone cannot tell the two apart. Below that length this function
/// never touches the key at all, no matter what the fresh read shows.
/// An unknown composer never earns Enter. Idle with unreadable input is a
/// refusal; Working keeps polling and confirms at the budget's end only
/// when that last fresh state is still Working and the input still unknown.
#[allow(clippy::too_many_arguments)]
fn nudge_stuck_composer(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    placeholder_before_send: bool,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<(), RunnerError> {
    let start = Instant::now();
    loop {
        let fresh_state = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT)
            .ok()
            .and_then(|result| {
                result
                    .payload
                    .as_ref()
                    .and_then(|p| snapshot(&p["result"]["agent"], name, pane))
            })
            .map(|(state, _)| state);
        // Read last, so that nothing sits between this screen and the Enter it
        // may earn (card `20261229-b-39a0c4`).
        let styled = match checked(herdr, argv::pane_read_styled(pane), COMMAND_TIMEOUT)
            .ok()
            .map(|result| result.stdout)
            .filter(|text| {
                !text.trim().is_empty() || prompt.chars().count() >= GHOST_ECHO_RISK_CHARS
            }) {
            Some(styled) => styled,
            None => {
                return Err(RunnerError::Refused(format!(
                    "prompt not submitted — could not read agent {name:?} in pane {pane:?} \
                     to confirm whether the prompt ever reached its own turn; nothing \
                     further was sent.\n\
                     The pane is still open; read it to see what the agent is showing."
                )));
            }
        };
        let text = input_line::plain(&styled);
        if let Some(reason) = dialog_or_menu_reason(&text, kind) {
            // Never press Enter into a trust/billing/model-switch dialog or an
            // open menu — only the agent's own unanswered composer, still
            // showing exactly the prompt it was handed, earns a nudge.
            return Err(attention(name, pane, reason));
        }
        if prompt.chars().count() < GHOST_ECHO_RISK_CHARS {
            // Too short to trust a composer-text match at all (see
            // `GHOST_ECHO_RISK_CHARS`): a ghost suggestion echoing a just-run
            // nudge this size is plausible, and nothing else here can tell
            // that apart from a genuine stuck paste. Never gamble the
            // keystroke — nothing further is sent, same as a composer that has
            // already moved on.
            return Ok(());
        }
        let composer = if input_line::input_line(&styled, kind) == InputLine::Empty {
            // Only a grey suggestion, even one that repeats the prompt.
            ComposerState::Clear
        } else {
            prompt_still_in_composer(&text, prompt, kind, placeholder_before_send)
        };
        if composer == ComposerState::Clear {
            // The composer moved on between the poll above and this read — a
            // slow settle, or a Working agent that submitted it while this
            // re-polled, not a stuck paste. Nothing further to send.
            return Ok(());
        }

        match fresh_state {
            Some(state) if state.is_ready_for_input() => {
                if composer == ComposerState::Unknown {
                    let blank = if text.trim().is_empty() {
                        " to confirm whether the prompt ever reached its own turn"
                    } else {
                        ""
                    };
                    return Err(RunnerError::Refused(format!(
                        "prompt not submitted — agent {name:?} in pane {pane:?} is idle but its \
                         input box could not be read{blank}; Enter was not pressed; \
                         nothing further was sent.\n\
                         The pane is still open; read it to see what the agent is showing."
                    )));
                }
                // The prompt plus anything else is a person's draft around it.
                if !input_line::holds_only(&styled, prompt, kind, !placeholder_before_send) {
                    return Err(RunnerError::Refused(format!(
                        "prompt not submitted — the input box of agent {name:?} in pane {pane:?} \
                         holds more than the prompt, so Enter was not pressed; nothing further \
                         was sent.\n\
                         The pane is still open; read it to see what the agent is showing."
                    )));
                }
                break;
            }
            Some(AgentState::Working) => {
                if !pause(&*herdr, start, timing.prompt / 2, timing.poll) {
                    if composer == ComposerState::Unknown {
                        return Ok(());
                    }
                    return Err(RunnerError::Refused(format!(
                        "prompt not submitted — agent {name:?} in pane {pane:?} stayed Working \
                         with the prompt still sitting in its own input box and never turned \
                         idle, so Enter was not pressed; nothing further was sent.\n\
                         The pane is still open; read it to see what the agent is showing."
                    )));
                }
            }
            Some(state) => {
                return Err(attention(
                    name,
                    pane,
                    format!(
                        "agent state is {state}, not idle; refusing to press Enter into its own composer"
                    ),
                ));
            }
            None => {
                return Err(RunnerError::Refused(format!(
                    "prompt not submitted — could not confirm agent {name:?} in pane {pane:?} is \
                     idle before pressing Enter; nothing further was sent.\n\
                     The pane is still open; read it to see what the agent is showing."
                )));
            }
        }
    }

    let sent = herdr.call(&argv::agent_send_keys(name, &["Enter"]), PROMPT_TIMEOUT)?;
    // A server error envelope is a refusal even when the process exits zero.
    let error = serde_json::from_str::<Value>(&sent.stderr)
        .ok()
        .filter(|payload| payload.get("error").is_some())
        .or_else(|| {
            sent.payload
                .clone()
                .filter(|payload| payload.get("error").is_some())
        });
    if !sent.ok() || error.is_some() {
        let message = error
            .as_ref()
            .and_then(|payload| payload["error"]["message"].as_str())
            .filter(|message| !message.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| sent.message());
        return Err(RunnerError::Refused(format!(
            "prompt not submitted — Enter retry for agent {name:?} in pane {pane:?} \
             was refused: {message}; nothing further was sent"
        )));
    }
    if confirm_submitted(
        herdr,
        name,
        pane,
        prompt,
        kind,
        placeholder_before_send,
        baseline_seq,
        timing,
    )? {
        return Ok(());
    }

    Err(RunnerError::Refused(format!(
        "prompt not submitted — agent {name:?} in pane {pane:?} still shows the prompt \
         sitting in its own input box after the prompt and one Enter; nothing further \
         was sent.\n\
         The pane is still open; read it to see what the agent is showing."
    )))
}

/// Whether a no-resend heartbeat landed, or only went unconfirmed —
/// [`deliver_heartbeat`]'s result. Unlike [`deliver_prompt_to`], an
/// unconfirmed landing is not an error: the send already happened and must
/// never be repeated, so there is nothing left to retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heartbeat {
    /// The agent picked up the heartbeat (seen `Working`, or its
    /// state-change sequence moved past the baseline into a terminal state).
    Landed,
    /// The wait ran out before landing was confirmed; the send itself still
    /// happened and is not retried. Carries the last observed agent state.
    Unconfirmed { last_status: String },
}

/// Deliver `prompt` to the already-idle/done agent `name` in `pane` exactly
/// once, then only watch for it landing — never a second `agent prompt`
/// call. Card `20261102-b-4f86db` (finding 1): `sweep --tick`'s hub
/// heartbeat, ported from Python's `_sweep_tick_orchestrator`
/// (`cli.py:11281-11480`), which sends `SWEEP_TICK_PROMPT` at most once
/// per project per tick and is explicit that an unconfirmed landing still
/// "counts as ticked: no re-send, no keys" — a repeating hub-cron heartbeat
/// is exactly the case where [`deliver_prompt_to`]'s own two-attempt retry
/// (right for a one-shot dispatch/reseed prompt) would risk typing the tick
/// text into a live pane twice.
///
/// Shares [`deliver_prompt_to`]'s own dialog, menu and input-box guard
/// ([`input_line::send_prompt`]) before sending, and its own landing condition
/// (`Working`, or `state_change_seq` past `baseline_seq` and terminal-for-
/// turn) while watching — just without the retry loop around either.
pub fn deliver_heartbeat(
    herdr: &mut impl Herdr,
    name: &str,
    pane: &str,
    prompt: &str,
    kind: &str,
    baseline_seq: u64,
    timing: &Timing,
) -> Result<Heartbeat, RunnerError> {
    let target = Target { name, pane, kind };
    let sent =
        input_line::send_prompt(herdr, target, prompt, Sending::Advisory, PROMPT_TIMEOUT)?.reply?;
    if matches!(
        sent.error_code(),
        Some(HerdrErrorCode::AgentBlocked | HerdrErrorCode::AgentNotReady)
    ) {
        return Err(attention(name, pane, sent.message()));
    }
    if !sent.ok() {
        return Err(RunnerError::Refused(sent.message()));
    }

    let start = Instant::now();
    let mut last_status = "unknown".to_string();
    loop {
        if let Ok(result) = checked(herdr, argv::agent_get(name), COMMAND_TIMEOUT) {
            if let Some((state, seq)) = result
                .payload
                .as_ref()
                .and_then(|p| snapshot(&p["result"]["agent"], name, pane))
            {
                last_status = state.as_str().to_string();
                if state == AgentState::Working
                    || (seq > baseline_seq && state.is_terminal_for_turn())
                {
                    return Ok(Heartbeat::Landed);
                }
            }
        }
        if !pause(&*herdr, start, timing.prompt, timing.poll) {
            break;
        }
    }
    Ok(Heartbeat::Unconfirmed { last_status })
}

// Unix only: each test starts an agent, which Windows refuses. The senders
// themselves are tested in `portable_tests`.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runner::failed_start::failed_to_start_reason;
    use crate::runner::orchestration::dispatch;
    use crate::runner::screens::is_brief_not_delivered;
    use crate::runner::test_support::{
        agy_fixture, fixture, grok_fixture, start_native_args, timing, trust_clear_timing, Fake,
        GetOverride, Sandbox, Store, AGY_1_5_25_IDLE, AGY_INLINE_AUTO_MODE, AGY_STARTUP_FOOTER,
        GROK_TRUST, HALF_TYPED,
    };
    use mv_herdr::envelope::CommandResult;
    use serde_json::json;
    use std::fs;

    #[test]
    fn failed_pane_read_cannot_prove_prompt_landed() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.fail_reads_after_prompt = true;
        assert!(dispatch(&mut store, &mut fake, "w52:p1", &timing()).is_err());
        // No screen could be saved, so the pane is still the only evidence.
        assert!(fake.called("pane", "close").is_empty());
        assert!(store
            .warnings
            .iter()
            .any(|w| w.contains("its screen could not be saved")));
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn stalled_prompt_is_retried_at_most_twice() {
        for stalled in [1, 2] {
            let (_sandbox, mut store, mut fake) = fixture();
            fake.stalled_prompts = stalled;
            let result = dispatch(&mut store, &mut fake, "w52:p1", &timing());
            assert_eq!(result.is_ok(), stalled == 1);
            assert_eq!(fake.called("agent", "prompt").len(), 2);
            assert_eq!(store.released, usize::from(stalled == 2));
        }
    }

    // --- Submission verification (card `20261106-b-19efc6`): a codex pane
    // dispatched by the Python fleet binary sat idle ~70 minutes with the
    // brief still sitting, unsubmitted, in its own input box — `agent
    // prompt` had returned success and `state_change_seq` had already
    // moved from the keystrokes alone. `deliver_prompt` must not accept
    // that as landed; it must require the composer to actually clear, try
    // one bare Enter if it does not, and fail the dispatch loudly rather
    // than leave a silent idle lane. ---

    #[test]
    fn prompt_lands_without_a_stuck_paste_and_never_needs_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(prompts.len(), 1, "no stuck paste, no Enter ever sent");
        assert!(!prompts[0].argv[4].is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_stuck_paste_is_submitted_with_one_bare_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = 1;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            1,
            "the original paste, then exactly one Enter — never a second full retype"
        );
        assert!(
            prompts[0].argv[4].contains("brief.md"),
            "first send carries the real brief: {:?}",
            prompts[0].argv[4]
        );
        assert_eq!(
            fake.called("agent", "send-keys")[0].argv[4],
            "Enter",
            "the nudge must be a bare Enter, not the brief retyped"
        );
        assert_eq!(store.started, [task.launch.agent_name]);
        assert_eq!(fake.called("agent", "send-keys").len(), 1);
    }

    #[test]
    fn a_claude_dropped_enter_is_submitted_via_send_keys() {
        let (_sandbox, mut store, mut fake) = fixture();
        store.launch.kind = "claude".into();
        store.launch.command = Some("CACHE=1 test-wrapper".into());
        store.launch.native_args =
            argv::native_args("test-model", "claude", Some("high"), &store.launch.cwd);
        fake.command_route = true;
        fake.stuck_pastes = 1;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        let keys = fake.called("agent", "send-keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(
            &keys[0].argv[3..],
            [task.launch.agent_name.clone(), "Enter".into()]
        );
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_enter_error_refuses_without_polling_or_retyping() {
        for (returncode, stderr_error) in [(0, false), (0, true), (1, false)] {
            let (_sandbox, mut store, mut fake) = fixture();
            fake.stuck_pastes = 1;
            let envelope = json!({"error": {
                "code": "send_keys_refused", "message": "injected Enter refusal"
            }});
            fake.enter_error = Some(CommandResult {
                argv: Vec::new(),
                returncode,
                stdout: String::new(),
                stderr: if stderr_error {
                    envelope.to_string()
                } else {
                    String::new()
                },
                payload: if stderr_error { None } else { Some(envelope) },
                protocol_error: None,
            });
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(matches!(error, RunnerError::Refused(_)), "{error}");
            assert!(error.to_string().contains("Enter retry"), "{error}");
            assert!(
                error.to_string().contains("injected Enter refusal"),
                "{error}"
            );
            assert_eq!(fake.called("agent", "prompt").len(), 1);
            assert_eq!(fake.called("agent", "send-keys").len(), 1);
            let retry = fake
                .calls
                .iter()
                .position(|call| call.argv[2] == "send-keys")
                .unwrap();
            // Dispatch may read the pane to classify its failure, but must
            // never resume confirm_submitted's agent-state polling.
            assert!(!fake.calls[retry + 1..]
                .iter()
                .any(|call| call.argv[1] == "agent" && call.argv[2] == "get"));
            assert!(store.started.is_empty());
            assert_eq!(store.failed_to_start.len(), 1);
        }
    }

    #[test]
    fn a_paste_that_not_even_enter_submits_fails_the_dispatch_loudly() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = usize::MAX;
        fake.enter_submits = false;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            1,
            "the original paste, then exactly one Enter — no silent idle lane, \
             and no third attempt that would retype the brief into a composer \
             that has already shown it will not submit"
        );
        let keys = fake.called("agent", "send-keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].argv[4], "Enter");
        assert!(
            error.to_string().contains("still shows the prompt"),
            "{error}"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
    }

    // --- Reviewer HOLD `20261106-reviewer-731eab`: a whole-pane
    // `text.contains(&prompt)` reads a brief retained in scrollback after
    // real submission as "still unsubmitted", so the one bare Enter above
    // can land on whatever the agent's fresh prompt shows next — including
    // editor ghost text. `deliver_prompt`/`confirm_submitted` must look
    // only at the pane's own composer region (`prompt_still_in_composer`),
    // never the whole pane. ---

    #[test]
    fn a_brief_retained_in_scrollback_never_draws_a_phantom_enter_into_ghost_text() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.leave_scrollback_ghost = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            1,
            "the brief landed and scrolled into history; its own composer \
             now holds unrelated ghost text, which a whole-pane match would \
             wrongly read as the brief still sitting there and answer with \
             an Enter — composer-scoped evidence must not"
        );
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_dialog_between_paste_and_enter_is_never_answered_with_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.dialog_after_paste = Some("Do you trust the files in this folder?");
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(
            matches!(error, RunnerError::NeedsAttention { .. }),
            "{error}"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original paste only — a dialog opening before any landing \
             confirmation must never be answered with a bare Enter"
        );
        assert!(store.started.is_empty());
        // Card `20261122-b-1961a6`: still parked on that trust dialog, so
        // not recorded `failed-to-start`.
        assert!(store.failed_to_start.is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    // --- Second Critic HOLD `20261106-reviewer-f7aaf4`: a composer still
    // holding the brief is not, on its own, licence for `deliver_prompt` to
    // press its own bare Enter. A *fresh* `agent get` read, taken right
    // before that key, must show the agent genuinely idle — a failed,
    // unknown, or non-idle (`Working`/`Blocked`) read must refuse the Enter
    // and fail the dispatch loudly instead. Separately, `confirm_submitted`
    // must not let a polling budget whose every `agent get` failed pass as
    // "not submitted" — that is zero evidence, not negative evidence. ---

    #[test]
    fn a_failed_fresh_read_before_the_key_refuses_the_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Fail);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original paste only — a fresh read that failed right before \
             the key must never be treated as licence to press Enter anyway"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_working_agent_still_holding_the_brief_on_the_fresh_read_refuses_the_enter() {
        // Card `20261122-b-4530a3`: the fresh read is taken only after the
        // composer was seen still holding the brief, so Working there is
        // not "landed late". With no budget left to wait for idle, the
        // dispatch fails plainly instead of recording `started`.
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Working);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains("stayed Working"), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original paste only — never a retype"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_blocked_agent_on_the_fresh_read_before_the_key_refuses_the_enter() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Blocked);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(
            matches!(error, RunnerError::NeedsAttention { .. }),
            "{error}"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the composer still shows the brief, but the fresh read says the \
             agent is Blocked on a dialog this text scan did not recognise — \
             never press Enter into that"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn a_polling_budget_with_zero_successful_reads_is_not_evidence_of_anything() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.fail = Some("get");
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "every `agent get` failed outright; `confirm_submitted` must \
             refuse to treat that as 'not submitted, go on and consider \
             Enter' — it must fail loudly instead, never reaching a bare \
             Enter: {:?}",
            fake.called("agent", "prompt")
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    // --- `deliver_prompt_to` extension (card `20261106-b-f174b0`): the same
    // stuck-paste submission check above — composer-specific evidence only,
    // one bare Enter gated on a fresh idle/done read, never a key into a
    // dialog or ghost text — now lives in `deliver_prompt_to` itself, which
    // `deliver_prompt` merely formats a prompt for. These regressions call
    // `deliver_prompt_to` directly, against the pane an ordinary dispatch
    // already landed into, the same way `commands::activity::nudge_one`
    // (nudge) and `commands::start`'s `--reseed` re-point do: a second
    // prompt sent to an already-running agent, not a first dispatch. ---

    /// Land an ordinary first prompt via `dispatch`, then hand back the
    /// agent/pane a nudge or reseed call site would already have found live,
    /// plus `fake`'s own current `state_change_seq` as the baseline the next
    /// `deliver_prompt_to` call should use — mirroring how a real caller
    /// reads `LiveAgent::state_change_seq` from a fresh listing rather than
    /// reusing the baseline `dispatch` itself used.
    fn nudge_fixture() -> (Sandbox, Store, Fake, Dispatched, u64) {
        let (sandbox, mut store, mut fake) = fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        let baseline = checked(
            &mut fake,
            argv::agent_get(&task.launch.agent_name),
            COMMAND_TIMEOUT,
        )
        .ok()
        .and_then(|result| {
            result
                .payload
                .as_ref()
                .and_then(|p| snapshot(&p["result"]["agent"], &task.launch.agent_name, &task.pane))
        })
        .expect("dispatch must leave a readable agent behind")
        .1;
        fake.calls.clear();
        (sandbox, store, fake, task, baseline)
    }

    /// Long enough to clear `GHOST_ECHO_RISK_CHARS`, so the regressions
    /// below that actually press the bare Enter exercise that path itself
    /// rather than being short-circuited by the ghost-echo length gate —
    /// which gets its own dedicated regression further down.
    const LONG_NUDGE: &str = "please resume the dispatched task and write its result file";

    fn claude_nudge_fixture() -> (Sandbox, Store, Fake, Dispatched, u64) {
        boxed_nudge_fixture("claude")
    }

    /// [`nudge_fixture`] for a vendor whose input box opens with `❯`.
    fn boxed_nudge_fixture(kind: &str) -> (Sandbox, Store, Fake, Dispatched, u64) {
        let (sandbox, store, fake, mut task, baseline) = nudge_fixture();
        task.launch.kind = kind.into();
        fake.edit(|state| {
            let agent = state["agents"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|agent| agent["name"] == task.launch.agent_name)
                .unwrap();
            agent["agent"] = json!(kind);
            state["text"][&task.pane] = json!("❯ ");
        });
        (sandbox, store, fake, task, baseline)
    }

    #[test]
    fn unreadable_submission_new_placeholder_gets_one_enter_then_confirms_clear() {
        for placeholder in ["❯ [Pasted text #1]", "❯ [Pasted text #1 +12 lines]"] {
            let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
            fake.stuck_pastes = 1;
            fake.stuck_composer_text = Some(placeholder);
            deliver_prompt_to(
                &mut fake,
                &task.launch.agent_name,
                &task.pane,
                LONG_NUDGE,
                "claude",
                baseline,
                &timing(),
            )
            .expect("the one Enter must clear the collapsed paste");
            assert_eq!(fake.called("agent", "prompt").len(), 1);
            assert_eq!(fake.called("agent", "send-keys").len(), 1);
        }
    }

    #[test]
    fn unreadable_submission_idle_without_a_marker_refuses_without_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
        fake.stuck_pastes = 1;
        fake.stuck_composer_text = Some("The prompt was typed but the input box is off screen");
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "claude",
            baseline,
            &timing(),
        )
        .expect_err("moved sequence without a readable composer is not submission");
        assert!(
            error.to_string().contains("prompt not submitted"),
            "{error}"
        );
        assert!(
            error.to_string().contains("input box could not be read"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn unreadable_submission_placeholder_that_stays_refuses_after_one_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
        fake.stuck_pastes = 1;
        fake.stuck_composer_text = Some("❯ [Pasted text #1 +12 lines]");
        fake.enter_submits = false;
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "claude",
            baseline,
            &timing(),
        )
        .expect_err("a placeholder still present after Enter is not submitted");
        assert!(
            error.to_string().contains("prompt not submitted"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert_eq!(fake.called("agent", "send-keys").len(), 1);
    }

    #[test]
    fn unreadable_submission_preexisting_placeholder_gets_no_prompt_and_no_enter() {
        for before in [
            "❯ [Pasted text #1]\n────",
            "❯ [Pasted text #1 +12 lines]\n────",
        ] {
            let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
            fake.edit(|state| state["text"][&task.pane] = json!(before));
            let error = deliver_prompt_to(
                &mut fake,
                &task.launch.agent_name,
                &task.pane,
                LONG_NUDGE,
                "claude",
                baseline,
                &timing(),
            )
            .expect_err("a human's existing collapsed draft must be left alone");
            assert!(error.to_string().contains(input_line::TYPING), "{error}");
            assert!(input_line::nothing_was_sent(&error));
            assert!(fake.called("agent", "prompt").is_empty());
            assert!(fake.called("agent", "send-keys").is_empty());
        }
    }

    /// A first brief goes out even when the box is off screen, but then a
    /// collapsed paste in it may be a person's, so it never earns Enter.
    #[test]
    fn unreadable_submission_placeholder_after_an_unseen_box_refuses_without_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
        fake.edit(|state| state["text"][&task.pane] = json!("The input box is off screen"));
        fake.stuck_pastes = 1;
        fake.stuck_composer_text = Some("❯ [Pasted text #1 +12 lines]");
        let error = deliver_brief_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "claude",
            baseline,
            &timing(),
        )
        .expect_err("nothing says whose paste this is");
        assert!(
            error.to_string().contains("prompt not submitted"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    /// Card `20261229-b-39a0c4`: the prompt sits unsubmitted and a person
    /// typed on behind it. Enter would submit both as one message.
    #[test]
    fn a_stuck_prompt_with_a_persons_text_behind_it_gets_no_enter() {
        for held in [
            "❯ please resume the dispatched task and write its result file and also\n────",
            "❯ [Pasted text #1 +12 lines] and also\n────",
        ] {
            let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
            fake.stuck_pastes = 1;
            fake.stuck_composer_text = Some(held);
            let error = deliver_prompt_to(
                &mut fake,
                &task.launch.agent_name,
                &task.pane,
                LONG_NUDGE,
                "claude",
                baseline,
                &timing(),
            )
            .expect_err("Enter would submit the person's text too");
            assert!(
                error.to_string().contains("holds more than the prompt"),
                "{error}"
            );
            assert_eq!(fake.called("agent", "prompt").len(), 1);
            assert!(fake.called("agent", "send-keys").is_empty());
        }
    }

    /// The gap a person can still type in is as small as it can be: the call
    /// before every prompt and every Enter is the styled read of the box.
    #[test]
    fn nothing_sits_between_the_input_box_check_and_the_prompt_or_the_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        let mut checked_sends = 0;
        for pair in fake.calls.windows(2) {
            if matches!(pair[1].argv[2].as_str(), "prompt" | "send-keys") {
                assert_eq!(pair[0].argv[1..3], ["pane", "read"], "{:?}", pair[0].argv);
                assert!(pair[0].argv.iter().any(|arg| arg == "--ansi"));
                checked_sends += 1;
            }
        }
        assert_eq!(checked_sends, 2, "one prompt and one Enter");
    }

    #[test]
    fn a_first_brief_is_not_typed_behind_a_half_typed_line() {
        let (_sandbox, mut store, mut fake) = fixture();
        fake.banner = Some(HALF_TYPED);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(error.to_string().contains(input_line::TYPING), "{error}");
        assert!(fake.called("agent", "prompt").is_empty());
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn unreadable_submission_short_prompt_keeps_no_marker_success() {
        let (_sandbox, _store, mut fake, task, baseline) = claude_nudge_fixture();
        fake.stuck_pastes = 1;
        fake.stuck_composer_text = Some("The input box is off screen");
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "continue",
            "claude",
            baseline,
            &timing(),
        )
        .unwrap();
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_lands_without_a_stuck_paste_and_never_needs_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "no stuck paste, no Enter ever sent"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_submits_a_stuck_paste_with_one_bare_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            1,
            "the original nudge, then exactly one Enter — never a second full retype"
        );
        assert_eq!(prompts[0].argv[4], LONG_NUDGE);
        let keys = fake.called("agent", "send-keys");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].argv[4], "Enter");
    }

    #[test]
    fn deliver_prompt_to_fails_loudly_when_not_even_enter_submits() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = usize::MAX;
        fake.enter_submits = false;
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original nudge, then exactly one Enter — no silent unconfirmed \
             nudge, and no third attempt that would retype it into a composer \
             that has already shown it will not submit"
        );
        assert!(
            error.to_string().contains("still shows the prompt"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "send-keys").len(), 1);
    }

    #[test]
    fn deliver_prompt_to_never_answers_a_dialog_opened_after_the_nudge_with_enter() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.dialog_after_paste = Some("Do you trust the files in this folder?");
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(
            matches!(error, RunnerError::NeedsAttention { .. }),
            "{error}"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the original nudge only — a dialog opening before any landing \
             confirmation must never be answered with a bare Enter"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    /// Whether an `agent get` (a [`confirm_submitted`] poll) was issued
    /// after the last `agent prompt` this fake saw.
    fn confirmed_after_last_prompt(fake: &Fake) -> bool {
        let last_prompt = fake
            .calls
            .iter()
            .rposition(|c| c.argv[1] == "agent" && c.argv[2] == "prompt")
            .expect("a prompt was sent");
        fake.calls[last_prompt..]
            .iter()
            .any(|c| c.argv[1] == "agent" && c.argv[2] == "get")
    }

    #[test]
    fn a_grok_trust_dialog_at_startup_delivers_the_brief_once_it_clears() {
        let (_sandbox, mut store, mut fake) = grok_fixture();
        fake.banner = Some(GROK_TRUST);
        fake.trust_clears_after_reads = Some(1);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &trust_clear_timing()).unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the brief is delivered exactly once, after the dialog clears"
        );
        assert!(confirmed_after_last_prompt(&fake));
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn a_trust_dialog_that_swallows_the_brief_re_sends_it_once_after_it_clears() {
        let (_sandbox, mut store, mut fake) = grok_fixture();
        fake.dialog_after_paste = Some(GROK_TRUST);
        fake.trust_clears_after_reads = Some(1);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &trust_clear_timing()).unwrap();
        let prompts = fake.called("agent", "prompt");
        assert_eq!(
            prompts.len(),
            2,
            "the swallowed send plus exactly one re-send of the same brief"
        );
        assert_eq!(prompts[0].argv[4], prompts[1].argv[4]);
        assert!(confirmed_after_last_prompt(&fake));
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn deliver_prompt_to_re_sends_at_most_once_when_the_trust_dialog_returns() {
        let (_sandbox, _store, mut fake, task, baseline) = boxed_nudge_fixture("grok");
        fake.dialog_after_paste = Some(GROK_TRUST);
        fake.dialog_after_paste_repeats = 1;
        // The second dialog would clear too: an unbounded re-send would
        // then send a third time and land.
        fake.trust_clears_after_reads = Some(1);
        fake.trust_clear_repeats = 1;
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "grok",
            baseline,
            &trust_clear_timing(),
        )
        .unwrap_err();
        assert!(is_trust_dialog(&error), "{error}");
        assert_eq!(fake.called("agent", "prompt").len(), 2);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_still_refuses_a_trust_dialog_already_up_before_sending() {
        // A nudge/reseed caller skips a parked pane at once; only a send
        // the dialog swallowed earns the wait-and-re-send.
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.edit(|state| state["text"][&task.pane] = json!(GROK_TRUST));
        // Would clear on the second read — a waiting caller would then send.
        fake.trust_clears_after_reads = Some(1);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            "grok",
            baseline,
            &trust_clear_timing(),
        )
        .unwrap_err();
        assert!(is_trust_dialog(&error), "{error}");
        assert!(fake.called("agent", "prompt").is_empty());
    }

    #[test]
    fn agy_idle_screens_dispatch_delivers_and_retries_only_once() {
        for screen in [AGY_STARTUP_FOOTER, AGY_INLINE_AUTO_MODE, AGY_1_5_25_IDLE] {
            for dropped in [0, 1, usize::MAX] {
                let (_sandbox, mut store, mut fake) = agy_fixture();
                fake.banner = Some(screen);
                fake.drop_prompts = dropped;
                let result = dispatch(&mut store, &mut fake, "w52:p1", &timing());
                if dropped == usize::MAX {
                    assert!(is_brief_not_delivered(&result.unwrap_err()));
                    assert!(store.started.is_empty());
                    assert_eq!(store.failed_to_start.len(), 1);
                } else {
                    let task = result.unwrap();
                    assert_eq!(store.started, [task.launch.agent_name]);
                    assert!(store.failed_to_start.is_empty());
                }
                let prompts = fake.called("agent", "prompt");
                assert_eq!(prompts.len(), if dropped == 0 { 1 } else { 2 });
                if prompts.len() == 2 {
                    assert_eq!(prompts[0].argv, prompts[1].argv);
                }
                assert!(fake.called("agent", "send-keys").is_empty());
            }
        }
    }

    #[test]
    fn an_agy_brief_is_delivered_on_the_first_try() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
        let start = &fake.called("agent", "start")[0].argv;
        assert_eq!(
            start[start.iter().position(|s| s == "--kind").unwrap() + 1],
            "agy"
        );
        assert_eq!(start_native_args(&fake), task.launch.native_args);
    }

    #[test]
    fn an_agy_brief_is_delivered_on_the_retry() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.drop_prompts = 1;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            2,
            "the dropped send plus exactly one retry"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_agy_brief_that_never_lands_is_needs_attention_and_is_not_sent_a_third_time() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.drop_prompts = usize::MAX;
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(is_brief_not_delivered(&error), "{error}");
        assert_eq!(
            failed_to_start_reason(&error),
            "needs-attention:brief-not-delivered"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            2,
            "one retry, never a third send"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(
            store.failed_to_start[0].2,
            "needs-attention:brief-not-delivered"
        );
        let worktree = store.launch.cwd.display().to_string();
        assert!(
            store.warnings.iter().any(|w| {
                w.contains("never accepted the brief")
                    && w.contains("brief-not-delivered")
                    && w.contains(&worktree)
            }),
            "brief-not-delivered warning must name the worktree {worktree:?}: {:?}",
            store.warnings
        );
        let evidence = fs::read_to_string(
            store
                .launch
                .project_root
                .join(".multiverse/evidence")
                .join(format!("{}-failed-to-start.txt", store.launch.task_id)),
        )
        .expect("brief-not-delivered must leave an evidence file behind");
        assert!(
            evidence.starts_with("reason: needs-attention:brief-not-delivered\n"),
            "{evidence}"
        );
    }

    #[test]
    fn an_agy_menu_read_then_working_is_started_not_needs_attention() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.agy_menu_after_prompt = Some(2);
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("agent", "prompt").len(), 1, "never re-sent");
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_agy_menu_screen_showing_the_accepted_brief_is_started() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.agy_menu_after_prompt = Some(usize::MAX);
        fake.agy_menu_echoes_brief = true;
        let task = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap();
        assert_eq!(fake.called("agent", "prompt").len(), 1, "never re-sent");
        assert!(fake.called("agent", "send-keys").is_empty());
        assert_eq!(store.started, [task.launch.agent_name]);
        assert!(store.failed_to_start.is_empty());
    }

    #[test]
    fn an_agy_menu_that_persists_is_still_needs_attention() {
        let (_sandbox, mut store, mut fake) = agy_fixture();
        fake.agy_menu_after_prompt = Some(usize::MAX);
        let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
        assert!(
            matches!(&error, RunnerError::NeedsAttention { reason, .. } if reason == "menu"),
            "{error}"
        );
        assert_eq!(fake.called("agent", "prompt").len(), 1, "never re-sent");
        assert!(fake.called("agent", "send-keys").is_empty());
        let reads_after_prompt = fake
            .calls
            .iter()
            .skip_while(|c| c.argv[1..3] != ["agent", "prompt"])
            .filter(|c| c.argv[1..3] == ["pane", "read"])
            .count();
        assert!(
            reads_after_prompt > AGY_ATTENTION_RECHECKS as usize,
            "the menu must be re-read before it is believed: {reads_after_prompt} reads"
        );
        assert!(store.started.is_empty());
        assert_eq!(store.failed_to_start.len(), 1);
        assert_eq!(store.failed_to_start[0].2, "needs-attention");
    }

    #[test]
    fn deliver_prompt_to_never_draws_a_phantom_enter_into_scrollback_ghost_text() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.leave_scrollback_ghost = true;
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the nudge landed and scrolled into history; composer-scoped \
             evidence must not mistake its own fresh ghost text for the \
             nudge still sitting unsubmitted"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_never_presses_enter_into_a_ghost_echo_of_a_completed_short_nudge() {
        // Card `20261106-b-e08cef`: unlike the scrollback-ghost regression
        // above, the fresh composer here echoes back the *same* short text
        // that was just run to completion — so `prompt_still_in_composer`
        // is (correctly, on text alone) fooled into reading it as still
        // unsubmitted. Only the length gate can save this one.
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.leave_scrollback_ghost_echo = true;
        deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap();
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the nudge already ran to completion; a ghost suggestion that \
             happens to repeat it verbatim must never draw a second, \
             phantom Enter"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_refuses_the_enter_on_a_failed_fresh_read() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Fail);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "a fresh read that failed right before the key must never be \
             treated as licence to press Enter anyway"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_does_not_treat_a_working_fresh_read_as_landed() {
        // Card `20261122-b-4530a3`: the composer still shows the nudge, so a
        // Working fresh read is not proof it reached the agent's own turn.
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Working);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("stayed Working"), "{error}");
        assert_eq!(fake.called("agent", "prompt").len(), 1);
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_refuses_the_enter_on_a_blocked_fresh_read() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.stuck_pastes = 1;
        fake.second_get_override = Some(GetOverride::Blocked);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            LONG_NUDGE,
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(
            matches!(error, RunnerError::NeedsAttention { .. }),
            "{error}"
        );
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "the composer still shows the nudge, but the fresh read says the \
             agent is Blocked on a dialog this text scan did not recognise — \
             never press Enter into that"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_refuses_when_no_agent_get_ever_succeeds() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.fail = Some("get");
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "every `agent get` failed outright; this must fail loudly \
             instead of reaching a bare Enter"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    #[test]
    fn deliver_prompt_to_refuses_a_vendor_dialog_that_opens_after_the_nudge() {
        let (_sandbox, _store, mut fake, task, baseline) = nudge_fixture();
        fake.dialog_after_paste = Some(CODEX_MODEL_SWITCH_FOR_NUDGE);
        let error = deliver_prompt_to(
            &mut fake,
            &task.launch.agent_name,
            &task.pane,
            "nudge text",
            &task.launch.kind,
            baseline,
            &timing(),
        )
        .unwrap_err();
        match error {
            RunnerError::NeedsAttention { reason, .. } => {
                assert_eq!(reason, "dialog (codex_model_switch_offer)");
            }
            other => panic!("{other}"),
        }
        assert_eq!(
            fake.called("agent", "prompt").len(),
            1,
            "a vendor-specific (billing/model-switch) dialog that opens after \
             the nudge must be recognised and refused the same way the \
             generic trust/approval scan already is, not mistaken for an \
             ordinary stuck composer"
        );
        assert!(fake.called("agent", "send-keys").is_empty());
    }

    const CODEX_MODEL_SWITCH_FOR_NUDGE: &str =
        include_str!("../../../../tests/fixtures/rate-limit/codex-model-switch-offer.txt");
}

/// The senders alone, against a Herdr inside the test: no agent is started.
#[cfg(test)]
mod portable_tests {
    use super::*;
    use crate::runner::failed_start::failed_to_start_reason;
    use crate::runner::screens::is_brief_not_delivered;
    use crate::runner::test_support::{
        boxed_composer, timing, AGY_1_5_25_IDLE, AGY_GENERATING, AGY_MENU_ESC_ONLY,
    };
    use mv_herdr::argv::HerdrCommand;
    use mv_herdr::envelope::CommandResult;
    use serde_json::json;

    // --- deliver_heartbeat (card 20261102-b-4f86db, finding 1) ------------

    /// A minimal in-process [`Herdr`] for [`deliver_heartbeat`] alone — no
    /// dispatch, no lock, no subprocess: just the three calls a heartbeat
    /// ever makes (`pane read`, `agent prompt`, `agent get`).
    struct HeartbeatFake {
        text: &'static str,
        prompt_error_code: Option<&'static str>,
        prompt_ok: bool,
        state: AgentState,
        seq: u64,
        prompt_calls: u32,
    }

    impl Herdr for HeartbeatFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("pane", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: self.text.to_string(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                ("agent", "prompt") => {
                    self.prompt_calls += 1;
                    if let Some(code) = self.prompt_error_code {
                        return Ok(CommandResult {
                            argv: command.argv.clone(),
                            returncode: 1,
                            stdout: String::new(),
                            stderr: json!({"error": {"code": code, "message": "blocked"}})
                                .to_string(),
                            payload: None,
                            protocol_error: None,
                        });
                    }
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: i32::from(!self.prompt_ok),
                        stdout: String::new(),
                        stderr: if self.prompt_ok {
                            String::new()
                        } else {
                            "injected failure".into()
                        },
                        payload: None,
                        protocol_error: None,
                    })
                }
                ("agent", "get") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(json!({"result": {"agent": {
                        "name": "demo-nexus",
                        "pane_id": "w1:p1",
                        "agent_status": self.state.as_str(),
                        "state_change_seq": self.seq,
                    }}})),
                    protocol_error: None,
                }),
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    /// Every sender in this module, against one screen that never changes.
    fn send_every_way(text: &'static str, kind: &str) -> [(&'static str, bool, String, u32); 3] {
        let send = |sender: &'static str| {
            let mut fake = HeartbeatFake {
                text,
                prompt_error_code: None,
                prompt_ok: true,
                state: AgentState::Working,
                seq: 5,
                prompt_calls: 0,
            };
            let (name, pane, timing) = ("demo-nexus", "w1:p1", timing());
            let result = match sender {
                "heartbeat" => {
                    deliver_heartbeat(&mut fake, name, pane, "tick", kind, 1, &timing).map(|_| ())
                }
                "prompt" => deliver_prompt_to(&mut fake, name, pane, "tick", kind, 1, &timing),
                _ => deliver_brief_to(&mut fake, name, pane, "tick", kind, 1, &timing),
            };
            let held = result
                .as_ref()
                .err()
                .is_some_and(input_line::nothing_was_sent);
            let message = result.err().map(|error| error.to_string());
            (sender, held, message.unwrap_or_default(), fake.prompt_calls)
        };
        [send("heartbeat"), send("prompt"), send("first brief")]
    }

    /// Card `20261229-b-39a0c4`. The fake panics on a key press, so "no
    /// prompt" here also means "no Enter".
    #[test]
    fn no_sender_types_behind_a_half_typed_line() {
        for (kind, text) in [
            (
                "claude",
                "────\n❯ please also check the\n────\n  ? for shortcuts\n",
            ),
            ("claude", "────\n❯ a\n────\n"),
            ("claude", "────\n❯ first line\n  second line\n────\n"),
            ("claude", "────\n❯ [Pasted text #1 +12 lines]\n────\n"),
            ("grok", "  ╭────╮\n  │ ❯ please also │\n  ╰────╯\n"),
            (
                "codex",
                "› please also check the\n\n  sample-model · 90% left\n",
            ),
            ("antigravity", "────\n> please also check the\n────\n"),
        ] {
            for (sender, held, message, prompts) in send_every_way(text, kind) {
                assert!(held, "{sender} to {kind}: {message:?}");
                assert!(message.contains(input_line::TYPING), "{message}");
                assert_eq!(prompts, 0, "{sender} to {kind}");
            }
        }
    }

    #[test]
    fn an_unknown_input_box_holds_back_everything_but_the_first_brief() {
        for kind in ["claude", "codex", "grok", "antigravity"] {
            let [heartbeat, prompt, brief] = send_every_way("Working on the sample", kind);
            for (sender, held, message, prompts) in [heartbeat, prompt] {
                assert!(held, "{sender} to {kind}: {message:?}");
                assert!(message.contains(input_line::UNREADABLE), "{message}");
                assert_eq!(prompts, 0, "{sender} to {kind}");
            }
            assert!(!brief.1, "{kind}: {}", brief.2);
            assert!(brief.3 > 0, "{kind}: the first brief is sent");
        }
    }

    #[test]
    fn a_grey_suggestion_or_an_empty_box_holds_nothing_back() {
        for (kind, text) in [
            (
                "claude",
                "────\n❯ \u{1b}[2mtry the sample task\u{1b}[0m\n────\n",
            ),
            ("claude", "────\n❯ \n────\n"),
            (
                "codex",
                "› \u{1b}[2mtry the sample task\u{1b}[0m\n\n  sample-model · 90% left\n",
            ),
            ("antigravity", "────\n>\n────\n"),
        ] {
            for (sender, held, message, prompts) in send_every_way(text, kind) {
                assert!(!held, "{sender} to {kind}: {message}");
                assert!(prompts > 0, "{sender} to {kind}");
            }
        }
    }

    #[test]
    fn deliver_heartbeat_sends_once_and_confirms_landing() {
        let mut fake = HeartbeatFake {
            text: "Ready >\n› \n",
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Working,
            seq: 5,
            prompt_calls: 0,
        };
        let outcome = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "codex",
            1,
            &timing(),
        )
        .unwrap();
        assert_eq!(outcome, Heartbeat::Landed);
        assert_eq!(fake.prompt_calls, 1);
    }

    #[test]
    fn deliver_heartbeat_never_resends_when_landing_is_unconfirmed() {
        // Still idle at the same sequence number the whole poll budget
        // (`timing()`'s own zero prompt/poll durations end the wait after
        // one observation): a landing that never confirms must still count
        // as sent, and must never trigger a second `agent prompt`.
        let mut fake = HeartbeatFake {
            text: "Ready >\n› \n",
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let outcome = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "codex",
            1,
            &timing(),
        )
        .unwrap();
        assert_eq!(
            outcome,
            Heartbeat::Unconfirmed {
                last_status: "idle".to_string()
            }
        );
        assert_eq!(fake.prompt_calls, 1);
    }

    #[test]
    fn deliver_heartbeat_refuses_to_type_into_a_dialog() {
        let mut fake = HeartbeatFake {
            text: "Do you trust the files in this folder?",
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let error = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "codex",
            0,
            &timing(),
        )
        .unwrap_err();
        assert!(matches!(error, RunnerError::NeedsAttention { .. }));
        assert_eq!(
            fake.prompt_calls, 0,
            "a dialog must never receive the tick text"
        );
    }

    #[test]
    fn deliver_heartbeat_reports_a_blocked_pane_without_resending() {
        let mut fake = HeartbeatFake {
            text: "Ready >\n› \n",
            prompt_error_code: Some("agent_blocked"),
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let error = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "codex",
            0,
            &timing(),
        )
        .unwrap_err();
        assert!(matches!(error, RunnerError::NeedsAttention { .. }));
        assert_eq!(fake.prompt_calls, 1);
    }

    // --- `confirm_submitted` (card `20261109-b-620eeb`): a claude dispatch
    // reported "submitted" with the brief still sitting, unsubmitted, in the
    // pane's own bordered composer. ---

    /// A minimal in-process [`Herdr`] for [`confirm_submitted`] alone: one
    /// `agent get` (`status`/`seq`; idle with the sequence already past
    /// baseline is the keystrokes-alone shape of card `20261106-b-19efc6`)
    /// and one `pane read`, returning `composer_text` verbatim, the same
    /// shape `HeartbeatFake` uses for [`deliver_heartbeat`].
    struct ConfirmFake {
        composer_text: String,
        status: &'static str,
        seq: u64,
    }
    impl Herdr for ConfirmFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("agent", "get") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: String::new(),
                    stderr: String::new(),
                    payload: Some(json!({"result": {"agent": {
                        "name": "demo-builder",
                        "pane_id": "w1:p1",
                        "agent_status": self.status,
                        "state_change_seq": self.seq,
                    }}})),
                    protocol_error: None,
                }),
                ("pane", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: self.composer_text.clone(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    #[test]
    fn confirm_submitted_refuses_a_claude_brief_still_wrapped_in_its_own_composer() {
        let prompt = "Read `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/\
                       brief.md` and execute it. Follow its write scope exactly. Write your \
                       findings to `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-\
                       000000/result.md` and then write `done`, `blocked`, or `failed` to \
                       `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/status`.";
        let mut fake = ConfirmFake {
            composer_text: boxed_composer(prompt, "claude", 60),
            status: "idle",
            seq: 1,
        };
        let landed = confirm_submitted(
            &mut fake,
            "demo-builder",
            "w1:p1",
            prompt,
            "claude",
            false,
            0,
            &timing(),
        )
        .expect("a readable idle agent must never error here");
        assert!(
            !landed,
            "the brief is still visibly wrapped across claude's own bordered \
             composer rows; confirm_submitted must not report it submitted \
             just because the keystrokes alone moved state_change_seq"
        );
    }

    /// The wrapped claude dispatch brief card `20261109-b-620eeb`'s own
    /// fixture uses, shared by the card `20261122-b-3acaeb` tests below.
    const CLAUDE_BRIEF_PROMPT: &str =
        "Read `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/\
         brief.md` and execute it. Follow its write scope exactly. Write your \
         findings to `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-\
         000000/result.md` and then write `done`, `blocked`, or `failed` to \
         `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/status`.";

    #[test]
    fn confirm_submitted_refuses_a_working_claude_whose_composer_still_holds_the_brief() {
        // Card `20261122-b-3acaeb`: under load a claude agent reported
        // Working while the brief still sat, unsubmitted, in its own boxed
        // composer; the Working fast-path declared it landed and Enter was
        // never retried. Seq is frozen at baseline, so only the composer
        // check can tell this apart from a real turn.
        let mut fake = ConfirmFake {
            composer_text: boxed_composer(CLAUDE_BRIEF_PROMPT, "claude", 60),
            status: "working",
            seq: 0,
        };
        let landed = confirm_submitted(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &timing(),
        )
        .expect("a readable working agent must never error here");
        assert!(
            !landed,
            "Working alone is not landed while claude's own composer still \
             shows the brief; the stuck-composer path must get its chance"
        );
    }

    #[test]
    fn confirm_submitted_still_lands_a_working_agent_with_a_frozen_seq_and_a_cleared_composer() {
        // The Codex accommodation the Working fast-path exists for: seq never
        // moves past baseline, but the agent is Working and its composer has
        // moved on — the brief survives only in scrollback above it.
        let mut fake = ConfirmFake {
            composer_text: format!(
                "{}\n\nWorking...\n\n{}",
                boxed_composer(CLAUDE_BRIEF_PROMPT, "claude", 60),
                boxed_composer("", "claude", 60),
            ),
            status: "working",
            seq: 0,
        };
        let landed = confirm_submitted(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &timing(),
        )
        .expect("a readable working agent must never error here");
        assert!(
            landed,
            "a Working agent whose own composer no longer holds the brief has \
             landed it, even with state_change_seq frozen at baseline"
        );
    }

    // --- `nudge_stuck_composer` (card `20261122-b-4530a3`): a Working
    // fresh read while the composer still holds the prompt is not landed. ---

    /// A scripted [`Herdr`] for [`nudge_stuck_composer`] alone: each `agent
    /// get` pops the next of `statuses` (the last one repeats), every `pane
    /// read` returns `composer_text`, and a bare Enter submits — the
    /// composer clears and the agent reports Working from then on.
    struct ScriptedComposerFake {
        composer_text: String,
        statuses: Vec<&'static str>,
        gets: usize,
        enters: usize,
    }
    impl Herdr for ScriptedComposerFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let reply = |stdout: String, payload: Option<Value>| CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout,
                stderr: String::new(),
                payload,
                protocol_error: None,
            };
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("agent", "get") => {
                    let status = if self.enters > 0 {
                        "working"
                    } else {
                        let index = self.gets.min(self.statuses.len() - 1);
                        self.statuses[index]
                    };
                    self.gets += 1;
                    Ok(reply(
                        String::new(),
                        Some(json!({"result": {"agent": {
                            "name": "demo-builder",
                            "pane_id": "w1:p1",
                            "agent_status": status,
                            "state_change_seq": 1,
                        }}})),
                    ))
                }
                ("pane", "read") => Ok(reply(self.composer_text.clone(), None)),
                ("agent", "send-keys") => {
                    self.enters += 1;
                    self.composer_text = boxed_composer("", "claude", 60);
                    Ok(reply(String::new(), None))
                }
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    fn short_wait() -> Timing {
        Timing {
            readiness: Duration::ZERO,
            prompt: Duration::from_millis(60),
            poll: Duration::from_millis(5),
        }
    }

    #[test]
    fn unreadable_submission_working_confirms_only_at_the_end_of_the_budget() {
        for text in ["Working on the requested task", ""] {
            let mut fake = ScriptedComposerFake {
                composer_text: text.into(),
                statuses: vec!["working"],
                gets: 0,
                enters: 0,
            };
            assert!(confirm_submitted(
                &mut fake,
                "demo-builder",
                "w1:p1",
                CLAUDE_BRIEF_PROMPT,
                "claude",
                false,
                1,
                &short_wait(),
            )
            .unwrap());
            assert!(fake.gets > 1, "unknown must keep polling before confirming");
            assert_eq!(fake.enters, 0);
        }
    }

    #[test]
    fn unreadable_submission_working_then_idle_does_not_confirm() {
        let mut fake = ScriptedComposerFake {
            composer_text: "The input box is off screen".into(),
            statuses: vec!["working", "idle"],
            gets: 0,
            enters: 0,
        };
        assert!(!confirm_submitted(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &short_wait(),
        )
        .unwrap());
        assert!(fake.gets > 1);
        assert_eq!(fake.enters, 0);
    }

    #[test]
    fn unreadable_submission_nudge_working_unknown_never_gets_enter() {
        for statuses in [vec!["working"], vec!["working", "idle"]] {
            let stays_working = statuses.len() == 1;
            let mut fake = ScriptedComposerFake {
                composer_text: "The input box is off screen".into(),
                statuses,
                gets: 0,
                enters: 0,
            };
            let result = nudge_stuck_composer(
                &mut fake,
                "demo-builder",
                "w1:p1",
                CLAUDE_BRIEF_PROMPT,
                "claude",
                false,
                0,
                &short_wait(),
            );
            assert_eq!(result.is_ok(), stays_working, "{result:?}");
            assert!(fake.gets > 1);
            assert_eq!(fake.enters, 0);
        }
    }

    #[test]
    fn nudge_stuck_composer_fails_when_a_working_agent_never_clears_its_composer() {
        let mut fake = ScriptedComposerFake {
            composer_text: boxed_composer(CLAUDE_BRIEF_PROMPT, "claude", 60),
            statuses: vec!["working"],
            gets: 0,
            enters: 0,
        };
        let error = nudge_stuck_composer(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &short_wait(),
        )
        .expect_err("Working with the brief still in the composer is not landed");
        assert!(matches!(error, RunnerError::Refused(_)), "{error}");
        assert!(error.to_string().contains("stayed Working"), "{error}");
        assert_eq!(fake.enters, 0, "never Enter into a Working agent");
        assert!(fake.gets > 1, "the budget must re-poll, got {}", fake.gets);
    }

    #[test]
    fn nudge_stuck_composer_presses_one_enter_once_a_working_agent_turns_idle() {
        let mut fake = ScriptedComposerFake {
            composer_text: boxed_composer(CLAUDE_BRIEF_PROMPT, "claude", 60),
            statuses: vec!["working", "idle"],
            gets: 0,
            enters: 0,
        };
        nudge_stuck_composer(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &short_wait(),
        )
        .expect("an idle read with the brief still there earns the Enter, which lands it");
        assert_eq!(fake.enters, 1, "exactly one guarded Enter");
    }

    #[test]
    fn a_blank_pane_after_the_prompt_gets_its_own_reason_tag() {
        // Card `20261122-b-3acaeb`: the post-prompt blank read used to fall
        // through to the generic `start-error` tag.
        let mut fake = ScriptedComposerFake {
            composer_text: String::new(),
            statuses: vec!["idle"],
            gets: 0,
            enters: 0,
        };
        let error = nudge_stuck_composer(
            &mut fake,
            "demo-builder",
            "w1:p1",
            CLAUDE_BRIEF_PROMPT,
            "claude",
            false,
            0,
            &short_wait(),
        )
        .unwrap_err();
        assert_eq!(failed_to_start_reason(&error), "blank-after-prompt");
        assert_eq!(fake.enters, 0);
    }

    #[test]
    fn deliver_heartbeat_refuses_to_type_into_an_ask_user_question_menu() {
        let mut fake = HeartbeatFake {
            text: "? Which should I do\n> a\n  b\nEnter to select · Esc to cancel",
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let error = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "claude",
            0,
            &timing(),
        )
        .unwrap_err();
        match error {
            RunnerError::NeedsAttention { reason, .. } => assert_eq!(reason, "menu"),
            other => panic!("{other}"),
        }
        assert_eq!(
            fake.prompt_calls, 0,
            "an open AskUserQuestion picker must never receive the tick text"
        );
    }

    #[test]
    fn deliver_heartbeat_and_prompt_do_not_misclassify_agy_generating_as_menu() {
        let mut fake = HeartbeatFake {
            text: AGY_GENERATING,
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Working,
            seq: 5,
            prompt_calls: 0,
        };
        let outcome = deliver_heartbeat(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "antigravity",
            1,
            &timing(),
        )
        .unwrap();
        assert_eq!(outcome, Heartbeat::Landed);
        assert_eq!(fake.prompt_calls, 1);

        // Real Antigravity menu is still refused by deliver_heartbeat.
        let mut menu_fake = HeartbeatFake {
            text: AGY_MENU_ESC_ONLY,
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Idle,
            seq: 1,
            prompt_calls: 0,
        };
        let err = deliver_heartbeat(
            &mut menu_fake,
            "demo-nexus",
            "w1:p1",
            "tick",
            "antigravity",
            0,
            &timing(),
        )
        .unwrap_err();
        assert!(
            matches!(&err, RunnerError::NeedsAttention { reason, .. } if reason == "menu"),
            "{err}"
        );
        assert_eq!(menu_fake.prompt_calls, 0);

        // `deliver_prompt_to` also passes `kind` through `visible`: an
        // Antigravity generating screen is not refused as `menu`. Advance
        // the sequence on send so delivery has evidence beyond `Working`.
        struct AdvancingPromptFake(HeartbeatFake);

        impl Herdr for AdvancingPromptFake {
            fn call(
                &mut self,
                command: &HerdrCommand,
                timeout: Duration,
            ) -> Result<CommandResult, RunnerError> {
                if command.argv[1] == "agent" && command.argv[2] == "prompt" {
                    self.0.seq += 1;
                }
                self.0.call(command, timeout)
            }
        }

        let mut prompt_fake = AdvancingPromptFake(HeartbeatFake {
            text: AGY_GENERATING,
            prompt_error_code: None,
            prompt_ok: true,
            state: AgentState::Working,
            seq: 5,
            prompt_calls: 0,
        });
        deliver_prompt_to(
            &mut prompt_fake,
            "demo-nexus",
            "w1:p1",
            "Read brief.md and execute it.",
            "antigravity",
            1,
            &timing(),
        )
        .unwrap();
        assert_eq!(prompt_fake.0.prompt_calls, 1);
        assert_eq!(prompt_fake.0.seq, 6);
    }

    /// Card `20261207-b-c5c711`: a reseed, nudge, grant, or wrap prompt to
    /// an Antigravity pane that never lands — the sequence never moves and
    /// the screen shows the idle prompt without the text — is reported as
    /// `brief-not-delivered` after one retry. Before the agy branch in
    /// `deliver_prompt_to`, the composer check could not see agy's `>`
    /// composer and this returned `Ok(())`.
    #[test]
    fn deliver_prompt_to_an_agy_pane_that_never_lands_is_brief_not_delivered() {
        for kind in ["antigravity", "agy"] {
            let mut fake = HeartbeatFake {
                text: AGY_1_5_25_IDLE,
                prompt_error_code: None,
                prompt_ok: true,
                state: AgentState::Idle,
                seq: 5,
                prompt_calls: 0,
            };
            let error = deliver_prompt_to(
                &mut fake,
                "demo-nexus",
                "w1:p1",
                "Re-read your seed and continue.",
                kind,
                5,
                &timing(),
            )
            .unwrap_err();
            assert!(is_brief_not_delivered(&error), "{kind}: {error}");
            assert_eq!(
                fake.prompt_calls, 2,
                "{kind}: one retry, never a third send"
            );
        }
    }

    /// Critic `20261207-critic-3ebe2d` (a): the sweep trust-redelivery
    /// caller used to pass a zero baseline. An idle Antigravity agent whose
    /// sequence was already past zero, and whose prompt never lands, must
    /// still be `brief-not-delivered` — its old sequence is not evidence.
    #[test]
    fn an_idle_agy_pane_with_an_old_sequence_and_a_zero_baseline_is_brief_not_delivered() {
        for kind in ["antigravity", "agy"] {
            let mut fake = HeartbeatFake {
                text: AGY_1_5_25_IDLE,
                prompt_error_code: None,
                prompt_ok: true,
                state: AgentState::Idle,
                seq: 7,
                prompt_calls: 0,
            };
            let error = deliver_prompt_to(
                &mut fake,
                "demo-nexus",
                "w1:p1",
                "Re-read your brief and execute it.",
                kind,
                0,
                &timing(),
            )
            .unwrap_err();
            assert!(is_brief_not_delivered(&error), "{kind}: {error}");
            assert_eq!(
                fake.prompt_calls, 2,
                "{kind}: one retry, never a third send"
            );
        }
    }

    /// Critic `20261207-critic-3ebe2d` (b): an Antigravity agent that was
    /// already `Working` before the send, whose sequence never moves and
    /// whose screen never shows the prompt, has given no evidence the
    /// prompt landed. `Working` alone used to confirm it.
    #[test]
    fn an_already_working_agy_pane_with_no_new_evidence_is_brief_not_delivered() {
        for kind in ["antigravity", "agy"] {
            let mut fake = HeartbeatFake {
                text: AGY_1_5_25_IDLE,
                prompt_error_code: None,
                prompt_ok: true,
                state: AgentState::Working,
                seq: 4,
                prompt_calls: 0,
            };
            let error = deliver_prompt_to(
                &mut fake,
                "demo-nexus",
                "w1:p1",
                "Wrap up your current task now.",
                kind,
                4,
                &timing(),
            )
            .unwrap_err();
            assert!(is_brief_not_delivered(&error), "{kind}: {error}");
            assert_eq!(
                fake.prompt_calls, 2,
                "{kind}: one retry, never a third send"
            );
        }
    }

    // --- `confirm_agy_delivered` (card `20261207-b-5484f2`): an agent that
    // was already working finishing its previous turn is not the new prompt
    // delivered. ---

    /// A [`Herdr`] for [`confirm_agy_delivered`] alone: each `agent get`
    /// answers the next `(state, seq)` reading in turn and then repeats the
    /// last; every `pane read` answers `text`.
    struct AgyReadingsFake {
        readings: Vec<(AgentState, u64)>,
        next: usize,
        text: &'static str,
    }

    impl Herdr for AgyReadingsFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("agent", "get") => {
                    let (state, seq) = self.readings[self.next.min(self.readings.len() - 1)];
                    self.next += 1;
                    Ok(CommandResult {
                        argv: command.argv.clone(),
                        returncode: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                        payload: Some(json!({"result": {"agent": {
                            "name": "demo-nexus",
                            "pane_id": "w1:p1",
                            "agent_status": state.as_str(),
                            "state_change_seq": seq,
                        }}})),
                        protocol_error: None,
                    })
                }
                ("pane", "read") => Ok(CommandResult {
                    argv: command.argv.clone(),
                    returncode: 0,
                    stdout: self.text.to_string(),
                    stderr: String::new(),
                    payload: None,
                    protocol_error: None,
                }),
                other => panic!("unexpected call {other:?}"),
            }
        }
    }

    /// A short real budget, so a scripted run of readings is polled through.
    fn agy_confirm_timing() -> Timing {
        Timing {
            readiness: Duration::ZERO,
            prompt: Duration::from_millis(100),
            poll: Duration::from_millis(1),
        }
    }

    fn confirm_agy_readings(
        pre_state: Option<AgentState>,
        readings: Vec<(AgentState, u64)>,
    ) -> (Result<bool, RunnerError>, usize) {
        let mut fake = AgyReadingsFake {
            readings,
            next: 0,
            text: AGY_1_5_25_IDLE,
        };
        let outcome = confirm_agy_delivered(
            &mut fake,
            "demo-nexus",
            "w1:p1",
            "Wrap up your current task now.",
            pre_state,
            4,
            &agy_confirm_timing(),
        );
        (outcome, fake.next)
    }

    /// Done-means (a) and (d): a pane already `Working` (or of unknown
    /// state) before the send whose sequence then moves into idle/done,
    /// with the prompt nowhere on screen, has only finished its previous
    /// turn — `Ok(false)`, so the caller retries.
    #[test]
    fn an_already_working_agy_pane_moving_into_idle_is_not_delivery() {
        for pre_state in [Some(AgentState::Working), None] {
            for finished in [AgentState::Idle, AgentState::Done] {
                let (outcome, reads) =
                    confirm_agy_readings(pre_state, vec![(AgentState::Working, 4), (finished, 5)]);
                assert!(
                    !outcome.expect("a readable agent must not error"),
                    "{pre_state:?} -> {finished:?}: the previous turn ending is not delivery"
                );
                assert!(
                    reads > 2,
                    "{pre_state:?}: must keep polling past the idle reading"
                );
            }
        }
    }

    /// Done-means (b) and (d): after that idle/done reading, a later
    /// `Working` whose sequence is past it is the new prompt starting.
    #[test]
    fn an_already_working_agy_pane_working_again_after_idle_is_delivery() {
        for pre_state in [Some(AgentState::Working), None] {
            let (outcome, _) = confirm_agy_readings(
                pre_state,
                vec![
                    (AgentState::Working, 4),
                    (AgentState::Idle, 5),
                    (AgentState::Working, 6),
                ],
            );
            assert!(
                outcome.expect("a readable agent must not error"),
                "{pre_state:?}: Working past the recorded idle sequence confirms delivery"
            );
        }
    }

    /// A `Working` reading past `baseline_seq` but not past the recorded
    /// idle sequence is still the previous turn — comparing it against the
    /// baseline instead of the idle sequence would accept it.
    #[test]
    fn an_already_working_agy_pane_working_at_the_idle_sequence_is_not_delivery() {
        let (outcome, _) = confirm_agy_readings(
            Some(AgentState::Working),
            vec![(AgentState::Idle, 5), (AgentState::Working, 5)],
        );
        assert!(
            !outcome.expect("a readable agent must not error"),
            "Working must move past the recorded idle sequence, not just the baseline"
        );
    }

    /// Done-means (c): a pane known idle before the send that moves into
    /// done ran a turn fast enough to finish between polls — still
    /// delivery, exactly as before.
    #[test]
    fn an_idle_agy_pane_moving_into_done_is_still_a_fast_turn() {
        let (outcome, reads) =
            confirm_agy_readings(Some(AgentState::Idle), vec![(AgentState::Done, 5)]);
        assert!(outcome.expect("a readable agent must not error"));
        assert_eq!(reads, 1, "the first moved reading confirms at once");
    }
}
