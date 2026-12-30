//! What a pane's text means: dialogs, menus, start screens, idle prompts and the
//! composer. The readers here look at a pane and never send a key.

use mv_herdr::argv;

use super::{checked, Herdr, RunnerError, COMMAND_TIMEOUT};
use crate::blocking_prompt;

/// Python's `_DIALOG_MENU_MARKERS`, verbatim: the fixed vocabulary an open
/// `AskUserQuestion` picker's own footer shows, however Herdr classifies the
/// pane's `agent_status` (card `20261102-b-5b1325` — such a pane reads
/// `done`, not `blocked`, so the trust/approval needles in
/// [`attention_reason`] never catch it on their own).
pub const DIALOG_MENU_MARKERS: &[&str] = &[
    "enter to select",
    "esc to cancel",
    "enter confirm",
    "esc not now",
    "↑/↓ choose",
];

/// Python's `_DIALOG_MENU_TAIL_LINES`: only the pane's last few non-blank
/// lines are scanned, so a pane that merely scrolled past this vocabulary
/// earlier is not mistaken for one still parked on it.
const DIALOG_MENU_TAIL_LINES: usize = 6;

/// Whether `c` is a non-empty Unicode Braille pattern used by Antigravity's
/// live generating spinner (`⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏⣾⣽⣻⢿⡿⣟⣯⣷`, etc.).
fn is_braille_spinner(c: char) -> bool {
    ('\u{2801}'..='\u{28FF}').contains(&c)
}

/// Whether `line` is Antigravity's active progress/generating status line
/// above the composer — e.g. `⣾  Target scope ... 4s` (braille spinner
/// followed by status text) or a `Generating...` / `Generating…` line.
fn is_agy_generating_status_line(line: &str) -> bool {
    let trimmed = line.trim();
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if is_braille_spinner(first) {
        let rest = chars.as_str();
        return rest.starts_with(char::is_whitespace) && !rest.trim().is_empty();
    }
    let lower = trimmed.to_lowercase();
    let body = lower
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
        .trim_start();
    let rest_after_gen = body
        .strip_prefix("generating...")
        .or_else(|| body.strip_prefix("generating…"));
    if let Some(after) = rest_after_gen {
        let after = after.trim();
        return after.is_empty()
            || after
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, 's' | 'm' | 'h' | '(' | ')' | ' '));
    }
    false
}

/// Whether `line` is Antigravity's two-column generating footer row
/// (`esc to cancel                                  auto · Gemini 4 Neon · high · AI Credits: 2000`):
/// starts with `esc to cancel`, followed by a column gap (at least two
/// spaces) and right-hand session telemetry (separated by ` · ` or naming
/// `AI Credits:`), never a `·`-prefixed menu hint like
/// `Esc to cancel · ↑/↓ to navigate`.
fn is_agy_generating_footer_row(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    let Some(rest) = lower.strip_prefix("esc to cancel") else {
        return false;
    };
    if !rest.starts_with("  ") {
        return false;
    }
    let right = rest.trim_start();
    !right.is_empty()
        && !right.starts_with('·')
        && (right.contains(" · ") || right.contains("ai credits:"))
}

/// Whether an `esc to cancel` line in an Antigravity pane tail is the live
/// generating footer rather than a real interactive menu/dialog footer
/// (backlog `20261206-b-5d8b7b`).
fn is_agy_generating_cancel_line(line: &str, tail: &[&str]) -> bool {
    if is_agy_generating_footer_row(line) {
        return true;
    }
    let lower = line.trim().to_lowercase();
    let Some(rest) = lower.strip_prefix("esc to cancel") else {
        return false;
    };
    let footer_shaped = rest.is_empty() || {
        let right = rest.trim_start();
        rest.starts_with("  ")
            && !right.starts_with('·')
            && !right.contains("enter")
            && !right.contains("navigate")
            && !right.contains("select")
            && !right.contains("confirm")
    };
    footer_shaped
        && tail
            .iter()
            .any(|other| is_agy_generating_status_line(other))
}

/// Whether `text`'s last few non-blank lines show an open question-menu
/// footer — Python's `dialog_or_menu_reason` menu-tail scan
/// (`tasks.py:1884-1893`), vendor-aware for Antigravity (backlog
/// `20261206-b-5d8b7b`). `text` is already the candidate dialog region
/// (or a short stub with no turn-end/composer).
///
/// Antigravity 1.5.25 shows `esc to cancel` in its footer the whole time it
/// is generating; when `kind` is Antigravity (`"antigravity"` / `"agy"`),
/// ignore an `esc to cancel` line that matches Antigravity's generating
/// footer shape or pairs with a live spinner / `Generating...` line, while
/// still treating any real menu marker or non-generating `esc to cancel`
/// menu (and all other vendors' `esc to cancel` menus) as a menu.
fn menu_reason_for(text: &str, kind: &str) -> bool {
    let tail: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let start = tail.len().saturating_sub(DIALOG_MENU_TAIL_LINES);
    let tail = &tail[start..];
    if !is_antigravity_kind(kind) {
        let joined = tail.join("\n").to_lowercase();
        return DIALOG_MENU_MARKERS
            .iter()
            .any(|marker| joined.contains(marker));
    }
    tail.iter().any(|line| {
        let lower = line.to_lowercase();
        DIALOG_MENU_MARKERS.iter().any(|&marker| {
            if !lower.contains(marker) {
                return false;
            }
            if marker == "esc to cancel" {
                !is_agy_generating_cancel_line(line, tail)
            } else {
                true
            }
        })
    })
}

/// Whether `text`'s last few non-blank lines show an open question-menu
/// footer ([`DIALOG_MENU_MARKERS`]). `kind` is the vendor (`"antigravity"` /
/// `"agy"` suppress Antigravity's generating `esc to cancel` footer).
/// Read-only: never a reason to type into the pane.
pub fn pane_has_open_menu(text: &str, kind: &str) -> bool {
    menu_reason_for(text, kind)
}

#[cfg(test)]
fn menu_reason(text: &str) -> bool {
    menu_reason_for(text, "")
}

/// [`attention_reason`]'s reason for a folder/workspace trust dialog —
/// Claude's "Do you trust the files in this folder?", codex's "Trust this
/// folder?", grok's "Do you trust the contents of this directory? y/n".
/// [`is_trust_dialog`] keys off it.
pub(super) const TRUST_DIALOG: &str = "trust dialog";

/// [`RunnerError::NeedsAttention`] reason when an Antigravity pane never
/// accepted the dispatch brief after one retry (card `20261204-b-5c4414`).
/// [`is_brief_not_delivered`] and [`failed_to_start_reason`](super::failed_start::failed_to_start_reason) key off it.
pub(super) const BRIEF_NOT_DELIVERED: &str = "brief-not-delivered";

const TRUST_NEEDLES: &[&str] = &[
    "do you trust",
    // Grok Build 1.0.92's first-run dialog (card `20261122-b-1961a6`,
    // `tests/fixtures/sandbox-dialog/grok-trust-directory.txt`).
    // "do you trust" above already matches it; named on its own so a
    // rewording of that lead-in still lands here.
    "trust the contents of this directory",
    "trust this folder",
    "trust this workspace",
    "trust the files",
    "trust this directory",
    "trust project",
    "workspace trust",
];

const APPROVAL_NEEDLES: &[&str] = &[
    "permission required",
    "approve this",
    "allow this",
    "requires approval",
    "select an option",
    "choose an option",
    "would you like to proceed",
    "would you like to allow",
    "press enter to continue",
];

fn line_has_yn(lower: &str) -> bool {
    lower.contains("y/n") || lower.contains("yes/no")
}

fn line_is_numbered_option(line: &str) -> bool {
    let trimmed = line
        .trim_start()
        .trim_start_matches(['│', '┃', '›', '>', ' ']);
    let digits = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return false;
    }
    let after = &trimmed[digits..];
    after.starts_with('.') || after.starts_with(')') || after.starts_with(" (")
}

/// A dialog shape in `region`: a question line matching `needles` (the
/// stub captures used across this crate are the question line alone), or
/// a needle line plus a y/n / numbered-option line, never a bare
/// substring of prose. Grok's `… directory? y/n` is both on one line.
fn region_has_shaped_dialog(region: &str, needles: &[&str]) -> bool {
    let mut saw_question = false;
    let mut saw_needle = false;
    let mut saw_options = false;
    for line in region.lines() {
        let lower = line.to_lowercase();
        let has_needle = needles.iter().any(|needle| lower.contains(needle));
        if has_needle {
            saw_needle = true;
            if lower.contains('?') || line_has_yn(&lower) {
                saw_question = true;
            }
        }
        if line_has_yn(&lower) || line_is_numbered_option(line) {
            saw_options = true;
        }
    }
    saw_question || (saw_needle && saw_options)
}

