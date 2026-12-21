//! The STATUS row: SEATS, OWED REPLIES, MAIL, and NEXUS LAST PASS, plus a
//! GRANTS card whenever operator lane grants are active or their state is
//! unreadable, and a REVIEW card whenever a project in view is pinned to one
//! seat or has borrowed a Critic. Without either the row is exactly the
//! four cards.

use std::collections::HashMap;

use crate::accounts::{AccountSnapshot, AccountState};
use crate::layout::{
    box_bottom, box_text, box_top_with_title, card_row_dims, cell_width, ljust_visible, truncate,
    SECTION_CARD_MIN_WIDTH,
};

/// `workers_snapshot`-derived seat counts for the SEATS card.
/// `live_agents`/`open_seats`/`working` are `None` exactly when Herdr
/// could not be asked — `seat_cap` is config and stays known either way,
/// matching `board.py`'s `WorkersSnapshot.max_concurrent`, which is never
/// gated on `herdr_ok` (card `20261102-b-48f352`: the whole card used to
/// disappear instead of rendering with `?` placeholders).
#[derive(Debug, Clone)]
pub struct SeatsSnapshot {
    /// Panes whose Herdr `agent_status` is literally `working`.
    pub working: Option<u32>,
    /// Held slots (`workers.workers`) — live non-orchestrator agents.
    pub live_agents: Option<u32>,
    pub open_seats: Option<u32>,
    pub seat_cap: u32,
    pub unrecognized: Vec<String>,
}

/// One unanswered `asked` entry for the OWED REPLIES card.
///
/// `project` is the holder (who owes), `sender` is who is owed — the
/// `'<owes> owes <is-owed> a reply to #<seq> (<age>)'` line
/// `board.py`'s `_owed_reply_card_lines` prints.
#[derive(Debug, Clone)]
pub struct OwedReply {
    pub project: String,
    pub sender: String,
    pub seq: u64,
    pub wait_text: String,
    pub warn: bool,
}

/// Per-project unread mail for the MAIL card.
#[derive(Debug, Clone)]
pub struct MailEntry {
    pub project: String,
    pub unread: u32,
    pub last_look_age: Option<String>,
}

/// One project's `orchestrator-pass` read for the LAST CYCLE card.
/// Clock fields are already `_compact_elapsed` strings (`"3h"`, `"?"`
/// lives as `None`).
#[derive(Debug, Clone)]
pub struct LastCycleEntry {
    pub project: String,
    pub mail_at: Option<String>,
    pub reconcile_at: Option<String>,
    pub backlog_at: Option<String>,
    pub overdue: bool,
    pub parked: bool,
    pub dormant: bool,
}

/// One active operator lane grant, already resolved by the caller from the
/// authoritative grant store. `expires_in` is preformatted (`"1h20m"`), the
/// same way [`LastCycleEntry`]'s clock fields are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantEntry {
    pub id: String,
    pub project: String,
    pub remaining: u32,
    pub used: u32,
    pub total: u32,
    pub expires_in: String,
    pub seat: Option<String>,
    pub role: Option<String>,
}

/// Fleet grant reservations for the GRANTS card and account details.
/// `Unknown` means the grant state could not be read; it renders `?`, never
/// as zero reserved lanes. An absent store is `Known(vec![])`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantsSnapshot {
    Known(Vec<GrantEntry>),
    Unknown,
}

/// One pinned project's Critic-review policy for the REVIEW card, or an
/// unpinned project that still has borrowed-Critic dispatch records.
/// `borrowed_critics` is every recorded borrowed-Critic task, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewEntry {
    pub project: String,
    /// The project's `seat` pin, if any.
    pub seat: Option<String>,
    /// The project's Critic reviews on the pinned seat's own vendor.
    pub single_vendor_review: bool,
    pub borrowed_critics: Vec<String>,
}

impl Default for GrantsSnapshot {
    fn default() -> Self {
        GrantsSnapshot::Known(Vec::new())
    }
}

