//! The one check every automatic send makes: does the agent's input box
//! already hold text? (card `20261229-b-39a0c4`)
//!
//! An automatic prompt is typed into the same input box a person uses. Sent
//! while a half-typed line sits there, both are submitted as one message.
//! [`send_prompt`] therefore reads the visible screen, looks at the input box
//! only, and sends in the very next Herdr call, or sends nothing at all. No
//! other call sits between the read and the send. A person can still start
//! typing in that gap: this makes it as small as two consecutive calls, it
//! does not close it.
//!
//! The read asks Herdr for styling (`--ansi`), because a grey suggestion in an
//! empty box is only told apart from typed text by how it is drawn. When in
//! doubt the answer is [`InputLine::Typed`] or [`InputLine::Unknown`], never
//! [`InputLine::Empty`]: a prompt that waits for the next pass is cheaper than
//! one glued to a person's draft.

use std::time::Duration;

use mv_herdr::argv;
use mv_herdr::envelope::CommandResult;

use crate::runner::{
    attention, attention_reason_for, checked, composer_marker, distinctive_tail,
    is_antigravity_kind, strip_composer_noise, visible, Herdr, RunnerError, COMMAND_TIMEOUT,
};

/// Why a prompt was held back: the input box holds text nobody here typed.
pub const TYPING: &str = "someone is typing in its input line; nothing was sent";

/// Why a repeating or advisory prompt was held back: the input box could not
/// be found on the screen, so nothing says it is empty.
pub const UNREADABLE: &str = "its input line could not be read; nothing was sent";

/// [`TYPING`], found before a second try: the first try did send something.
const TYPING_BEFORE_RESEND: &str =
    "someone is typing in its input line; the prompt was not sent again";

/// [`UNREADABLE`], found before a second try.
const UNREADABLE_BEFORE_RESEND: &str =
    "its input line could not be read; the prompt was not sent again";

/// What an agent's input box holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputLine {
    /// Nothing, or only a grey suggestion or placeholder.
    Empty,
    /// Text a person (or an earlier prompt) left there, unsubmitted.
    Typed,
    /// No input box this module recognises is on the screen.
    Unknown,
}

/// Which prompt is about to be sent, which decides what an
/// [`InputLine::Unknown`] box means. An [`InputLine::Typed`] box always holds
/// the prompt back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sending {
    /// A repeating or advisory prompt to an idle agent: a nudge, a heartbeat,
    /// a notice, a wrap request, a re-seed. An unknown box holds it back.
    Advisory,
    /// The same for an agent Herdr reports as working. Its screen is not
    /// checked for a menu: a working footer (`esc to cancel`) can read as one,
    /// and a real menu replaces the input box, so the box is unknown anyway.
    ToWorking,
    /// The dispatcher's own first brief or seed. An unknown box does not hold
    /// it back, because an agent that never gets its brief is lost work.
    FirstBrief,
}

/// The agent a prompt is for.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    /// What `agent prompt` is addressed to: an agent name or a pane id.
    pub name: &'a str,
    /// The pane whose screen is read.
    pub pane: &'a str,
    /// The vendor (`claude`, `codex`, `grok`, `antigravity`).
    pub kind: &'a str,
}

/// A prompt that was sent.
#[derive(Debug)]
pub struct Sent {
    /// The screen just before the send, without styling.
    pub screen: String,
    /// Herdr's reply to the send, or why the call failed.
    pub reply: Result<CommandResult, RunnerError>,
}

/// Read the target's screen and, if its input box is free, send `prompt` in
/// the very next call. `Err` means no prompt was sent: a dialog or menu is
/// open, the screen could not be read, or the box is taken ([`TYPING`],
/// [`UNREADABLE`]; see [`nothing_was_sent`]).
pub fn send_prompt(
    herdr: &mut impl Herdr,
    target: Target<'_>,
    prompt: &str,
    sending: Sending,
    timeout: Duration,
) -> Result<Sent, RunnerError> {
    let Target { name, pane, kind } = target;
    let screen = match checked(herdr, argv::pane_read_styled(pane), COMMAND_TIMEOUT) {
        Ok(read) => {
            let screen = plain(&read.stdout);
            if sending != Sending::ToWorking {
                if let Some(reason) = attention_reason_for(&screen, kind) {
                    return Err(attention(name, pane, reason));
                }
            }
            if screen.trim().is_empty() {
                return Err(RunnerError::Refused("pane is unreadable".into()));
            }
            match input_line(&read.stdout, kind) {
                InputLine::Typed => return Err(attention(name, pane, TYPING)),
                InputLine::Unknown if sending != Sending::FirstBrief => {
                    return Err(attention(name, pane, UNREADABLE));
                }
                InputLine::Unknown | InputLine::Empty => {}
            }
            screen
        }
        // Without styling a suggestion looks typed, so the box stays unknown.
        Err(_) if sending == Sending::FirstBrief => visible(herdr, name, pane, kind)?,
        Err(error) => return Err(error),
    };
    let reply = herdr.call(&argv::agent_prompt(name, prompt, false, None), timeout);
    Ok(Sent { screen, reply })
}

/// Whether `error` is [`send_prompt`] holding a prompt back because of the
/// input box. Nothing was typed or pressed, so the caller must not count the
/// prompt as delivered, nor as one of a limited number of tries.
pub fn nothing_was_sent(error: &RunnerError) -> bool {
    matches!(
        error,
        RunnerError::NeedsAttention { reason, .. } if reason == TYPING || reason == UNREADABLE
    )
}

/// The routing log's `reason=` for a dispatch whose first brief was held back
/// by [`send_prompt`] because of the input box, or `None` when `error` is
/// anything else. The pane of such a dispatch may hold a person's text, so
/// nothing closes it before [`held_pane_is_free`] says so. Unlike
/// [`nothing_was_sent`] this includes a second try that was held back.
///
/// Each starts with [`mv_state::tasks::BRIEF_HELD`], by which later passes
/// know the pane.
pub(crate) fn held_start_reason(error: &RunnerError) -> Option<&'static str> {
    let RunnerError::NeedsAttention { reason, .. } = error else {
        return None;
    };
    match reason.as_str() {
        TYPING | TYPING_BEFORE_RESEND => Some(
            "needs-attention:input-line: someone is typing in the pane, so its brief was held \
             back and the pane was left open; submit or clear the text there, then dispatch again",
        ),
        UNREADABLE | UNREADABLE_BEFORE_RESEND => Some(
            "needs-attention:input-line: the pane's input line could not be read, so its brief \
             was held back and the pane was left open; submit or clear any text there, then \
             dispatch again",
        ),
        _ => None,
    }
}

/// Whether a pane that was left open because its brief was held back
/// ([`mv_state::tasks::SweepTask::brief_held`]) can be treated like any other
/// failed start's again. `styled` is a fresh `--ansi` read of it, or `None`
/// when that failed; `occupied` is whether Herdr lists an agent in it.
///
/// Text in the box keeps the pane, and so does a screen that cannot be read.
/// A box that is not recognised keeps it while an agent is there; without
/// one, the agent has exited and its box is gone.
pub fn held_pane_is_free(styled: Option<&str>, kind: &str, occupied: bool) -> bool {
    styled.is_some_and(|styled| match input_line(styled, kind) {
        InputLine::Empty => true,
        InputLine::Typed => false,
        InputLine::Unknown => !occupied,
    })
}