/// Scan already-cut dialog-region text. Tests use this on the whole pane
/// as the revert check for card `20261122-b-8ad25a`.
fn attention_reason_in(region: &str, kind: &str) -> Option<&'static str> {
    if region_has_shaped_dialog(region, TRUST_NEEDLES) {
        Some(TRUST_DIALOG)
    } else if region_has_shaped_dialog(region, APPROVAL_NEEDLES) {
        Some("approval dialog or menu")
    } else if menu_reason_for(region, kind) {
        Some("menu")
    } else {
        None
    }
}

/// Vendor-aware [`attention_reason`]: suppresses Antigravity's generating
/// footer (`esc to cancel` alongside a spinner / `Generating...` line or
/// session telemetry row) when `kind` is `"antigravity"` or `"agy"`
/// (backlog `20261206-b-5d8b7b`), while preserving real Antigravity
/// dialogs/menus and every other vendor's `esc to cancel` menu detection.
pub fn attention_reason_for(text: &str, kind: &str) -> Option<&'static str> {
    attention_reason_in(blocking_prompt::dialog_region(text), kind)
}

/// Return a reason to leave the pane open for a human. Never send keystrokes
/// to trust/approval dialogs or an interactive menu. Only the
/// [`blocking_prompt::dialog_region`] is read, and only a dialog shape
/// matches — a report that merely mentions "Do you trust" above an idle
/// composer is not a live dialog (card `20261122-b-8ad25a`).
///
/// Callers that know the account's vendor `kind` should prefer
/// [`attention_reason_for`] so Antigravity's generating footer is not
/// misclassified as an interactive menu.
pub fn attention_reason(text: &str) -> Option<&'static str> {
    attention_reason_for(text, "")
}

/// The vendor-specific half of Python's `tasks.dialog_or_menu_reason`
/// (`tasks.py:1854-1894`): a billing, model-switch, sandbox-approval, or CLI
/// update dialog [`attention_reason`]'s own generic trust/approval wording
/// does not recognise. `kind` is `PreparedLaunch::kind` ("codex"/"claude"/
/// "grok"); same fail-open contract as [`blocking_prompt::classify_prompt`]
/// itself — an unrecognised `kind` or no matching shape yields `None`.
/// The menu-tail scan half of `dialog_or_menu_reason` lives in
/// [`attention_reason`] (via [`menu_reason`]) so every `visible` caller —
/// reseed, first prompt, heartbeat, sweep nudge — refuses an open
/// AskUserQuestion picker. `_codex_trust_prompt` is already covered by
/// [`attention_reason`]'s own "trust dialog" branch for every `kind`, not
/// just codex.
fn vendor_dialog_reason(text: &str, kind: &str) -> Option<String> {
    blocking_prompt::classify_prompt(text, kind).map(|prompt| format!("dialog ({})", prompt.rule))
}

/// Python's `tasks.dialog_or_menu_reason` (`tasks.py:1854-1894`): vendor
/// billing/model-switch/approval shapes first, then the generic
/// trust/approval/menu scan. A nudge (and any other "about to type into
/// this pane" caller) uses this *before* `agent prompt`, so a parked
/// dialog is never sent keystrokes.
pub fn dialog_or_menu_reason(text: &str, kind: &str) -> Option<String> {
    if let Some(reason) = vendor_dialog_reason(text, kind) {
        return Some(reason);
    }
    match attention_reason_for(text, kind) {
        Some("menu") => Some("menu".into()),
        Some(other) => Some(format!("dialog ({other})")),
        None => None,
    }
}

/// Usage-limit wording that, asked as a question or followed by options, is a
/// prompt [`blocking_prompt::classify_prompt`] has no exact shape for.
const USAGE_LIMIT_NEEDLES: &[&str] = &[
    "request increase",
    "limit to reset",
    "usage limit",
    "upgrade your plan",
    "buy more credits",
];

/// Wording only a sign-in screen shows. `tests/fixtures` has no capture of
/// one, so this list is not checked against a real screen. One phrase is
/// enough for [`human_dialog`], where it only keeps a failed start's pane open;
/// [`parked_prompt`] can meet the same words in a healthy pane's last answer
/// and needs a [`login_form`].
const LOGIN_NEEDLES: &[&str] = &[
    "select login method",
    "sign in with chatgpt",
    "sign in with google",
    "log in with google",
    "login with google",
    "finish signing in",
    "use the url below to sign in",
    "paste code here if prompted",
    "how would you like to authenticate",
    "waiting for authentication",
    "authentication required",
    "enter your api key",
    "please run /login",
];

/// Whether the last line of `text` is a shell waiting for a command, or for
/// the rest of one that was cut (`quote>`). A lone `>` is not counted: a
/// vendor's own input box can look the same.
fn at_shell_prompt(text: &str) -> bool {
    let Some(line) = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
    else {
        return false;
    };
    let cut = line.split_once('>').is_some_and(|(open, _)| {
        !open.trim().is_empty()
            && open
                .split_whitespace()
                .all(|word| matches!(word, "quote" | "dquote" | "bquote" | "cmdsubst" | "heredoc"))
    });
    cut || line == "%" || line.ends_with(" %") || line.ends_with('$')
}

/// [`blocking_prompt::classify_prompt`]'s exact captured shapes, named for the
/// operator. An empty `kind` tries every vendor.
fn classified_dialog(text: &str, kind: &str) -> Option<String> {
    let prompt = if kind.is_empty() {
        ["codex", "grok"]
            .into_iter()
            .find_map(|vendor| blocking_prompt::classify_prompt(text, vendor))
    } else {
        blocking_prompt::classify_prompt(text, kind)
    }?;
    Some(match prompt.rule.as_str() {
        rule if rule.ends_with("_limit_reached") => "usage-limit prompt".to_owned(),
        rule if rule.ends_with("_permission_request") => "permission dialog".to_owned(),
        "codex_model_switch_offer" => "model-switch prompt".to_owned(),
        "codex_cli_update_prompt" => "update prompt".to_owned(),
        rule => format!("prompt ({rule})"),
    })
}

/// The vendor dialog `text` shows waiting for a human, named for the
/// operator: a usage-limit, login, trust or permission prompt, or any other
/// dialog or menu [`dialog_or_menu_reason`] knows. `None` for a dead launch
/// pane: an empty one, a cut launch line, or a shell, even one with a dialog
/// left above its prompt by an agent that has since exited. An empty `kind`
/// tries every vendor.
pub fn human_dialog(text: &str, kind: &str) -> Option<String> {
    if at_shell_prompt(text) {
        return None;
    }
    if let Some(prompt) = classified_dialog(text, kind) {
        return Some(prompt);
    }
    let region = blocking_prompt::dialog_region(text);
    if region_has_shaped_dialog(region, USAGE_LIMIT_NEEDLES) {
        return Some("usage-limit prompt".to_owned());
    }
    let lower = region.to_lowercase();
    if LOGIN_NEEDLES.iter().any(|needle| lower.contains(needle)) {
        return Some("login prompt".to_owned());
    }
    attention_reason_for(text, kind).map(str::to_owned)
}

/// [`parked_prompt`]'s name for a question menu.
pub const PICKER_PROMPT: &str = "picker";

/// Whether `row` starts with a menu's cursor.
fn has_menu_cursor(row: &str) -> bool {
    row.trim_start_matches(['│', '┃', ' '])
        .starts_with(['❯', '›', '>'])
}

/// The row a menu starts at: the last option numbered 1, else, for a menu
/// without numbers, the first row with a cursor.
fn menu_start(rows: &[&str]) -> Option<usize> {
    let first_option = |row: &&str| {
        row.trim_start_matches(['│', '┃', '❯', '›', '>', ' '])
            .strip_prefix('1')
            .is_some_and(|rest| rest.starts_with(['.', ')']))
    };
    rows.iter()
        .rposition(first_option)
        .or_else(|| rows.iter().position(|row| has_menu_cursor(row)))
}