fn section_card(title: &str, lines: &[String], width: usize) -> Vec<String> {
    let mut out = vec![box_top_with_title(title, width)];
    if lines.is_empty() {
        out.push(box_text("(none)", width));
    } else {
        for line in lines {
            out.push(box_text(line, width));
        }
    }
    out.push(box_bottom(width));
    out
}

fn seats_card_lines(
    seats: &SeatsSnapshot,
    accounts: &[AccountSnapshot],
    width: usize,
) -> Vec<String> {
    let fmt = |value: Option<u32>| value.map_or_else(|| "?".to_string(), |n| n.to_string());
    let mut lines = vec![
        format!("{} working", fmt(seats.working)),
        format!("{} held / {} cap", fmt(seats.live_agents), seats.seat_cap),
    ];
    for account in accounts {
        if account.state == AccountState::Available {
            continue;
        }
        let symbol = account.state.symbol();
        // HalfOpen always shows its "HALF-OPEN" label (with any extra
        // detail appended), since the bare detail text alone wouldn't say
        // what state the account is in. Every other non-Available state
        // shows only its own detail text, which already carries that
        // context (e.g. a cooldown or cap reason).
        let detail = if account.state == AccountState::HalfOpen {
            match &account.detail {
                Some(detail) if !detail.is_empty() => {
                    format!("{} {detail}", account.state.label())
                }
                _ => account.state.label().to_string(),
            }
        } else {
            account.detail.clone().unwrap_or_default()
        };
        let text = if detail.is_empty() {
            format!("{symbol} {}", account.name)
        } else {
            format!("{symbol} {} {detail}", account.name)
        };
        lines.push(text);
    }
    if !seats.unrecognized.is_empty() {
        lines.push(format!("unrecognized: {}", seats.unrecognized.join(", ")));
    }
    section_card("SEATS", &lines, width)
}

fn owed_reply_card_lines(replies: &[OwedReply], width: usize) -> Vec<String> {
    let inner = width.saturating_sub(4);
    // Below the width a full sentence needs, fold every reply down to one
    // "<project>: N owed" line per project instead of one line per reply,
    // so a narrow card stays readable rather than showing mangled fragments.
    let lines: Vec<String> = if inner < 28 {
        // First-seen project order, counted through an index so a large
        // inbox stays linear rather than rescanning `counts` per reply.
        let mut counts: Vec<(&str, u32)> = Vec::new();
        let mut index: HashMap<&str, usize> = HashMap::new();
        for reply in replies {
            let slot = *index.entry(reply.project.as_str()).or_insert_with(|| {
                counts.push((reply.project.as_str(), 0));
                counts.len() - 1
            });
            counts[slot].1 += 1;
        }
        counts
            .into_iter()
            .map(|(project, n)| format!("{project}: {n} owed"))
            .collect()
    } else {
        replies
            .iter()
            .map(|r| {
                let prefix = if r.warn { "⚠ " } else { "" };
                let head = format!("{prefix}{} owes {}", r.project, r.sender);
                let tail = format!("#{} ({})", r.seq, r.wait_text);
                let full = format!("{head} a reply to {tail}");
                let condensed = format!("{head} {tail}");
                // Prefer the full sentence; drop "a reply to" first since
                // the "#<seq> (<age>)" tail is the identifying part worth
                // keeping, and only truncate with an ellipsis as the last
                // resort once even that doesn't fit.
                if cell_width(&full) <= inner {
                    full
                } else if cell_width(&condensed) <= inner {
                    condensed
                } else {
                    truncate(&condensed, inner)
                }
            })
            .collect()
    };
    section_card(&format!("OWED REPLIES ({})", replies.len()), &lines, width)
}

fn mail_card_lines(mail: &[MailEntry], width: usize) -> Vec<String> {
    let total: u32 = mail.iter().map(|m| m.unread).sum();
    let lines: Vec<String> = mail
        .iter()
        .map(|m| {
            let since = m.last_look_age.as_deref().unwrap_or("never opened");
            format!("{}  {} · {since}", m.project, m.unread)
        })
        .collect();
    section_card(&format!("MAIL ({total})"), &lines, width)
}

