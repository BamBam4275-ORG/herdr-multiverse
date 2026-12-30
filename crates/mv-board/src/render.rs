//! `render`/`render_merged`: the parseable one-shot text report used
//! by the one-shot `board` command and the `multiverse-board` plugin
//! action.
//!
//! Neither function does any I/O. Both take an already-resolved snapshot —
//! the CLI lane builds one from `mv-state`/`mv-engine`/a live Herdr
//! `agent list` and hands it here. Nothing in this module reads
//! `.multiverse/`, and nothing here prints the worktree-discovery
//! "ignored: not a lane" diagnostic — that belongs to `mv-state::worktrees`
//! alone, never to board output.

use crate::accounts::{account_section_header, render_account_cards, AccountSnapshot};
use crate::card::{
    placement, split_backlog, split_dispatched, BacklogItemSnapshot, Card, DispatchedTaskSnapshot,
    PlacedCard, Placement,
};
use crate::columns::{
    render_columns_merged_with, sort_backlog, sort_backlog_placed, sort_blocked,
    sort_blocked_placed, sort_in_progress, sort_in_progress_placed, ColumnLayout,
};
use crate::layout::{truncate, wrap_two};

pub use crate::columns::{BoardColumn, CardsPerRow, StatusFilter};
use crate::status_cards::{
    render_status_cards_with_review, GrantsSnapshot, LastCycleEntry, MailEntry, OwedReply,
    ReviewEntry, SeatsSnapshot,
};

/// A bright, dark-terminal-readable 3-entry palette. Red/bright-blue and
/// the non-bright set are excluded as unreadable (the same rationale
/// `board.py`'s `_PALETTE` records, from a reported screenshot); bright
/// cyan is reserved for [`AGENT_COLOR`]; bright white is excluded outright
/// so a project color can never collide with the white/default-bright
/// text drawn inside the box, nor with a status signal's own color (the
/// BLOCKED column's bold-red emphasis).
const PROJECT_PALETTE: [u8; 3] = [92, 93, 95];

/// Every agent renders in the same color — a past per-agent hash was
/// reverted as unreadable/arbitrary.
pub const AGENT_COLOR: u8 = 96;

/// Hash a project name into one of the four palette colors. Uses
/// `crc32fast` (matching `zlib.crc32`), not a salted-per-process `hash()`,
/// so the same project gets the same color across runs.
pub fn project_color(name: &str) -> u8 {
    let crc = crc32fast::hash(name.as_bytes());
    PROJECT_PALETTE[(crc % PROJECT_PALETTE.len() as u32) as usize]
}

/// One project's resolved tasks and backlog, plus its configured short
/// name (board doesn't invent project abbreviations; the CLI lane already
/// has that from config).
#[derive(Debug, Clone)]
pub struct ProjectSnapshot {
    pub name: String,
    pub short: String,
    pub tasks: Vec<DispatchedTaskSnapshot>,
    pub backlog: Vec<BacklogItemSnapshot>,
    /// Compact GitHub freshness label (`gh 3↓`, `gh ok`, …), or `None`
    /// when the project has no cache file so goldens stay byte-stable.
    pub github: Option<String>,
}

/// Shared fleet-health data behind the ACCOUNTS/STATUS rows — the same for
/// a single-project `render` and the pooled `render_merged`.
#[derive(Debug, Clone, Default)]
pub struct FleetHealth {
    pub accounts: Vec<AccountSnapshot>,
    /// The ACCOUNTS row's own `"fleet N/M"` header — `running` is `None`
    /// only when Herdr could not be asked; `capacity` comes from config and
    /// stays known even then (`board.py`'s `WorkersSnapshot.max_concurrent`
    /// is never gated on `herdr_ok`).
    pub accounts_running: Option<u32>,
    pub accounts_capacity: Option<u32>,
    pub seats: Option<SeatsSnapshot>,
    pub owed_replies: Vec<OwedReply>,
    pub mail: Vec<MailEntry>,
    pub last_cycle: Vec<LastCycleEntry>,
    /// Active operator lane grants for the GRANTS status card, resolved by
    /// the caller; `Unknown` when the grant state could not be read.
    pub grants: GrantsSnapshot,
    /// Pinned projects' Critic-review policy and borrowed Critics for the
    /// REVIEW status card; empty (no card) when no project in view has one.
    pub review: Vec<ReviewEntry>,
}

/// Inputs for `render`: one project's board.
#[derive(Debug, Clone)]
pub struct BoardSnapshot {
    pub project: ProjectSnapshot,
    pub fleet_health: FleetHealth,
}

/// Inputs for `render_merged`: the pooled fleet view.
#[derive(Debug, Clone)]
pub struct FleetSnapshot {
    pub projects: Vec<ProjectSnapshot>,
    pub fleet_health: FleetHealth,
}

/// Terminal geometry and display flags, computed by the caller the same
/// way `cmd_board` does today (subtract header/ACCOUNTS/STATUS line counts
/// from `shutil.get_terminal_size()`, or a fixed default off a tty).
#[derive(Debug, Clone, Copy)]
pub struct RenderOptions {
    pub width: usize,
    /// Whole terminal height for tty auto packing; None keeps a fixed card limit.
    pub height: Option<usize>,
    /// Cards shown per column before "+N more".
    pub limit: usize,
    pub color: bool,
    pub cards_per_row: CardsPerRow,
    pub statuses: StatusFilter,
}

/// Narrowest board [`render`], [`render_by_project`] and
/// [`render_merged`] lay out: the width at which an empty column's box
/// still reads `(none)` unclipped (4 cells of border and padding around a
/// 6-cell body). Below it every card is border fragments, so the board
/// prints [`TOO_SMALL`] instead.
pub const MIN_BOARD_WIDTH: usize = 10;

/// Fewest terminal rows an auto-packed board (`height: Some(_)`) lays out:
/// one column's top border, a body row and its bottom border.
pub const MIN_BOARD_HEIGHT: usize = 3;

/// The board's only line when the terminal is below [`MIN_BOARD_WIDTH`]
/// columns or [`MIN_BOARD_HEIGHT`] rows, clipped to the width like every
/// other line (so it is empty at width 0).
pub const TOO_SMALL: &str = "terminal too small";

/// `Some` exactly when `options` leave no room for a board: one
/// [`TOO_SMALL`] line, never wider than `options.width`.
fn too_small(options: &RenderOptions) -> Option<Vec<String>> {
    let short = options.height.is_some_and(|rows| rows < MIN_BOARD_HEIGHT);
    (options.width < MIN_BOARD_WIDTH || short).then(|| vec![truncate(TOO_SMALL, options.width)])
}