/// Whether `row` is a key hint under a menu, not a sentence.
fn is_key_hint(row: &str) -> bool {
    let lower = row.trim().to_lowercase();
    ["press enter to continue", "press enter to confirm"]
        .iter()
        .any(|hint| lower.starts_with(hint))
        // Grok's two footer rows.
        || ["↑/↓ navigate", "tab:next "]
            .iter()
            .chain(DIALOG_MENU_MARKERS)
            .any(|marker| lower.contains(marker))
}

/// The rows of `text`'s dialog region that are not blank, not even inside a
/// box's borders.
fn dialog_rows(text: &str) -> Vec<&str> {
    blocking_prompt::dialog_region(text)
        .lines()
        .filter(|line| !line.replace(['│', '┃'], " ").trim().is_empty())
        .collect()
}

/// Whether the option at `rows[last]` is at the bottom of the pane: under it
/// there are only its own description, indented past its start, and key hints.
fn is_last_on_screen(rows: &[&str], last: usize) -> bool {
    let option = rows[last].chars().position(char::is_alphanumeric);
    rows[last + 1..].iter().all(|row| {
        let text = row.chars().position(|c| !matches!(c, '│' | '┃' | ' '));
        is_key_hint(row) || (text > option && !has_menu_cursor(row))
    })
}

/// Whether the last numbered option in `rows` is at the bottom of the pane.
/// For a screen its wording already identifies: Grok numbers its options
/// without a dot and shows no cursor, so [`is_live_menu`] misses them.
fn options_end_pane(rows: &[&str]) -> bool {
    let is_option = |row: &&str| {
        let row = row.trim_start_matches(['│', '┃', '❯', '›', '>', ' ']);
        let rest = row.trim_start_matches(|c: char| c.is_ascii_digit());
        rest.len() < row.len() && rest.starts_with(['.', ')', ' '])
    };
    rows.iter()
        .rposition(is_option)
        .is_some_and(|last| is_last_on_screen(rows, last))
}

/// Whether `menu` (non-blank rows from [`menu_start`] on) is the numbered menu
/// the pane is on now: it has a cursor, and its last option is at the bottom.
/// A menu quoted in an answer has more text, or an input box, below it.
fn is_live_menu(menu: &[&str]) -> bool {
    let is_option =
        |row: &&str| line_is_numbered_option(row.trim_start_matches(['│', '┃', '❯', ' ']));
    let Some(last) = menu.iter().rposition(is_option) else {
        return false;
    };
    menu.iter()
        .any(|row| is_option(row) && has_menu_cursor(row))
        && is_last_on_screen(menu, last)
}

/// Whether `rows` end in Grok's weekly-limit menu as a live pane draws it,
/// `1 (○) Upgrade tier`. [`classified_dialog`] knows only its plain form.
fn grok_limit_menu(rows: &[&str]) -> bool {
    let shows = |start: &str| {
        rows.iter().any(|row| {
            row.trim_start_matches(['│', '┃', ' '])
                .to_lowercase()
                .starts_with(start)
        })
    };
    shows("you hit your weekly limit.") && shows("2 (○) buy more credits") && options_end_pane(rows)
}

/// Whether `rows` end in a folder-trust screen without numbered options:
/// Grok's y/n question, or Antigravity's two answers.
fn unnumbered_trust_screen(rows: &[&str]) -> bool {
    let find = |start: &str| {
        rows.iter()
            .rposition(|row| row.trim().to_lowercase().starts_with(start))
    };
    let grok = find("do you trust the contents of this directory?").is_some()
        && rows
            .last()
            .is_some_and(|row| row.trim().to_lowercase().starts_with("y:trust"));
    let antigravity = find("> yes, i trust this folder").is_some_and(|yes| {
        find("no, i don't trust this folder")
            .is_some_and(|no| no == yes + 1 && is_last_on_screen(rows, no))
    });
    grok || antigravity
}

/// Whether `rows` (the non-blank rows of the dialog region) end in a vendor's
/// own sign-in screen: the `Select login method` menu, Codex's sign-in menu,
/// or Claude's request for the browser's code.
fn login_form(rows: &[&str]) -> bool {
    let lower = |row: &str| row.trim().to_lowercase();
    let asks_for_code = rows
        .iter()
        .rev()
        .find(|row| !is_key_hint(row))
        .is_some_and(|row| lower(row).starts_with("paste code here if prompted"))
        && rows
            .iter()
            .any(|row| lower(row).contains("use the url below to sign in"));
    let menu = menu_start(rows).is_some_and(|start| {
        let (above, menu) = rows.split_at(start);
        let titled = above
            .last()
            .is_some_and(|row| lower(row).trim_end_matches(':') == "select login method");
        let codex = lower(menu[0]).ends_with("1. sign in with chatgpt")
            && menu
                .iter()
                .any(|row| lower(row).contains("provide your own api key"));
        (titled || codex) && is_live_menu(menu)
    });
    asks_for_code || menu
}

/// The prompt `text` shows when it carries a vendor's own marks, so that it
/// cannot be a decision picker with similar wording: a [`login_form`], or a
/// live usage, trust or permission menu whose options or key hints are the
/// vendor's. [`classified_dialog`] has the exact captured shapes.
fn vendor_prompt(rows: &[&str], kind: &str) -> Option<&'static str> {
    if login_form(rows) {
        return Some("login prompt");
    }
    if unnumbered_trust_screen(rows) {
        return Some(TRUST_DIALOG);
    }
    if grok_limit_menu(rows) {
        return Some("usage-limit prompt");
    }
    let (above, menu) = rows.split_at(menu_start(rows)?);
    if !is_live_menu(menu) {
        return None;
    }
    let menu = menu
        .iter()
        .flat_map(|row| row.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let offers = |marks: &[&str]| marks.iter().any(|mark| menu.contains(mark));
    let asks = |questions: &[&str]| {
        above.iter().any(|row| {
            let row = row.trim_start_matches(['│', '┃', ' ']).to_lowercase();
            questions.iter().any(|question| row.starts_with(question))
        })
    };
    if offers(&["stop and wait for limit to reset"]) {
        return Some("usage-limit prompt");
    }
    if offers(&["yes, i trust this folder"])
        || (asks(&["do you trust the ", "trust this folder?"])
            && offers(&["trust and continue", "no, exit", "no, quit"]))
    {
        return Some(TRUST_DIALOG);
    }
    let permission = match kind {
        "claude" => {
            asks(CLAUDE_PERMISSION_NEEDLES)
                && offers(&[
                    "tab to amend",
                    "yes, and don't ask again",
                    "tell claude what to do differently",
                ])
        }
        "codex" => {
            asks(CODEX_PERMISSION_NEEDLES)
                && offers(&[
                    "yes, grant these permissions",
                    "yes, and don't ask again",
                    "tell codex what to do differently",
                ])
        }
        _ => false,
    };
    permission.then_some("permission dialog")
}

/// The kind of prompt a Nexus pane is parked on, never its text. Only a prompt
/// at the bottom of the pane counts: wording alone, or a prompt quoted above
/// more text or an input box, is an ordinary answer. A screen with a vendor's
/// own marks is that vendor's prompt. Any other menu is a [`PICKER_PROMPT`],
/// even one worded like a permission or usage question, so that a decision
/// picker keeps its detailed report. `None` for a shell and for any screen
/// with no prompt.
pub fn parked_prompt(text: &str, kind: &str) -> Option<String> {
    if at_shell_prompt(text) {
        return None;
    }
    let rows = dialog_rows(text);
    let classified = classified_dialog(text, kind);
    if classified.is_some() && options_end_pane(&rows) {
        return classified;
    }
    if let Some(prompt) = vendor_prompt(&rows, kind) {
        return Some(prompt.to_owned());
    }
    let region = blocking_prompt::dialog_region(text);
    let open_menu =
        menu_reason_for(region, kind) && rows.last().is_some_and(|row| is_key_hint(row));
    // A menu whose footer is not drawn yet counts only when it asks for something.
    let asks = || {
        region_has_shaped_dialog(region, USAGE_LIMIT_NEEDLES)
            || attention_reason_for(text, kind).is_some()
            || start_screen(text, kind) == Some(StartScreen::Permission)
    };
    let live_menu = || menu_start(&rows).is_some_and(|start| is_live_menu(&rows[start..]));
    (open_menu || (asks() && live_menu())).then(|| PICKER_PROMPT.to_owned())
}