fn last_cycle_age(c: &LastCycleEntry, narrow: bool) -> String {
    if narrow {
        [
            c.mail_at.as_deref(),
            c.reconcile_at.as_deref(),
            c.backlog_at.as_deref(),
        ]
        .into_iter()
        .flatten()
        .next()
        .unwrap_or("?")
        .to_string()
    } else {
        format!(
            "{} · {} · {}",
            c.mail_at.as_deref().unwrap_or("?"),
            c.reconcile_at.as_deref().unwrap_or("?"),
            c.backlog_at.as_deref().unwrap_or("?"),
        )
    }
}

fn last_cycle_card_lines(cycles: &[LastCycleEntry], width: usize) -> Vec<String> {
    let inner = width.saturating_sub(4);
    let narrow = inner < 28;
    let mut lines: Vec<String> = Vec::new();
    if !narrow && cycles.iter().any(|c| !c.dormant) {
        lines.push(
            "mail/reconcile/backlog (? never, 0s just now) · ⚠ overdue · warn=overdue".to_string(),
        );
    }
    for c in cycles {
        if c.dormant {
            lines.push(format!("{}  dormant (manual start)", c.project));
            continue;
        }
        let age = last_cycle_age(c, narrow);
        if c.parked {
            lines.push(format!("{}  ✗ parked  {age}", c.project));
        } else if narrow {
            let status = if c.overdue { "warn" } else { "✓" };
            lines.push(format!("{}  {status}  {age}", c.project));
        } else {
            let status = if c.overdue { "⚠ overdue" } else { "✓" };
            lines.push(format!("{}  {status}  {age}", c.project));
        }
    }
    let title = "NEXUS LAST PASS";
    section_card(title, &lines, width)
}

/// `None` when there is nothing to report: no active grant and a readable
/// store. Reserved lanes come only from grants, never from live workers.
fn grants_card_lines(grants: &GrantsSnapshot, width: usize) -> Option<Vec<String>> {
    let narrow = width.saturating_sub(4) < 28;
    let entries = match grants {
        GrantsSnapshot::Unknown => {
            let line = if narrow {
                "? unreadable"
            } else {
                "? reserved · grant state unreadable"
            };
            return Some(section_card("GRANTS (?)", &[line.to_string()], width));
        }
        GrantsSnapshot::Known(entries) if entries.is_empty() => return None,
        GrantsSnapshot::Known(entries) => entries,
    };
    let reserved: u64 = entries.iter().map(|g| u64::from(g.remaining)).sum();
    let lines: Vec<String> = entries
        .iter()
        .map(|g| {
            if narrow {
                return format!("{}  {} left", g.project, g.remaining);
            }
            let mut line = format!(
                "{}  {} left · {}/{} used · exp {}",
                g.project, g.remaining, g.used, g.total, g.expires_in
            );
            if let Some(seat) = &g.seat {
                line.push_str(&format!(" · {seat}"));
            }
            if let Some(role) = &g.role {
                line.push_str(&format!(" · {role}"));
            }
            line
        })
        .collect();
    Some(section_card(&format!("GRANTS ({reserved})"), &lines, width))
}

/// `None` when no project in view is pinned or has borrowed a Critic. A
/// pinned project reads `single-vendor review` unless it opted into
/// `borrow_critic`; borrowed Critics show as a count and the latest task.
fn review_card_lines(review: &[ReviewEntry], width: usize) -> Option<Vec<String>> {
    if review.is_empty() {
        return None;
    }
    let narrow = width.saturating_sub(4) < 28;
    let mut lines = Vec::new();
    for entry in review {
        if let Some(seat) = &entry.seat {
            let policy = match (entry.single_vendor_review, narrow) {
                (true, true) => "1-vendor",
                (true, false) => "single-vendor review",
                (false, true) => "may borrow",
                (false, false) => "critic may borrow",
            };
            lines.push(if narrow {
                format!("{}  {policy}", entry.project)
            } else {
                format!("{}  {seat} · {policy}", entry.project)
            });
        }
        if let Some(latest) = entry.borrowed_critics.last() {
            let count = entry.borrowed_critics.len();
            lines.push(if narrow {
                format!("{}  {count} borrowed", entry.project)
            } else {
                format!(
                    "{}  {count} borrowed critic{} · latest {latest}",
                    entry.project,
                    if count == 1 { "" } else { "s" }
                )
            });
        }
    }
    Some(section_card("REVIEW", &lines, width))
}