/// Why the pane of any other failed start is left open: [`InputLine::Typed`],
/// found right before an automatic close ([`failed_start_pane_is_free`]).
pub(crate) const LEFT_FOR_TYPING: &str =
    "someone is typing in the pane; submit or clear the text there, then dispatch again";

/// Whether a finished pane, or a failed start whose brief was not held
/// back, may be closed. `styled` is an `--ansi` read of it made right before
/// the close, or `None` when that failed.
///
/// Unlike [`held_pane_is_free`], only text in the box keeps the pane. A box
/// that is not recognised and a read that failed do not, or every launch that
/// died would leave its pane behind. `briefs` are the prompts dispatch itself
/// may have typed there: one that sits in the box unsubmitted, with nothing
/// else, is nobody's text.
pub fn failed_start_pane_is_free(styled: Option<&str>, kind: &str, briefs: &[String]) -> bool {
    styled.is_none_or(|styled| {
        input_line(styled, kind) != InputLine::Typed
            || briefs
                .iter()
                .any(|brief| holds_only(styled, brief, kind, false))
    })
}

/// The shared verdict immediately before automatically closing a finished pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinishedPaneCheck {
    /// Neither background work nor a person's input keeps the pane open.
    Clear,
    /// Claude's footer still reports a running shell or monitor.
    WaitingOnShell,
    /// Antigravity still reports a running background task.
    WaitingOnTask,
    /// Background work cannot be ruled out for Claude or Antigravity.
    Unreadable,
    /// The input line holds text, or is unknown after a held brief.
    HeldText,
}

/// The explanation used by every finished-pane close path for a held input line.
pub const HELD_TEXT_REASON: &str =
    "someone is typing in the pane, or its input line is still unknown after a held brief: \
     submit or clear the text there, then try again";

impl FinishedPaneCheck {
    /// Why the pane stays open, or `None` when it may close.
    pub fn kept_because(self) -> Option<&'static str> {
        match self {
            Self::Clear => None,
            Self::WaitingOnShell => Some("waiting-on-shell: a background shell is still running"),
            Self::WaitingOnTask => Some("waiting-on-task: a background task is still running"),
            Self::Unreadable => Some("pane could not be read to rule out running background work"),
            Self::HeldText => Some(HELD_TEXT_REASON),
        }
    }
}

/// Ask both close questions using one fresh styled read, after identity and
/// readiness checks. Strip styling for the footer classifier: escape codes
/// around the composer or inside footer segments must not hide running work.
/// Other vendors get only the existing input-line check and no extra read.
/// `occupied` and `brief_held` have the same meaning as in [`held_pane_is_free`].
pub fn finished_pane_check(
    styled: Option<&str>,
    kind: &str,
    briefs: &[String],
    brief_held: bool,
    occupied: bool,
) -> FinishedPaneCheck {
    if matches!(kind, "claude" | "antigravity") {
        let Some(styled) = styled.filter(|text| !text.trim().is_empty()) else {
            return FinishedPaneCheck::Unreadable;
        };
        let text = plain(styled);
        if text.trim().is_empty() {
            return FinishedPaneCheck::Unreadable;
        }
        if crate::dispatch::pane_busy_with_background_work(kind, &text) {
            return if kind == "claude" {
                FinishedPaneCheck::WaitingOnShell
            } else {
                FinishedPaneCheck::WaitingOnTask
            };
        }
    }
    let free = if brief_held {
        held_pane_is_free(styled, kind, occupied)
    } else {
        failed_start_pane_is_free(styled, kind, briefs)
    };
    if free {
        FinishedPaneCheck::Clear
    } else {
        FinishedPaneCheck::HeldText
    }
}

/// `error` from a [`send_prompt`] that was a second try, so its reason no
/// longer claims that nothing was sent.
pub(crate) fn before_resend(error: RunnerError) -> RunnerError {
    match error {
        RunnerError::NeedsAttention {
            agent,
            pane,
            reason,
        } => {
            let reason = match reason.as_str() {
                TYPING => TYPING_BEFORE_RESEND.to_owned(),
                UNREADABLE => UNREADABLE_BEFORE_RESEND.to_owned(),
                _ => reason,
            };
            RunnerError::NeedsAttention {
                agent,
                pane,
                reason,
            }
        }
        other => other,
    }
}

/// What the input box on a styled (`--ansi`) screen of a `kind` agent holds.
pub fn input_line(styled: &str, kind: &str) -> InputLine {
    let screen = cells(styled);
    let Some(composer) = composer(&screen, kind) else {
        return InputLine::Unknown;
    };
    if composer.closed {
        return classify(&composer.lines, kind);
    }
    // No closing rule. The paragraph that starts at the marker is the box's.
    let end = composer
        .lines
        .iter()
        .position(|line| is_blank(line))
        .unwrap_or(composer.lines.len());
    let first = &composer.lines[..end];
    // Only Codex draws no rule under its box. Anywhere else this is a marker
    // in old output, or a screen that is not known here.
    let typed = if kind == "codex" {
        InputLine::Typed
    } else {
        InputLine::Unknown
    };
    if classify(first, kind) != InputLine::Empty {
        return typed;
    }
    let suggestion = !first.iter().all(|line| is_blank(line));
    match above_footer(&composer, suggestion).map(|rows| classify(rows, kind)) {
        Some(InputLine::Empty) => InputLine::Empty,
        // A draft that starts with a blank line. Without a background, text
        // down there can as well be output below an old marker.
        Some(InputLine::Typed) if composer.ground.is_some() && !suggestion => typed,
        _ => InputLine::Unknown,
    }
}

/// Whether the input box holds `prompt` and nothing else, so that Enter would
/// submit exactly that. A box that scrolled may show only the prompt's end. A
/// lone collapsed paste counts only when `paste_is_ours`: the box was seen
/// empty just before `prompt` was sent.
pub(crate) fn holds_only(styled: &str, prompt: &str, kind: &str, paste_is_ours: bool) -> bool {
    let screen = cells(styled);
    let Some(composer) = composer(&screen, kind) else {
        return false;
    };
    let rows = if composer.closed {
        &composer.lines[..]
    } else if let Some(rows) = above_footer(&composer, false) {
        rows
    } else {
        // The last lines may be a draft's: no Enter.
        return false;
    };
    let held: String = rows
        .iter()
        .map(|line| strip_composer_noise(&text(line)))
        .collect();
    let wanted = strip_composer_noise(prompt);
    held == wanted
        || (wanted.ends_with(&held)
            && held.ends_with(&strip_composer_noise(distinctive_tail(prompt))))
        || (paste_is_ours && is_lone_paste(&held))
}

/// `[Pastedtext#1]` or `[Pastedtext#1+3lines]`, with nothing around it.
fn is_lone_paste(held: &str) -> bool {
    held.strip_prefix("[Pastedtext#")
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|inside| {
            !inside.is_empty()
                && inside
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '+')
        })
}