fn render_accounts(health: &FleetHealth, width: usize) -> Vec<String> {
    if health.accounts.is_empty() {
        return Vec::new();
    }
    let mut out = vec![account_section_header(
        health.accounts_running,
        health.accounts_capacity,
        width,
    )];
    out.extend(render_account_cards(&health.accounts, width));
    out
}

fn render_status(health: &FleetHealth, width: usize) -> Vec<String> {
    let Some(seats) = &health.seats else {
        return Vec::new();
    };
    render_status_cards_with_review(
        seats,
        &health.owed_replies,
        &health.mail,
        &health.last_cycle,
        &health.accounts,
        &health.grants,
        &health.review,
        width,
    )
}

/// Render one project's board: ACCOUNTS row, the project name, the
/// BLOCKED / IN PROGRESS / BACKLOG columns, then the STATUS row —
/// `cli.cmd_board`'s own print order (`print(account_lines)`, then
/// `"\n{project.name}"` + `render()`, then `status_lines`).
pub fn render(snapshot: &BoardSnapshot, options: &RenderOptions) -> Vec<String> {
    if let Some(lines) = too_small(options) {
        return lines;
    }
    let mut out = render_accounts(&snapshot.fleet_health, options.width);
    out.push(String::new());
    out.push(project_heading(&snapshot.project, options.width));

    let status = render_status(&snapshot.fleet_health, options.width);
    // Convert a whole-terminal row budget into what's left for the
    // columns: subtract the ACCOUNTS/blank/name lines already in `out`
    // and the acknowledged line and STATUS rows that will still follow,
    // plus a small fixed margin (shared with `render_by_project`/
    // `render_merged` below).
    let acknowledged = acknowledged_lines(&snapshot.project, options);
    let height = options
        .height
        .map(|rows| rows.saturating_sub(out.len() + acknowledged.len() + status.len() + 2));
    out.extend(project_columns(&snapshot.project, options, height));
    out.extend(acknowledged);
    out.extend(status);
    out
}

/// One line for the outcomes [`Placement::Acknowledged`] keeps out of the
/// columns: how many, and the command that lists them. It wraps once when the
/// terminal is too narrow for the command. Dispatched work belongs to IN
/// PROGRESS, so a `--status` filter without that column drops this as well.
fn acknowledged_lines(project: &ProjectSnapshot, options: &RenderOptions) -> Vec<String> {
    let count = project
        .tasks
        .iter()
        .filter(|task| placement(task) == Placement::Acknowledged)
        .count();
    if count == 0 || !options.statuses.in_progress {
        return Vec::new();
    }
    let plural = if count == 1 { "" } else { "s" };
    let (first, rest) = wrap_two(
        &format!(
            "{count} acknowledged outcome{plural}: multiverse tasks {} --acknowledged",
            project.name
        ),
        options.width,
    );
    std::iter::once(first).chain(rest).collect()
}

/// Tag every card with `project`'s own color, leaving the bottom-right
/// project-short rail blank — that label only earns its keep once cards
/// from several projects share one column (the merged fleet view's own
/// [`place_cards`]); a single project's own board already says which
/// project it is in the heading above the columns.
fn colorize_cards(cards: Vec<Card>, color: u8) -> Vec<PlacedCard> {
    cards
        .into_iter()
        .map(|card| PlacedCard {
            card,
            project_short: None,
            color: Some(color),
            agent_color: None,
        })
        .collect()
}

fn project_columns(
    project: &ProjectSnapshot,
    options: &RenderOptions,
    height: Option<usize>,
) -> Vec<String> {
    let (mut blocked, mut in_progress) = split_dispatched(&project.tasks);
    let (backlog_blocked, mut backlog): (Vec<Card>, Vec<Card>) = split_backlog(&project.backlog);
    blocked.extend(backlog_blocked);
    sort_blocked(&mut blocked);
    sort_in_progress(&mut in_progress);
    sort_backlog(&mut backlog);
    let color = project_color(&project.name);
    render_columns_merged_with(
        &colorize_cards(blocked, color),
        &colorize_cards(in_progress, color),
        &colorize_cards(backlog, color),
        ColumnLayout {
            total_width: options.width,
            limit: options.limit,
            height,
            color: options.color,
            cards_per_row: options.cards_per_row,
            statuses: options.statuses,
        },
    )
}

/// Stack project boards, with ACCOUNTS and STATUS printed once for the fleet.
pub fn render_by_project(fleet: &FleetSnapshot, options: &RenderOptions) -> Vec<String> {
    if let Some(lines) = too_small(options) {
        return lines;
    }
    let mut out = render_accounts(&fleet.fleet_health, options.width);
    let status = render_status(&fleet.fleet_health, options.width);
    let count = fleet.projects.len();
    let acknowledged: Vec<Vec<String>> = fleet
        .projects
        .iter()
        .map(|project| acknowledged_lines(project, options))
        .collect();
    let acknowledged_rows: usize = acknowledged.iter().map(Vec::len).sum();
    // `out` only holds the once-printed ACCOUNTS rows here; each loop
    // iteration below still pushes its own blank line + project name (2
    // more lines) before its columns, so `2 * count` reserves room for
    // those not-yet-emitted headers before splitting what's left evenly
    // across projects (plus the same small fixed margin as `render`/
    // `render_merged`).
    let height = options.height.map(|rows| {
        rows.saturating_sub(out.len() + acknowledged_rows + status.len() + 2 * count + 2)
            / count.max(1)
    });
    for (project, acknowledged) in fleet.projects.iter().zip(acknowledged) {
        out.push(String::new());
        out.push(project_heading(project, options.width));
        out.extend(project_columns(project, options, height));
        out.extend(acknowledged);
    }
    out.extend(status);
    out
}

fn project_heading(project: &ProjectSnapshot, width: usize) -> String {
    match project.github.as_deref() {
        Some(label) if !label.is_empty() => truncate(&format!("{}  {label}", project.name), width),
        _ => truncate(&project.name, width),
    }
}

fn place_cards(cards: Vec<Card>, project: &ProjectSnapshot) -> Vec<PlacedCard> {
    let color = project_color(&project.name);
    cards
        .into_iter()
        .map(|card| {
            let agent_color = card.agent.as_ref().map(|_| AGENT_COLOR);
            PlacedCard {
                card,
                project_short: Some(project.short.clone()),
                color: Some(color),
                agent_color,
            }
        })
        .collect()
}