/// Render the four STATUS cards (five with GRANTS), wrapping to further
/// rows of the same column count once `width` cannot hold them all at
/// [`SECTION_CARD_MIN_WIDTH`] — `board.py`'s `_card_row_dims`.
pub fn render_status_cards(
    seats: &SeatsSnapshot,
    owed_replies: &[OwedReply],
    mail: &[MailEntry],
    last_cycle: &[LastCycleEntry],
    accounts: &[AccountSnapshot],
    grants: &GrantsSnapshot,
    total_width: usize,
) -> Vec<String> {
    render_status_cards_with_review(
        seats,
        owed_replies,
        mail,
        last_cycle,
        accounts,
        grants,
        &[],
        total_width,
    )
}

/// [`render_status_cards`] plus a trailing REVIEW card when `review` is
/// non-empty. Renders no lines at a `total_width` of 0.
#[allow(clippy::too_many_arguments)]
pub fn render_status_cards_with_review(
    seats: &SeatsSnapshot,
    owed_replies: &[OwedReply],
    mail: &[MailEntry],
    last_cycle: &[LastCycleEntry],
    accounts: &[AccountSnapshot],
    grants: &GrantsSnapshot,
    review: &[ReviewEntry],
    total_width: usize,
) -> Vec<String> {
    // Nothing fits in zero columns; the floors below would emit 1-cell
    // card fragments.
    if total_width == 0 {
        return Vec::new();
    }
    let show_grants = !matches!(grants, GrantsSnapshot::Known(entries) if entries.is_empty());
    let (cols, per_card) = card_row_dims(
        4 + usize::from(show_grants) + usize::from(!review.is_empty()),
        total_width,
        SECTION_CARD_MIN_WIDTH.min(total_width.max(1)),
    );
    let mut blocks = vec![
        seats_card_lines(seats, accounts, per_card),
        owed_reply_card_lines(owed_replies, per_card),
        mail_card_lines(mail, per_card),
        last_cycle_card_lines(last_cycle, per_card),
    ];
    blocks.extend(grants_card_lines(grants, per_card));
    blocks.extend(review_card_lines(review, per_card));
    let mut out = Vec::new();
    // Group the four cards into rows of `cols` cards each, stretch every
    // card in a row to that row's tallest card so their bottom borders
    // line up, then join the row's cards side by side with one space
    // between (an n-up row), one printed line at a time.
    for row in blocks.chunks(cols.max(1)) {
        let height = row.iter().map(|c| c.len()).max().unwrap_or(0);
        let padded: Vec<Vec<String>> = row
            .iter()
            .map(|block| pad_card_block(block, height, per_card))
            .collect();
        for i in 0..height {
            let joined = padded
                .iter()
                .map(|c| c.get(i).cloned().unwrap_or_else(|| " ".repeat(per_card)))
                .collect::<Vec<_>>()
                .join(" ");
            out.push(ljust_visible(&joined, total_width));
        }
    }
    out
}