/// Whether `error` is a pane parked on a folder/workspace trust dialog,
/// whichever read caught it: [`visible`]'s bare [`TRUST_DIALOG`] or
/// [`dialog_or_menu_reason`]'s `dialog (trust dialog)`. Card
/// `20261122-b-1961a6`: such a pane is waiting on one human keypress, not
/// failed — the agent is alive behind it — so a dispatch waits for it to
/// clear ([`wait_for_trust_dialog_to_clear`](super::waits::wait_for_trust_dialog_to_clear)) and re-delivers its brief,
/// and [`finalize_dispatch_attempt`](super::failed_start::finalize_dispatch_attempt) never records it `failed-to-start`
/// while the dialog is still up.
pub(super) fn is_trust_dialog(error: &RunnerError) -> bool {
    matches!(
        error,
        RunnerError::NeedsAttention { reason, .. }
            if reason == TRUST_DIALOG || reason == &format!("dialog ({TRUST_DIALOG})")
    )
}

/// A screen a starting agent waits at until a human answers it. The start
/// check counts a pane showing one as still starting
/// ([`wait_at_start_screen`](super::waits::wait_at_start_screen)). Recognition only: nothing here answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StartScreen {
    FolderTrust,
    Permission,
}

impl StartScreen {
    /// The `<screen>` in the dispatch output's `waiting at <screen>`.
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::FolderTrust => "folder-trust screen",
            Self::Permission => "permission prompt",
        }
    }

    /// The [`RunnerError::NeedsAttention`] reason for a pane showing it.
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::FolderTrust => TRUST_DIALOG,
            Self::Permission => "approval dialog or menu",
        }
    }
}

/// Claude Code's permission questions: a shell command, a new file, an
/// edit, and a network connection out of its sandbox.
const CLAUDE_PERMISSION_NEEDLES: &[&str] = &[
    "do you want to proceed?",
    "do you want to create ",
    "do you want to make this edit",
    "do you want to allow this connection",
];

/// Codex's approval questions, from its TUI's `approval_overlay.rs`.
const CODEX_PERMISSION_NEEDLES: &[&str] = &[
    "would you like to run the following command?",
    "would you like to make the following edits?",
    "would you like to grant these permissions?",
    "do you want to approve network access to",
];

/// The folder-trust or permission screen `text` shows for vendor `kind`, if
/// any. Narrower than [`dialog_or_menu_reason`] on purpose: a billing,
/// update or model-switch dialog, or a question menu, is not a start screen
/// and fails the start check at once, as it always has. A permission
/// question counts only when numbered options show with it.
pub(super) fn start_screen(text: &str, kind: &str) -> Option<StartScreen> {
    if attention_reason_for(text, kind) == Some(TRUST_DIALOG) {
        return Some(StartScreen::FolderTrust);
    }
    let asks = |needles: &[&str]| {
        let region = blocking_prompt::dialog_region(text);
        let lower = region.to_lowercase();
        needles.iter().any(|needle| lower.contains(needle))
            && region.lines().any(line_is_numbered_option)
    };
    let permission = match kind {
        "claude" => asks(CLAUDE_PERMISSION_NEEDLES),
        "codex" => asks(CODEX_PERMISSION_NEEDLES),
        // Grok's tool approval has no question line, only its options.
        "grok" => blocking_prompt::classify_prompt(text, kind)
            .is_some_and(|prompt| prompt.rule == "grok_sandbox_permission_request"),
        _ => false,
    };
    permission.then_some(StartScreen::Permission)
}

/// [`start_screen`] on a fresh read of `pane`; an unreadable pane shows none.
pub(super) fn start_screen_in_pane(
    herdr: &mut impl Herdr,
    pane: &str,
    kind: &str,
) -> Option<StartScreen> {
    start_screen(&read_for_classification(herdr, pane)?, kind)
}

pub(super) fn is_brief_not_delivered(error: &RunnerError) -> bool {
    matches!(
        error,
        RunnerError::NeedsAttention { reason, .. } if reason == BRIEF_NOT_DELIVERED
    )
}

pub(crate) fn is_antigravity_kind(kind: &str) -> bool {
    matches!(kind, "antigravity" | "agy")
}

/// Antigravity shows a lone `>` composer, `> Auto mode` on one line, or
/// the idle footer's `? for shortcuts` and `Auto mode` lines. Require
/// markers at the start of their lines, whitespace before the inline mode
/// label, and whitespace or a colon after it so prose is not readiness
/// evidence. [`visible`] refuses
/// dialogs first.
pub(super) fn agy_idle_prompt_visible(text: &str) -> bool {
    let mut shortcuts = false;
    let mut auto_mode = false;
    for line in text.lines().map(str::trim) {
        if line == ">" {
            return true;
        }
        if line.strip_prefix('>').is_some_and(|rest| {
            rest.starts_with(char::is_whitespace)
                && rest
                    .trim_start()
                    .strip_prefix("Auto mode")
                    .is_some_and(|hint| {
                        hint.is_empty()
                            || hint.starts_with(char::is_whitespace)
                            || hint.starts_with(':')
                    })
        }) {
            return true;
        }
        shortcuts |= line.starts_with("? for shortcuts");
        let mode_line = line.strip_prefix("> ").unwrap_or(line);
        auto_mode |= mode_line == "Auto mode"
            || mode_line.starts_with("Auto mode ")
            || mode_line.starts_with("Auto mode:");
    }
    shortcuts && auto_mode
}

/// Whether `prompt` actually reached the pane — wrapping and box-drawing
/// stripped, same as [`prompt_still_in_composer`], but over the whole
/// screen: an accepted brief may sit in the composer *or* have already
/// scrolled into the turn.
pub(super) fn agy_prompt_accepted(text: &str, prompt: &str) -> bool {
    let haystack = strip_composer_noise(text);
    haystack.contains(&strip_composer_noise(prompt))
        || haystack.contains(&strip_composer_noise(distinctive_tail(prompt)))
}

pub(super) fn update_screen(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "update available",
        "updating codex",
        "update codex",
        "new version of codex",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(crate) fn attention(agent: &str, pane: &str, reason: impl Into<String>) -> RunnerError {
    RunnerError::NeedsAttention {
        agent: agent.into(),
        pane: pane.into(),
        reason: reason.into(),
    }
}

/// `pub(crate)` (card `20261102-b-b4ede0`) so `crate::sweep_nudges` can
/// reuse this exact dialog-or-unreadable gate — the same read, the same
/// [`attention_reason_for`] classification — before it ever sends a canned
/// nudge into a pane, rather than re-deriving a second copy of it.
pub(crate) fn visible(
    herdr: &mut impl Herdr,
    agent: &str,
    pane: &str,
    kind: &str,
) -> Result<String, RunnerError> {
    let result = checked(
        herdr,
        argv::pane_read(pane, Some("visible"), None),
        COMMAND_TIMEOUT,
    )?;
    if let Some(reason) = attention_reason_for(&result.stdout, kind) {
        return Err(attention(agent, pane, reason));
    }
    if result.stdout.trim().is_empty() {
        return Err(RunnerError::Refused("pane is unreadable".into()));
    }
    Ok(result.stdout)
}

/// Refuse a first prompt until the pane is clear of a billing, model-switch,
/// or other vendor dialog [`visible`]'s own generic trust/approval check
/// does not recognise. Python's `_wait_for_prompt_pane` (`runner.py:3607-
/// 3651`), minus its own retry loop: by the time this runs, [`wait_ready`](super::wait_ready)
/// has already retried/waited for a readable pane Herdr itself reports
/// ready, so this is one more read rather than a second poll loop. Only
/// called from [`dispatch`](super::dispatch)'s own first-prompt path — Python's own call
/// site is just as singular (`_start_agent`'s caller, never `_prompt_once`'s
/// own mid-retry dialog check, which has no equivalent here; see
/// [`deliver_prompt_to`](super::deliver_prompt_to)'s doc comment).
pub(super) fn refuse_if_parked_on_dialog(
    herdr: &mut impl Herdr,
    agent: &str,
    pane: &str,
    kind: &str,
) -> Result<(), RunnerError> {
    let text = visible(herdr, agent, pane, kind)?;
    if let Some(reason) = vendor_dialog_reason(&text, kind) {
        return Err(attention(agent, pane, reason));
    }
    Ok(())
}

/// A plain, best-effort pane read for breaker classification, mirroring
/// `_maybe_trip_breaker`'s own `herdr.agent_read` (`runner.py:3061-3071`): a
/// read failure or empty text is "nothing to classify", not a dispatch
/// failure in its own right, so this returns `None` rather than propagating
/// a [`RunnerError`] — the caller already has its own dispatch error to
/// report and must not have it replaced by a diagnostic read's own failure.
pub(super) fn read_for_classification(herdr: &mut impl Herdr, pane: &str) -> Option<String> {
    let result = checked(
        herdr,
        argv::pane_read(pane, Some("visible"), None),
        COMMAND_TIMEOUT,
    )
    .ok()?;
    (!result.stdout.trim().is_empty()).then_some(result.stdout)
}

/// The glyph each supported `kind`'s own idle composer opens a line with.
/// `codex` draws `›`; `claude` and `grok` both draw `❯` — confirmed for
/// grok against its own bordered composer in
/// `tests/fixtures/rate-limit/grok-weekly-quota-remaining.txt`, where a
/// lone `❯` sits inside the input box. Any other/unrecognised `kind`
/// falls back to the same `❯`, the majority shape — `PreparedLaunch::kind`
/// only ever carries one of the three above in practice.
pub(crate) fn composer_marker(kind: &str) -> &'static str {
    match kind {
        "codex" => "›",
        _ => "❯",
    }
}

