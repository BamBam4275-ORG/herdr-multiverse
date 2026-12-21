//! The ACCOUNTS row: one boxed card per configured account.

use crate::layout::{
    box_bottom, box_text, box_top_with_corner, box_top_with_title, card_row_dims, cell_width,
    ljust_visible, pad_to, truncate, ACCOUNT_CARD_DETAIL_MIN_WIDTH, ACCOUNT_CARD_LIVE_MIN_WIDTH,
    ACCOUNT_CARD_MIN_WIDTH,
};
use crate::status_cards::GrantsSnapshot;

/// An account's availability label — always exactly one of these, derived
/// by the caller from the same checks a real dispatch makes (selector
/// availability/breaker/open-count, plus the draining flag).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    Available,
    AtCap,
    Fenced,
    Draining,
    HalfOpen,
}

impl AccountState {
    /// The all-caps status word shown next to [`Self::symbol`] on an
    /// account card's state line (e.g. `"AVAILABLE"`, `"AT CAP"`).
    pub fn label(self) -> &'static str {
        match self {
            AccountState::Available => "AVAILABLE",
            AccountState::AtCap => "AT CAP",
            AccountState::Fenced => "FENCED",
            AccountState::Draining => "DRAINING",
            AccountState::HalfOpen => "HALF-OPEN",
        }
    }

    /// `board.py`'s `_STATE_SYMBOL`.
    pub fn symbol(self) -> &'static str {
        match self {
            AccountState::Available => "✓",
            AccountState::AtCap | AccountState::HalfOpen => "◐",
            AccountState::Fenced => "✗",
            AccountState::Draining => "◔",
        }
    }
}

/// One account's resolved data, as the caller will populate it from
/// `mv-engine::{selector, breaker, seatstate, usage}`.
#[derive(Debug, Clone)]
pub struct AccountSnapshot {
    pub name: String,
    /// Display model (`account.model`, else the Builder role's model for
    /// this kind, else `vendor`) — the right half of the top-border title
    /// `name · model`.
    pub model: String,
    pub vendor: String,
    pub kind: String,
    pub state: AccountState,
    /// Routed workers counted against the account cap, including startup grace.
    /// `None` when Herdr could not be asked.
    pub seats_open: Option<u32>,
    pub seats_free: Option<u32>,
    pub seats_total: Option<u32>,
    pub over_cap: bool,
    /// e.g. `"resets in 12m"` or a FENCED/DRAINING reason.
    pub detail: Option<String>,
    /// One line per active quota window, e.g. `"5h: 40%"`.
    pub quota_windows: Vec<String>,
    /// 24h token usage, already formatted for display (`"41.2M in · 0.9M
    /// out"`). `None` renders as `"tok 24h n/a"`.
    pub tokens_24h: Option<String>,
    /// Snapshot clock, printed on the card's own top-border corner.
    pub as_of: Option<String>,
    /// Active grants targeted at this seat. Untargeted grants belong to a
    /// project and appear only on the GRANTS status card; live workers are
    /// never read as reservations. `Unknown` renders `?`, not none.
    pub grants: GrantsSnapshot,
    /// The stored failure kind (e.g. `"timeout"`) of this seat's configured
    /// usage provider's last refresh, shown as a `provider error: <kind>`
    /// line so an `n/a` or stale quota line is not mistaken for a healthy
    /// read. `None` draws nothing.
    pub provider_error: Option<String>,
}

/// Detail lines for seat-targeted grants: none for a readable store with no
/// grant on this seat, one `?` line when the grant state is unreadable.
fn account_grant_lines(grants: &GrantsSnapshot) -> Vec<String> {
    match grants {
        GrantsSnapshot::Unknown => vec!["grants ? (state unreadable)".to_string()],
        GrantsSnapshot::Known(entries) => entries
            .iter()
            .map(|g| {
                format!(
                    "grant {}: {} reserved · exp {}",
                    g.project, g.remaining, g.expires_in
                )
            })
            .collect(),
    }
}

fn account_card_title(account: &AccountSnapshot) -> String {
    let model = if account.model.is_empty() {
        account.vendor.as_str()
    } else {
        account.model.as_str()
    };
    if model.is_empty() {
        account.name.clone()
    } else {
        format!("{} · {model}", account.name)
    }
}