/// Render the pooled fleet view: every project's BLOCKED/IN PROGRESS/
/// BACKLOG cards interleaved into one set of three columns, each card
/// tagged with its project's short name and color.
pub fn render_merged(fleet: &FleetSnapshot, options: &RenderOptions) -> Vec<String> {
    // Merged fleet view: accounts, then columns immediately (no per-project
    // heading), then the STATUS row — `cli.cmd_board`'s non-`--by-project`
    // branch.
    if let Some(lines) = too_small(options) {
        return lines;
    }
    let mut out = render_accounts(&fleet.fleet_health, options.width);

    let mut blocked: Vec<PlacedCard> = Vec::new();
    let mut in_progress: Vec<PlacedCard> = Vec::new();
    let mut backlog: Vec<PlacedCard> = Vec::new();

    for project in &fleet.projects {
        let (mut p_blocked, p_in_progress) = split_dispatched(&project.tasks);
        let (bl_blocked, bl_backlog) = split_backlog(&project.backlog);
        p_blocked.extend(bl_blocked);

        blocked.extend(place_cards(p_blocked, project));
        in_progress.extend(place_cards(p_in_progress, project));
        backlog.extend(place_cards(bl_backlog, project));
    }

    sort_blocked_placed(&mut blocked);
    sort_in_progress_placed(&mut in_progress);
    sort_backlog_placed(&mut backlog);

    let status = render_status(&fleet.fleet_health, options.width);
    let acknowledged: Vec<String> = fleet
        .projects
        .iter()
        .flat_map(|project| acknowledged_lines(project, options))
        .collect();
    // Same height-budget math as `render`'s own `+2` margin; there are no
    // per-project headers to reserve for here since the merged view skips
    // them.
    let height = options
        .height
        .map(|rows| rows.saturating_sub(out.len() + acknowledged.len() + status.len() + 2));
    out.extend(render_columns_merged_with(
        &blocked,
        &in_progress,
        &backlog,
        ColumnLayout {
            total_width: options.width,
            height,
            limit: options.limit,
            color: options.color,
            cards_per_row: options.cards_per_row,
            statuses: options.statuses,
        },
    ));
    out.extend(acknowledged);
    out.extend(status);
    out
}