/// The last `COMPOSER_TAIL_CHARS` characters of `prompt`, char-boundary
/// safe. `prompt` is a single line with no newlines of its own to anchor
/// a line-based match, so when a composer's finite height has scrolled
/// its opening line out of view, this distinctive tail — it always ends
/// in three real, backtick-quoted file paths — is what's left to look
/// for.
const COMPOSER_TAIL_CHARS: usize = 48;

pub(crate) fn distinctive_tail(prompt: &str) -> &str {
    match prompt.char_indices().rev().nth(COMPOSER_TAIL_CHARS - 1) {
        Some((at, _)) => &prompt[at..],
        None => prompt,
    }
}

/// Below this length, [`nudge_stuck_composer`](super::delivery::nudge_stuck_composer) never presses the bare
/// Enter it would otherwise offer a stuck composer — no matter what a
/// fresh read shows. `distinctive_tail` above leans on a long prompt
/// always ending in three real, backtick-quoted file paths: nothing else
/// would coincidentally reproduce that, so a composer-text match is
/// trustworthy evidence the prompt is still sitting there, unsubmitted.
/// A short prompt carries no such distinctive content, and Claude Code
/// can offer a ghost (inline, not-yet-accepted) suggestion at a fresh
/// idle composer that repeats a just-run short nudge verbatim (card
/// `20261106-b-e08cef`) — that reads, in the composer's own region,
/// exactly like the same nudge still sitting there unsubmitted, and pane
/// text alone cannot tell the two apart. Reusing `COMPOSER_TAIL_CHARS` as
/// the cutoff ties the two together: the same length below which a
/// composer match stops being distinctive is where it stops being
/// trustworthy enough to act on, too. Below it, a genuinely stuck short
/// paste is left unresolved rather than risk re-submitting a nudge that
/// already ran.
pub(super) const GHOST_ECHO_RISK_CHARS: usize = COMPOSER_TAIL_CHARS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ComposerState {
    HoldsPrompt,
    Clear,
    Unknown,
}

fn has_paste_placeholder(region: &str) -> bool {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    region.split("[Pastedtext#").skip(1).any(|tail| {
        let Some((paste, _)) = tail.split_once(']') else {
            return false;
        };
        match paste.split_once('+') {
            None => digits(paste),
            Some((id, lines)) => digits(id) && lines.strip_suffix("lines").is_some_and(digits),
        }
    })
}

pub(super) fn composer_has_paste_placeholder(text: &str, kind: &str) -> bool {
    text.rfind(composer_marker(kind))
        .is_some_and(|start| has_paste_placeholder(&strip_composer_noise(&text[start..])))
}

/// Composer-specific evidence that `prompt` has not yet been submitted:
/// not "appears anywhere in the pane" but "appears in the input-box
/// region" — the pane's own text from the *last* occurrence of `kind`'s
/// own composer marker onward. Reviewer HOLD `20261106-reviewer-731eab`:
/// a brief retained in scrollback after a real submission still satisfies
/// a whole-pane `contains`, so the one bare Enter below it unlocks can
/// land on whatever the agent's *next* turn shows at its own fresh
/// prompt — including editor ghost text. Scrollback sits *above* the
/// pane's last marker, never after it, so it is excluded by construction
/// once the search starts there instead of at byte 0.
///
/// No marker means unknown, not clear. A collapsed paste placeholder is
/// evidence for a long prompt only when none was present just before this
/// send. Otherwise it may be a human's draft and also reads as unknown.
/// Callers without a before-send reading must pass `true` for that guard.
///
/// Card `20261109-b-620eeb`: claude's own composer (like grok's, both
/// drawing the shared `❯` marker — see `composer_marker`) is boxed, not
/// the bare unbounded line codex's own `›` composer is. A prompt long
/// enough to wrap — every dispatch brief is, by construction of three
/// backtick-quoted paths, several of them longer than a realistic box's
/// own inner width on their own — lands across several of that box's own
/// rows, each one broken from the last by a real line break *and* a `│`
/// border character, landing wherever the box's own fixed width falls,
/// not only at one of the brief's own spaces. A literal `contains` over
/// that region never matches a wrapped brief at all, so a lane dispatched
/// to claude could have its prompt accepted as "submitted" while still
/// sitting, unsubmitted, in its own composer.
/// [`strip_composer_noise`] drops the border and every wrap-inserted line
/// break — never replacing either with a space, since a hard wrap lands
/// wherever the box's own width runs out, including mid-path, not only at
/// an original space — from both sides before they are compared, so the
/// match still finds the brief regardless of where the box happened to
/// break it.
pub(crate) fn prompt_still_in_composer(
    text: &str,
    prompt: &str,
    kind: &str,
    placeholder_before_send: bool,
) -> ComposerState {
    let Some(start) = text.rfind(composer_marker(kind)) else {
        return ComposerState::Unknown;
    };
    let region = strip_composer_noise(&text[start..]);
    if prompt.chars().count() >= GHOST_ECHO_RISK_CHARS && has_paste_placeholder(&region) {
        return if placeholder_before_send {
            ComposerState::Unknown
        } else {
            ComposerState::HoldsPrompt
        };
    }
    if region.contains(&strip_composer_noise(prompt))
        || region.contains(&strip_composer_noise(distinctive_tail(prompt)))
    {
        ComposerState::HoldsPrompt
    } else {
        ComposerState::Clear
    }
}