/// Stretch a boxed card to `height` by inserting blank interior lines
/// before its bottom border, so every card sharing an n-up row keeps
/// its `└…┘` on the same printed row. Mirrors `board.py`'s
/// `_pad_card_block` (the STATUS row used to space-fill *after* a short
/// card closed, so OWED's bottom sat above SEATS/MAIL).
fn pad_card_block(block: &[String], height: usize, width: usize) -> Vec<String> {
    let pad = height.saturating_sub(block.len());
    if pad == 0 || block.is_empty() {
        return block.to_vec();
    }
    let blank = box_text("", width);
    let mut out = Vec::with_capacity(height);
    out.extend_from_slice(&block[..block.len() - 1]);
    out.extend(std::iter::repeat_n(blank, pad));
    out.push(block[block.len() - 1].clone());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::cell_width;

    fn seats() -> SeatsSnapshot {
        SeatsSnapshot {
            working: Some(2),
            live_agents: Some(3),
            open_seats: Some(1),
            seat_cap: 4,
            unrecognized: vec![],
        }
    }

    #[test]
    fn seats_card_shows_question_marks_when_herdr_could_not_be_asked() {
        let seats = SeatsSnapshot {
            working: None,
            live_agents: None,
            open_seats: None,
            seat_cap: 4,
            unrecognized: vec![],
        };
        let lines = seats_card_lines(&seats, &[], 40);
        assert!(lines.iter().any(|l| l.contains("? working")), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("? held / 4 cap")),
            "{lines:?}"
        );
    }

    #[test]
    fn status_cards_never_overflow_the_requested_width_at_any_size() {
        let replies = vec![OwedReply {
            project: "herdr-multiverse".into(),
            sender: "sandbox".into(),
            seq: 1,
            wait_text: "2h".into(),
            warn: false,
        }];
        let mail = vec![MailEntry {
            project: "herdr-multiverse".into(),
            unread: 2,
            last_look_age: Some("1h ago".into()),
        }];
        let cycles = vec![LastCycleEntry {
            project: "herdr-multiverse".into(),
            mail_at: None,
            reconcile_at: Some("14:00".into()),
            backlog_at: None,
            overdue: true,
            parked: false,
            dormant: false,
        }];
        for width in [20usize, 24, 40, 80, 120, 200] {
            let lines = render_status_cards(
                &seats(),
                &replies,
                &mail,
                &cycles,
                &[],
                &GrantsSnapshot::default(),
                width,
            );
            for line in &lines {
                assert!(cell_width(line) <= width.max(SECTION_CARD_MIN_WIDTH) * 4 + 4);
            }
        }
    }

    /// Width-zero policy: no lines at 0, and every line within the width
    /// from 1 up to 500 columns with hostile text in every card.
    #[test]
    fn status_cards_render_nothing_at_zero_and_fit_at_extreme_widths() {
        let hostile = "\u{9879}\u{76ee}\u{1F600}e\u{0301}\u{1b}]52;c;QUJDRA==\u{07}";
        let replies = vec![OwedReply {
            project: hostile.into(),
            sender: hostile.into(),
            seq: 1,
            wait_text: hostile.into(),
            warn: true,
        }];
        let mail = vec![MailEntry {
            project: hostile.into(),
            unread: 1,
            last_look_age: Some(hostile.into()),
        }];
        let cycles = vec![LastCycleEntry {
            project: hostile.into(),
            mail_at: Some(hostile.into()),
            reconcile_at: None,
            backlog_at: None,
            overdue: true,
            parked: false,
            dormant: false,
        }];
        let review = vec![ReviewEntry {
            project: hostile.into(),
            seat: Some(hostile.into()),
            single_vendor_review: false,
            borrowed_critics: vec![hostile.into()],
        }];
        let render = |width| {
            render_status_cards_with_review(
                &seats(),
                &replies,
                &mail,
                &cycles,
                &[],
                &GrantsSnapshot::Unknown,
                &review,
                width,
            )
        };
        assert_eq!(render(0), Vec::<String>::new());
        for width in [1usize, 2, 500] {
            let lines = render(width);
            assert!(!lines.is_empty(), "width {width}");
            for line in &lines {
                assert!(cell_width(line) <= width, "width {width}: {line:?}");
                assert!(!line.contains('\u{1b}'), "width {width}: {line:?}");
            }
        }
    }

    /// The narrow fold keeps first-seen project order and per-project
    /// counts across a large inbox (5000 replies over 200 projects) — the
    /// grouping is indexed, so this stays linear in the reply count.
    #[test]
    fn owed_replies_narrow_fold_keeps_first_seen_order_across_a_large_inbox() {
        let replies: Vec<OwedReply> = (0..5000u64)
            .map(|seq| OwedReply {
                project: format!("p{:03}", (seq * 7) % 200),
                sender: "s".into(),
                seq,
                wait_text: "1m".into(),
                warn: false,
            })
            .collect();
        // Inner width 27, one cell under the full-sentence floor.
        let lines = owed_reply_card_lines(&replies, 31);
        // Top border, 200 project lines, bottom border.
        assert_eq!(lines.len(), 202);
        assert!(lines[0].contains("OWED REPLIES (5000)"), "{}", lines[0]);
        assert!(lines[1].contains("p000: 25 owed"), "{}", lines[1]);
        assert!(lines[2].contains("p007: 25 owed"), "{}", lines[2]);
        assert!(lines[200].contains("p193: 25 owed"), "{}", lines[200]);
    }

    #[test]
    fn owed_replies_falls_back_to_an_inbox_count_below_the_narrow_floor() {
        let replies = vec![
            OwedReply {
                project: "proj".into(),
                sender: "a".into(),
                seq: 1,
                wait_text: "1h".into(),
                warn: false,
            },
            OwedReply {
                project: "proj".into(),
                sender: "b".into(),
                seq: 2,
                wait_text: "2h".into(),
                warn: false,
            },
        ];
        let lines = owed_reply_card_lines(&replies, SECTION_CARD_MIN_WIDTH);
        assert!(lines.iter().any(|l| l.contains("2 owed")));
    }

    #[test]
    fn last_cycle_overdue_flag_survives_narrow_condensation() {
        let cycles = vec![LastCycleEntry {
            project: "proj".into(),
            mail_at: None,
            reconcile_at: None,
            backlog_at: None,
            overdue: true,
            parked: false,
            dormant: false,
        }];
        let lines = last_cycle_card_lines(&cycles, SECTION_CARD_MIN_WIDTH);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("warn") || l.contains('\u{26a0}')),
            "{lines:?}"
        );
    }

    #[test]
    fn last_cycle_card_title_says_nexus_at_wide_and_narrow_widths() {
        let cycles = vec![LastCycleEntry {
            project: "proj".into(),
            mail_at: None,
            reconcile_at: None,
            backlog_at: None,
            overdue: false,
            parked: false,
            dormant: false,
        }];
        for width in [SECTION_CARD_MIN_WIDTH, 80] {
            let lines = last_cycle_card_lines(&cycles, width);
            let rendered = lines.join("\n");
            assert!(rendered.contains("NEXUS LAST PASS"), "{rendered:?}");
            assert!(!rendered.to_lowercase().contains("orch"), "{rendered:?}");
        }
        let wide = last_cycle_card_lines(&cycles, 80).join("\n");
        assert!(wide.contains("warn=overdue"), "{wide:?}");
        assert!(wide.contains("? never"), "{wide:?}");
        assert!(wide.contains("0s just now"), "{wide:?}");
    }

    #[test]
    fn last_cycle_parked_renders_a_distinct_marker_from_overdue_and_ok() {
        // Scout 0b79b7 finding 1: every `LastCycleEntry` built in this
        // module's own tests set `parked: false`, so the `✗ parked`
        // branch (`last_cycle_card_lines`, distinct from the `⚠
        // overdue`/`✓` lines) was never exercised.
        let cycles = vec![LastCycleEntry {
            project: "proj".into(),
            mail_at: None,
            reconcile_at: None,
            backlog_at: None,
            overdue: false,
            parked: true,
            dormant: false,
        }];
        let lines = last_cycle_card_lines(&cycles, SECTION_CARD_MIN_WIDTH);
        let rendered = lines.join("\n");
        assert!(rendered.contains("proj  \u{2717} parked"), "{rendered:?}");
        assert!(!rendered.contains('\u{26a0}'), "{rendered:?}");
    }

    #[test]
    fn last_cycle_dormant_renders_manual_start_label() {
        let cycles = vec![LastCycleEntry {
            project: "proj".into(),
            mail_at: None,
            reconcile_at: None,
            backlog_at: None,
            overdue: false,
            parked: false,
            dormant: true,
        }];
        let rendered = last_cycle_card_lines(&cycles, 80).join("\n");
        assert!(
            rendered.contains("proj  dormant (manual start)"),
            "{rendered:?}"
        );
        assert!(!rendered.contains('\u{26a0}'), "{rendered:?}");
        assert!(!rendered.contains("mail/reconcile/backlog"), "{rendered:?}");
    }

    #[test]
    fn osc_52_in_a_project_or_agent_name_does_not_reach_status_output() {
        let seats = SeatsSnapshot {
            working: Some(1),
            live_agents: Some(1),
            open_seats: Some(1),
            seat_cap: 2,
            unrecognized: vec!["evil\u{1b}]52;c;EVIL\u{07}agent".into()],
        };
        let replies = vec![OwedReply {
            project: "p\u{1b}]0;pwned\u{07}roj".into(),
            sender: "x".into(),
            seq: 1,
            wait_text: "1h".into(),
            warn: false,
        }];
        let lines = render_status_cards(
            &seats,
            &replies,
            &[],
            &[],
            &[],
            &GrantsSnapshot::default(),
            200,
        );
        for line in &lines {
            assert!(!line.contains('\u{1b}'), "{line:?}");
            assert!(!line.contains('\u{07}'), "{line:?}");
            assert!(!line.contains("]52;"), "{line:?}");
            assert!(!line.contains("pwned"), "{line:?}");
        }
        assert!(lines.iter().any(|l| l.contains("unrecognized")));
        assert!(lines.iter().any(|l| l.contains("evilagent")));
        assert!(lines.iter().any(|l| l.contains("proj")));
    }

    #[test]
    fn shorter_status_cards_keep_their_bottom_border_on_the_tallest_row() {
        // SEATS has two body lines; OWED is empty (`(none)` only); MAIL
        // has one. Without interior padding OWED closed a row early and
        // the joined line filled with spaces instead of `│   │`.
        let seats = SeatsSnapshot {
            working: Some(0),
            live_agents: Some(0),
            open_seats: Some(3),
            seat_cap: 3,
            unrecognized: vec![],
        };
        let mail = vec![MailEntry {
            project: "sandbox".into(),
            unread: 0,
            last_look_age: Some("offline (no live Nexus)".into()),
        }];
        let lines =
            render_status_cards(&seats, &[], &mail, &[], &[], &GrantsSnapshot::default(), 80);
        let bottoms: Vec<&String> = lines.iter().filter(|l| l.contains('└')).collect();
        assert!(
            !bottoms.is_empty(),
            "expected a bottom border, got {lines:?}"
        );
        assert_eq!(
            bottoms[0].matches('└').count(),
            3,
            "first status row should close SEATS, OWED, and MAIL together, got {:?}",
            bottoms[0]
        );
    }

    fn grant(project: &str, remaining: u32, seat: Option<&str>) -> GrantEntry {
        GrantEntry {
            id: format!("grant-{project}"),
            project: project.into(),
            remaining,
            used: 1,
            total: remaining + 1,
            expires_in: "1h30m".into(),
            seat: seat.map(str::to_owned),
            role: Some("builder".into()),
        }
    }

    #[test]
    fn no_active_grants_keeps_the_four_card_status_row_unchanged() {
        let lines = render_status_cards(
            &seats(),
            &[],
            &[],
            &[],
            &[],
            &GrantsSnapshot::Known(vec![]),
            120,
        );
        assert!(lines.iter().all(|l| !l.contains("GRANTS")), "{lines:?}");
        assert_eq!(lines[0].matches('┌').count(), 4, "{lines:?}");
    }

    #[test]
    fn unreadable_grant_state_renders_unknown_never_zero() {
        let lines =
            render_status_cards(&seats(), &[], &[], &[], &[], &GrantsSnapshot::Unknown, 120);
        let rendered = lines.join("\n");
        assert!(rendered.contains("GRANTS (?)"), "{rendered}");
        assert!(rendered.contains("? unreadable"), "{rendered}");
        assert!(!rendered.contains("GRANTS (0)"), "{rendered}");
        let wide = grants_card_lines(&GrantsSnapshot::Unknown, 60).unwrap();
        assert!(
            wide.iter()
                .any(|l| l.contains("? reserved · grant state unreadable")),
            "{wide:?}"
        );
    }

    #[test]
    fn grants_card_golden_render() {
        let grants = GrantsSnapshot::Known(vec![
            grant("alpha", 2, Some("seat-a")),
            grant("beta", 3, None),
        ]);
        let lines = grants_card_lines(&grants, 60).expect("active grants render a card");
        let golden = [
            "┌─ GRANTS (5) ─────────────────────────────────────────────┐",
            "│ alpha  2 left · 1/3 used · exp 1h30m · seat-a · builder  │",
            "│ beta  3 left · 1/4 used · exp 1h30m · builder            │",
            "└──────────────────────────────────────────────────────────┘",
        ];
        assert_eq!(lines, golden);
        let narrow = grants_card_lines(&grants, SECTION_CARD_MIN_WIDTH).unwrap();
        assert!(
            narrow.iter().any(|l| l.contains("alpha  2 left")),
            "{narrow:?}"
        );
        let row = render_status_cards(&seats(), &[], &[], &[], &[], &grants, 120);
        assert_eq!(row[0].matches('┌').count(), 5, "{row:?}");
        for width in [20usize, 40, 80, 120, 200] {
            let row = render_status_cards(&seats(), &[], &[], &[], &[], &grants, width);
            for line in &row {
                assert!(
                    cell_width(line) <= width.max(SECTION_CARD_MIN_WIDTH),
                    "{line:?}"
                );
            }
        }
    }

    fn review(project: &str, single: bool, borrowed: &[&str]) -> ReviewEntry {
        ReviewEntry {
            project: project.into(),
            seat: Some("seat-a".into()),
            single_vendor_review: single,
            borrowed_critics: borrowed.iter().map(|t| (*t).to_owned()).collect(),
        }
    }

    #[test]
    fn review_card_golden_render() {
        let entries = vec![
            review("project-a", true, &[]),
            review("project-b", false, &["task-1", "task-2"]),
            ReviewEntry {
                project: "project-c".into(),
                seat: None,
                single_vendor_review: false,
                borrowed_critics: vec!["task-3".into()],
            },
        ];
        let lines = review_card_lines(&entries, 60).expect("pinned projects render a card");
        let golden = [
            "┌─ REVIEW ─────────────────────────────────────────────────┐",
            "│ project-a  seat-a · single-vendor review                 │",
            "│ project-b  seat-a · critic may borrow                    │",
            "│ project-b  2 borrowed critics · latest task-2            │",
            "│ project-c  1 borrowed critic · latest task-3             │",
            "└──────────────────────────────────────────────────────────┘",
        ];
        assert_eq!(lines, golden);
        let narrow = review_card_lines(&entries, 30).unwrap();
        let narrow = narrow.join("\n");
        assert!(narrow.contains("project-a  1-vendor"), "{narrow}");
        assert!(narrow.contains("project-b  2 borrowed"), "{narrow}");
    }

    #[test]
    fn review_card_joins_the_status_row_only_when_a_project_needs_it() {
        let none = render_status_cards_with_review(
            &seats(),
            &[],
            &[],
            &[],
            &[],
            &GrantsSnapshot::default(),
            &[],
            120,
        );
        assert!(none.iter().all(|l| !l.contains("REVIEW")), "{none:?}");
        assert_eq!(none[0].matches('┌').count(), 4, "{none:?}");
        let entries = vec![review("project-a", true, &[])];
        for width in [20usize, 40, 80, 120, 200] {
            let row = render_status_cards_with_review(
                &seats(),
                &[],
                &[],
                &[],
                &[],
                &GrantsSnapshot::default(),
                &entries,
                width,
            );
            assert!(row.iter().any(|l| l.contains("REVIEW")), "{row:?}");
            for line in &row {
                assert!(
                    cell_width(line) <= width.max(SECTION_CARD_MIN_WIDTH),
                    "{line:?}"
                );
            }
        }
        let wide = render_status_cards_with_review(
            &seats(),
            &[],
            &[],
            &[],
            &[],
            &GrantsSnapshot::default(),
            &entries,
            200,
        );
        assert_eq!(wide[0].matches('┌').count(), 5, "{wide:?}");
    }
}