#[cfg(test)]
const SNAPSHOT_80: [&str; 23] = [
    "",
    "demo",
    "┌─ BLOCKED ────────────────────────────────────────────────────────────────────┐",
    "│ ┌───────────────────────────────────┐ ┌───────────────────────────────────┐  │",
    "│ │ 20261102-fixer-aaaaaa             │ │ 20261102-b-111111                 │  │",
    "│ │ work on 20261102-fixer-aaaaaa     │ │ which account should we use?      │  │",
    "│ │ claude 5m                         │ │ P1                                │  │",
    "│ └───────────── Builder ─────────────┘ └────────────── asked ──────────────┘  │",
    "└──────────────────────────────────────────────────────────────────────────────┘",
    "┌─ IN PROGRESS ────────────────────────────────────────────────────────────────┐",
    "│ ┌───────────────────────────────────┐                                        │",
    "│ │ 20261102-fixer-bbbbbb             │                                        │",
    "│ │ work on 20261102-fixer-bbbbbb     │                                        │",
    "│ │ claude 5m                         │                                        │",
    "│ └───────────── Builder ─────────────┘                                        │",
    "└──────────────────────────────────────────────────────────────────────────────┘",
    "┌─ BACKLOG ────────────────────────────────────────────────────────────────────┐",
    "│ ┌───────────────────────────────────┐                                        │",
    "│ │ 20261102-b-222222                 │                                        │",
    "│ │ write the docs                    │                                        │",
    "│ │ P2                                │                                        │",
    "│ └───────────────────────────────────┘                                        │",
    "└──────────────────────────────────────────────────────────────────────────────┘",
];
#[cfg(test)]
const SNAPSHOT_120: [&str; 23] = [
    "",
    "demo",
    "┌─ BLOCKED ────────────────────────────────────────────────────────────────────────────────────────────────────────────┐",
    "│ ┌───────────────────────────────────────────────────────┐ ┌───────────────────────────────────────────────────────┐  │",
    "│ │ 20261102-fixer-aaaaaa                                 │ │ 20261102-b-111111                                     │  │",
    "│ │ work on 20261102-fixer-aaaaaa                         │ │ which account should we use?                          │  │",
    "│ │ claude 5m                                             │ │ P1                                                    │  │",
    "│ └─────────────────────── Builder ───────────────────────┘ └──────────────────────── asked ────────────────────────┘  │",
    "└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘",
    "┌─ IN PROGRESS ────────────────────────────────────────────────────────────────────────────────────────────────────────┐",
    "│ ┌───────────────────────────────────────────────────────┐                                                            │",
    "│ │ 20261102-fixer-bbbbbb                                 │                                                            │",
    "│ │ work on 20261102-fixer-bbbbbb                         │                                                            │",
    "│ │ claude 5m                                             │                                                            │",
    "│ └─────────────────────── Builder ───────────────────────┘                                                            │",
    "└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘",
    "┌─ BACKLOG ────────────────────────────────────────────────────────────────────────────────────────────────────────────┐",
    "│ ┌───────────────────────────────────────────────────────┐                                                            │",
    "│ │ 20261102-b-222222                                     │                                                            │",
    "│ │ write the docs                                        │                                                            │",
    "│ │ P2                                                    │                                                            │",
    "│ └───────────────────────────────────────────────────────┘                                                            │",
    "└──────────────────────────────────────────────────────────────────────────────────────────────────────────────────────┘",
];
#[cfg(test)]
const SNAPSHOT_160: [&str; 14] = [
    "",
    "demo",
    "┌─ BLOCKED ────────────────────────────────────────┐ ┌─ IN PROGRESS ────────────────────────────────────┐ ┌─ BACKLOG ────────────────────────────────────────┐",
    "│ ┌──────────────────────────────────────────────┐ │ │ ┌──────────────────────────────────────────────┐ │ │ ┌──────────────────────────────────────────────┐ │",
    "│ │ 20261102-fixer-aaaaaa                        │ │ │ │ 20261102-fixer-bbbbbb                        │ │ │ │ 20261102-b-222222                            │ │",
    "│ │ work on 20261102-fixer-aaaaaa                │ │ │ │ work on 20261102-fixer-bbbbbb                │ │ │ │ write the docs                               │ │",
    "│ │ claude 5m                                    │ │ │ │ claude 5m                                    │ │ │ │ P2                                           │ │",
    "│ └────────────────── Builder ───────────────────┘ │ │ └────────────────── Builder ───────────────────┘ │ │ └──────────────────────────────────────────────┘ │",
    "│ ┌──────────────────────────────────────────────┐ │ │                                                  │ │                                                  │",
    "│ │ 20261102-b-111111                            │ │ │                                                  │ │                                                  │",
    "│ │ which account should we use?                 │ │ │                                                  │ │                                                  │",
    "│ │ P1                                           │ │ │                                                  │ │                                                  │",
    "│ └─────────────────── asked ────────────────────┘ │ │                                                  │ │                                                  │",
    "└──────────────────────────────────────────────────┘ └──────────────────────────────────────────────────┘ └──────────────────────────────────────────────────┘",
];
#[cfg(test)]
const SNAPSHOT_200: [&str; 14] = [
    "",
    "demo",
    "┌─ BLOCKED ──────────────────────────────────────────────────────┐ ┌─ IN PROGRESS ──────────────────────────────────────────────────┐ ┌─ BACKLOG ──────────────────────────────────────────────────────┐",
    "│ ┌────────────────────────────────────────────────────────────┐ │ │ ┌────────────────────────────────────────────────────────────┐ │ │ ┌────────────────────────────────────────────────────────────┐ │",
    "│ │ 20261102-fixer-aaaaaa                                      │ │ │ │ 20261102-fixer-bbbbbb                                      │ │ │ │ 20261102-b-222222                                          │ │",
    "│ │ work on 20261102-fixer-aaaaaa                              │ │ │ │ work on 20261102-fixer-bbbbbb                              │ │ │ │ write the docs                                             │ │",
    "│ │ claude 5m                                                  │ │ │ │ claude 5m                                                  │ │ │ │ P2                                                         │ │",
    "│ └───────────────────────── Builder ──────────────────────────┘ │ │ └───────────────────────── Builder ──────────────────────────┘ │ │ └────────────────────────────────────────────────────────────┘ │",
    "│ ┌────────────────────────────────────────────────────────────┐ │ │                                                                │ │                                                                │",
    "│ │ 20261102-b-111111                                          │ │ │                                                                │ │                                                                │",
    "│ │ which account should we use?                               │ │ │                                                                │ │                                                                │",
    "│ │ P1                                                         │ │ │                                                                │ │                                                                │",
    "│ └────────────────────────── asked ───────────────────────────┘ │ │                                                                │ │                                                                │",
    "└────────────────────────────────────────────────────────────────┘ └────────────────────────────────────────────────────────────────┘ └────────────────────────────────────────────────────────────────┘",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::AccountState;
    use crate::card::{LiveAgentStatus, TaskOutcome};
    use crate::layout::{cell_width, visible_width};

    fn task(
        id: &str,
        outcome: Option<TaskOutcome>,
        live: Option<LiveAgentStatus>,
    ) -> DispatchedTaskSnapshot {
        DispatchedTaskSnapshot {
            task_id: id.into(),
            title: Some(format!("work on {id}")),
            role: "Builder".into(),
            account: "claude".into(),
            elapsed_text: "5m".into(),
            elapsed_seconds: Some(300),
            limited_count: 0,
            outcome,
            live_status: live,
            state_note: None,
            stale_pane_note: None,
            dirty_done_detail: None,
            acknowledged: false,
            corner_clock: None,
            corner_age: None,
            agent: None,
        }
    }

    fn project(name: &str, tasks: Vec<DispatchedTaskSnapshot>) -> ProjectSnapshot {
        ProjectSnapshot {
            name: name.into(),
            short: name.chars().take(4).collect(),
            tasks,
            backlog: Vec::new(),
            github: None,
        }
    }

    #[test]
    fn terminal_safety_plain_field_uses_board_escape_parser() {
        let dirty = "visible\x1b]52;c;secret\x07\x1b]8;;https://example.test\x1b\\link\x1b]8;;\x1b\\\x1b[2J\x1b[4A\x07\u{9b}2J\0\nnext";
        let clean = crate::layout::sanitize_field(dirty);
        assert!(clean.chars().all(|c| !c.is_control()), "{clean:?}");
        assert_eq!(clean, "visiblelink  \\nnext");
        assert_eq!(crate::layout::sanitize_field(&clean), clean);
        assert_eq!(
            crate::layout::sanitize_field("ordinary café 🦀"),
            "ordinary café 🦀"
        );
        assert_eq!(
            crate::layout::sanitize_field("a\r\nb\u{2028}c\u{2029}d\te"),
            "a\\nb\\nc\\nd e"
        );
    }

    #[test]
    fn render_never_overflows_and_project_color_is_stable() {
        let a = project(
            "alpha",
            vec![task(
                "20261102-fixer-a",
                None,
                Some(LiveAgentStatus::Running),
            )],
        );
        let snapshot = BoardSnapshot {
            project: a,
            fleet_health: FleetHealth::default(),
        };
        let options = RenderOptions {
            width: 120,
            height: None,
            limit: 10,
            color: false,
            cards_per_row: CardsPerRow::Auto,
            statuses: StatusFilter::all(),
        };
        let lines = render(&snapshot, &options);
        for line in &lines {
            assert!(cell_width(line) <= 120, "{line:?}");
        }
        assert_eq!(project_color("alpha"), project_color("alpha"));
    }

    #[test]
    fn project_heading_renders_each_github_kind_and_omits_when_absent() {
        let options = RenderOptions {
            width: 80,
            height: None,
            limit: 10,
            color: false,
            cards_per_row: CardsPerRow::Auto,
            statuses: StatusFilter::all(),
        };
        let labels = ["gh 3\u{2193}", "gh ok", "gh \u{2013}", "gh ?"];
        for label in labels {
            let mut project = project("alpha", Vec::new());
            project.github = Some(label.into());
            let snapshot = BoardSnapshot {
                project,
                fleet_health: FleetHealth::default(),
            };
            let lines = render(&snapshot, &options);
            assert!(
                lines.iter().any(|line| line.contains(label)),
                "missing {label:?} in {lines:?}"
            );
        }
        let project = project("alpha", Vec::new());
        let snapshot = BoardSnapshot {
            project,
            fleet_health: FleetHealth::default(),
        };
        let lines = render(&snapshot, &options);
        assert!(lines.iter().any(|line| line == "alpha"), "{lines:?}");
        assert!(lines.iter().all(|line| !line.contains("gh ")), "{lines:?}");
    }

    /// The project-name header line was once the one rendered element
    /// `render`/`render_by_project` never clipped to width (unlike every
    /// card/column/account line, all bounded via `layout.rs`'s
    /// `truncate`/`pad_to`). Reverting the `truncate()` call at either
    /// push site (render.rs:139 or :214) back to a bare `sanitize_title()`
    /// makes this fail.
    #[test]
    fn long_project_name_header_stays_within_width() {
        let long_name = "x".repeat(300);
        for width in [40usize, 80, 200] {
            let snapshot = BoardSnapshot {
                project: project(&long_name, vec![]),
                fleet_health: FleetHealth::default(),
            };
            let options = RenderOptions {
                width,
                height: None,
                limit: 10,
                color: false,
                cards_per_row: CardsPerRow::Auto,
                statuses: StatusFilter::all(),
            };
            let lines = render(&snapshot, &options);
            for line in &lines {
                assert!(cell_width(line) <= width, "width {width}: {line:?}");
            }

            let fleet = FleetSnapshot {
                projects: vec![project(&long_name, vec![])],
                fleet_health: FleetHealth::default(),
            };
            let lines = render_by_project(&fleet, &options);
            for line in &lines {
                assert!(cell_width(line) <= width, "width {width}: {line:?}");
            }
        }
    }

    /// Render-level (not primitive-level) coverage for CJK, emoji, and
    /// combining characters in every untrusted display string the header
    /// and cards carry: project name, task title, and account name. Runs
    /// through `render`, the real `board`-command entry point, at the
    /// widths the brief calls out, asserting no emitted line ever exceeds
    /// the configured width and nothing panics.
    #[test]
    fn wide_unicode_project_task_and_account_names_never_overflow_render() {
        let wide = "\u{9879}\u{76ee}\u{1F600}e\u{0301}\u{30bd}\u{30fc}\u{30c8}".repeat(20);
        let mut dispatched = task("20261102-fixer-wide", None, Some(LiveAgentStatus::Running));
        dispatched.title = Some(wide.clone());
        dispatched.agent = Some(wide.clone());

        let project_snapshot = project(&wide, vec![dispatched]);
        let fleet_health = FleetHealth {
            accounts: vec![AccountSnapshot {
                name: wide.clone(),
                model: wide.clone(),
                vendor: String::new(),
                kind: String::new(),
                state: AccountState::Available,
                seats_open: Some(1),
                seats_free: Some(1),
                seats_total: Some(2),
                over_cap: false,
                detail: None,
                quota_windows: vec![],
                tokens_24h: None,
                as_of: None,
                grants: GrantsSnapshot::default(),
                provider_error: None,
            }],
            accounts_running: None,
            accounts_capacity: None,
            seats: None,
            owed_replies: vec![],
            mail: vec![],
            last_cycle: vec![],
            grants: GrantsSnapshot::default(),
            review: vec![],
        };

        for width in [40usize, 80, 200] {
            let snapshot = BoardSnapshot {
                project: project_snapshot.clone(),
                fleet_health: fleet_health.clone(),
            };
            let options = RenderOptions {
                width,
                height: None,
                limit: 10,
                color: false,
                cards_per_row: CardsPerRow::Auto,
                statuses: StatusFilter::all(),
            };
            let lines = render(&snapshot, &options);
            for line in &lines {
                assert!(cell_width(line) <= width, "width {width}: {line:?}");
            }
        }
    }

    #[test]
    fn distinct_project_names_in_a_fixture_get_distinct_colors() {
        let names = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"];
        let colors: std::collections::HashSet<u8> =
            names.iter().map(|name| project_color(name)).collect();
        assert!(
            colors.len() >= 2,
            "expected at least two distinct colors among {names:?}, got {colors:?}"
        );
    }

    #[test]
    fn project_palette_never_maps_to_white_or_a_status_signal_color() {
        const WHITE: u8 = 97;
        let reserved = [31u8, 91, AGENT_COLOR];
        for &code in PROJECT_PALETTE.iter() {
            assert_ne!(code, WHITE, "palette must exclude white");
            assert!(
                !reserved.contains(&code),
                "palette entry {code} collides with a reserved status/agent color"
            );
        }
    }

    #[test]
    fn single_project_cards_colorize_only_when_color_is_enabled_and_no_color_stays_golden() {
        let snapshot = BoardSnapshot {
            project: mixed_board(),
            fleet_health: FleetHealth::default(),
        };
        let plain_options = RenderOptions {
            width: 80,
            height: None,
            limit: 10,
            color: false,
            cards_per_row: CardsPerRow::Auto,
            statuses: StatusFilter::all(),
        };
        let plain = render(&snapshot, &plain_options);
        assert_eq!(
            plain,
            SNAPSHOT_80.to_vec(),
            "NO_COLOR/plain rendering must stay byte-identical to the golden board"
        );
        let colored_options = RenderOptions {
            color: true,
            ..plain_options
        };
        let colored = render(&snapshot, &colored_options);
        let expected_code = format!("\u{1b}[{}m", project_color("demo"));
        assert!(
            colored.iter().any(|line| line.contains(&expected_code)),
            "{colored:?}"
        );
        assert_ne!(colored, plain);
        // The Linux board-tab screenshot showed `[92m` / `[0m` as literal
        // text with no ESC glyph. This crate does emit the ESC byte
        // (0x1b) in front of every SGR; the fragments came from
        // `watch::draw` handing those raw sequences to ratatui, which
        // dropped the ESC and drew the rest (see `watch::sgr_text`).
        assert!(
            colored.iter().any(|line| line.contains('\u{1b}')),
            "colored render must include the ESC byte, not just [NNm: {colored:?}"
        );
        assert!(
            plain.iter().all(|line| !line.contains('\u{1b}')),
            "plain render must be ESC-free: {plain:?}"
        );
    }

    #[test]
    fn render_merged_tags_every_card_with_its_project_short_name() {
        let fleet = FleetSnapshot {
            projects: vec![
                project(
                    "alpha",
                    vec![task("20261102-fixer-a", Some(TaskOutcome::Blocked), None)],
                ),
                project(
                    "bravo",
                    vec![task("20261102-fixer-b", Some(TaskOutcome::Blocked), None)],
                ),
            ],
            fleet_health: FleetHealth::default(),
        };
        let options = RenderOptions {
            width: 150,
            height: None,
            limit: 10,
            color: true,
            cards_per_row: CardsPerRow::Auto,
            statuses: StatusFilter::all(),
        };
        let lines = render_merged(&fleet, &options);
        assert!(
            lines.iter().any(|l| l.contains("alph")),
            "merged footer must name alpha's short: {lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.contains("brav")),
            "merged footer must name bravo's short: {lines:?}"
        );
        for line in &lines {
            assert!(visible_width(line) <= 150, "{line:?}");
        }
    }

    fn backlog_item(
        id: &str,
        title: &str,
        priority: u8,
        status: crate::card::BacklogStatus,
    ) -> BacklogItemSnapshot {
        BacklogItemSnapshot {
            id: id.into(),
            title: title.into(),
            priority,
            created_order: 0,
            due_text: None,
            overdue: false,
            role_hint: None,
            status,
            answered: None,
            elapsed_seconds: None,
            corner_clock: None,
            corner_age: None,
        }
    }

    /// Card `20261229-b-2849eb`: every view counts the acknowledged outcomes
    /// of each project in one line and gives them no card; a `--status`
    /// filter without IN PROGRESS drops the line. Revert: return no line from
    /// `acknowledged_lines`.
    #[test]
    fn acknowledged_outcomes_are_one_line_per_project() {
        let acknowledged = |id: &str| {
            let mut task = task(id, Some(TaskOutcome::Blocked), None);
            task.acknowledged = true;
            task
        };
        let fleet = FleetSnapshot {
            projects: vec![
                project(
                    "alpha",
                    vec![
                        acknowledged("20261102-fixer-seen01"),
                        acknowledged("20261102-fixer-seen02"),
                        task("20261102-fixer-new001", Some(TaskOutcome::Blocked), None),
                    ],
                ),
                project("bravo", vec![acknowledged("20261102-fixer-seen03")]),
            ],
            fleet_health: FleetHealth::default(),
        };
        let alpha = "2 acknowledged outcomes: multiverse tasks alpha --acknowledged";
        let bravo = "1 acknowledged outcome: multiverse tasks bravo --acknowledged";
        for height in [None, Some(60)] {
            for (view, lines) in every_view(&fleet, &options(80, height)) {
                let count = |wanted: &str| lines.iter().filter(|line| *line == wanted).count();
                assert_eq!(count(alpha), 1, "{view}: {lines:?}");
                assert_eq!(count(bravo), usize::from(view != "render"), "{view}");
                let text = lines.join("\n");
                assert!(!text.contains("seen0"), "{view}: {text}");
                assert!(text.contains("new001"), "{view}: {text}");
            }
        }
        let blocked_only = RenderOptions {
            statuses: StatusFilter::from_keys([BoardColumn::Blocked]),
            ..options(80, None)
        };
        for (view, lines) in every_view(&fleet, &blocked_only) {
            let text = lines.join("\n");
            assert!(!text.contains("acknowledged"), "{view}: {text}");
            assert!(!text.contains("new001"), "{view}: {text}");
        }
        let narrow = acknowledged_lines(&fleet.projects[0], &options(40, None));
        assert_eq!(
            narrow,
            [
                "2 acknowledged outcomes: multiverse",
                "tasks alpha --acknowledged"
            ]
        );
    }

    /// What waits for its Nexus comes before a lane that has waited longer.
    /// Revert: drop `needs_nexus` from `in_progress_cmp`.
    #[test]
    fn what_a_nexus_has_to_look_at_is_first_in_progress() {
        let mut running = task(
            "20261102-fixer-running",
            None,
            Some(LiveAgentStatus::Running),
        );
        running.elapsed_seconds = Some(9_000);
        let new = task("20261102-fixer-blocked", Some(TaskOutcome::Blocked), None);
        let fleet = FleetSnapshot {
            projects: vec![project("alpha", vec![running, new])],
            fleet_health: FleetHealth::default(),
        };
        let one_up = RenderOptions {
            cards_per_row: CardsPerRow::One,
            ..options(80, None)
        };
        for (view, lines) in every_view(&fleet, &one_up) {
            let row = |id: &str| lines.iter().position(|line| line.contains(id));
            let (first, second) = (row("fixer-blocked"), row("fixer-running"));
            assert!(first.is_some() && first < second, "{view}: {lines:?}");
        }
    }

    /// A board with one card in each of BLOCKED (a lane at a prompt),
    /// BLOCKED (an unanswered ask), IN PROGRESS, and BACKLOG — enough of a
    /// mix to exercise n-up packing (two BLOCKED cards) and the plain
    /// single-card columns together.
    fn mixed_board() -> ProjectSnapshot {
        let mut project = project(
            "demo",
            vec![
                task(
                    "20261102-fixer-aaaaaa",
                    None,
                    Some(LiveAgentStatus::HerdrBlocked),
                ),
                task(
                    "20261102-fixer-bbbbbb",
                    None,
                    Some(LiveAgentStatus::Running),
                ),
            ],
        );
        project.backlog = vec![
            backlog_item(
                "20261102-b-111111",
                "which account should we use?",
                1,
                crate::card::BacklogStatus::Asked,
            ),
            backlog_item(
                "20261102-b-222222",
                "write the docs",
                2,
                crate::card::BacklogStatus::Open,
            ),
        ];
        project
    }

    /// Pins `render`'s output at the common terminal widths this task was
    /// asked to keep byte-stable: a regression guard against the n-up
    /// packing this task ported (`board.py`'s `_column_parts`/`_n_up_rows`/
    /// `_resolve_cards_per_row`) silently drifting again. Not a claim that
    /// these are the only correct strings — a deliberate change to the
    /// layout should update them deliberately, the same way any other
    /// pinned-output test is updated.
    #[test]
    fn snapshot_render_at_common_terminal_widths() {
        let snapshot = BoardSnapshot {
            project: mixed_board(),
            fleet_health: FleetHealth::default(),
        };
        for width in [80usize, 120, 160, 200] {
            let options = RenderOptions {
                width,
                height: None,
                limit: 10,
                color: false,
                cards_per_row: CardsPerRow::Auto,
                statuses: StatusFilter::all(),
            };
            let lines = render(&snapshot, &options);
            for line in &lines {
                assert!(cell_width(line) <= width, "width {width}: {line:?}");
            }
            let golden: &[&str] = match width {
                80 => &SNAPSHOT_80,
                120 => &SNAPSHOT_120,
                160 => &SNAPSHOT_160,
                200 => &SNAPSHOT_200,
                _ => unreachable!(),
            };
            assert_eq!(lines, golden, "width {width}");
        }
    }

    /// Snapshot-to-render: grant state reaches the STATUS row through
    /// `FleetHealth` alone; rendering reads nothing else.
    #[test]
    fn render_carries_fleet_grant_state_into_the_status_row() {
        use crate::status_cards::GrantEntry;
        let options = RenderOptions {
            width: 200,
            height: None,
            limit: 10,
            color: false,
            cards_per_row: CardsPerRow::Auto,
            statuses: StatusFilter::all(),
        };
        let seats = SeatsSnapshot {
            working: Some(0),
            live_agents: Some(0),
            open_seats: Some(2),
            seat_cap: 2,
            unrecognized: vec![],
        };
        let mut snapshot = BoardSnapshot {
            project: project("alpha", vec![]),
            fleet_health: FleetHealth {
                seats: Some(seats),
                ..FleetHealth::default()
            },
        };
        let absent = render(&snapshot, &options).join("\n");
        assert!(!absent.contains("GRANTS"), "{absent}");
        snapshot.fleet_health.grants = GrantsSnapshot::Known(vec![GrantEntry {
            id: "grant-a".into(),
            project: "alpha".into(),
            remaining: 2,
            used: 0,
            total: 2,
            expires_in: "45m".into(),
            seat: None,
            role: None,
        }]);
        let active = render(&snapshot, &options).join("\n");
        assert!(active.contains("GRANTS (2)"), "{active}");
        assert!(
            active.contains("alpha  2 left · 0/2 used · exp 45m"),
            "{active}"
        );
        snapshot.fleet_health.grants = GrantsSnapshot::Unknown;
        let unknown = render(&snapshot, &options).join("\n");
        assert!(unknown.contains("GRANTS (?)"), "{unknown}");
    }

    #[test]
    fn render_carries_pinned_project_review_policy_into_the_status_row() {
        let options = RenderOptions {
            width: 260,
            height: None,
            limit: 10,
            color: false,
            cards_per_row: CardsPerRow::Auto,
            statuses: StatusFilter::all(),
        };
        let mut snapshot = BoardSnapshot {
            project: project("project-a", vec![]),
            fleet_health: FleetHealth {
                seats: Some(SeatsSnapshot {
                    working: Some(0),
                    live_agents: Some(0),
                    open_seats: Some(2),
                    seat_cap: 2,
                    unrecognized: vec![],
                }),
                ..FleetHealth::default()
            },
        };
        let absent = render(&snapshot, &options).join("\n");
        assert!(!absent.contains("REVIEW"), "{absent}");
        snapshot.fleet_health.review = vec![ReviewEntry {
            project: "project-a".into(),
            seat: Some("seat-a".into()),
            single_vendor_review: true,
            borrowed_critics: vec![],
        }];
        let pinned = render(&snapshot, &options).join("\n");
        assert!(pinned.contains("REVIEW"), "{pinned}");
        assert!(
            pinned.contains("project-a  seat-a · single-vendor review"),
            "{pinned}"
        );
    }

    #[test]
    fn render_never_emits_the_not_a_lane_diagnostic() {
        let snapshot = BoardSnapshot {
            project: project("alpha", vec![]),
            fleet_health: FleetHealth {
                accounts: vec![AccountSnapshot {
                    name: "claude".into(),
                    model: String::new(),
                    vendor: String::new(),
                    kind: String::new(),
                    state: AccountState::Available,
                    seats_open: Some(1),
                    seats_free: Some(1),
                    seats_total: Some(2),
                    over_cap: false,
                    detail: None,
                    quota_windows: vec![],
                    tokens_24h: None,
                    as_of: None,
                    grants: GrantsSnapshot::default(),
                    provider_error: None,
                }],
                accounts_running: None,
                accounts_capacity: None,
                seats: None,
                owed_replies: vec![],
                mail: vec![],
                last_cycle: vec![],
                grants: GrantsSnapshot::default(),
                review: vec![],
            },
        };
        let options = RenderOptions {
            width: 100,
            height: None,
            limit: 10,
            color: false,
            cards_per_row: CardsPerRow::Auto,
            statuses: StatusFilter::all(),
        };
        let lines = render(&snapshot, &options);
        assert!(lines.iter().all(|l| !l.contains("not a lane")));
    }

    fn assert_no_injected_escapes(lines: &[String]) {
        for line in lines {
            assert!(!line.contains('\u{1b}'), "ESC survived: {line:?}");
            assert!(!line.contains('\u{07}'), "BEL survived: {line:?}");
            assert!(
                !line.chars().any(|c| matches!(
                    c,
                    '\u{90}' | '\u{98}' | '\u{9b}' | '\u{9d}' | '\u{9e}' | '\u{9f}'
                )),
                "C1 introducer survived: {line:?}"
            );
            assert!(!line.contains("]52;"), "{line:?}");
            assert!(!line.contains("[2J"), "{line:?}");
            assert!(!line.contains("pwned"), "{line:?}");
            assert!(!line.contains("QUJDRA"), "{line:?}");
        }
    }

    /// Injects OSC 52 / OSC 0 / CSI / C1 into every untrusted field the
    /// board actually prints from a task or backlog card — title, agent
    /// (pane name), and pane-derived status notes — and asserts none of
    /// those sequences survive in the rendered frame.
    #[test]
    fn untrusted_task_title_card_title_agent_and_pane_text_cannot_inject_terminal_sequences() {
        let osc52 = "\u{1b}]52;c;QUJDRA==\u{07}";
        let osc0 = "\u{1b}]0;pwned\u{07}";
        let csi = "\u{1b}[2J";
        let c1 = "\u{9b}2K";

        let mut dispatched = task(
            "20261102-fixer-cccccc",
            None,
            Some(LiveAgentStatus::Running),
        );
        dispatched.title = Some(format!("task{osc52}title"));
        dispatched.agent = Some(format!("agent{csi}name"));
        dispatched.state_note = Some(format!("note{osc0}live"));
        dispatched.stale_pane_note = Some(format!("pane{c1}text"));

        let mut project = project("demo", vec![dispatched]);
        project.name = format!("proj{osc52}ect");
        project.backlog = vec![backlog_item(
            "20261102-b-333333",
            &format!("card{osc0}title"),
            1,
            crate::card::BacklogStatus::Open,
        )];

        let snapshot = BoardSnapshot {
            project,
            fleet_health: FleetHealth::default(),
        };
        let options = RenderOptions {
            width: 80,
            height: None,
            limit: 10,
            color: false,
            cards_per_row: CardsPerRow::Auto,
            statuses: StatusFilter::all(),
        };
        let lines = render(&snapshot, &options);
        assert_no_injected_escapes(&lines);
        let joined = lines.join("\n");
        assert!(joined.contains("tasktitle"), "{joined}");
        assert!(joined.contains("cardtitle"), "{joined}");
        assert!(joined.contains("agentname"), "{joined}");
        assert!(joined.contains("panetext"), "{joined}");
        assert!(joined.contains("notelive"), "{joined}");
        assert!(joined.contains("project"), "{joined}");
    }

    /// Every section the board can print (ACCOUNTS, a project heading,
    /// all three columns, and every STATUS card), each fed hostile text:
    /// wide CJK, emoji, combining marks, and terminal escapes.
    fn hostile_full_fleet(projects: usize, tasks_per_project: usize) -> FleetSnapshot {
        use crate::status_cards::GrantEntry;
        let hostile = "\u{9879}\u{76ee}\u{1F600}e\u{0301}\u{1b}]52;c;QUJDRA==\u{07}\u{9b}2K";
        let mut out = Vec::new();
        for p in 0..projects {
            let tasks = (0..tasks_per_project)
                .map(|t| {
                    let outcome = match t % 3 {
                        0 => Some(TaskOutcome::Blocked),
                        _ => None,
                    };
                    let mut dispatched = task(
                        &format!("20261102-fixer-{p:03}{t:04}"),
                        outcome,
                        Some(LiveAgentStatus::Running),
                    );
                    dispatched.title = Some(format!("{hostile} task {t}"));
                    dispatched.agent = Some(hostile.into());
                    dispatched
                })
                .collect();
            let mut snapshot = project(&format!("{hostile}{p}"), tasks);
            snapshot.github = Some(format!("gh {hostile}"));
            snapshot.backlog = (0..3)
                .map(|b| {
                    backlog_item(
                        &format!("20261102-b-{p:03}{b:03}"),
                        &format!("{hostile} card {b}"),
                        (b % 4) as u8,
                        if b == 0 {
                            crate::card::BacklogStatus::Asked
                        } else {
                            crate::card::BacklogStatus::Open
                        },
                    )
                })
                .collect();
            out.push(snapshot);
        }
        let account = AccountSnapshot {
            name: hostile.into(),
            model: hostile.into(),
            vendor: String::new(),
            kind: String::new(),
            state: AccountState::HalfOpen,
            seats_open: Some(1),
            seats_free: Some(1),
            seats_total: Some(2),
            over_cap: true,
            detail: Some(hostile.into()),
            quota_windows: vec![format!("5h: {hostile}")],
            tokens_24h: Some(hostile.into()),
            as_of: Some(hostile.into()),
            grants: GrantsSnapshot::default(),
            provider_error: Some(hostile.into()),
        };
        FleetSnapshot {
            fleet_health: FleetHealth {
                accounts: vec![account.clone(), account],
                accounts_running: Some(1),
                accounts_capacity: Some(4),
                seats: Some(SeatsSnapshot {
                    working: Some(1),
                    live_agents: Some(1),
                    open_seats: Some(1),
                    seat_cap: 4,
                    unrecognized: vec![hostile.into()],
                }),
                owed_replies: (0..projects)
                    .map(|p| OwedReply {
                        project: format!("{hostile}{p}"),
                        sender: hostile.into(),
                        seq: p as u64,
                        wait_text: "3m".into(),
                        warn: p % 2 == 0,
                    })
                    .collect(),
                mail: vec![MailEntry {
                    project: hostile.into(),
                    unread: 2,
                    last_look_age: Some(hostile.into()),
                }],
                last_cycle: vec![LastCycleEntry {
                    project: hostile.into(),
                    mail_at: Some("1m".into()),
                    reconcile_at: None,
                    backlog_at: Some(hostile.into()),
                    overdue: true,
                    parked: false,
                    dormant: false,
                }],
                grants: GrantsSnapshot::Known(vec![GrantEntry {
                    id: "grant-a".into(),
                    project: hostile.into(),
                    remaining: 1,
                    used: 0,
                    total: 1,
                    expires_in: "1h".into(),
                    seat: Some(hostile.into()),
                    role: Some(hostile.into()),
                }]),
                review: vec![ReviewEntry {
                    project: hostile.into(),
                    seat: Some(hostile.into()),
                    single_vendor_review: true,
                    borrowed_critics: vec![hostile.into()],
                }],
            },
            projects: out,
        }
    }

    fn options(width: usize, height: Option<usize>) -> RenderOptions {
        RenderOptions {
            width,
            height,
            limit: 10,
            color: true,
            cards_per_row: CardsPerRow::Auto,
            statuses: StatusFilter::all(),
        }
    }

    /// Each of the three public renderers over one hostile fleet.
    fn every_view(
        fleet: &FleetSnapshot,
        options: &RenderOptions,
    ) -> Vec<(&'static str, Vec<String>)> {
        let single = BoardSnapshot {
            project: fleet.projects[0].clone(),
            fleet_health: fleet.fleet_health.clone(),
        };
        vec![
            ("render", render(&single, options)),
            ("by_project", render_by_project(fleet, options)),
            ("merged", render_merged(fleet, options)),
        ]
    }

    /// Width-zero policy: below `MIN_BOARD_WIDTH` columns or
    /// `MIN_BOARD_HEIGHT` rows the board is one `TOO_SMALL` line clipped to
    /// the width (empty at 0); from the minimum up to 500 columns, every
    /// section renders and no line is wider than the terminal.
    #[test]
    fn extreme_dimensions_render_too_small_or_fit_with_hostile_text() {
        let fleet = hostile_full_fleet(2, 4);
        for width in [0usize, 1, 2, 9, 10, 11, 40, 500] {
            for height in [
                None,
                Some(0),
                Some(1),
                Some(2),
                Some(3),
                Some(24),
                Some(500),
            ] {
                let plain = RenderOptions {
                    color: false,
                    ..options(width, height)
                };
                for (_, lines) in every_view(&fleet, &plain) {
                    assert_no_injected_escapes(&lines);
                }
                for (view, lines) in every_view(&fleet, &options(width, height)) {
                    let at = format!("{view} at {width}x{height:?}");
                    for line in &lines {
                        assert!(visible_width(line) <= width, "{at}: {line:?}");
                    }
                    let short = height.is_some_and(|rows| rows < MIN_BOARD_HEIGHT);
                    if width < MIN_BOARD_WIDTH || short {
                        assert_eq!(lines, vec![truncate(TOO_SMALL, width)], "{at}");
                    } else if width < 40 {
                        // Titles clip at these widths; the board still lays out.
                        assert!(lines.len() > 1, "{at}: {lines:?}");
                    } else {
                        let joined = lines.join("\n");
                        for section in ["ACCOUNTS", "SEATS", "BLOCKED", "BACKLOG"] {
                            assert!(joined.contains(section), "{at} lost {section}:\n{joined}");
                        }
                    }
                }
            }
        }
        assert_eq!(truncate(TOO_SMALL, 0), "");
        assert_eq!(truncate(TOO_SMALL, 1), "…");
        assert_eq!(truncate(TOO_SMALL, 500), TOO_SMALL);
    }

    /// 200 projects and 5000 tasks: output stays bounded by the column
    /// card limit (the merged view does not grow with the task count), and
    /// the whole render finishes far inside a generous bound — a hang
    /// guard against a quadratic regression, not a latency target.
    #[test]
    fn large_fleet_renders_bounded_output_in_bounded_time() {
        let started = std::time::Instant::now();
        let fleet = hostile_full_fleet(200, 25);
        assert_eq!(
            fleet.projects.iter().map(|p| p.tasks.len()).sum::<usize>(),
            5000
        );
        // Already past every column's card limit, so only the STATUS row's
        // per-project owed replies can still grow between the two.
        let small = hostile_full_fleet(20, 25);
        for width in [80usize, 500] {
            let options = RenderOptions {
                color: false,
                ..options(width, None)
            };
            let merged = render_merged(&fleet, &options);
            let merged_small = render_merged(&small, &options);
            for line in &merged {
                assert!(visible_width(line) <= width, "{line:?}");
            }
            // The columns are capped at `limit` cards plus a `+N more`
            // footer each; one owed-reply line per extra project is the
            // only growth.
            let status_growth = 200 - 20;
            assert!(
                merged.len() <= merged_small.len() + status_growth,
                "{} lines vs {} for the small fleet",
                merged.len(),
                merged_small.len()
            );
            assert!(merged.iter().any(|line| line.contains("more")));
            let by_project = render_by_project(&fleet, &options);
            let per_project = render_by_project(&small, &options).len() / 20;
            assert!(by_project.len() <= per_project * 200 + status_growth);
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(60),
            "rendering 5000 tasks took {:?}",
            started.elapsed()
        );
    }
}