/// Drops a composer's own box-drawing border (`│╭╮╰╯─`) and all
/// whitespace, including every line break a box's own word- or
/// character-wrap inserts partway through a dispatch prompt (see
/// [`deliver_prompt`](super::delivery::deliver_prompt)) — never replacing a dropped break with a space,
/// since a hard wrap can land mid-path, not only at one of the prompt's
/// own spaces, and inserting one there would corrupt the very match this
/// exists to make possible. Dropping real spaces on both sides of a
/// comparison is harmless: [`prompt_still_in_composer`] applies this to
/// `prompt`/`distinctive_tail(prompt)` exactly the same way, so whatever
/// whitespace either side loses, it loses identically. A no-op on codex's
/// own unbounded, unbordered composer line, which already has neither.
///
/// The paths in a prompt get one spelling on Windows: an earlier version typed
/// them with both separators, and such a prompt can still sit in a box.
pub(crate) fn strip_composer_noise(text: &str) -> String {
    mv_core::path::one_spelling(text)
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '│' | '╭' | '╮' | '╰' | '╯' | '─'))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::runner::orchestration::dispatch;
    #[cfg(unix)]
    use crate::runner::test_support::{agy_fixture, timing};
    use crate::runner::test_support::{
        boxed_composer, AGY_1_5_25_IDLE, AGY_GENERATING, AGY_IDLE, AGY_INLINE_AUTO_MODE, AGY_MENU,
        AGY_MENU_ESC_ONLY, AGY_STARTUP_FOOTER, AGY_TRUST, CODEX_APPROVAL, CODEX_EXHAUSTED,
        CODEX_MODEL_SWITCH, CODEX_TRUST, GROK_APPROVAL, GROK_EXHAUSTED, GROK_TRUST, START_SCREENS,
    };

    #[test]
    fn a_parked_prompt_is_named_by_kind_and_a_question_picker_is_always_a_picker() {
        let picker =
            include_str!("../../../../tests/fixtures/sandbox-dialog/ask-user-question-menu.txt");
        let about_limits = picker.replace("ship first?", "ship after the usage limit resets?");
        for (kind, screen, expected) in [
            (
                "claude",
                include_str!(
                    "../../../../tests/fixtures/sandbox-dialog/claude-command-permission.txt"
                ),
                Some("permission dialog"),
            ),
            (
                "codex",
                include_str!(
                    "../../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt"
                ),
                Some("permission dialog"),
            ),
            (
                "claude",
                include_str!("../../../../tests/fixtures/sandbox-dialog/claude-folder-trust.txt"),
                Some("trust dialog"),
            ),
            (
                "codex",
                include_str!("../../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt"),
                Some("update prompt"),
            ),
            (
                "claude",
                "Select login method:\n\n❯ 1. Claude account with subscription\n  \
                 2. Anthropic Console account\n",
                Some("login prompt"),
            ),
            ("codex", CODEX_TRUST, Some("trust dialog")),
            ("grok", GROK_TRUST, Some("trust dialog")),
            ("antigravity", AGY_TRUST, Some("trust dialog")),
            ("grok", GROK_APPROVAL, Some("permission dialog")),
            ("codex", CODEX_MODEL_SWITCH, Some("model-switch prompt")),
            ("codex", CODEX_EXHAUSTED, Some("usage-limit prompt")),
            ("grok", GROK_EXHAUSTED, Some("usage-limit prompt")),
            (
                "grok",
                include_str!(
                    "../../../../tests/fixtures/rate-limit/grok-weekly-limit-live-pane.txt"
                ),
                Some("usage-limit prompt"),
            ),
            // Its last option wraps.
            (
                "codex",
                "Would you like to make the following edits?\n\n› 1. Yes, proceed (y)\n  \
                 2. No, and tell Codex what to do differently\n     (esc)\n",
                Some("permission dialog"),
            ),
            ("claude", picker, Some(PICKER_PROMPT)),
            ("claude", about_limits.as_str(), Some(PICKER_PROMPT)),
            // Its footer is not drawn yet.
            (
                "claude",
                "Do you want to proceed?\n❯ 1. Ship now\n  2. Wait\n",
                Some(PICKER_PROMPT),
            ),
            ("claude", CLAUDE_IDLE_TRUST_PROSE, None),
            (
                "claude",
                "Select login method:\nagent@host sandbox % \n",
                None,
            ),
        ] {
            assert_eq!(
                parked_prompt(screen, kind).as_deref(),
                expected,
                "{kind}: {screen}"
            );
        }
    }

    /// Task `20261229-builder-246584`: a vendor's own sign-in screen at the
    /// bottom of the pane is a login prompt; the same words, or the same
    /// screen with an answer's text or an input box under it, are not.
    #[test]
    fn only_a_vendors_own_sign_in_screen_is_a_parked_login_prompt() {
        // Revert mutation: match any of `LOGIN_NEEDLES` in `parked_prompt`
        // (the quotes), or drop `login_form` from `vendor_prompt` (the forms).
        const CLAUDE_MENU: &str = "Select login method:\n\n\
            ❯ 1. Claude account with subscription · Pro, Max, Team, or\n     Enterprise\n\n  \
            2. Anthropic Console account · API usage billing\n     Billed by use\n";
        const CODEX_MENU: &str = "Welcome to Codex\n\n\
            > 1. Sign in with ChatGPT\n     Usage included with paid plans\n\n  \
            2. Provide your own API key\n     Pay for what you use\n";
        const CLAUDE_CODE: &str = "Browser didn't open? Use the url below to sign in\n\n\
            https://example.com/oauth\n\nPaste code here if prompted >\n";
        for form in [CLAUDE_MENU, CODEX_MENU, CLAUDE_CODE] {
            for hint in ["", "\n  Press enter to continue\n", "\n Esc to cancel\n"] {
                let screen = format!("⏺ An earlier answer.\n\n{form}{hint}");
                for kind in ["claude", "codex", "grok", "antigravity"] {
                    assert_eq!(
                        parked_prompt(&screen, kind).as_deref(),
                        Some("login prompt"),
                        "{kind}: {screen}"
                    );
                }
            }
            for below in ["I left it for you.\n", ">\n────────\n", "> \n"] {
                let screen = format!("⏺ The pane shows:\n\n{form}\n{below}");
                for kind in ["claude", "codex", "grok", "antigravity"] {
                    assert_eq!(parked_prompt(&screen, kind), None, "{kind}: {screen}");
                }
            }
        }
        for needle in LOGIN_NEEDLES {
            let screen = format!("⏺ The pane said \"{needle}\". Shall I retry?\n  1. Yes\n");
            assert_eq!(parked_prompt(&screen, "claude"), None, "{screen}");
            // A failed start's pane is still kept on the words alone.
            assert_eq!(
                human_dialog(&screen, "claude").as_deref(),
                Some("login prompt"),
                "{screen}"
            );
        }
    }

    /// Task `20261229-builder-22ba82`: a real prompt quoted above an answer's
    /// text or an input box is not one the pane is parked on, for any vendor.
    #[test]
    fn a_quoted_vendor_prompt_is_not_a_parked_prompt() {
        // Revert mutation: drop `options_end_pane`, `is_live_menu`
        // or `unnumbered_trust_screen`'s bottom check, or `open_menu`'s last
        // row check.
        for screen in [
            include_str!("../../../../tests/fixtures/sandbox-dialog/claude-command-permission.txt"),
            include_str!("../../../../tests/fixtures/sandbox-dialog/claude-folder-trust.txt"),
            include_str!("../../../../tests/fixtures/sandbox-dialog/ask-user-question-menu.txt"),
            include_str!("../../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt"),
            CODEX_TRUST,
            CODEX_APPROVAL,
            CODEX_MODEL_SWITCH,
            CODEX_EXHAUSTED,
            GROK_TRUST,
            GROK_APPROVAL,
            GROK_EXHAUSTED,
            include_str!("../../../../tests/fixtures/rate-limit/grok-weekly-limit-live-pane.txt"),
            AGY_TRUST,
            "What do you want to do?\n\n❯ 1. Stop and wait for limit to reset\n  \
             2. Upgrade your plan\n\nEnter to confirm · Esc to cancel\n",
        ] {
            for below in ["I left it for you.\n", ">\n────────\n", "│ > │\n"] {
                let screen = format!("⏺ The pane shows:\n\n{screen}\n{below}");
                for kind in ["claude", "codex", "grok", "antigravity"] {
                    assert_eq!(parked_prompt(&screen, kind), None, "{kind}: {screen}");
                }
            }
        }
    }

    #[test]
    fn each_vendors_trust_and_permission_screens_are_start_screens() {
        for (kind, text, screen) in START_SCREENS {
            assert_eq!(start_screen(text, kind), Some(*screen), "{kind}: {text}");
        }
        for (kind, question) in [
            ("claude", "Do you want to create notes.md?"),
            ("claude", "Do you want to make this edit to notes.md?"),
            ("claude", "Do you want to allow this connection?"),
            ("codex", "Would you like to make the following edits?"),
            ("codex", "Would you like to grant these permissions?"),
            (
                "codex",
                "Do you want to approve network access to \"example.com\"?",
            ),
        ] {
            let text = format!("{question}\n\n  1. Yes\n  2. No\n");
            assert_eq!(
                start_screen(&text, kind),
                Some(StartScreen::Permission),
                "{text}"
            );
            assert_eq!(
                start_screen(question, kind),
                None,
                "a question with no options is prose: {question}"
            );
        }
    }

    #[test]
    fn other_dialogs_and_quoted_prompts_are_not_start_screens() {
        for (kind, text) in [
            (
                "codex",
                include_str!("../../../../tests/fixtures/stall-cause/codex-cli-update-prompt.txt"),
            ),
            ("codex", CODEX_MODEL_SWITCH),
            ("codex", CODEX_EXHAUSTED),
            ("grok", GROK_EXHAUSTED),
            (
                "claude",
                include_str!(
                    "../../../../tests/fixtures/sandbox-dialog/claude-idle-with-trust-prose-in-scrollback.txt"
                ),
            ),
            (
                "claude",
                "Which plan?\n1. Keep\n2. Pause\nEnter to select · Esc to cancel\n",
            ),
        ] {
            assert_eq!(start_screen(text, kind), None, "{kind}: {text}");
        }
    }

    #[test]
    fn the_grok_trust_dialog_is_classified_as_a_trust_dialog() {
        assert_eq!(attention_reason(GROK_TRUST), Some(TRUST_DIALOG));
        assert_eq!(
            dialog_or_menu_reason(GROK_TRUST, "grok").as_deref(),
            Some("dialog (trust dialog)")
        );
        // The question line alone, without the reconstructed frame.
        assert_eq!(
            attention_reason("Do you trust the contents of this directory? y/n"),
            Some(TRUST_DIALOG)
        );
    }

    #[test]
    fn agy_idle_prompt_is_a_lone_gt_and_not_a_trust_option_line() {
        assert!(agy_idle_prompt_visible(AGY_IDLE));
        assert!(!agy_idle_prompt_visible("Starting Antigravity..."));
        assert!(!agy_idle_prompt_visible(AGY_TRUST));
        assert!(!agy_idle_prompt_visible("Ready >"));
        assert_eq!(attention_reason(AGY_TRUST), Some(TRUST_DIALOG));
    }

    #[test]
    fn agy_startup_footer_is_ready_without_a_lone_gt() {
        assert!(agy_idle_prompt_visible(AGY_STARTUP_FOOTER));
        assert!(agy_idle_prompt_visible(
            "  ? for shortcuts\n  Auto mode (shift+tab to cycle)\n"
        ));
        assert!(!agy_idle_prompt_visible("? for shortcuts\n"));
        assert!(!agy_idle_prompt_visible("Auto mode\n"));
        assert!(!agy_idle_prompt_visible(
            "? for shortcuts\nAuto models are available\n"
        ));
        assert!(!agy_idle_prompt_visible(
            "The footer says ? for shortcuts and Auto mode.\n"
        ));
    }

    #[test]
    fn agy_1_5_25_idle_screen_is_ready() {
        assert!(agy_idle_prompt_visible(AGY_1_5_25_IDLE));
    }

    #[test]
    fn agy_inline_auto_mode_is_ready_without_shortcuts() {
        assert!(agy_idle_prompt_visible(AGY_INLINE_AUTO_MODE));
        for screen in [
            "  > Auto mode (shift+tab to cycle)  \n",
            "\t>\tAuto mode\n",
            ">  Auto mode\t(shift+tab to cycle)\n",
            "> Auto mode:\n",
            "\t>\tAuto mode: edits & safe commands auto-approved\n",
        ] {
            assert!(agy_idle_prompt_visible(screen), "{screen:?}");
        }
    }

    #[test]
    fn agy_inline_auto_mode_rejects_prose_and_other_quoted_lines() {
        for screen in [
            "The composer says > Auto mode.\n",
            "Auto mode appears after > in the composer.\n",
            "> This quote mentions Auto mode\n",
            "> > Auto mode\n",
            "> Auto models are available\n",
            "> Auto model\n",
            "> Auto modes\n",
            "> Auto modeish\n",
            ">Auto mode\n",
            ">Auto mode: edits & safe commands auto-approved\n",
            "> Auto mode.\n",
            "? for shortcuts\n> Auto modes: edits auto-approved\n",
        ] {
            assert!(!agy_idle_prompt_visible(screen), "{screen:?}");
        }
    }

    // Unix only: Windows refuses to start an agent.
    #[cfg(unix)]
    #[test]
    fn agy_inline_auto_mode_does_not_bypass_trust_or_permission_dialogs() {
        for (screen, expected_reason) in [
            (
                "Do you trust the contents of this project?\n\n\
                 > Yes, I trust this folder\n  No, I don't trust this folder\n\n\
                 > Auto mode\n",
                TRUST_DIALOG,
            ),
            (
                "Would you like to allow this command?\n\n\
                 1. Yes\n  2. No\n\n> Auto mode\n",
                "approval dialog or menu",
            ),
            (
                "Do you trust the contents of this project?\n\n\
                 > Yes, I trust this folder\n  No, I don't trust this folder\n\n\
                 > Auto mode: edits & safe commands auto-approved\n",
                TRUST_DIALOG,
            ),
            (
                "Would you like to allow this command?\n\n\
                 1. Yes\n  2. No\n\n> Auto mode: edits & safe commands auto-approved\n",
                "approval dialog or menu",
            ),
        ] {
            let (_sandbox, mut store, mut fake) = agy_fixture();
            fake.banner = Some(screen);
            let error = dispatch(&mut store, &mut fake, "w52:p1", &timing()).unwrap_err();
            assert!(
                matches!(&error, RunnerError::NeedsAttention { reason, .. } if reason == expected_reason),
                "{error}"
            );
            assert!(fake.called("agent", "prompt").is_empty());
            assert!(fake.called("agent", "send-keys").is_empty());
            assert!(store.started.is_empty());
        }
    }

    // --- Card `20261206-b-f80020`: a `menu` read right after an
    // Antigravity brief is re-checked before it becomes failed-to-start. ---

    // --- Backlog `20261206-b-5d8b7b`: Antigravity's generating footer
    // (`esc to cancel` with spinner/`Generating...` or session telemetry)
    // is not a menu for Antigravity, while real Antigravity menus/dialogs
    // and other vendors' `esc to cancel` menus remain menus. ---

    #[test]
    fn agy_generating_screen_has_no_attention_reason_for_antigravity() {
        let narrow_generating = "Generating...\n\
             ────────────────────────────────────────\n\
             >\n\
             ────────────────────────────────────────\n\
             esc to cancel\n";
        let narrow_spinner = "⠋ Thinking about the diff... 2s\n\
             ────────────────────────────────────────\n\
             >\n\
             ────────────────────────────────────────\n\
             esc to cancel\n";
        let footer_only = "─────────────────────────────────────────────────────────────────────────────\n\
             >\n\
             ─────────────────────────────────────────────────────────────────────────────\n\
             esc to cancel                                  auto · Gemini 4 Neon · high · AI Credits: 2000\n";

        for screen in [
            AGY_GENERATING,
            narrow_generating,
            narrow_spinner,
            footer_only,
        ] {
            for kind in ["antigravity", "agy"] {
                assert_eq!(
                    attention_reason_for(screen, kind),
                    None,
                    "generating agy screen must not classify as attention for kind={kind}: {screen:?}"
                );
                assert_eq!(
                    dialog_or_menu_reason(screen, kind),
                    None,
                    "generating agy screen must not classify as dialog/menu for kind={kind}: {screen:?}"
                );
            }
        }
    }

    #[test]
    fn real_agy_menu_and_dialog_screens_still_classify_as_attention() {
        let confirm_or_cancel_after_spinner = "⣾  Running command... 2s\n\
             Run this shell command?\n\
             > 1. Yes\n  2. No\n\
             Press enter to confirm or esc to cancel\n";
        let nav_hint_after_spinner = "⠋ Working... 1s\n\
             ? Pick a file\n\
             > a.rs\n  b.rs\n\
             Esc to cancel · ↑/↓ to navigate\n";
        let menu_above_generating_footer = "? Pick one\n\
             > Option A\n  Option B\n\
             Enter to select\n\
             esc to cancel                                  auto · Gemini 4 Neon · high · AI Credits: 2000\n";

        for screen in [
            AGY_MENU,
            AGY_MENU_ESC_ONLY,
            confirm_or_cancel_after_spinner,
            nav_hint_after_spinner,
            menu_above_generating_footer,
        ] {
            for kind in ["antigravity", "agy"] {
                assert_eq!(
                    attention_reason_for(screen, kind),
                    Some("menu"),
                    "real agy menu must classify as menu for kind={kind}: {screen:?}"
                );
                assert_eq!(
                    dialog_or_menu_reason(screen, kind).as_deref(),
                    Some("menu"),
                    "real agy menu must classify as menu for kind={kind}: {screen:?}"
                );
            }
        }
        for kind in ["antigravity", "agy"] {
            assert_eq!(attention_reason_for(AGY_TRUST, kind), Some(TRUST_DIALOG));
        }
    }

    #[test]
    fn claude_and_codex_esc_to_cancel_menus_are_unchanged() {
        let claude_menu = "? Which approach?\n\
             > Option A\n  Option B\n\
             Enter to select · ↑/↓ to navigate · Esc to cancel\n";
        let codex_cancel_only = "Select an action\n\
             › 1. Continue\n  2. Abort\n\
             Press enter to confirm or esc to cancel\n";
        let codex_fixture = include_str!(
            "../../../../tests/fixtures/sandbox-dialog/codex-reviewer-loopback-approval.txt"
        );

        assert_eq!(attention_reason_for(claude_menu, "claude"), Some("menu"));
        assert_eq!(
            dialog_or_menu_reason(claude_menu, "claude").as_deref(),
            Some("menu")
        );
        assert_eq!(
            attention_reason_for(codex_cancel_only, "codex"),
            Some("menu")
        );
        assert_eq!(
            dialog_or_menu_reason(codex_cancel_only, "codex").as_deref(),
            Some("menu")
        );
        assert_eq!(attention_reason_for(codex_fixture, "codex"), Some("menu"));
        assert!(
            dialog_or_menu_reason(codex_fixture, "codex").is_some(),
            "codex loopback approval fixture must still classify as dialog/menu"
        );
        // Non-Antigravity kinds keep matching `esc to cancel` unconditionally,
        // even on the Antigravity footer shape.
        for kind in ["claude", "codex", "grok", ""] {
            assert_eq!(
                attention_reason_for(AGY_GENERATING, kind),
                Some("menu"),
                "non-agy kind={kind:?} must keep esc-to-cancel menu detection"
            );
        }
    }

    #[test]
    fn menu_reason_only_matches_an_open_menu_in_the_pane_tail() {
        let menu = "earlier scrollback\n\n? Pick one\n> option a\n  option b\n\n\
                    Enter to select · Esc to cancel";
        assert!(menu_reason(menu));
        assert!(pane_has_open_menu(menu, ""));
        assert_eq!(attention_reason(menu), Some("menu"));
        assert!(!menu_reason("just some ordinary working output"));
        assert!(!pane_has_open_menu("just some ordinary working output", ""));
        assert_eq!(attention_reason("just some ordinary working output"), None);
    }

    #[test]
    fn dialog_or_menu_reason_names_a_trust_dialog_before_any_prompt() {
        let text = "Trust this folder?\n› 1. Trust and continue\n2. Cancel\n";
        let reason = dialog_or_menu_reason(text, "codex").expect("trust dialog");
        assert!(
            reason.starts_with("dialog ("),
            "python prints 'parked on a dialog (…); nothing was sent', got {reason:?}"
        );
        assert!(dialog_or_menu_reason("Ready >", "codex").is_none());
    }

    #[test]
    fn menu_reason_ignores_markers_scrolled_out_of_the_tail() {
        let scrolled = "Enter to select · Esc to cancel\n\
                        line 1\nline 2\nline 3\nline 4\nline 5\nline 6";
        assert!(!menu_reason(scrolled));
        assert_eq!(attention_reason(scrolled), None);
    }

    const CLAUDE_IDLE_TRUST_PROSE: &str = include_str!(
        "../../../../tests/fixtures/sandbox-dialog/claude-idle-with-trust-prose-in-scrollback.txt"
    );

    #[test]
    fn trust_prose_in_scrollback_classifies_idle_for_nudge() {
        assert_eq!(attention_reason(CLAUDE_IDLE_TRUST_PROSE), None);
        assert!(dialog_or_menu_reason(CLAUDE_IDLE_TRUST_PROSE, "claude").is_none());
        assert!(dialog_or_menu_reason(CLAUDE_IDLE_TRUST_PROSE, "grok").is_none());
        assert!(dialog_or_menu_reason(CLAUDE_IDLE_TRUST_PROSE, "codex").is_none());
        // Revert check: whole-pane shape scan still fires, so restoring
        // whole-pane search in attention_reason fails the None asserts.
        assert_eq!(
            attention_reason_in(CLAUDE_IDLE_TRUST_PROSE, ""),
            Some(TRUST_DIALOG)
        );
        let lower = CLAUDE_IDLE_TRUST_PROSE.to_lowercase();
        assert!(lower.contains("do you trust"));
        assert!(lower.contains("trust dialog"));
        assert!(lower.contains("update available"));
    }

    #[test]
    fn a_bare_trust_substring_without_dialog_shape_is_not_attention() {
        assert_eq!(
            attention_reason("Grok trust-dialog card CLOSED after the report"),
            None
        );
        assert_eq!(
            attention_reason("the report mentioned Do you trust prompts in passing"),
            None
        );
    }

    // --- `prompt_still_in_composer` (reviewer HOLD `20261106-reviewer-
    // 731eab`): composer-region-only evidence, never a whole-pane scan. ---

    #[test]
    fn prompt_still_in_composer_requires_the_marker_after_the_prompt() {
        let prompt = "Read `brief.md` and execute it.";
        let in_composer = format!("some earlier output\n\n› {prompt}");
        assert_eq!(
            prompt_still_in_composer(&in_composer, prompt, "codex", false),
            ComposerState::HoldsPrompt
        );
    }

    /// Fails if a prompt typed by an earlier version, which mixed the separators
    /// in its paths, reads as submitted while it still sits in the composer.
    #[cfg(windows)]
    #[test]
    fn prompt_still_in_composer_knows_each_spelling_of_a_path() {
        let prompt = r"Read `C:\p\.multiverse\tasks\t1\brief.md` and execute it.";
        for path in [
            r"C:\p\.multiverse\tasks\t1\brief.md",
            "C:/p/.multiverse/tasks/t1/brief.md",
            r"C:\p\.multiverse/tasks\t1\brief.md",
        ] {
            let screen = format!("› Read `{path}` and execute it.");
            assert_eq!(
                prompt_still_in_composer(&screen, prompt, "codex", false),
                ComposerState::HoldsPrompt,
                "{path}"
            );
        }
    }

    #[test]
    fn composer_marker_is_vendor_specific_for_codex_and_shared_for_claude_and_grok() {
        assert_eq!(composer_marker("codex"), "›");
        assert_eq!(composer_marker("claude"), "❯");
        assert_eq!(composer_marker("grok"), "❯");
    }

    #[test]
    fn prompt_still_in_composer_ignores_a_copy_left_in_scrollback() {
        let prompt = "Read `brief.md` and execute it.";
        // The brief sits above the pane's last marker, in scrollback; the
        // composer itself has moved on to unrelated ghost text.
        let scrolled_past = format!("› {prompt}\n\nTask completed.\n\n› some ghost suggestion");
        assert_eq!(
            prompt_still_in_composer(&scrolled_past, prompt, "codex", false),
            ComposerState::Clear
        );
    }

    #[test]
    fn prompt_still_in_composer_is_unknown_with_no_marker_at_all() {
        let prompt = "Read `brief.md` and execute it.";
        // No `›` anywhere: an unrecognisable screen is never "still
        // unsubmitted" — `deliver_prompt` must not press Enter into it.
        assert_eq!(
            prompt_still_in_composer(prompt, prompt, "codex", false),
            ComposerState::Unknown
        );
    }

    #[test]
    fn prompt_still_in_composer_accepts_a_wrapped_composer_via_its_tail() {
        let prompt = "Read `/very/long/path/to/brief.md` and execute it. Follow its write \
                       scope exactly. Write your findings to `/very/long/path/to/result.md` \
                       and then write `done`, `blocked`, or `failed` to `/very/long/path/to/status`.";
        // The composer's finite height has scrolled the opening line out of
        // view; only the tail (still ending in a real file path) remains.
        let tail = distinctive_tail(prompt);
        let wrapped = format!("› …{tail}");
        assert_eq!(
            prompt_still_in_composer(&wrapped, prompt, "codex", false),
            ComposerState::HoldsPrompt
        );
    }

    #[test]
    fn prompt_still_in_composer_recognises_a_wrapped_bordered_claude_composer() {
        // Card `20261109-b-620eeb`: dispatch reported success with exactly
        // this brief shape still sitting, unsubmitted, in the claude pane's
        // own composer. `width` is deliberately narrower than
        // `COMPOSER_TAIL_CHARS`, so the wrap cuts through the *middle* of
        // `distinctive_tail`'s own fallback window too — the fix must not
        // merely rely on that fallback landing on one unbroken row by luck.
        let prompt = "Read `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/\
                       brief.md` and execute it. Follow its write scope exactly. Write your \
                       findings to `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-\
                       000000/result.md` and then write `done`, `blocked`, or `failed` to \
                       `/worktrees/demo-builder-000000/.multiverse/tasks/demo-builder-000000/status`.";
        let boxed = boxed_composer(prompt, "claude", 30);
        assert_eq!(
            prompt_still_in_composer(&boxed, prompt, "claude", false),
            ComposerState::HoldsPrompt,
            "the brief is still sitting in claude's own bordered, wrapped \
             composer; the box's own border characters and the wrap's line \
             breaks must not defeat the match:\n{boxed}"
        );
    }
}
