//! `Card`/`PlacedCard`: the per-item renderable unit, and the input
//! snapshot types a caller (the CLI lane, eventually) fills in from
//! resolved task/backlog data. `mv-board` never reads `.multiverse/`
//! itself — these structs are the whole contract with that side effect.

/// Which board column a card belongs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Column {
    Blocked,
    InProgress,
    Backlog,
}

/// What a dispatched lane's own pane and status file say about it.
/// [`placement`] turns it into a column. Only [`Self::HerdrBlocked`] and
/// [`Self::PromptBlocked`] mean that a prompt is open in a live pane, which
/// agents may not answer; every other value waits on the lane or its Nexus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveAgentStatus {
    Running,
    Awaiting,
    Unrecorded,
    Stalled,
    /// Herdr itself reports the pane as blocked.
    HerdrBlocked,
    /// The prompt classifier caught a dialog Herdr mislabels idle/done/unknown.
    PromptBlocked,
    /// The status file holds a token outside `done`/`blocked`/`failed` — a
    /// garbled (e.g. truncated) write, not silence. Always wins over
    /// `Running`/`Stalled`/`Awaiting`, no matter what the live pane
    /// reports — card `20261117-b-46b159`, matching `tasks`'s own
    /// `garbled` row (card `20261117-b-437eeb`). Only a prompt open in the
    /// lane's own pane goes before it, since that waits for the human.
    Garbled,
}

/// A task's recorded terminal outcome, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskOutcome {
    Done,
    Blocked,
    Failed,
}

/// Why a `done` lane is not known to be clean.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DirtyDone {
    /// `git status` listed uncommitted changes: the counts and first paths.
    Uncommitted(String),
    /// The lane is on disk but `git status` failed or did not finish, so
    /// nobody knows whether it holds any.
    Unreadable,
}

/// A dispatched task, already resolved by the caller from `mv-state::tasks`
/// plus a live Herdr `agent list` snapshot. Field names mirror
/// `board.py`'s `_Card` inputs (`account elapsed [limited ×N]` status text,
/// `_state_note`/`_stale_pane_note`/dirty-done detail).
#[derive(Debug, Clone)]
pub struct DispatchedTaskSnapshot {
    pub task_id: String,
    pub title: Option<String>,
    /// Display role name. Left as an opaque string rather than an enum:
    /// role display naming (old vs. new names) is `mv-config`'s call, not
    /// board's — see `result.md` for why this crate doesn't take a side.
    pub role: String,
    pub account: String,
    pub elapsed_text: String,
    /// Seconds elapsed, used only for sort order (longest-waiting first).
    /// `None` sorts last, matching Python's "unknown last".
    pub elapsed_seconds: Option<u64>,
    pub limited_count: u32,
    pub outcome: Option<TaskOutcome>,
    /// For a recorded outcome, `None` means that its own pane is not live.
    pub live_status: Option<LiveAgentStatus>,
    /// `"awaiting, no live agent"` / `"unrecorded, needs --reconcile"` / etc.
    pub state_note: Option<String>,
    /// `"stale: pane gone <age>"` past `STALE_AFTER_MINUTES`.
    pub stale_pane_note: Option<String>,
    /// Set when the status file says `done` but the lane has uncommitted
    /// changes, or git could not read it.
    pub dirty_done_detail: Option<DirtyDone>,
    /// Whether the outcome recorded last is itself acknowledged. A newer
    /// outcome after an acknowledgement is not.
    pub acknowledged: bool,
    /// Pre-formatted top-right corner clock, from `finished_at` or
    /// `dispatched_at` (`board.py`'s `_task_card.corner_when`).
    pub corner_clock: Option<String>,
    pub corner_age: Option<String>,
    /// Live Herdr pane name, when one is recorded. Empty means the
    /// agent line is omitted — the account still lives on `status_text`.
    pub agent: Option<String>,
}

/// A backlog item's current lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BacklogStatus {
    Open,
    Asked,
    Done,
}