/// Top border: `name · model` on the left, `'as of HH:MM'` on the right
/// once there is one — `board.py`'s `_account_card_top`. The model is
/// the first thing dropped as the card narrows, then the corner clock.
fn account_card_top(account: &AccountSnapshot, width: usize) -> String {
    let title = account_card_title(account);
    let corner = account
        .as_of
        .as_deref()
        .filter(|when| !when.is_empty())
        .map(|when| format!("as of {when}"))
        .unwrap_or_default();
    if corner.is_empty() {
        return box_top_with_title(&title, width);
    }
    if let Some(combined) = box_top_with_corner(&title, &corner, width) {
        return combined;
    }
    if !account.model.is_empty() {
        if let Some(combined) = box_top_with_corner(&account.name, &corner, width) {
            return combined;
        }
    }
    box_top_with_title(&title, width)
}

fn account_state_line(account: &AccountSnapshot) -> String {
    let symbol = account.state.symbol();
    if account.state == AccountState::AtCap {
        let open = account
            .seats_open
            .map_or_else(|| "?".to_string(), |n| n.to_string());
        let cap = account
            .seats_total
            .map_or_else(|| "?".to_string(), |n| n.to_string());
        if account.over_cap {
            format!("{symbol} CAP BELOW COUNT {open}/{cap}")
        } else {
            format!("{symbol} SEATS FULL {open}/{cap}")
        }
    } else {
        format!("{symbol} {}", account.state.label())
    }
}

fn account_card_lines(account: &AccountSnapshot, width: usize) -> Vec<String> {
    let mut lines = vec![account_card_top(account, width)];
    lines.push(box_text(&account_state_line(account), width));

    if width >= ACCOUNT_CARD_LIVE_MIN_WIDTH {
        // `seats_total` is config (the cap), known whether or not Herdr
        // could be asked; `seats_open` needs a live open-agent count and
        // is `None` exactly when Herdr was unreachable. Python prints
        // `"seats {open}/{cap} free {free}"` with `?` for the unknown
        // half, same as the SEATS status card's own placeholder.
        if let Some(total) = account.seats_total {
            let open = account
                .seats_open
                .map_or_else(|| "?".to_string(), |n| n.to_string());
            let free = account
                .seats_free
                .map_or_else(|| "?".to_string(), |n| n.to_string());
            let mut seats_text = format!("seats {open}/{total} free {free}");
            if account.over_cap {
                seats_text = format!("{open} counted; cap {total} below count");
            }
            lines.push(box_text(&seats_text, width));
            if account.over_cap {
                lines.push(box_text("new dispatch refused", width));
            }
        }
    }
    // Detail, quota-window, and token lines are the next things dropped
    // after the live seats line as the card narrows — only shown once the
    // card clears the detail-tier minimum width.
    if width >= ACCOUNT_CARD_DETAIL_MIN_WIDTH {
        if let Some(detail) = &account.detail {
            if !detail.is_empty() {
                lines.push(box_text(detail, width));
            }
        }
        for grant in account_grant_lines(&account.grants) {
            lines.push(box_text(&grant, width));
        }
        for window in &account.quota_windows {
            lines.push(box_text(window, width));
        }
        if let Some(kind) = account.provider_error.as_deref() {
            lines.push(box_text(&format!("provider error: {kind}"), width));
        }
        let tokens = match &account.tokens_24h {
            Some(tokens) if !tokens.is_empty() => format!("tok 24h {tokens}"),
            _ => "tok 24h n/a".to_string(),
        };
        lines.push(box_text(&tokens, width));
    }
    lines.push(box_bottom(width));
    lines
}

/// The unboxed `"ACCOUNTS" ... "fleet N/M"` line printed above the account
/// cards — mirrors `board.py`'s `_section_header`: `right` (the dynamic
/// fleet total) is never truncated, `left` (the static "ACCOUNTS" label)
/// gives way first, down to dropped entirely, once `width` cannot hold
/// both plus a one-cell gap. `running`/`capacity` are `None` only when
/// Herdr could not be asked — `cap` itself is config, not Herdr, state, so
/// a live-listing failure alone must never blank it out.
pub fn account_section_header(running: Option<u32>, capacity: Option<u32>, width: usize) -> String {
    let right = format!(
        "fleet {}/{}",
        running.map_or_else(|| "?".to_string(), |n| n.to_string()),
        capacity.map_or_else(|| "?".to_string(), |n| n.to_string()),
    );
    let right = truncate(&right, width);
    let remaining = width.saturating_sub(cell_width(&right));
    if remaining == 0 {
        return pad_to(&right, width);
    }
    let left = truncate("ACCOUNTS", remaining.saturating_sub(1));
    let gap = remaining.saturating_sub(cell_width(&left)).max(1);
    pad_to(&format!("{left}{}{right}", " ".repeat(gap)), width)
}