/// How one character is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ink {
    Normal,
    /// Dim, or in a grey a vendor uses for suggestions.
    Faint,
    /// Inverse: the cell a drawn cursor sits on.
    Cursor,
}

#[derive(Debug, Clone, Copy)]
struct Cell {
    ch: char,
    ink: Ink,
    /// The background it is drawn on, see [`ground`].
    ground: Option<u32>,
}

type Line = Vec<Cell>;

/// The lines of one input box, without its marker and side borders.
struct Composer {
    lines: Vec<Line>,
    /// A rule closes the box, so `lines` is the whole box and nothing else.
    closed: bool,
    /// The background the marker is drawn on. Codex draws its whole box on
    /// one, and its footer on none.
    ground: Option<u32>,
}

/// Find the input box: the last line that opens with the vendor's marker, down
/// to the rule that closes it. `None` when there is no marker, or when what is
/// below it shows that the marker is old output and not the box.
fn composer(screen: &[Line], kind: &str) -> Option<Composer> {
    let (at, start, bordered) =
        screen.iter().enumerate().rev().find_map(|(at, line)| {
            marker(line, kind).map(|(start, bordered)| (at, start, bordered))
        })?;
    let rules: Vec<usize> = (at + 1..screen.len())
        .filter(|&index| is_rule(&screen[index], bordered))
        .collect();
    let (end, closed) = match rules[..] {
        [] => (screen.len(), false),
        [end] if kind != "codex" => (end, true),
        _ => return None,
    };
    let mut lines = vec![inside(&screen[at][start..], bordered)];
    lines.extend(screen[at + 1..end].iter().map(|line| {
        let indent = indent(line);
        match line.get(indent) {
            Some(cell) if cell.ch == '│' => inside(&line[indent + 1..], true),
            _ => line.clone(),
        }
    }));
    Some(Composer {
        lines,
        closed,
        ground: screen[at][start - 1].ground,
    })
}

/// The rows of an unruled box, without the vendor's footer below them. `None`
/// when what is below may be something else, a draft's last paragraph above
/// all.
///
/// The footer is the last paragraph, when its first line is indented by two
/// and [`is_footer`]. Its further lines need no known word: one of them can be
/// the wrapped end of a task title. A draft's paragraph can look the same, so
/// one of these must tell them apart: a `suggestion` in the box, which is never
/// shown together with a draft; the box's background, which a footer is not
/// drawn on; or, without a background, a footer that is faint throughout.
fn above_footer(composer: &Composer, suggestion: bool) -> Option<&[Line]> {
    let lines = &composer.lines[..];
    let on_ground = |line: &Line| line.iter().any(|cell| cell.ground == composer.ground);
    let Some(last) = lines.iter().rposition(|line| !is_blank(line)) else {
        return Some(lines);
    };
    let start = lines[..last]
        .iter()
        .rposition(|line| is_blank(line))
        .map(|gap| gap + 1)
        .filter(|&start| indent(&lines[start]) == 2 && is_footer(&lines[start]));
    if composer.ground.is_some() && !suggestion {
        let end = 1 + lines[1..].iter().take_while(|line| on_ground(line)).count();
        if last < end {
            return Some(&lines[..end]);
        }
        let start = start.filter(|&start| start >= end)?;
        let only_footer = lines[end..start].iter().all(|line| is_blank(line))
            && !lines[start..=last].iter().any(on_ground);
        return only_footer.then_some(&lines[..end]);
    }
    let Some(start) = start else {
        return Some(lines);
    };
    let sure = suggestion || lines[start..=last].iter().all(|line| is_faint(line));
    sure.then_some(&lines[..start])
}

/// Where the text after the marker starts, and whether the line has a side
/// border. A marker further in than one column is a pasted line inside a
/// draft, not the start of the box.
fn marker(line: &[Cell], kind: &str) -> Option<(usize, bool)> {
    let agy = is_antigravity_kind(kind);
    let glyph = if agy {
        '>'
    } else {
        composer_marker(kind).chars().next()?
    };
    let mut at = indent(line);
    let bordered = line.get(at).is_some_and(|cell| cell.ch == '│');
    let mut depth = at;
    if bordered {
        depth = indent(&line[at + 1..]);
        at += 1 + depth;
    }
    if line.get(at)?.ch != glyph {
        return None;
    }
    let after = &line[at + 1..];
    if agy {
        // `>` also opens a quoted line, so it needs a space after it.
        let spaced = after.first().is_none_or(|cell| cell.ch.is_whitespace());
        // Antigravity 1.5 indents its empty box by two.
        let hint = is_agy_hint(&text(after));
        return (spaced && (depth < 2 || hint)).then_some((at + 1, bordered));
    }
    (depth < 2).then_some((at + 1, bordered))
}

/// `line` up to its closing side border, if it has side borders.
fn inside(line: &[Cell], bordered: bool) -> Line {
    let end = line
        .iter()
        .rposition(|cell| !cell.ch.is_whitespace())
        .filter(|&last| bordered && line[last].ch == '│')
        .unwrap_or(line.len());
    line[..end].to_vec()
}

/// A line that closes or opens a box. A draft's own lines are indented by two
/// or start with a side border, so a rule pasted into a draft is not one.
fn is_rule(line: &[Cell], bordered: bool) -> bool {
    let indent = indent(line);
    let Some(first) = line.get(indent) else {
        return false;
    };
    match first.ch {
        '╰' | '╭' => bordered || indent < 2,
        '─' | '━' => {
            indent < 2
                && line[indent..]
                    .iter()
                    .take(3)
                    .filter(|c| c.ch == first.ch)
                    .count()
                    == 3
        }
        _ => false,
    }
}

fn classify(lines: &[Line], kind: &str) -> InputLine {
    let ink: Vec<Cell> = lines
        .iter()
        .flatten()
        .copied()
        .filter(|cell| !cell.ch.is_whitespace())
        .collect();
    let Some((first, rest)) = ink.split_first() else {
        return InputLine::Empty;
    };
    if is_antigravity_kind(kind) {
        let shown: Vec<String> = lines.iter().map(|line| text(line)).collect();
        if is_agy_hint(&shown.join(" ")) {
            return InputLine::Empty;
        }
    }
    // A collapsed paste or image is a draft however the vendor draws it.
    let held: String = ink.iter().map(|cell| cell.ch).collect();
    if held.contains("[Pasted") || held.contains("[Image") {
        return InputLine::Typed;
    }
    // A cursor drawn on a suggestion covers its first letter. A single letter
    // under the cursor is typed: no suggestion is that short.
    let suggestion = match first.ink {
        Ink::Faint => true,
        Ink::Cursor => !rest.is_empty(),
        Ink::Normal => false,
    };
    if suggestion && rest.iter().all(|cell| cell.ink == Ink::Faint) {
        InputLine::Empty
    } else {
        InputLine::Typed
    }
}

/// The text Antigravity shows in its own empty box.
fn is_agy_hint(shown: &str) -> bool {
    let Some(rest) = shown.trim().strip_prefix("Auto mode") else {
        return false;
    };
    let rest = rest
        .strip_prefix(": edits & safe commands auto-approved")
        .unwrap_or(rest)
        .trim();
    rest.is_empty() || rest == "(shift+tab to cycle)"
}