/// A backlog card, resolved by the caller from `mv-state::backlog`.
#[derive(Debug, Clone)]
pub struct BacklogItemSnapshot {
    pub id: String,
    pub title: String,
    pub priority: u8,
    /// Monotonic creation order; lower sorts earlier within a priority.
    pub created_order: u64,
    pub due_text: Option<String>,
    pub overdue: bool,
    pub role_hint: Option<String>,
    pub status: BacklogStatus,
    /// Only meaningful when `status == Asked`: how the item was answered, in
    /// words. An `asked` item with an answer moves to BACKLOG, not BLOCKED.
    pub answered: Option<&'static str>,
    pub elapsed_seconds: Option<u64>,
    /// Pre-formatted top-right corner clock, from `item.updated_at`.
    pub corner_clock: Option<String>,
    pub corner_age: Option<String>,
}

/// One renderable card: a dispatched task or a backlog item, already
/// reduced to display text.
#[derive(Debug, Clone)]
pub struct Card {
    pub id_line: String,
    pub title: String,
    pub agent: Option<String>,
    pub status_text: Option<String>,
    pub priority: Option<u8>,
    pub due_text: Option<String>,
    pub overdue: bool,
    pub role: Option<String>,
    /// Top-right corner clock (`"04:08"` / `"yday 04:08"` / `"Oct 12"`),
    /// already formatted by the caller from `corner_when`. Empty means
    /// the card draws a plain top border.
    pub corner_clock: Option<String>,
    /// Top-right corner age (`"12m"`), paired with [`Self::corner_clock`].
    /// Dropped first as the card narrows (`board.py`'s `_card_top`).
    pub corner_age: Option<String>,
    /// Sort-only: not rendered.
    pub(crate) wait_seconds: Option<u64>,
    pub(crate) acknowledged: bool,
    pub(crate) needs_nexus: bool,
}

/// A `Card` carrying its project's color tag. `render`'s single-project
/// cards get a color but leave `project_short` blank — the project is
/// already named in the heading above the columns; the merged fleet view
/// is the one that needs the label, since its cards come from several
/// projects at once.
#[derive(Debug, Clone)]
pub struct PlacedCard {
    pub card: Card,
    pub project_short: Option<String>,
    pub color: Option<u8>,
    pub agent_color: Option<u8>,
}

/// Where a dispatched task belongs on the board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// BLOCKED: a prompt is open in its live pane, and only the human may
    /// answer it.
    Blocked,
    /// IN PROGRESS, sorted first: its Nexus has to look at it.
    NeedsNexus,
    /// IN PROGRESS.
    InProgress,
    /// No column: a blocked outcome that was acknowledged and has no live
    /// pane. Each project counts these in one line.
    Acknowledged,
    /// No column: it ended `done` or `failed`.
    Settled,
}

/// The words on every card that waits for its Nexus and not for the human.
pub const NEXUS_HAS_TO_LOOK: &str = "its Nexus has to look";

/// The one rule for where a dispatched task goes. The human's own words:
/// "blocked are ones that require my response only" (card
/// `20261229-b-2849eb`). `status --json` counts lanes by the same rule.
///
/// A `state_note` starting `"queued, position "` is a ticket with no pane and
/// no outcome (dispatch-queue.md §11). A dirty or unreadable `done` lane and
/// a `"pane gone, status "` note stay visible whatever outcome is recorded:
/// the status file alone never settles them.
pub fn placement(task: &DispatchedTaskSnapshot) -> Placement {
    let noted = |prefix: &str| {
        task.state_note
            .as_deref()
            .is_some_and(|note| note.starts_with(prefix))
    };
    if noted("queued, position ") {
        return Placement::InProgress;
    }
    let unsettled = task.dirty_done_detail.is_some() || noted("pane gone, status ");
    if !unsettled && matches!(task.outcome, Some(TaskOutcome::Done | TaskOutcome::Failed)) {
        return Placement::Settled;
    }
    match task.live_status {
        Some(LiveAgentStatus::HerdrBlocked | LiveAgentStatus::PromptBlocked) => {
            return Placement::Blocked
        }
        Some(LiveAgentStatus::Garbled) => return Placement::NeedsNexus,
        _ => {}
    }
    match task.outcome {
        _ if unsettled => Placement::NeedsNexus,
        Some(TaskOutcome::Blocked) if !task.acknowledged => Placement::NeedsNexus,
        Some(TaskOutcome::Blocked) if task.live_status.is_none() => Placement::Acknowledged,
        _ => Placement::InProgress,
    }
}