/// Render one boxed card per account, as many per row as fit at
/// `ACCOUNT_CARD_MIN_WIDTH`, wrapping the rest onto further rows of the
/// same column count (`board.py`'s `_card_row_dims`/`_layout_card_blocks`)
/// rather than cramming every account into one row and losing seats/quota/
/// token detail to a floor-width squeeze — confirmed against the real
/// fleet's 6+ configured accounts, which did exactly that at the fixed
/// 80-column placeholder width (this task's `result.md`).
///
/// Nothing fits in zero columns, so a `total_width` of 0 renders no lines;
/// any wider width keeps every line within it.
pub fn render_account_cards(accounts: &[AccountSnapshot], total_width: usize) -> Vec<String> {
    if accounts.is_empty() || total_width == 0 {
        return Vec::new();
    }
    let (cols, per_card) = card_row_dims(
        accounts.len(),
        total_width,
        ACCOUNT_CARD_MIN_WIDTH.min(total_width.max(1)),
    );
    let blocks: Vec<Vec<String>> = accounts
        .iter()
        .map(|a| account_card_lines(a, per_card))
        .collect();
    let blank = box_text("", per_card);
    let mut out = Vec::new();
    for row in blocks.chunks(cols.max(1)) {
        let height = row.iter().map(|c| c.len()).max().unwrap_or(0);
        // Pad shorter cards with blank interior lines, inserted just before
        // the bottom border, so every card sharing this row still closes at
        // the same height.
        let padded: Vec<_> = row
            .iter()
            .map(|card| {
                let mut card = card.clone();
                while card.len() < height {
                    card.insert(card.len() - 1, blank.clone());
                }
                card
            })
            .collect();
        for i in 0..height {
            let joined = padded
                .iter()
                .map(|card| card[i].clone())
                .collect::<Vec<_>>()
                .join(" ");
            out.push(ljust_visible(&joined, total_width));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::cell_width;

    fn account(name: &str) -> AccountSnapshot {
        AccountSnapshot {
            name: name.into(),
            model: "gpt-test".into(),
            vendor: "codex".into(),
            kind: "codex".into(),
            state: AccountState::Available,
            seats_open: Some(2),
            seats_free: Some(2),
            seats_total: Some(4),
            over_cap: false,
            detail: Some("resets in 12m".into()),
            quota_windows: vec!["5h: 40%".into()],
            tokens_24h: None,
            as_of: Some("14:32".into()),
            grants: GrantsSnapshot::default(),
            provider_error: None,
        }
    }

    #[test]
    fn account_card_marks_a_stored_provider_error_and_nothing_without_one() {
        let mut seat = account("claude");
        let plain = render_account_cards(std::slice::from_ref(&seat), 40);
        assert!(
            !plain.iter().any(|l| l.contains("provider error")),
            "{plain:?}"
        );
        seat.provider_error = Some("timeout".into());
        let lines = render_account_cards(std::slice::from_ref(&seat), 40);
        assert!(
            lines.contains(&"│ provider error: timeout              │".to_string()),
            "{lines:?}"
        );
        for line in &lines {
            assert!(cell_width(line) <= 40, "{line:?}");
        }
    }

    #[test]
    fn account_card_shows_seat_grants_and_unknown_grant_state() {
        use crate::status_cards::GrantEntry;
        let mut seat = account("claude");
        let plain = render_account_cards(std::slice::from_ref(&seat), 40).join("\n");
        assert!(!plain.contains("grant"), "{plain}");
        seat.grants = GrantsSnapshot::Known(vec![GrantEntry {
            id: "grant-a".into(),
            project: "alpha".into(),
            remaining: 2,
            used: 1,
            total: 3,
            expires_in: "1h30m".into(),
            seat: Some("claude".into()),
            role: None,
        }]);
        let lines = render_account_cards(std::slice::from_ref(&seat), 40);
        assert!(
            lines.contains(&"│ grant alpha: 2 reserved · exp 1h30m  │".to_string()),
            "{lines:?}"
        );
        seat.grants = GrantsSnapshot::Unknown;
        let unknown = render_account_cards(&[seat], 40).join("\n");
        assert!(unknown.contains("grants ? (state unreadable)"), "{unknown}");
    }

    #[test]
    fn account_cards_pad_inside_the_border_to_equal_heights() {
        let mut short = account("claude");
        short.detail = None;
        let long = account("codex");
        let lines = render_account_cards(&[short, long], 80);
        let bottom = lines.last().unwrap();
        assert_eq!(
            bottom.chars().filter(|ch| *ch == '└').count(),
            2,
            "{lines:?}"
        );
        for line in &lines[..lines.len() - 1] {
            assert!(!line.contains('└'), "{lines:?}");
        }
    }

    #[test]
    fn account_cards_never_overflow_the_requested_width_at_any_size() {
        let accounts = vec![account("claude"), account("codex"), account("grok")];
        for width in [20usize, 22, 30, 60, 100, 200] {
            let lines = render_account_cards(&accounts, width);
            for line in &lines {
                assert!(cell_width(line) <= width, "width {width}: {line:?}");
            }
        }
    }

    /// Width-zero policy: no lines at 0 (the 1-cell floor used to emit a
    /// visible border cell there), and every line within the width from 1
    /// up to 500 columns, hostile wide/combining text included.
    #[test]
    fn account_cards_render_nothing_at_zero_and_fit_at_extreme_widths() {
        let hostile = "\u{9879}\u{76ee}\u{1F600}e\u{0301}\u{1b}]52;c;QUJDRA==\u{07}";
        let mut wide = account(hostile);
        wide.model = hostile.into();
        wide.detail = Some(hostile.into());
        let accounts = vec![wide, account("codex")];
        assert_eq!(render_account_cards(&accounts, 0), Vec::<String>::new());
        for width in [1usize, 2, 500] {
            let lines = render_account_cards(&accounts, width);
            assert!(!lines.is_empty(), "width {width}");
            for line in &lines {
                assert!(cell_width(line) <= width, "width {width}: {line:?}");
                assert!(!line.contains('\u{1b}'), "width {width}: {line:?}");
            }
        }
    }

    #[test]
    fn six_accounts_wrap_to_further_rows_instead_of_cramming_one_row() {
        // The real fleet shape this task's result.md investigates: six
        // accounts at the CLI's 80-column placeholder width used to squeeze
        // every card below `ACCOUNT_CARD_LIVE_MIN_WIDTH`/`_DETAIL_MIN_WIDTH`,
        // dropping seats/quota/token lines everywhere. Wrapping to three
        // per row instead keeps every card at a legible width.
        let accounts: Vec<AccountSnapshot> = [
            "claude",
            "codex",
            "codex-work",
            "grok",
            "local",
            "claude-work",
        ]
        .iter()
        .map(|name| account(name))
        .collect();
        let lines = render_account_cards(&accounts, 80);
        for line in &lines {
            assert!(cell_width(line) <= 80, "{line:?}");
        }
        assert!(
            lines.iter().any(|l| l.contains("seats 2/4 free")),
            "wrapped cards should still clear the seats-line floor: {lines:?}"
        );
    }

    #[test]
    fn account_card_top_embeds_the_clock_without_changing_the_border_width() {
        let account = account("claude");
        for width in [10usize, 16, 22, 40, 60] {
            let top = account_card_top(&account, width);
            assert_eq!(cell_width(&top), width);
        }
    }

    #[test]
    fn account_card_names_the_model_and_tok_24h_n_a() {
        let lines = render_account_cards(&[account("explorer-seat")], 80);
        assert!(
            lines.iter().any(|l| l.contains("explorer-seat · gpt-test")),
            "{lines:?}"
        );
        assert!(lines.iter().any(|l| l.contains("✓ AVAILABLE")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("tok 24h n/a")), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("seats 2/4 free 2")),
            "{lines:?}"
        );
    }

    #[test]
    fn every_account_label_is_one_of_the_five_fixed_strings() {
        for state in [
            AccountState::Available,
            AccountState::AtCap,
            AccountState::Fenced,
            AccountState::Draining,
            AccountState::HalfOpen,
        ] {
            assert!(
                ["AVAILABLE", "AT CAP", "FENCED", "DRAINING", "HALF-OPEN"].contains(&state.label())
            );
        }
    }

    #[test]
    fn account_section_header_shows_fleet_running_over_capacity() {
        let header = account_section_header(Some(4), Some(15), 40);
        assert_eq!(cell_width(&header), 40);
        assert!(header.starts_with("ACCOUNTS"), "{header:?}");
        assert!(header.trim_end().ends_with("fleet 4/15"), "{header:?}");
    }

    #[test]
    fn account_section_header_reads_unknown_running_as_a_question_mark() {
        let header = account_section_header(None, Some(15), 40);
        assert!(header.contains("fleet ?/15"), "{header:?}");
    }

    #[test]
    fn account_section_header_never_exceeds_the_requested_width() {
        for width in 0..30 {
            let header = account_section_header(Some(4), Some(15), width);
            assert!(cell_width(&header) <= width, "width {width}: {header:?}");
        }
    }

    #[test]
    fn narrow_cards_drop_detail_but_keep_the_state_label() {
        let accounts = vec![account("claude")];
        let lines = render_account_cards(&accounts, ACCOUNT_CARD_MIN_WIDTH);
        assert!(lines.iter().any(|l| l.contains("AVAILABLE")));
    }

    #[test]
    fn a_capped_seats_line_survives_an_unknown_open_count() {
        let mut claude = account("claude");
        claude.seats_open = None;
        claude.seats_free = None;
        let lines = render_account_cards(&[claude], 80);
        assert!(
            lines.iter().any(|l| l.contains("seats ?/4 free ?")),
            "{lines:?}"
        );
    }

    #[test]
    fn account_state_line_renders_each_non_available_state_including_seats_full() {
        let mut at_cap = account("claude");
        at_cap.state = AccountState::AtCap;
        let lines = render_account_cards(&[at_cap], 80);
        assert!(
            lines.iter().any(|l| l.contains("◐ SEATS FULL 2/4")),
            "{lines:?}"
        );

        let mut fenced = account("claude");
        fenced.state = AccountState::Fenced;
        let lines = render_account_cards(&[fenced], 80);
        assert!(lines.iter().any(|l| l.contains("✗ FENCED")), "{lines:?}");

        let mut draining = account("claude");
        draining.state = AccountState::Draining;
        let lines = render_account_cards(&[draining], 80);
        assert!(lines.iter().any(|l| l.contains("◔ DRAINING")), "{lines:?}");

        let mut half_open = account("claude");
        half_open.state = AccountState::HalfOpen;
        let lines = render_account_cards(&[half_open], 80);
        assert!(lines.iter().any(|l| l.contains("◐ HALF-OPEN")), "{lines:?}");
    }

    #[test]
    fn an_over_cap_account_explains_the_cap_is_below_the_count() {
        let mut claude = account("claude");
        claude.over_cap = true;
        claude.state = AccountState::AtCap;
        claude.seats_open = Some(5);
        claude.seats_total = Some(4);
        claude.seats_free = Some(0);
        assert!(account_state_line(&claude).contains("CAP BELOW COUNT 5/4"));
        for state in [AccountState::AtCap, AccountState::Fenced] {
            claude.state = state;
            let lines = render_account_cards(std::slice::from_ref(&claude), 80);
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains("5 counted; cap 4 below count")),
                "{lines:?}"
            );
            assert!(
                lines.iter().any(|l| l.contains("new dispatch refused")),
                "{lines:?}"
            );
        }
    }

    #[test]
    fn osc_52_in_an_account_name_or_detail_does_not_reach_output() {
        let mut claude = account("claude");
        claude.name = "claude\u{1b}]52;c;EVIL\u{07}".into();
        claude.detail = Some("\u{1b}]0;pwned\u{07}resets in 12m".into());
        let lines = render_account_cards(&[claude], 80);
        for line in &lines {
            assert!(!line.contains('\u{1b}'), "{line:?}");
            assert!(!line.contains('\u{07}'), "{line:?}");
            assert!(!line.contains("]52;"), "{line:?}");
            assert!(!line.contains("pwned"), "{line:?}");
        }
        assert!(lines.iter().any(|l| l.contains("claude")));
        assert!(lines.iter().any(|l| l.contains("resets in 12m")));
    }
}