/// A status line a vendor draws under its box: all faint, or worded like one.
fn is_footer(line: &[Cell]) -> bool {
    let shown = text(line).to_lowercase();
    is_faint(line)
        || [
            " · ",
            "shortcuts",
            "context left",
            "% left",
            "esc to",
            "shift+tab",
            "auto mode",
        ]
        .iter()
        .any(|needle| shown.contains(needle))
}

fn is_faint(line: &[Cell]) -> bool {
    line.iter()
        .filter(|cell| !cell.ch.is_whitespace())
        .all(|cell| cell.ink == Ink::Faint)
}

fn indent(line: &[Cell]) -> usize {
    line.iter()
        .take_while(|cell| cell.ch.is_whitespace())
        .count()
}

fn is_blank(line: &[Cell]) -> bool {
    line.iter().all(|cell| cell.ch.is_whitespace())
}

fn text(line: &[Cell]) -> String {
    line.iter().map(|cell| cell.ch).collect()
}

/// `styled` without its escapes, as a plain read would have returned it.
pub(crate) fn plain(styled: &str) -> String {
    let lines: Vec<String> = cells(styled).iter().map(|line| text(line)).collect();
    lines.join("\n")
}

/// The current drawing attributes that matter here.
#[derive(Default)]
struct Pen {
    dim: bool,
    grey: bool,
    inverse: bool,
    ground: Option<u32>,
}

impl Pen {
    fn ink(&self) -> Ink {
        if self.dim || self.grey {
            Ink::Faint
        } else if self.inverse {
            Ink::Cursor
        } else {
            Ink::Normal
        }
    }