fn status_text(snapshot: &DispatchedTaskSnapshot) -> String {
    // `board.py`'s `_task_card`: account, compact elapsed, then
    // `limited ×N` with no brackets — role lives on the bottom rail.
    let mut parts = vec![snapshot.account.as_str(), snapshot.elapsed_text.as_str()];
    let limited = format!("limited ×{}", snapshot.limited_count);
    if snapshot.limited_count > 0 {
        parts.push(&limited);
    }
    parts.join(" ")
}

/// Build the renderable card for one dispatched task.
pub fn task_card(snapshot: &DispatchedTaskSnapshot) -> Card {
    let needs_nexus = placement(snapshot) == Placement::NeedsNexus;
    let mut notes = Vec::new();
    if needs_nexus && snapshot.outcome == Some(TaskOutcome::Blocked) {
        notes.push("recorded blocked".to_string());
    }
    if let Some(note) = &snapshot.state_note {
        notes.push(note.clone());
    }
    if let Some(note) = &snapshot.stale_pane_note {
        notes.push(note.clone());
    }
    // A dirty-done detail always wins over the acknowledged note: once a
    // lane is flagged for uncommitted changes, or as unreadable, showing just
    // "acknowledged" would hide that it still needs a decision.
    match &snapshot.dirty_done_detail {
        Some(DirtyDone::Uncommitted(detail)) => notes.push(format!(
            "done but lane has uncommitted changes({detail}): commit, or record failed/superseded"
        )),
        Some(DirtyDone::Unreadable) => notes.push(
            "done but git could not read the lane: check it for uncommitted work before pruning"
                .to_string(),
        ),
        None if snapshot.acknowledged => notes.push("acknowledged".to_string()),
        None => {}
    }
    let mut status = status_text(snapshot);
    if needs_nexus {
        // Before the reason: a card shows two lines of this text at most.
        status.push_str(&format!(", {NEXUS_HAS_TO_LOOK}: {}", notes.join(", ")));
    } else if !notes.is_empty() {
        // Python joins notes with `", "`, not an em-dash.
        status.push_str(", ");
        status.push_str(&notes.join(", "));
    }
    Card {
        id_line: snapshot.task_id.clone(),
        title: snapshot.title.clone().unwrap_or_default(),
        agent: snapshot.agent.clone(),
        status_text: Some(status),
        priority: None,
        due_text: None,
        overdue: false,
        role: Some(snapshot.role.clone()).filter(|role| !role.is_empty()),
        corner_clock: snapshot.corner_clock.clone(),
        corner_age: snapshot.corner_age.clone(),
        wait_seconds: snapshot.elapsed_seconds,
        acknowledged: snapshot.acknowledged,
        needs_nexus,
    }
}

/// Build the renderable card for one backlog item. An unanswered `asked`
/// item puts `"asked"` in the bottom-rail role slot (`board.py`'s
/// `_backlog_card`); an answered one puts `"answered"` and sits in
/// BACKLOG. An answer from the local page says so on its own line, since a
/// narrow card drops a long footer. The top-right corner is the item's
/// `updated_at` clock, not the role word.
pub fn backlog_card(item: &BacklogItemSnapshot) -> Card {
    let role = match item.status {
        BacklogStatus::Asked if item.answered.is_some() => Some("answered".to_string()),
        BacklogStatus::Asked => Some("asked".to_string()),
        _ => item.role_hint.clone().filter(|role| !role.is_empty()),
    };
    // Avoid double-prefixing: some callers already format `due_text` as
    // `"due ..."` themselves, others pass the bare value.
    let due_text = item.due_text.as_ref().map(|due| {
        if due.starts_with("due ") {
            due.clone()
        } else {
            format!("due {due}")
        }
    });
    Card {
        id_line: item.id.clone(),
        title: item.title.clone(),
        agent: None,
        status_text: item
            .answered
            .filter(|words| item.status == BacklogStatus::Asked && *words != "answered")
            .map(str::to_string),
        priority: Some(item.priority),
        due_text,
        overdue: item.overdue,
        role,
        corner_clock: item.corner_clock.clone(),
        corner_age: item.corner_age.clone(),
        wait_seconds: item.elapsed_seconds,
        acknowledged: item.answered.is_some(),
        needs_nexus: false,
    }
}

/// Split dispatched tasks into (BLOCKED, IN PROGRESS), by [`placement`].
pub fn split_dispatched(tasks: &[DispatchedTaskSnapshot]) -> (Vec<Card>, Vec<Card>) {
    let mut blocked = Vec::new();
    let mut in_progress = Vec::new();
    for task in tasks {
        match placement(task) {
            Placement::Blocked => blocked.push(task_card(task)),
            Placement::NeedsNexus | Placement::InProgress => in_progress.push(task_card(task)),
            Placement::Acknowledged | Placement::Settled => {}
        }
    }
    (blocked, in_progress)
}