    /// Apply one `ESC [ … m` sequence.
    fn apply(&mut self, params: &str) {
        let mut codes = params.split(';');
        while let Some(code) = codes.next() {
            if let Some(colour) = code.strip_prefix("38:") {
                let mut parts = colour.split(':');
                self.grey = match parts.next() {
                    Some("5") => parts.next().is_some_and(is_grey_index),
                    // `2:r:g:b`, or `2:<space>:r:g:b`.
                    Some("2") => {
                        let rgb: Vec<&str> = parts.collect();
                        rgb.len() >= 3 && is_grey_rgb(&rgb[rgb.len() - 3..])
                    }
                    _ => false,
                };
                continue;
            }
            if let Some(colour) = code.strip_prefix("48:") {
                let parts: Vec<&str> = colour.split(':').collect();
                self.ground = match parts[..] {
                    ["5", index] => ground(&[index]),
                    ["2", .., red, green, blue] => ground(&[red, green, blue]),
                    _ => None,
                };
                continue;
            }
            match code {
                "" | "0" | "00" => *self = Self::default(),
                "2" | "02" => self.dim = true,
                "22" => self.dim = false,
                "7" | "07" => self.inverse = true,
                "27" => self.inverse = false,
                "90" => self.grey = true,
                "30" | "31" | "32" | "33" | "34" | "35" | "36" | "37" | "39" | "91" | "92"
                | "93" | "94" | "95" | "96" | "97" => self.grey = false,
                "40" | "41" | "42" | "43" | "44" | "45" | "46" | "47" | "100" | "101" | "102"
                | "103" | "104" | "105" | "106" | "107" => self.ground = ground(&[code]),
                "49" => self.ground = None,
                "38" | "48" | "58" => {
                    let (grey, ground) = match codes.next() {
                        Some("5") => {
                            let index = codes.next().unwrap_or_default();
                            (is_grey_index(index), ground(&[index]))
                        }
                        Some("2") => {
                            let rgb: Vec<&str> = codes.by_ref().take(3).collect();
                            (rgb.len() == 3 && is_grey_rgb(&rgb), ground(&rgb))
                        }
                        _ => (false, None),
                    };
                    match code {
                        "38" => self.grey = grey,
                        "48" => self.ground = ground,
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
}

/// A background colour, `[index]` or `[red, green, blue]`, as one number that
/// is only ever compared with another.
fn ground(parts: &[&str]) -> Option<u32> {
    parts.iter().try_fold(1_u32, |sum, part| {
        let level: u8 = part.parse().ok()?;
        Some((sum << 8) | u32::from(level))
    })
}

/// A mid grey: neither the near-white nor the near-black a theme draws its
/// ordinary text in.
fn is_grey_rgb(rgb: &[&str]) -> bool {
    let levels: Vec<u8> = rgb.iter().filter_map(|part| part.parse().ok()).collect();
    let (Some(&low), Some(&high)) = (levels.iter().min(), levels.iter().max()) else {
        return false;
    };
    levels.len() == 3 && high - low <= 16 && low >= 64 && high <= 160
}

/// [`is_grey_rgb`] for a colour of the 256-colour palette.
fn is_grey_index(index: &str) -> bool {
    match index.parse::<u8>() {
        // Bright black; the two mid greys of the cube; the middle of the ramp.
        Ok(8 | 59 | 102) => true,
        Ok(ramp @ 232..=255) => (64..=160).contains(&(8 + 10 * (u32::from(ramp) - 232))),
        _ => false,
    }
}

/// Split a styled screen into lines of drawn characters.
fn cells(styled: &str) -> Vec<Line> {
    let mut lines = vec![Line::new()];
    let mut pen = Pen::default();
    let mut chars = styled.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => lines.push(Line::new()),
            '\r' => {}
            '\u{1b}' => match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    let end = loop {
                        match chars.next() {
                            Some(end @ '\u{40}'..='\u{7e}') => break Some(end),
                            Some(other) => params.push(other),
                            None => break None,
                        }
                    };
                    match end {
                        Some('m') => pen.apply(&params),
                        // Cursor forward stands for that many blanks.
                        Some('C') => {
                            let count = params.parse::<u16>().unwrap_or(1).clamp(1, 1000);
                            if let Some(line) = lines.last_mut() {
                                line.extend((0..count).map(|_| Cell {
                                    ch: ' ',
                                    ink: Ink::Normal,
                                    ground: None,
                                }));
                            }
                        }
                        _ => {}
                    }
                }
                // A title or link: skip to its end, BEL or `ESC \`.
                Some(']') => {
                    while let Some(inner) = chars.next() {
                        if inner == '\u{7}' {
                            break;
                        }
                        if inner == '\u{1b}' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                // A character-set choice names one more character.
                Some('(' | ')') => {
                    chars.next();
                }
                _ => {}
            },
            _ => {
                if let Some(line) = lines.last_mut() {
                    line.push(Cell {
                        ch,
                        ink: pen.ink(),
                        ground: pen.ground,
                    });
                }
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "────────────────────────────────────────";
    const DIM: &str = "\u{1b}[2m";
    const OFF: &str = "\u{1b}[0m";

    /// Claude's box: two rules, the marker, and a faint footer.
    fn claude(box_text: &str) -> String {
        format!(
            "⏺ The sample is ready.\n\n{RULE}\n❯\u{a0}{box_text}\n{RULE}\n  \
             {DIM}? for shortcuts{OFF}\n"
        )
    }

    /// Claude's older bordered box, one row per line.
    fn claude_bordered(rows: &[&str]) -> String {
        let mut out = "╭──────────────────────────────╮\n".to_owned();
        for (index, row) in rows.iter().enumerate() {
            let lead = if index == 0 { "❯ " } else { "  " };
            out.push_str(&format!("│ {lead}{row}   │\n"));
        }
        out + "╰──────────────────────────────╯\n  ? for shortcuts\n"
    }

    fn codex(box_text: &str) -> String {
        format!("• The sample is ready.\n\n› {box_text}\n\n  {DIM}sample-model · 90% left{OFF}\n")
    }

    fn grok(box_text: &str) -> String {
        format!(
            "  The sample is ready.\n\n  ╭──────────────────────────╮\n  │ ❯ {box_text}   │\n  \
             ╰── Weekly limit left: 40% ─╯\n\n  sample-model\n"
        )
    }

    fn agy(box_text: &str) -> String {
        format!("  The sample is ready.\n{RULE}\n> {box_text}\n{RULE}\n  ? for shortcuts\n")
    }

    const GROUND: &str = "\u{1b}[48;2;57;57;57m";
    const WHITE: &str = "\u{1b}[38;2;255;255;255m";
    const PROMPT: &str =
        "Read the sample brief and then write the sample result to the sample path.";

    /// The three lines Codex draws under its box: model and folder, the
    /// wrapped end of the task title, key hints.
    fn codex_footer() -> [String; 3] {
        let dot = format!("{OFF}\u{1b}[38;2;165;165;165m · {OFF}");
        let blue = "\u{1b}[38;2;137;180;250m";
        [
            format!("  {OFF}{blue}sample-model high{dot}{blue}~/some/folder/that/is/long{dot}"),
            format!("  {OFF}\u{1b}[38;2;242;205;205mExample title of the task{OFF}"),
            "  ← for agents · ? for shortcuts           ⚠ 2 warnings · f2 to view".to_owned(),
        ]
    }

    /// Codex's screen as it draws it: `rows` in a box on a background with a
    /// blank row above and below, then `footer`.
    fn codex_drawn(above: &str, rows: &[&str], footer: &[String]) -> String {
        let blank = format!("{OFF}{GROUND}{}{OFF}\n", " ".repeat(60));
        let mut out = format!("{above}\n\n{blank}");
        for (index, row) in rows.iter().enumerate() {
            let lead = if index == 0 {
                format!("{OFF}\u{1b}[1m{WHITE}{GROUND}›{OFF}{GROUND} ")
            } else {
                format!("{OFF}{GROUND}  ")
            };
            out.push_str(&format!("{lead}{row}{OFF}{GROUND}    {OFF}\n"));
        }
        out + &blank + &footer.join("\n") + "\n"
    }

    /// Codex's screen without a footer, with `first`, a blank line and `a · b`
    /// in its box. The read returned the blank line without any cells, so
    /// without the box's background.
    fn codex_drawn_with_a_gap(first: &str) -> String {
        let gap = format!("{OFF}{GROUND}  {OFF}{GROUND}    {OFF}\n");
        let screen = codex_drawn("", &[first, "", "a · b"], &[]);
        assert_eq!(screen.matches(&gap).count(), 1, "{screen:?}");
        screen.replace(&gap, "\n")
    }

    /// The suggestion in Codex's empty box.
    fn codex_suggestion() -> String {
        format!("{OFF}{DIM}{WHITE}{GROUND}Ask Codex to do anything")
    }

    /// Every vendor's screen with `box_text` in its box.
    fn every_vendor(box_text: &str) -> [(&'static str, String); 5] {
        [
            ("claude", claude(box_text)),
            ("claude", claude_bordered(&[box_text])),
            ("codex", codex(box_text)),
            ("grok", grok(box_text)),
            ("antigravity", agy(box_text)),
        ]
    }

    fn assert_every_vendor(box_text: &str, expected: InputLine) {
        for (kind, screen) in every_vendor(box_text) {
            assert_eq!(input_line(&screen, kind), expected, "{kind}: {screen:?}");
        }
    }

    #[test]
    fn an_empty_box_is_empty() {
        assert_every_vendor("", InputLine::Empty);
        // The cell a cursor is drawn on is not text.
        assert_every_vendor("\u{1b}[7m \u{1b}[27m", InputLine::Empty);
    }

    #[test]
    fn a_half_typed_line_is_typed() {
        assert_every_vendor("please also check the", InputLine::Typed);
        assert_every_vendor("please also\u{1b}[7m \u{1b}[0m", InputLine::Typed);
    }

    #[test]
    fn one_letter_is_typed_with_the_cursor_after_it_or_on_it() {
        assert_every_vendor("a", InputLine::Typed);
        assert_every_vendor("a\u{1b}[7m \u{1b}[0m", InputLine::Typed);
        assert_every_vendor("\u{1b}[7ma\u{1b}[0m", InputLine::Typed);
    }

    #[test]
    fn a_grey_suggestion_is_empty_in_every_way_a_vendor_draws_one() {
        for grey in [
            "\u{1b}[2m",
            "\u{1b}[90m",
            "\u{1b}[38;5;8m",
            "\u{1b}[38;5;244m",
            "\u{1b}[38;2;153;153;153m",
            "\u{1b}[38:2::120:120:125m",
            "\u{1b}[38:5:240m",
            "\u{1b}[0;2;39m",
        ] {
            assert_every_vendor(&format!("{grey}try the sample task{OFF}"), InputLine::Empty);
            // The drawn cursor covers the first letter.
            assert_every_vendor(
                &format!("\u{1b}[7mt\u{1b}[27m{grey}ry the sample task{OFF}"),
                InputLine::Empty,
            );
        }
    }

    #[test]
    fn typed_text_in_a_theme_colour_or_before_a_grey_hint_is_typed() {
        for colour in [
            "\u{1b}[37m",
            "\u{1b}[38;2;255;255;255m",
            "\u{1b}[38;2;0;0;0m",
            "\u{1b}[38;2;76;79;105m",
            "\u{1b}[38;5;15m",
            "\u{1b}[48;5;244m",
            "\u{1b}[2m\u{1b}[22m",
            "\u{1b}[90m\u{1b}[39m",
        ] {
            assert_every_vendor(&format!("{colour}a draft{OFF}"), InputLine::Typed);
        }
        assert_every_vendor(&format!("/he{DIM}lp{OFF}"), InputLine::Typed);
    }

    #[test]
    fn a_collapsed_paste_or_image_is_typed_even_when_it_is_faint() {
        for chip in [
            "[Pasted text #1 +12 lines]",
            "[Pasted Content 2048 chars]",
            "[Image #1]",
        ] {
            assert_every_vendor(chip, InputLine::Typed);
            assert_every_vendor(&format!("{DIM}{chip}{OFF}"), InputLine::Typed);
        }
    }

    #[test]
    fn a_wrapped_multi_line_draft_is_typed() {
        let draft = "first line of a draft\n  second line\n\n  and a last one";
        for (kind, screen) in [
            ("claude", claude(draft)),
            ("codex", codex(draft)),
            ("antigravity", agy(draft)),
            (
                "claude",
                claude_bordered(&["first line of a draft", "second line", "", "last"]),
            ),
            // A first row left empty, text only below it.
            ("claude", claude_bordered(&["", "second line"])),
        ] {
            assert_eq!(input_line(&screen, kind), InputLine::Typed, "{screen:?}");
        }
    }

    #[test]
    fn codex_with_a_task_title_in_its_footer_is_empty() {
        let [status, title, hints] = codex_footer();
        let suggestion = codex_suggestion();
        for above in [
            "• The sample is ready.",
            "• Working (12s • esc to interrupt)",
        ] {
            for footer in [
                &[status.clone(), title.clone(), hints.clone()][..],
                &[status.clone(), hints.clone()],
            ] {
                for row in ["", suggestion.as_str()] {
                    let screen = codex_drawn(above, &[row], footer);
                    assert_eq!(input_line(&screen, "codex"), InputLine::Empty, "{screen:?}");
                }
            }
        }
        // A terminal Codex draws no background in.
        let screen = codex_drawn("", &[&suggestion], &codex_footer()).replace(GROUND, "");
        assert_eq!(input_line(&screen, "codex"), InputLine::Empty);
    }

    #[test]
    fn a_draft_above_codexs_footer_is_typed() {
        let long = [
            "a first line that is long enough to wrap in the box",
            "and goes on here · with a dot",
            "",
            "sample · second paragraph",
            "and its end",
        ];
        for above in [
            "• The sample is ready.",
            "• Working (12s • esc to interrupt)",
        ] {
            for rows in [
                &["a"][..],
                &["a · b"],
                &long,
                &["", "", "a · b", "and more"],
            ] {
                for footer in [&codex_footer()[..], &[]] {
                    let screen = codex_drawn(above, rows, footer);
                    assert_eq!(input_line(&screen, "codex"), InputLine::Typed, "{screen:?}");
                    let bare = screen.replace(GROUND, "");
                    assert_ne!(input_line(&bare, "codex"), InputLine::Empty, "{bare:?}");
                }
            }
        }
    }

    /// What is left of the draft on the background is not a footer.
    #[test]
    fn a_draft_below_a_gap_in_codexs_background_is_not_empty() {
        let screen = codex_drawn_with_a_gap("");
        assert_ne!(input_line(&screen, "codex"), InputLine::Empty, "{screen:?}");
    }

    #[test]
    fn ordinary_text_below_an_old_codex_marker_stays_unknown() {
        for below in [
            "  something else entirely\n  and · more",
            "• ran · the sample\n  and more",
            "  sample · output\n\n  and more",
        ] {
            for row in ["", &codex_suggestion()] {
                let screen = codex_drawn("", &[row], &[below.to_owned()]);
                for screen in [screen.replace(GROUND, ""), screen] {
                    let held = input_line(&screen, "codex");
                    assert_eq!(held, InputLine::Unknown, "{screen:?}");
                }
            }
        }
    }

    #[test]
    fn a_background_is_read_in_every_way_it_is_written() {
        for ground in [
            "\u{1b}[48;5;237m",
            "\u{1b}[48:5:237m",
            "\u{1b}[48:2::57:57:57m",
            "\u{1b}[48:2:57:57:57m",
            "\u{1b}[100m",
        ] {
            let rows = ["", "", "a · b"];
            let screen = codex_drawn("", &rows, &codex_footer()).replace(GROUND, ground);
            assert_eq!(input_line(&screen, "codex"), InputLine::Typed, "{screen:?}");
        }
    }

    /// A pasted marker or rule inside a draft is part of the draft.
    #[test]
    fn a_marker_or_rule_pasted_into_a_draft_does_not_hide_it() {
        let draft = format!("look at this\n  ❯ \n  {RULE}\n  › ");
        assert_eq!(input_line(&claude(&draft), "claude"), InputLine::Typed);
        assert_eq!(input_line(&codex(&draft), "codex"), InputLine::Typed);
    }

    #[test]
    fn only_the_box_is_read_not_the_output_above_it() {
        let screen = format!("❯ an earlier prompt\n\n⏺ done\n\n{}", claude(""));
        assert_eq!(input_line(&screen, "claude"), InputLine::Empty);
        let screen = format!("› an earlier prompt\n\n{}", codex(""));
        assert_eq!(input_line(&screen, "codex"), InputLine::Empty);
    }

    #[test]
    fn a_screen_without_a_known_box_is_unknown() {
        for kind in ["claude", "codex", "grok", "antigravity"] {
            for screen in ["", "working on it", "Ready >\n", "? for shortcuts\n"] {
                assert_eq!(input_line(screen, kind), InputLine::Unknown, "{screen:?}");
            }
        }
        // The last marker is an earlier prompt: the box itself is not drawn.
        let old = format!("❯ an earlier prompt\n\n{RULE}\n! ls\n{RULE}\n  footer\n");
        assert_eq!(input_line(&old, "claude"), InputLine::Unknown);
        assert_eq!(
            input_line("❯ ./start\nstarting\n", "claude"),
            InputLine::Unknown
        );
        assert_eq!(
            input_line("› \n\n  something else entirely\n", "codex"),
            InputLine::Unknown
        );
    }

    #[test]
    fn antigravitys_own_hint_is_empty_and_anything_added_to_it_is_not() {
        let hint = "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)";
        assert_eq!(input_line(&agy(hint), "antigravity"), InputLine::Empty);
        assert_eq!(input_line(&agy(hint), "agy"), InputLine::Empty);
        assert_eq!(
            input_line("Antigravity CLI\n\n  > Auto mode\n", "antigravity"),
            InputLine::Empty
        );
        assert_eq!(
            input_line(&agy("Auto mode is what I wanted to ask"), "antigravity"),
            InputLine::Typed
        );
    }

    #[test]
    fn plain_text_is_the_screen_without_its_escapes() {
        let screen = "a\n  b │ c\n";
        assert_eq!(plain(screen), screen);
        assert_eq!(
            plain("\u{1b}]0;title\u{7}\u{1b}[1;31ma\u{1b}[0m\u{1b}[3Cb\u{1b}[K\r\n\u{1b}(Bc"),
            "a   b\nc"
        );
        assert_eq!(plain("\u{1b}]8;;link\u{1b}\\x\u{1b}["), "x");
    }

    #[test]
    fn enter_is_only_for_a_box_that_holds_the_prompt_and_nothing_else() {
        let prompt = "Read the sample brief and then write the sample result to the sample path.";
        for (kind, screen) in every_vendor(prompt) {
            assert!(holds_only(&screen, prompt, kind, false), "{kind}");
        }
        for (kind, screen) in every_vendor(&format!("{prompt} and one more thing")) {
            assert!(!holds_only(&screen, prompt, kind, true), "{kind}");
        }
        for (kind, screen) in every_vendor(&format!("wait, {prompt}")) {
            assert!(!holds_only(&screen, prompt, kind, true), "{kind}");
        }
        for (kind, screen) in every_vendor("[Pasted text #2 +3 lines]") {
            assert!(holds_only(&screen, prompt, kind, true), "{kind}");
            assert!(!holds_only(&screen, prompt, kind, false), "{kind}");
        }
        for (kind, screen) in every_vendor("[Pasted text #2 +3 lines] and see") {
            assert!(!holds_only(&screen, prompt, kind, true), "{kind}");
        }
        let two = claude_bordered(&["[Pasted text #1]", "[Pasted text #2]"]);
        assert!(!holds_only(&two, prompt, "claude", true));
    }

    /// Fails if a prompt typed by an earlier version, which mixed the separators
    /// in its paths, is no longer known as the brief of the same lane.
    #[cfg(windows)]
    #[test]
    fn a_prompt_is_known_in_each_spelling_of_its_path() {
        let read = |path: &str| format!("Read `{path}` and execute it.");
        let prompt = read(r"C:\p\.multiverse\tasks\t1\brief.md");
        for path in [
            r"C:\p\.multiverse\tasks\t1\brief.md",
            "C:/p/.multiverse/tasks/t1/brief.md",
            r"C:\p\.multiverse/tasks\t1\brief.md",
        ] {
            for (kind, screen) in every_vendor(&read(path)) {
                assert!(holds_only(&screen, &prompt, kind, false), "{kind}: {path}");
            }
        }
        for (kind, screen) in every_vendor(&read(r"C:\p\.multiverse/tasks\t2\brief.md")) {
            assert!(!holds_only(&screen, &prompt, kind, false), "{kind}");
        }
    }

    #[test]
    fn a_stuck_prompt_above_codexs_footer_earns_enter() {
        let (start, end) = PROMPT.split_at(40);
        let [status, title, hints] = codex_footer();
        for footer in [
            &[status.clone(), title, hints.clone()][..],
            &[status, hints],
        ] {
            for rows in [&[PROMPT][..], &[start, end]] {
                let screen = codex_drawn("", rows, footer);
                assert!(holds_only(&screen, PROMPT, "codex", false), "{screen:?}");
            }
        }
    }

    /// A draft's last paragraph can be worded like a footer. Cutting it off
    /// would press Enter on the draft.
    #[test]
    fn a_drafts_paragraph_that_looks_like_a_footer_earns_no_enter() {
        for rows in [
            &[PROMPT, "", "a · b"][..],
            &[PROMPT, "", "a · b", "and more"],
            &[PROMPT, "", "and more"],
            &[PROMPT, "a · b"],
        ] {
            for footer in [&codex_footer()[..], &[]] {
                let screen = codex_drawn("", rows, footer);
                for screen in [screen.replace(GROUND, ""), screen] {
                    assert!(!holds_only(&screen, PROMPT, "codex", true), "{screen:?}");
                }
            }
        }
        // Without a background nothing tells this footer from a draft.
        let screen = codex_drawn("", &[PROMPT], &codex_footer()).replace(GROUND, "");
        assert!(!holds_only(&screen, PROMPT, "codex", true));
    }

    #[test]
    fn a_prompt_above_a_gap_in_codexs_background_earns_no_enter() {
        let screen = codex_drawn_with_a_gap(PROMPT);
        assert!(!holds_only(&screen, PROMPT, "codex", true), "{screen:?}");
    }

    /// Answers a styled read, a plain read and a prompt, and logs each call.
    /// Anything else, a key press above all, is a test failure.
    struct Screen {
        styled: Option<String>,
        plain: &'static str,
        calls: Vec<&'static str>,
    }

    impl Herdr for Screen {
        fn call(
            &mut self,
            command: &argv::HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let styled = command.argv.iter().any(|arg| arg == "--ansi");
            let (call, stdout) = match (command.argv[2].as_str(), styled) {
                ("read", true) => ("styled read", self.styled.clone()),
                ("read", false) => ("plain read", Some(self.plain.to_owned())),
                ("prompt", _) => ("prompt", Some(String::new())),
                other => panic!("unexpected call {other:?}"),
            };
            self.calls.push(call);
            Ok(CommandResult {
                argv: command.argv.clone(),
                returncode: i32::from(stdout.is_none()),
                stdout: stdout.unwrap_or_default(),
                stderr: String::new(),
                payload: None,
                protocol_error: None,
            })
        }
    }

    fn send(
        styled: Option<String>,
        plain: &'static str,
        sending: Sending,
    ) -> (Result<Sent, RunnerError>, Vec<&'static str>) {
        let mut herdr = Screen {
            styled,
            plain,
            calls: Vec::new(),
        };
        let target = Target {
            name: "demo-nexus",
            pane: "w1:p1",
            kind: "claude",
        };
        let sent = send_prompt(&mut herdr, target, "tick", sending, Duration::ZERO);
        (sent, herdr.calls)
    }

    const EVERY_SENDING: [Sending; 3] =
        [Sending::Advisory, Sending::ToWorking, Sending::FirstBrief];

    #[test]
    fn a_free_box_is_read_once_and_the_prompt_is_the_very_next_call() {
        for sending in EVERY_SENDING {
            let (sent, calls) = send(Some(claude(&format!("{DIM}try it{OFF}"))), "", sending);
            assert!(sent.unwrap().screen.contains("❯\u{a0}try it"));
            assert_eq!(calls, ["styled read", "prompt"]);
        }
    }

    #[test]
    fn a_taken_box_gets_no_prompt_whoever_asks() {
        for sending in EVERY_SENDING {
            let (sent, calls) = send(Some(claude("a")), "", sending);
            let error = sent.unwrap_err();
            assert!(nothing_was_sent(&error), "{error}");
            assert!(error.to_string().contains(TYPING), "{error}");
            assert_eq!(calls, ["styled read"]);
        }
    }

    #[test]
    fn an_unknown_box_holds_back_all_but_the_first_brief() {
        for sending in [Sending::Advisory, Sending::ToWorking] {
            let (sent, calls) = send(Some("working on it".into()), "", sending);
            let error = sent.unwrap_err();
            assert!(nothing_was_sent(&error), "{error}");
            assert!(error.to_string().contains(UNREADABLE), "{error}");
            assert_eq!(calls, ["styled read"]);
        }
        let (sent, calls) = send(Some("working on it".into()), "", Sending::FirstBrief);
        assert!(sent.is_ok());
        assert_eq!(calls, ["styled read", "prompt"]);
    }

    /// A Herdr that cannot style its reply still lets a first brief through,
    /// on the plain read it always used.
    #[test]
    fn without_styling_only_the_first_brief_goes_out() {
        for sending in [Sending::Advisory, Sending::ToWorking] {
            let (sent, calls) = send(None, "❯ \n", sending);
            assert!(sent.is_err());
            assert_eq!(calls, ["styled read"]);
        }
        let (sent, calls) = send(None, "❯ \n", Sending::FirstBrief);
        assert!(sent.is_ok());
        assert_eq!(calls, ["styled read", "plain read", "prompt"]);
    }

    #[test]
    fn a_dialog_is_reported_as_a_dialog() {
        for sending in [Sending::Advisory, Sending::FirstBrief] {
            let trust = "Do you trust the files in this folder?".to_owned();
            let (sent, calls) = send(Some(trust), "", sending);
            let error = sent.unwrap_err();
            assert!(error.to_string().contains("trust dialog"), "{error}");
            assert!(!nothing_was_sent(&error));
            assert_eq!(calls, ["styled read"]);
        }
    }

    #[test]
    fn a_second_try_never_claims_that_nothing_was_sent() {
        for reason in [TYPING, UNREADABLE] {
            let held = attention("demo-nexus", "w1:p1", reason);
            assert!(nothing_was_sent(&held));
            let again = before_resend(held);
            assert!(!nothing_was_sent(&again));
            assert!(again.to_string().contains("not sent again"), "{again}");
        }
    }

    /// Return `None` for the second try's reasons and a pane whose brief was
    /// held back then is closed as an ordinary failed start.
    #[test]
    fn every_hold_for_the_input_line_is_recorded_as_one() {
        for reason in [TYPING, UNREADABLE] {
            let held = attention("demo-nexus", "w1:p1", reason);
            let first = held_start_reason(&held).unwrap();
            assert!(first.starts_with(mv_state::tasks::BRIEF_HELD), "{first}");
            assert!(first.contains("left open"), "{first}");
            assert_eq!(held_start_reason(&before_resend(held)), Some(first));
        }
        for other in [
            attention("demo-nexus", "w1:p1", "trust dialog"),
            RunnerError::Refused(TYPING.to_owned()),
        ] {
            assert_eq!(held_start_reason(&other), None, "{other}");
        }
    }

    /// Answer `true` for `Typed` and a later clean-up closes the pane with
    /// the text still in it; answer `false` for `Empty` and it never closes.
    #[test]
    fn a_held_pane_is_free_once_its_box_is_empty() {
        for occupied in [true, false] {
            for (kind, typed, empty) in [
                ("claude", claude("half a line"), claude("")),
                ("codex", codex("half a line"), codex("")),
            ] {
                assert!(!held_pane_is_free(Some(&typed), kind, occupied), "{kind}");
                assert!(held_pane_is_free(Some(&empty), kind, occupied), "{kind}");
            }
            assert!(!held_pane_is_free(None, "claude", occupied));
        }
        // No box on the screen: hidden while an agent is there, gone with it.
        assert!(!held_pane_is_free(Some("working on it"), "claude", true));
        assert!(held_pane_is_free(Some("host % "), "claude", false));
    }

    /// Skip stripping ANSI and styled composer/footer captures lose their
    /// background-work signal. Treat all vendors as unreadable and Codex's
    /// existing failed-read close behavior changes.
    #[test]
    fn finished_close_uses_styled_text_for_input_and_plain_text_for_background_work() {
        let claude =
            include_str!("../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt");
        let agy =
            include_str!("../../../tests/fixtures/stall-cause/agy-background-task-running.txt");
        for (kind, running, clear, expected) in [
            (
                "claude",
                claude,
                claude.replace(" · 1 shell", ""),
                FinishedPaneCheck::WaitingOnShell,
            ),
            (
                "antigravity",
                agy,
                include_str!("../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt")
                    .to_owned(),
                FinishedPaneCheck::WaitingOnTask,
            ),
        ] {
            let styled = running
                .replace("❯", "\u{1b}[36m❯\u{1b}[0m")
                .replace("1 shell", "\u{1b}[2m1 shell\u{1b}[0m")
                .replace("●", "\u{1b}[32m●\u{1b}[0m")
                .replace("1 task(s)", "1 \u{1b}[2mtask(s)\u{1b}[0m");
            assert!(crate::dispatch::pane_busy_with_background_work(
                kind, running
            ));
            assert!(
                !crate::dispatch::pane_busy_with_background_work(kind, &styled),
                "raw styled text is not reliable for {kind}"
            );
            assert_eq!(
                finished_pane_check(Some(&styled), kind, &[], false, true),
                expected
            );
            assert_eq!(
                finished_pane_check(Some(&clear), kind, &[], false, true),
                FinishedPaneCheck::Clear
            );
            for unreadable in [None, Some(""), Some("\u{1b}[0m")] {
                assert_eq!(
                    finished_pane_check(unreadable, kind, &[], false, true),
                    FinishedPaneCheck::Unreadable
                );
            }
        }
        assert_eq!(
            finished_pane_check(None, "codex", &[], false, true),
            FinishedPaneCheck::Clear
        );
        assert_eq!(
            finished_pane_check(Some(&codex("a draft")), "codex", &[], false, true),
            FinishedPaneCheck::HeldText
        );
        assert_eq!(
            finished_pane_check(
                Some(&codex("\u{1b}[2mTry another task\u{1b}[0m")),
                "codex",
                &[],
                false,
                true
            ),
            FinishedPaneCheck::Clear
        );
    }

    /// Finished screens already used by the input-line tests must keep only
    /// a person's draft. Treat a suggestion, queued output or our own brief
    /// as typed and this test leaves a worker's place occupied forever.
    #[test]
    fn finished_screens_release_suggestions_queued_output_and_the_runs_own_brief() {
        let briefs = [PROMPT.to_owned()];
        for (text, free) in [
            ("a follow-up draft", false),
            ("", true),
            ("\u{1b}[2mTry another sample task\u{1b}[0m", true),
            (PROMPT, true),
        ] {
            for (kind, screen) in every_vendor(text) {
                let queued = format!("Queued message (already sent): {PROMPT}\n\n{screen}");
                assert_eq!(
                    failed_start_pane_is_free(Some(&queued), kind, &briefs),
                    free,
                    "{kind}, {text:?}: only the current input box can hold a draft"
                );
            }
        }
        let followup = include_str!("../../../tests/fixtures/composer/claude-done-followup.txt");
        assert!(
            !failed_start_pane_is_free(Some(followup), "claude", &briefs),
            "the captured finished Claude pane holds a person's follow-up"
        );
        let hint = agy("Auto mode: edits & safe commands auto-approved (shift+tab to cycle)");
        assert!(failed_start_pane_is_free(
            Some(&hint),
            "antigravity",
            &briefs
        ));
        for text in ["", "\u{1b}[2mTry another sample task\u{1b}[0m"] {
            let footer = codex_drawn("Completed", &[text], &codex_footer());
            assert!(
                failed_start_pane_is_free(Some(&footer), "codex", &briefs),
                "a task title in the finished Codex footer must not hold its pane"
            );
        }
    }

    /// Card `20261230-b-bfa520`. Answer `true` for `Typed` and the pane closes
    /// with a person's text in it; answer `false` for an unknown box or a
    /// failed read, or drop `briefs`, and dead launches leave their panes.
    #[test]
    fn only_a_persons_text_keeps_the_pane_of_an_ordinary_failed_start() {
        let briefs = ["another brief".to_owned(), PROMPT.to_owned()];
        let behind = format!("{PROMPT} and also");
        for (text, briefs, free) in [
            ("half a line", &briefs[..], false),
            (behind.as_str(), &briefs[..], false),
            (PROMPT, &briefs[..0], false),
            (PROMPT, &briefs[..], true),
            ("", &briefs[..], true),
        ] {
            for (kind, screen) in every_vendor(text) {
                assert_eq!(
                    failed_start_pane_is_free(Some(&screen), kind, briefs),
                    free,
                    "{kind}: {text:?}"
                );
            }
        }
        for unknown in [Some("working on it"), Some("host % "), Some(""), None] {
            assert!(
                failed_start_pane_is_free(unknown, "claude", &briefs),
                "{unknown:?}"
            );
        }
    }
}