/// Split backlog items into (BLOCKED, BACKLOG). BLOCKED holds the questions
/// without an answer that counts. `done` renders in neither.
pub fn split_backlog(items: &[BacklogItemSnapshot]) -> (Vec<Card>, Vec<Card>) {
    let mut blocked = Vec::new();
    let mut backlog = Vec::new();
    for item in items {
        match item.status {
            BacklogStatus::Done => continue,
            BacklogStatus::Open => backlog.push(backlog_card(item)),
            BacklogStatus::Asked => {
                if item.answered.is_some() {
                    backlog.push(backlog_card(item));
                } else {
                    blocked.push(backlog_card(item));
                }
            }
        }
    }
    (blocked, backlog)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatched(
        outcome: Option<TaskOutcome>,
        live: Option<LiveAgentStatus>,
    ) -> DispatchedTaskSnapshot {
        DispatchedTaskSnapshot {
            task_id: "20261102-fixer-abc123".into(),
            title: Some("do the thing".into()),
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

    /// Each task's column, and the text on its card.
    fn placed(task: DispatchedTaskSnapshot) -> (&'static str, String) {
        let (blocked, in_progress) = split_dispatched(&[task]);
        let text = |cards: &[Card]| cards[0].status_text.clone().unwrap();
        match (blocked.len(), in_progress.len()) {
            (1, 0) => ("BLOCKED", text(&blocked)),
            (0, 1) => ("IN PROGRESS", text(&in_progress)),
            (0, 0) => ("", String::new()),
            both => panic!("one task gave {both:?} cards"),
        }
    }

    /// Card `20261229-b-2849eb`. Revert: give a blocked outcome
    /// `Placement::Blocked` in `placement`.
    #[test]
    fn a_new_blocked_outcome_waits_for_its_nexus_in_progress() {
        let t = dispatched(Some(TaskOutcome::Blocked), None);
        assert_eq!(placement(&t), Placement::NeedsNexus);
        assert_eq!(
            placed(t),
            (
                "IN PROGRESS",
                "claude 5m, its Nexus has to look: recorded blocked".into()
            )
        );
    }

    /// Revert: drop the `Placement::Acknowledged` arm in `placement`.
    #[test]
    fn an_acknowledged_outcome_without_a_live_pane_leaves_the_columns() {
        let mut t = dispatched(Some(TaskOutcome::Blocked), None);
        t.acknowledged = true;
        assert_eq!(placement(&t), Placement::Acknowledged);
        assert_eq!(placed(t).0, "");
    }

    #[test]
    fn an_acknowledged_outcome_with_a_live_pane_keeps_its_card() {
        for (live, column) in [
            (LiveAgentStatus::HerdrBlocked, "BLOCKED"),
            (LiveAgentStatus::PromptBlocked, "BLOCKED"),
            (LiveAgentStatus::Stalled, "IN PROGRESS"),
            (LiveAgentStatus::Running, "IN PROGRESS"),
        ] {
            let mut t = dispatched(Some(TaskOutcome::Blocked), Some(live));
            t.acknowledged = true;
            let (found, text) = placed(t);
            assert_eq!(found, column, "{live:?}");
            assert_eq!(text, "claude 5m, acknowledged", "{live:?}");
        }
    }

    /// A lane that only waits is never in BLOCKED, whatever it waits for.
    #[test]
    fn a_lane_without_a_prompt_is_not_in_blocked() {
        for live in [
            None,
            Some(LiveAgentStatus::Running),
            Some(LiveAgentStatus::Awaiting),
            Some(LiveAgentStatus::Unrecorded),
            Some(LiveAgentStatus::Stalled),
        ] {
            assert_eq!(
                placed(dispatched(None, live)),
                ("IN PROGRESS", "claude 5m".into()),
                "{live:?}"
            );
        }
    }

    #[test]
    fn a_herdr_blocked_live_agent_lands_in_blocked_not_in_progress() {
        let t = dispatched(None, Some(LiveAgentStatus::HerdrBlocked));
        let (blocked, in_progress) = split_dispatched(&[t]);
        assert_eq!(blocked.len(), 1);
        assert!(in_progress.is_empty());
    }

    #[test]
    fn a_garbled_status_waits_for_its_nexus_in_progress() {
        let mut t = dispatched(None, Some(LiveAgentStatus::Garbled));
        t.state_note = Some("status file holds an unrecognized value".into());
        assert_eq!(
            placed(t),
            (
                "IN PROGRESS",
                "claude 5m, its Nexus has to look: status file holds an unrecognized value".into()
            )
        );
    }

    #[test]
    fn a_prompt_blocked_running_task_lands_in_blocked_with_its_note() {
        let mut t = dispatched(None, Some(LiveAgentStatus::PromptBlocked));
        t.state_note = Some("stalled, agent is live but not working".into());
        let (blocked, _) = split_dispatched(&[t]);
        assert_eq!(blocked.len(), 1);
        assert!(blocked[0]
            .status_text
            .as_ref()
            .unwrap()
            .contains("stalled, agent is live but not working"));
    }

    #[test]
    fn a_dirty_done_lane_waits_for_its_nexus_in_progress() {
        let mut t = dispatched(None, None);
        t.dirty_done_detail = Some(DirtyDone::Uncommitted(
            "1 modified + 0 untracked: foo.rs".into(),
        ));
        assert_eq!(
            placed(t),
            (
                "IN PROGRESS",
                "claude 5m, its Nexus has to look: done but lane has uncommitted changes(1 \
                 modified + 0 untracked: foo.rs): commit, or record failed/superseded"
                    .into()
            )
        );
    }

    /// Card `20261229-b-bb7267`: nobody saw changes in a lane git could not
    /// read, so its card claims none and does not say to commit. Revert: give
    /// `Unreadable` the `Uncommitted` wording in `task_card`.
    #[test]
    fn a_done_lane_git_could_not_read_has_its_own_wording() {
        let mut t = dispatched(None, None);
        t.dirty_done_detail = Some(DirtyDone::Unreadable);
        t.acknowledged = true;
        assert_eq!(
            placed(t),
            (
                "IN PROGRESS",
                "claude 5m, its Nexus has to look: done but git could not read the lane: check \
                 it for uncommitted work before pruning"
                    .into()
            )
        );
    }

    #[test]
    fn a_confirmed_gone_pane_waits_for_its_nexus_in_progress() {
        let mut t = dispatched(None, None);
        t.state_note = Some("pane gone, status done".into());
        assert_eq!(
            placed(t),
            (
                "IN PROGRESS",
                "claude 5m, its Nexus has to look: pane gone, status done".into()
            )
        );
    }

    #[test]
    fn an_unrecorded_pane_with_no_gone_confirmation_still_lands_in_progress() {
        let mut t = dispatched(None, None);
        t.state_note = Some("unrecorded, needs --reconcile".into());
        let (blocked, in_progress) = split_dispatched(&[t]);
        assert!(blocked.is_empty());
        assert_eq!(in_progress.len(), 1);
    }

    #[test]
    fn a_queued_snapshot_lands_in_progress_not_blocked_or_done() {
        let mut t = dispatched(None, None);
        t.state_note = Some("queued, position 1".into());
        t.elapsed_seconds = Some(720);
        let (blocked, in_progress) = split_dispatched(&[t]);
        assert!(blocked.is_empty());
        assert_eq!(in_progress.len(), 1);
        assert!(in_progress[0]
            .status_text
            .as_ref()
            .unwrap()
            .contains("queued, position 1"));
    }

    #[test]
    fn a_done_outcome_renders_in_neither_column() {
        let t = dispatched(Some(TaskOutcome::Done), None);
        let (blocked, in_progress) = split_dispatched(&[t]);
        assert!(blocked.is_empty());
        assert!(in_progress.is_empty());
    }

    fn backlog_item(status: BacklogStatus, annotated: bool) -> BacklogItemSnapshot {
        BacklogItemSnapshot {
            id: "20261102-b-def456".into(),
            title: "investigate the thing".into(),
            priority: 1,
            created_order: 0,
            due_text: None,
            overdue: false,
            role_hint: None,
            status,
            answered: annotated.then_some("answered"),
            elapsed_seconds: None,
            corner_clock: None,
            corner_age: None,
        }
    }

    #[test]
    fn an_asked_item_is_absent_from_backlog_and_present_in_blocked() {
        let item = backlog_item(BacklogStatus::Asked, false);
        let (blocked, backlog) = split_backlog(&[item]);
        assert_eq!(blocked.len(), 1);
        assert!(backlog.is_empty());
    }

    #[test]
    fn an_unanswered_asked_item_carries_the_asked_footer() {
        let card = backlog_card(&backlog_item(BacklogStatus::Asked, false));
        assert_eq!(card.role.as_deref(), Some("asked"));
    }

    #[test]
    fn an_answered_asked_item_has_the_answered_footer() {
        let card = backlog_card(&backlog_item(BacklogStatus::Asked, true));
        assert_eq!(card.role.as_deref(), Some("answered"));
    }

    #[test]
    fn an_answer_from_the_local_page_says_so_on_the_card() {
        let mut item = backlog_item(BacklogStatus::Asked, true);
        assert_eq!(backlog_card(&item).status_text, None);
        item.answered = Some("answered on the local page");
        let card = backlog_card(&item);
        assert_eq!(card.role.as_deref(), Some("answered"));
        assert_eq!(
            card.status_text.as_deref(),
            Some("answered on the local page")
        );
        assert_eq!(split_backlog(&[item]).1.len(), 1);
    }

    #[test]
    fn an_open_item_has_no_asked_footer() {
        let card = backlog_card(&backlog_item(BacklogStatus::Open, false));
        assert_eq!(card.role, None);
    }

    #[test]
    fn an_answered_ask_moves_to_backlog() {
        let item = backlog_item(BacklogStatus::Asked, true);
        let (blocked, backlog) = split_backlog(&[item]);
        assert!(blocked.is_empty());
        assert_eq!(backlog.len(), 1);
    }

    #[test]
    fn a_done_backlog_item_renders_in_neither_column() {
        let item = backlog_item(BacklogStatus::Done, false);
        let (blocked, backlog) = split_backlog(&[item]);
        assert!(blocked.is_empty());
        assert!(backlog.is_empty());
    }
}
