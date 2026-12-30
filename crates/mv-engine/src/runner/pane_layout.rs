//! Where a worker pane goes in the caller's tab, how the panes are evened out, and
//! how a finished pane is closed.

use mv_herdr::argv;
use mv_herdr::envelope::CommandResult;

use super::platform::task_dir;
use super::{checked, Dispatched, Herdr, COMMAND_TIMEOUT};
use crate::input_line;
use crate::sweep_nudges::dispatch_brief_prompt;

#[derive(Debug, Clone)]
pub(super) struct Rectangle {
    pub(super) pane: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

pub(super) fn rectangles(result: &CommandResult) -> Option<Vec<Rectangle>> {
    let panes = result.payload.as_ref()?["result"]["layout"]["panes"].as_array()?;
    panes
        .iter()
        .map(|p| {
            // Card `20261102-b-01b66f`: each pane's geometry is nested under
            // its own `rect` object (Python's `herdr.pane_layout`/
            // `_where_to_split`/`_row_panes` all read `pane.get("rect")`,
            // never a flat `x`/`y`/`width`/`height` on the pane entry
            // itself) — reading the flat fields silently finds nothing,
            // which always sent `placement`/`equalize` down their
            // layout-unavailable fallback: every dispatch split "right" off
            // the caller's own pane forever, which is exactly the operator's report
            // of panes piling up in the hub tab instead of stacking in a
            // column.
            let rect = &p["rect"];
            let rectangle = Rectangle {
                pane: p["pane_id"].as_str()?.into(),
                x: rect["x"].as_f64()?,
                y: rect["y"].as_f64()?,
                width: rect["width"].as_f64()?,
                height: rect["height"].as_f64()?,
            };
            (rectangle.x.is_finite()
                && rectangle.y.is_finite()
                && rectangle.width.is_finite()
                && rectangle.height.is_finite()
                && rectangle.width > 0.0
                && rectangle.height > 0.0)
                .then_some(rectangle)
        })
        .collect()
}

/// A new pane below this many rows leaves Codex start-up failing with "did
/// not become readable and ready" (card `20261108-b-35a7f8`): five or more
/// dispatches were lost to a right column that kept splitting its own
/// most-recently-created (and already smallest) pane, squashing it toward
/// nothing with every new worker.
const MIN_PANE_ROWS: f64 = 12.0;

/// A new pane narrower than this many columns is crowded: an agent's
/// composer and tool output wrap every few words, and a width split halves
/// the pane it splits. Unlike `MIN_PANE_ROWS`, this floor never stops a
/// split — a worker always gets a pane in the caller's own tab, never a new
/// tab (card `20261212-b-f5b6ea`) — it only makes dispatch warn that the
/// tab is crowded.
const MIN_PANE_COLS: f64 = 40.0;

/// `placement`'s decision: which pane to split in two, and which way.
/// There is deliberately no new-tab outcome (card `20261212-b-f5b6ea`):
/// every worker pane is a split in the caller's own tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Placement {
    /// `None` pane means "split `--current`", matching Python's own `None`
    /// return from `_where_to_split` (`runner.py:728-794`) for both of its
    /// own believe-neither-the-layout-nor-our-id cases: the origin pane
    /// missing from the layout here mirrors Python's `mine not in rects`.
    Split(Option<String>, &'static str),
}

/// Where to put the next pane: always a split in the origin's own tab,
/// never a new tab (card `20261212-b-f5b6ea`).
///
/// Herdr lays a tab out as a binary split tree: a split divides one pane
/// in two and nothing else. A `"right"` split never makes a full-height
/// column, only two panes side by side in the split pane's own row band,
/// and a `"down"` split only stacks two panes in its own column band. So
/// the target is chosen across every worker pane — every pane right of
/// the origin — never by column (card `20261212-b-051b18`): picking "the
/// rightmost column" kept choosing the pane the last right split made,
/// crowding every later worker into that one row while the other rows
/// kept their full width.
///
/// While any worker pane can be halved without either half dropping
/// below `MIN_PANE_ROWS`, the one with the largest area gets a down split
/// — never the smallest or most recently created pane, which is exactly
/// what squashed a live builder to 4 rows (card `20261108-b-35a7f8`).
/// Equal areas resolve to the tallest, then the rightmost, then the lowest
/// pane. Otherwise the widest worker pane gets a right split, whatever
/// its width (`crowding_warning` reports a split under `MIN_PANE_COLS`);
/// equal widths resolve to the largest area, then the rightmost, then the
/// lowest pane. Each order is total over distinct panes, so the choice
/// never depends on the order Herdr lists panes in. With no worker pane
/// yet, the first split is a width split of the origin itself, so no
/// pane's row count is ever at risk.
pub(super) fn placement(current: &str, layout: &[Rectangle]) -> Placement {
    let Some(origin) = layout.iter().find(|r| r.pane == current) else {
        return Placement::Split(None, "right");
    };
    let workers = layout
        .iter()
        .filter(|r| r.x >= origin.x + origin.width - 1.0);
    let area = |r: &&Rectangle| r.width * r.height;
    if let Some(roomiest) = workers
        .clone()
        .filter(|r| r.height >= 2.0 * MIN_PANE_ROWS)
        .max_by(|a, b| {
            area(a)
                .total_cmp(&area(b))
                .then(a.height.total_cmp(&b.height))
                .then(a.x.total_cmp(&b.x))
                .then(a.y.total_cmp(&b.y))
        })
    {
        return Placement::Split(Some(roomiest.pane.clone()), "down");
    }
    let widest = workers.max_by(|a, b| {
        a.width
            .total_cmp(&b.width)
            .then(area(a).total_cmp(&area(b)))
            .then(a.x.total_cmp(&b.x))
            .then(a.y.total_cmp(&b.y))
    });
    match widest {
        Some(widest) => Placement::Split(Some(widest.pane.clone()), "right"),
        None => Placement::Split(Some(current.into()), "right"),
    }
}

/// The one dispatch warning line for a width split whose halves fall under
/// `MIN_PANE_COLS`. The split still happens — a worker is never sent to a
/// new tab (card `20261212-b-f5b6ea`) — but the tab is now crowded, and
/// the warning names the pane being split and the size of each half.
/// `None` for a down split, a split of `--current` (nothing to measure),
/// or halves at or above the floor.
pub(super) fn crowding_warning(decision: &Placement, layout: &[Rectangle]) -> Option<String> {
    let Placement::Split(Some(pane), "right") = decision else {
        return None;
    };
    let rect = layout.iter().find(|r| r.pane == *pane)?;
    let half = rect.width / 2.0;
    (half < MIN_PANE_COLS).then(|| {
        format!(
            "the Nexus tab is crowded: splitting pane {pane} ({:.0}x{:.0}) right \
             leaves two {half:.0}x{:.0} panes, under the {MIN_PANE_COLS:.0}-column floor",
            rect.width, rect.height, rect.height
        )
    })
}

pub(super) fn equalize(herdr: &mut impl Herdr, pane: &str) {
    // Cosmetic, bounded, and fail-open: neither an older Herdr without the
    // layout surface nor a resize refusal should lose a running dispatch.
    for _ in 0..10 {
        let Ok(result) = checked(herdr, argv::pane_layout(pane), COMMAND_TIMEOUT) else {
            return;
        };
        let Some(mut layout) = rectangles(&result) else {
            return;
        };
        for _ in 0..4 {
            let Some(target) = layout.iter().find(|r| r.pane == pane) else {
                return;
            };
            let rows: Vec<_> = layout
                .iter()
                .filter(|r| (r.x - target.x).abs() <= 1.0)
                .collect();
            if rows.len() < 2 {
                return;
            }
            let total: f64 = rows.iter().map(|r| r.height).sum();
            let share = total / rows.len() as f64;
            let Some(row) = rows.iter().max_by(|a, b| {
                (share - a.height)
                    .abs()
                    .total_cmp(&(share - b.height).abs())
            }) else {
                return;
            };
            let delta = share - row.height;
            if delta.abs() <= 1.0 {
                return;
            }
            let Ok(resized) = checked(
                herdr,
                argv::pane_resize(&row.pane, "down", delta / total),
                COMMAND_TIMEOUT,
            ) else {
                return;
            };
            let Some(resize) = resized.payload.as_ref().map(|p| &p["result"]["resize"]) else {
                return;
            };
            if resize["changed"].as_bool() != Some(true) {
                return;
            }
            let synthetic = CommandResult {
                payload: Some(serde_json::json!({"result": {"layout": resize["layout"]}})),
                ..resized.clone()
            };
            let Some(next) = rectangles(&synthetic) else {
                break;
            };
            layout = next;
        }
    }
}

/// Panes sharing `anchor`'s row, sorted left to right — Python's
/// `_row_panes` (`runner.py:803-825`). Exact `y` equality, not the
/// tolerance-based grouping `equalize` above uses for columns: Python reads
/// the same rects a fresh `pane layout` or resize reply reports, with no
/// slack of its own. `None` when `anchor` is not in `layout` at all,
/// mirroring Python's own `anchor_pane not in rects` case.
fn row_panes(layout: &[Rectangle], anchor: &str) -> Option<Vec<Rectangle>> {
    let anchor_y = layout.iter().find(|r| r.pane == anchor)?.y;
    let mut row: Vec<Rectangle> = layout
        .iter()
        .filter(|r| r.y == anchor_y)
        .map(|r| Rectangle {
            pane: r.pane.clone(),
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        })
        .collect();
    row.sort_by(|a, b| a.x.total_cmp(&b.x));
    Some(row)
}

/// Evens out the widths of every pane sharing `anchor`'s row — Python's
/// `equalize_row` (`runner.py:829-920`). Best-effort, same posture as
/// `equalize` above: a bad reply, a row of one, or herdr itself missing is
/// a silent no-op, never a reason to fail the dispatch this tidies up
/// after. Never touches a pane outside `anchor`'s own row.
///
/// One `pane layout` read seeds the row; every pass after that reads the
/// row straight back off each resize's own reply, never re-polling
/// layout, same as Python. Each pass walks the row left to right one
/// boundary at a time: the first resize on a boundary uses the whole
/// row's width as its distance estimate (a deliberate undershoot per
/// Python's own comment, since a boundary's containing split is narrower
/// than the full row for every pane but the first), and each resize after
/// that recalibrates from how far the previous one actually moved the
/// divider. Stops once every width is within 1 column of an equal share,
/// a resize comes back `changed: false`, or 10 passes have run.
fn equalize_row(herdr: &mut impl Herdr, anchor: &str) {
    equalize_widths(herdr, anchor, |layout| row_panes(layout, anchor));
}

/// The worker panes crossing `anchor`'s vertical midpoint, sorted left to
/// right: one pane per worker column at that height, and never `origin`
/// (the caller's own pane, the Nexus) or anything left of it. `None` when
/// either pane is missing from `layout`.
fn worker_row(layout: &[Rectangle], origin: &str, anchor: &str) -> Option<Vec<Rectangle>> {
    let home = layout.iter().find(|r| r.pane == origin)?;
    let target = layout.iter().find(|r| r.pane == anchor)?;
    let edge = home.x + home.width - 1.0;
    let middle = target.y + target.height / 2.0;
    let mut row: Vec<Rectangle> = layout
        .iter()
        .filter(|r| r.x >= edge && r.y <= middle && middle < r.y + r.height)
        .cloned()
        .collect();
    row.sort_by(|a, b| a.x.total_cmp(&b.x));
    Some(row)
}

/// Evens out the widths of the worker columns right of `origin`, measured
/// across the row `anchor` (the pane just split off) sits in — card
/// `20261212-b-f5b6ea`'s re-balance after a right split, as `equalize`
/// evens row heights within a column after a down split. `origin`'s own
/// width is never touched: the row starts at the first worker column's
/// left edge, and only dividers between worker panes move. Same bounded,
/// fail-open loop as `equalize_row`: a resize refusal never loses the
/// dispatch.
pub(super) fn equalize_columns(herdr: &mut impl Herdr, origin: &str, anchor: &str) {
    equalize_widths(herdr, anchor, |layout| worker_row(layout, origin, anchor));
}

/// The resize loop behind `equalize_row` and `equalize_columns`: `select`
/// picks the row to even out of each layout read, and a reply whose row
/// changes length ends it.
fn equalize_widths(
    herdr: &mut impl Herdr,
    anchor: &str,
    select: impl Fn(&[Rectangle]) -> Option<Vec<Rectangle>>,
) {
    let Ok(result) = checked(herdr, argv::pane_layout(anchor), COMMAND_TIMEOUT) else {
        return;
    };
    let Some(layout) = rectangles(&result) else {
        return;
    };
    let Some(mut row) = select(&layout) else {
        return;
    };
    if row.len() < 2 {
        return;
    }

    for _ in 0..10 {
        let count = row.len();
        let left_edge = row[0].x;
        let last = &row[count - 1];
        let total_width = last.x + last.width - left_edge;
        let target_share = total_width / count as f64;
        if row.iter().all(|p| (p.width - target_share).abs() <= 1.0) {
            return;
        }

        for i in 0..count - 1 {
            let target_boundary = (left_edge + (i + 1) as f64 * total_width / count as f64).round();
            let mut span = total_width;
            for _ in 0..4 {
                let delta = target_boundary - row[i + 1].x;
                if delta.abs() <= 1.0 {
                    break;
                }
                // `--amount` must be positive: `direction` alone says which
                // way the divider goes. Move it with the pane on the side
                // it travels toward, whose own edge it is.
                let (pane, direction) = if delta > 0.0 {
                    (row[i].pane.clone(), "right")
                } else {
                    (row[i + 1].pane.clone(), "left")
                };
                let amount = (delta.abs() / span).min(0.5);
                let before = row[i + 1].x;
                let Ok(resized) = checked(
                    herdr,
                    argv::pane_resize(&pane, direction, amount),
                    COMMAND_TIMEOUT,
                ) else {
                    break;
                };
                let Some(resize) = resized.payload.as_ref().map(|p| &p["result"]["resize"]) else {
                    break;
                };
                if resize["changed"].as_bool() == Some(false) {
                    break;
                }
                let synthetic = CommandResult {
                    payload: Some(serde_json::json!({"result": {"layout": resize["layout"]}})),
                    ..resized.clone()
                };
                let Some(new_layout) = rectangles(&synthetic) else {
                    break;
                };
                let Some(new_row) = select(&new_layout) else {
                    break;
                };
                if new_row.len() != count {
                    break;
                }
                row = new_row;
                let moved = (row[i + 1].x - before).abs();
                if moved == 0.0 {
                    break;
                }
                span = moved / amount;
            }
        }
    }
}

/// Close `pane`, then best-effort tidy whatever row it leaves behind —
/// Python's `DispatchRunner.teardown` + `equalize_row` (`runner.py:3208-3225`,
/// `:829-920`), called once a `--wait` dispatch or council turn settles with
/// a usable `done` result (`self.close_pane_when_done and live.status is
/// TaskStatus.DONE`). `anchor` is the caller's own long-lived pane
/// (`HERDR_PANE_ID`); an empty anchor skips the tidy read, the same way
/// Python's own `if ":" in mine` guard does. The closed pane's own row can
/// no longer be read by its id once it is gone (`pane layout` takes
/// `--pane`, and there is no `--tab`), so this equalizes from the
/// orchestrator's own long-lived pane instead — the same anchor
/// `_where_to_split` already trusts for the same reason.
/// One fresh styled read checks both background work and the input line.
/// Keeping a pane does not change the successful result or its exit code.
pub fn teardown(herdr: &mut impl Herdr, dispatched: &Dispatched, anchor: &str) {
    let pane = &dispatched.pane;
    let styled = checked(herdr, argv::pane_read_styled(pane), COMMAND_TIMEOUT)
        .ok()
        .map(|read| read.stdout);
    let brief = dispatch_brief_prompt(&task_dir(&dispatched.launch).join("brief.md"));
    let check = input_line::finished_pane_check(
        styled.as_deref(),
        &dispatched.launch.kind,
        &[brief],
        false,
        true,
    );
    if let Some(reason) = check.kept_because() {
        eprintln!(
            "  kept {} (pane={pane}): {reason}",
            dispatched.launch.task_id
        );
        return;
    }
    close_and_equalize(herdr, pane, anchor);
}

fn close_and_equalize(herdr: &mut impl Herdr, pane: &str, anchor: &str) {
    let _ = checked(herdr, argv::pane_close(pane), COMMAND_TIMEOUT);
    if anchor.is_empty() {
        return;
    }
    equalize_row(herdr, anchor);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::orchestration::{create_pane, PanePlacement};
    use crate::runner::platform::write_brief;
    use crate::runner::test_support::{fixture, Sandbox, Store};
    use crate::runner::{DispatchStore, RunnerError};
    use mv_herdr::argv::HerdrCommand;
    use serde_json::{json, Value};
    use std::fs;
    use std::time::{Duration, SystemTime};

    /// `placement` returns the `Placement` enum (card `20261108-b-35a7f8`)
    /// rather than a bare tuple. `top` and `bottom` are equal in area and
    /// height, and the tie resolves to the lower pane, same as the old
    /// bottom-of-column pick. Card `20261212-b-051b18` widened the search
    /// to every worker pane, so `far` (the largest worker pane) takes the
    /// next pane once it exists.
    #[test]
    fn split_placement_stacks_in_the_largest_worker_pane() {
        let rectangle = |pane: &str, x, y, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width: 100.0,
            height,
        };
        let column = [
            rectangle("caller", 0.0, 0.0, 100.0),
            rectangle("top", 100.0, 0.0, 50.0),
            rectangle("bottom", 100.0, 50.0, 50.0),
        ];
        assert_eq!(
            placement("caller", &column),
            Placement::Split(Some("bottom".into()), "down")
        );
        let layout = [
            rectangle("caller", 0.0, 0.0, 100.0),
            rectangle("top", 100.0, 0.0, 50.0),
            rectangle("bottom", 100.0, 50.0, 50.0),
            rectangle("far", 200.0, 0.0, 100.0),
        ];
        assert_eq!(
            placement("caller", &layout),
            Placement::Split(Some("far".into()), "down")
        );
        assert_eq!(
            placement("far", &layout),
            Placement::Split(Some("far".into()), "right")
        );
        // Origin pane missing from the layout: `None` means "split
        // `--current`" (the fallback matching Python's own `_where_to_split`
        // `mine not in rects` case), not an explicit (wrong) pane id.
        assert_eq!(
            placement("missing", &layout),
            Placement::Split(None, "right")
        );
    }

    /// Card `20261108-b-35a7f8`, done-when (1): a right column of a
    /// 40-row and a 4-row pane must split the 40-row one, not the 4-row
    /// pane a most-recently-created pick would choose — and the computed
    /// 50/50 ratio a plain split applies keeps both resulting halves at or
    /// above `MIN_PANE_ROWS` (40.0 / 2.0 == 20.0 >= 12.0).
    #[test]
    fn split_placement_splits_the_tallest_pane_in_the_column_not_the_smallest() {
        let rectangle = |pane: &str, x, y, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width: 100.0,
            height,
        };
        let layout = [
            rectangle("caller", 0.0, 0.0, 44.0),
            rectangle("short", 100.0, 0.0, 4.0),
            rectangle("tall", 100.0, 4.0, 40.0),
        ];
        assert_eq!(
            placement("caller", &layout),
            Placement::Split(Some("tall".into()), "down")
        );
        let tallest = layout.iter().find(|r| r.pane == "tall").unwrap();
        assert!(
            tallest.height / 2.0 >= MIN_PANE_ROWS,
            "the computed ratio must keep both halves usable: {}",
            tallest.height
        );
    }

    /// Card `20261212-b-f5b6ea` (replacing card `20261108-b-35a7f8`'s
    /// new-tab fallback): when every worker pane is too short to halve
    /// without a side dropping below `MIN_PANE_ROWS` (12 and 10 rows here;
    /// both < 2.0 * 12.0), placement splits a pane by width — never a new
    /// tab. Among equally wide panes the larger area wins (card
    /// `20261212-b-051b18`), and among equal areas the lowest one.
    #[test]
    fn split_placement_splits_right_when_no_pane_can_be_split_within_the_minimum() {
        let rectangle = |pane: &str, x, y, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width: 100.0,
            height,
        };
        let uneven = [
            rectangle("caller", 0.0, 0.0, 22.0),
            rectangle("a", 100.0, 0.0, 12.0),
            rectangle("b", 100.0, 12.0, 10.0),
        ];
        assert_eq!(
            placement("caller", &uneven),
            Placement::Split(Some("a".into()), "right")
        );
        let even = [
            rectangle("caller", 0.0, 0.0, 20.0),
            rectangle("a", 100.0, 0.0, 10.0),
            rectangle("b", 100.0, 10.0, 10.0),
        ];
        assert_eq!(
            placement("caller", &even),
            Placement::Split(Some("b".into()), "right")
        );
    }

    /// Card `20261212-b-051b18` (replacing card `20261212-b-f5b6ea`'s
    /// rightmost-column-first walk): the down split goes to the largest
    /// worker pane in any column — `near`, though `r1` sits in the
    /// rightmost column and has room too — and once no pane can be halved
    /// above `MIN_PANE_ROWS`, the widest pane splits right, here the
    /// rightmost and then lowest of six equal panes.
    #[test]
    fn split_placement_splits_the_largest_worker_pane_down_in_any_column() {
        let rectangle = |pane: &str, x, y, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width: 50.0,
            height,
        };
        let roomy = [
            rectangle("caller", 0.0, 0.0, 48.0),
            rectangle("near", 50.0, 0.0, 48.0),
            rectangle("r1", 100.0, 0.0, 30.0),
            rectangle("r2", 100.0, 30.0, 18.0),
        ];
        assert_eq!(
            placement("caller", &roomy),
            Placement::Split(Some("near".into()), "down")
        );
        let rightmost_full = [
            rectangle("caller", 0.0, 0.0, 48.0),
            rectangle("near", 50.0, 0.0, 48.0),
            rectangle("r1", 100.0, 0.0, 16.0),
            rectangle("r2", 100.0, 16.0, 16.0),
            rectangle("r3", 100.0, 32.0, 16.0),
        ];
        assert_eq!(
            placement("caller", &rightmost_full),
            Placement::Split(Some("near".into()), "down")
        );
        let both_full = [
            rectangle("caller", 0.0, 0.0, 48.0),
            rectangle("n1", 50.0, 0.0, 16.0),
            rectangle("n2", 50.0, 16.0, 16.0),
            rectangle("n3", 50.0, 32.0, 16.0),
            rectangle("r1", 100.0, 0.0, 16.0),
            rectangle("r2", 100.0, 16.0, 16.0),
            rectangle("r3", 100.0, 32.0, 16.0),
        ];
        assert_eq!(
            placement("caller", &both_full),
            Placement::Split(Some("r3".into()), "right")
        );
    }

    /// Card `20261212-b-051b18`: after several overflows, one row is
    /// already split right twice (`m1`, `m2`, `m3` at 90, 45 and 45
    /// columns) while the rows above and below it keep their full 180.
    /// The next right split goes to a full-width pane in another row —
    /// the lower of the two — never back into the crowded row, though
    /// `m3` is the rightmost pane in the tab and the old
    /// rightmost-column walk picked it.
    #[test]
    fn split_placement_sends_a_right_split_to_a_full_width_row_not_the_crowded_one() {
        let rectangle = |pane: &str, x, y, width| Rectangle {
            pane: pane.into(),
            x,
            y,
            width,
            height: 16.0,
        };
        let layout = [
            Rectangle {
                pane: "caller".into(),
                x: 0.0,
                y: 0.0,
                width: 60.0,
                height: 48.0,
            },
            rectangle("top", 60.0, 0.0, 180.0),
            rectangle("m1", 60.0, 16.0, 90.0),
            rectangle("m2", 150.0, 16.0, 45.0),
            rectangle("m3", 195.0, 16.0, 45.0),
            rectangle("bottom", 60.0, 32.0, 180.0),
        ];
        assert_eq!(
            placement("caller", &layout),
            Placement::Split(Some("bottom".into()), "right")
        );
        let crowding = crowding_warning(&placement("caller", &layout), &layout);
        assert_eq!(crowding, None, "90-column halves are not crowded");
    }

    /// Card `20261212-b-051b18`: a down split wins while any worker pane is
    /// at least `2.0 * MIN_PANE_ROWS` (24) rows tall — even a narrow pane
    /// under half the area of a wide, short one — and a pane one row
    /// shorter than that leaves the wide pane to split right.
    #[test]
    fn split_placement_prefers_a_down_split_while_any_pane_is_24_rows_tall() {
        let rectangle = |pane: &str, x, y, width, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width,
            height,
        };
        let tall = [
            rectangle("caller", 0.0, 0.0, 40.0, 40.0),
            rectangle("wide", 40.0, 0.0, 200.0, 16.0),
            rectangle("narrow", 40.0, 16.0, 50.0, 24.0),
        ];
        assert_eq!(
            placement("caller", &tall),
            Placement::Split(Some("narrow".into()), "down")
        );
        let short = [
            rectangle("caller", 0.0, 0.0, 40.0, 39.0),
            rectangle("wide", 40.0, 0.0, 200.0, 16.0),
            rectangle("narrow", 40.0, 16.0, 50.0, 23.0),
        ];
        assert_eq!(
            placement("caller", &short),
            Placement::Split(Some("wide".into()), "right")
        );
    }

    /// Every ordering of `panes`, for the listing-order checks below.
    fn orderings(panes: &[Rectangle]) -> Vec<Vec<Rectangle>> {
        if panes.len() <= 1 {
            return vec![panes.to_vec()];
        }
        let mut out = Vec::new();
        for i in 0..panes.len() {
            let mut rest = panes.to_vec();
            let first = rest.remove(i);
            for mut tail in orderings(&rest) {
                tail.insert(0, first.clone());
                out.push(tail);
            }
        }
        out
    }

    /// Card `20261212-b-051b18`: each tie-break step picks the same pane
    /// in every one of the layout's listing orders. Down splits: equal
    /// areas go to the tallest, then equal heights to the rightmost, then
    /// equal columns to the lowest. Right splits: equal widths go to the
    /// largest area, then the rightmost, then the lowest.
    #[test]
    fn split_placement_tie_breaks_ignore_the_layout_listing_order() {
        let rectangle = |pane: &str, x, y, width, height| Rectangle {
            pane: pane.into(),
            x,
            y,
            width,
            height,
        };
        let cases = [
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 48.0),
                    rectangle("tallest", 50.0, 0.0, 50.0, 48.0),
                    rectangle("upper", 100.0, 0.0, 100.0, 24.0),
                    rectangle("lower", 100.0, 24.0, 100.0, 24.0),
                ],
                Placement::Split(Some("tallest".into()), "down"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 48.0),
                    rectangle("left", 50.0, 0.0, 50.0, 48.0),
                    rectangle("right", 100.0, 0.0, 50.0, 48.0),
                    rectangle("short", 150.0, 0.0, 50.0, 20.0),
                ],
                Placement::Split(Some("right".into()), "down"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 48.0),
                    rectangle("upper", 50.0, 0.0, 100.0, 24.0),
                    rectangle("lower", 50.0, 24.0, 100.0, 24.0),
                    rectangle("short", 150.0, 0.0, 50.0, 20.0),
                ],
                Placement::Split(Some("lower".into()), "down"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 30.0),
                    rectangle("larger", 50.0, 0.0, 100.0, 16.0),
                    rectangle("smaller", 50.0, 16.0, 100.0, 14.0),
                    rectangle("narrow", 150.0, 0.0, 60.0, 20.0),
                ],
                Placement::Split(Some("larger".into()), "right"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 32.0),
                    rectangle("left", 50.0, 0.0, 60.0, 16.0),
                    rectangle("right", 110.0, 0.0, 60.0, 16.0),
                    rectangle("below", 50.0, 16.0, 40.0, 16.0),
                ],
                Placement::Split(Some("right".into()), "right"),
            ),
            (
                [
                    rectangle("caller", 0.0, 0.0, 50.0, 32.0),
                    rectangle("upper", 50.0, 0.0, 60.0, 16.0),
                    rectangle("lower", 50.0, 16.0, 60.0, 16.0),
                    rectangle("beside", 110.0, 0.0, 40.0, 16.0),
                ],
                Placement::Split(Some("lower".into()), "right"),
            ),
        ];
        for (layout, expected) in cases {
            for ordering in orderings(&layout) {
                let listed: Vec<&str> = ordering.iter().map(|r| r.pane.as_str()).collect();
                assert_eq!(
                    placement("caller", &ordering),
                    expected,
                    "listing order {listed:?}"
                );
            }
        }
    }

    /// Card `20261212-b-f5b6ea`: only a width split whose halves fall under
    /// `MIN_PANE_COLS` warns, and the warning names the pane and both sizes.
    #[test]
    fn crowding_warning_names_the_pane_sizes_only_under_the_column_floor() {
        let rectangle = |pane: &str, width| Rectangle {
            pane: pane.into(),
            x: 100.0,
            y: 0.0,
            width,
            height: 18.0,
        };
        let layout = [rectangle("narrow", 60.0), rectangle("wide", 80.0)];
        let warning = crowding_warning(&Placement::Split(Some("narrow".into()), "right"), &layout)
            .expect("30-column halves are under the 40-column floor");
        assert!(warning.contains("Nexus tab is crowded"), "{warning}");
        assert!(warning.contains("narrow (60x18)"), "{warning}");
        assert!(warning.contains("two 30x18 panes"), "{warning}");
        assert_eq!(
            crowding_warning(&Placement::Split(Some("wide".into()), "right"), &layout),
            None,
            "40-column halves sit exactly on the floor, not under it"
        );
        assert_eq!(
            crowding_warning(&Placement::Split(Some("narrow".into()), "down"), &layout),
            None
        );
        assert_eq!(
            crowding_warning(&Placement::Split(None, "right"), &layout),
            None
        );
    }

    /// Card `20261102-b-01b66f`: `rectangles()` must read each pane's
    /// geometry from a nested `rect` object, the shape Python's own
    /// `herdr.pane_layout` caller (`runner.py`'s `_where_to_split`/
    /// `_row_panes`, both reading `pane.get("rect")`) has always assumed.
    /// A flat `x`/`y`/`width`/`height` on the pane entry itself parses as
    /// present but always `None` here, so this is the one schema shape a
    /// synthetic `Vec<Rectangle>` built by hand (as every other test in
    /// this file does) can never catch — only a real `pane layout`-shaped
    /// envelope exercises the field lookup at all.
    #[test]
    fn rectangles_reads_the_nested_rect_object() {
        let result = CommandResult {
            argv: vec![],
            returncode: 0,
            stdout: String::new(),
            stderr: String::new(),
            payload: Some(json!({"result": {"layout": {"panes": [
                {"pane_id": "caller", "rect": {"x": 0.0, "y": 0.0, "width": 100.0, "height": 100.0}},
                {"pane_id": "right", "rect": {"x": 100.0, "y": 0.0, "width": 50.0, "height": 100.0}},
            ]}}})),
            protocol_error: None,
        };
        let layout = rectangles(&result).expect("a well-formed layout must parse");
        assert_eq!(layout.len(), 2);
        assert_eq!(
            placement("caller", &layout),
            Placement::Split(Some("right".into()), "down"),
            "a right-hand column already exists and must be reused, not grown rightward again"
        );
    }

    // --- create_pane in the Nexus tab (card 20261212-b-f5b6ea) -------------

    /// One tab's binary split tree, as `fake-herdr` models it: `"right"` is
    /// side by side, `"down"` is stacked, and the ratio is the first
    /// child's share of the split.
    enum SplitTree {
        Leaf(String),
        Split(&'static str, f64, Box<SplitTree>, Box<SplitTree>),
    }

    fn leaf(pane: &str) -> Box<SplitTree> {
        Box::new(SplitTree::Leaf(pane.into()))
    }

    fn side_by_side(ratio: f64, first: Box<SplitTree>, second: Box<SplitTree>) -> Box<SplitTree> {
        Box::new(SplitTree::Split("right", ratio, first, second))
    }

    fn stacked(ratio: f64, first: Box<SplitTree>, second: Box<SplitTree>) -> Box<SplitTree> {
        Box::new(SplitTree::Split("down", ratio, first, second))
    }

    impl SplitTree {
        fn contains(&self, pane: &str) -> bool {
            match self {
                SplitTree::Leaf(id) => id == pane,
                SplitTree::Split(_, _, first, second) => {
                    first.contains(pane) || second.contains(pane)
                }
            }
        }

        fn rects(&self, x: f64, y: f64, width: f64, height: f64, out: &mut Vec<Value>) {
            match self {
                SplitTree::Leaf(id) => out.push(json!({
                    "pane_id": id,
                    "rect": {"x": x, "y": y, "width": width, "height": height},
                })),
                SplitTree::Split("right", ratio, first, second) => {
                    let left = width * ratio;
                    first.rects(x, y, left, height, out);
                    second.rects(x + left, y, width - left, height, out);
                }
                SplitTree::Split(_, ratio, first, second) => {
                    let top = height * ratio;
                    first.rects(x, y, width, top, out);
                    second.rects(x, y + top, width, height - top, out);
                }
            }
        }

        /// `pane split`: replace leaf `pane` with an even split of it and
        /// `new`, `new` second (right of or below it).
        fn split_leaf(&mut self, pane: &str, direction: &'static str, new: &str) -> bool {
            if matches!(self, SplitTree::Leaf(id) if *id == pane) {
                let old = std::mem::replace(self, SplitTree::Leaf(String::new()));
                *self = SplitTree::Split(direction, 0.5, Box::new(old), leaf(new));
                return true;
            }
            match self {
                SplitTree::Leaf(_) => false,
                SplitTree::Split(_, _, first, second) => {
                    first.split_leaf(pane, direction, new)
                        || second.split_leaf(pane, direction, new)
                }
            }
        }

        /// `pane resize`, as `equalize` and `equalize_widths` read it:
        /// `down`/`up` grow/shrink `pane` by `amount` of its innermost
        /// stacked split; `right` moves `pane`'s own right edge right and
        /// `left` its own left edge left, by `amount` of the side-by-side
        /// split that edge divides.
        fn resize(&mut self, pane: &str, direction: &str, amount: f64) -> bool {
            let SplitTree::Split(split, ratio, first, second) = self else {
                return false;
            };
            let in_first = first.contains(pane);
            if !in_first && !second.contains(pane) {
                return false;
            }
            let child = if in_first { first } else { second };
            if child.resize(pane, direction, amount) {
                return true;
            }
            let change = match (*split, direction, in_first) {
                ("down", "down", true) | ("down", "up", false) => amount,
                ("down", "down", false) | ("down", "up", true) => -amount,
                ("right", "right", true) => amount,
                ("right", "left", false) => -amount,
                _ => return false,
            };
            let next = (*ratio + change).clamp(0.05, 0.95);
            if (next - *ratio).abs() < 1e-12 {
                return false;
            }
            *ratio = next;
            true
        }
    }

    /// A minimal in-process [`Herdr`] for `create_pane`'s placement and
    /// re-balance alone: one tab, `width` x `height`, laid out by `tree`.
    /// Handles `pane layout`/`split`/`resize`/`rename` and panics on
    /// anything else — a `tab create` above all — so a call dispatch was
    /// not supposed to make fails loudly.
    struct TabFake {
        tree: Box<SplitTree>,
        width: f64,
        height: f64,
        splits: usize,
        /// Every call's argv after the binary.
        calls: Vec<Vec<String>>,
    }

    impl TabFake {
        fn new(width: f64, height: f64, tree: Box<SplitTree>) -> Self {
            Self {
                tree,
                width,
                height,
                splits: 0,
                calls: Vec::new(),
            }
        }

        fn layout(&self) -> Value {
            let mut panes = Vec::new();
            self.tree
                .rects(0.0, 0.0, self.width, self.height, &mut panes);
            json!({"panes": panes})
        }

        fn panes(&self) -> Vec<Rectangle> {
            let result = CommandResult {
                argv: vec![],
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload: Some(json!({"result": {"layout": self.layout()}})),
                protocol_error: None,
            };
            rectangles(&result).expect("the fake's own layout must parse")
        }

        fn rect(&self, pane: &str) -> Rectangle {
            self.panes()
                .into_iter()
                .find(|r| r.pane == pane)
                .unwrap_or_else(|| panic!("pane {pane} is not in the layout"))
        }

        fn calls_to(&self, action: &str) -> Vec<&Vec<String>> {
            self.calls
                .iter()
                .filter(|c| c[0] == "pane" && c[1] == action)
                .collect()
        }

        /// `(pane, direction)` for every `pane resize`, in order.
        fn resizes(&self) -> Vec<(String, String)> {
            self.calls_to("resize")
                .into_iter()
                .map(|c| {
                    (
                        flag_value(c, "--pane").unwrap().to_owned(),
                        flag_value(c, "--direction").unwrap().to_owned(),
                    )
                })
                .collect()
        }
    }

    fn flag_value<'a>(call: &'a [String], name: &str) -> Option<&'a str> {
        let at = call.iter().position(|a| a == name)?;
        call.get(at + 1).map(String::as_str)
    }

    impl Herdr for TabFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let argv = &command.argv;
            self.calls.push(argv[1..].to_vec());
            let ok = |payload: Value| CommandResult {
                argv: argv.clone(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload: Some(payload),
                protocol_error: None,
            };
            let flag = |name: &str| flag_value(&argv[1..], name).map(str::to_owned);
            match (argv[1].as_str(), argv[2].as_str()) {
                ("pane", "layout") => Ok(ok(json!({"result": {"layout": self.layout()}}))),
                ("pane", "split") => {
                    let target = flag("--pane").expect("dispatch must name the pane it splits");
                    let direction = match flag("--direction").as_deref() {
                        Some("down") => "down",
                        _ => "right",
                    };
                    self.splits += 1;
                    let new = format!("new{}", self.splits);
                    assert!(
                        self.tree.split_leaf(&target, direction, &new),
                        "split of a pane not in the tab: {target}"
                    );
                    Ok(ok(json!({"result": {"pane": {"pane_id": new}}})))
                }
                ("pane", "resize") => {
                    let pane = flag("--pane").unwrap();
                    let direction = flag("--direction").unwrap();
                    let amount: f64 = flag("--amount").unwrap().parse().unwrap();
                    let changed = self.tree.resize(&pane, &direction, amount);
                    Ok(ok(json!({"result": {"resize": {
                        "changed": changed,
                        "layout": self.layout(),
                    }}})))
                }
                ("pane", "rename") => Ok(ok(json!({"result": {}}))),
                _ => panic!("unexpected herdr call in TabFake: {argv:?}"),
            }
        }
    }

    /// Run `create_pane` beside `caller` against `tab`, under the fleet
    /// lock the real caller holds, and return the store for its warnings.
    fn place_in_tab(tab: &mut TabFake) -> (Sandbox, Store, String) {
        let (sandbox, mut store, _fake) = fixture();
        let launch = store.launch.clone();
        let fleet = store.lock_fleet().unwrap();
        let (mut owned_pane, mut owned_agent, mut owned_workspace) = (None, None, None);
        let pane = create_pane(
            &mut store,
            tab,
            &launch,
            &PanePlacement::Beside("caller".into()),
            &mut owned_pane,
            &mut owned_agent,
            &mut owned_workspace,
        )
        .expect("a split in the caller's own tab must succeed");
        drop(fleet);
        assert_eq!(owned_pane.as_deref(), Some(pane.as_str()));
        assert!(
            !tab.calls.iter().any(|c| c[0] == "tab"),
            "dispatch must never call `tab create`: {:?}",
            tab.calls
        );
        assert!(
            !tab.calls_to("resize")
                .iter()
                .any(|c| flag_value(c, "--pane") == Some("caller")),
            "the caller's own pane must never be resized: {:?}",
            tab.calls
        );
        (sandbox, store, pane)
    }

    fn assert_near(actual: f64, expected: f64, what: &str) {
        assert!(
            (actual - expected).abs() <= 1.0,
            "{what}: {actual} is not within 1 of {expected}"
        );
    }

    /// Card `20261212-b-f5b6ea`: a full worker column (18, 15 and 15 rows,
    /// none halvable above `MIN_PANE_ROWS`) gets a new column to its right
    /// — a width split of its tallest pane — in the same tab, never a new
    /// tab. The halves are 90 columns, so nothing is crowded and nothing
    /// needs evening out.
    #[test]
    fn dispatch_splits_a_full_worker_column_to_the_right_without_a_tab() {
        let mut tab = TabFake::new(
            240.0,
            48.0,
            side_by_side(
                0.25,
                leaf("caller"),
                stacked(0.375, leaf("a"), stacked(0.5, leaf("b"), leaf("c"))),
            ),
        );
        let (_sandbox, store, pane) = place_in_tab(&mut tab);
        assert_eq!(pane, "new1");
        let split = tab.calls_to("split")[0];
        assert_eq!(flag_value(split, "--pane"), Some("a"));
        assert_eq!(flag_value(split, "--direction"), Some("right"));
        let new = tab.rect("new1");
        assert_eq!(
            (new.x, new.y, new.width, new.height),
            (150.0, 0.0, 90.0, 18.0)
        );
        assert!(tab.resizes().is_empty(), "{:?}", tab.resizes());
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
    }

    /// Card `20261212-b-f5b6ea`: a right split is followed by evening out
    /// the worker widths across the split pane's row. `a` (100 columns,
    /// the widest worker pane; every other row is already 90 + 90) splits
    /// into two 50s beside `d`'s 80, and those three are then evened out
    /// to 60 each by moving only the dividers between them (card
    /// `20261212-b-051b18`: never a row height, never another row, never
    /// the caller's own edge).
    #[test]
    fn dispatch_equalizes_worker_column_widths_after_a_right_split() {
        let mut tab = TabFake::new(
            240.0,
            48.0,
            side_by_side(
                0.25,
                leaf("caller"),
                stacked(
                    0.375,
                    side_by_side(5.0 / 9.0, leaf("a"), leaf("d")),
                    stacked(
                        0.5,
                        side_by_side(0.5, leaf("b"), leaf("e")),
                        side_by_side(0.5, leaf("c"), leaf("f")),
                    ),
                ),
            ),
        );
        let (_sandbox, store, pane) = place_in_tab(&mut tab);
        assert_eq!(pane, "new1");
        let split = tab.calls_to("split")[0];
        assert_eq!(flag_value(split, "--pane"), Some("a"));
        assert_eq!(flag_value(split, "--direction"), Some("right"));
        let resizes = tab.resizes();
        assert!(!resizes.is_empty(), "the 50/50/80 row must be evened out");
        assert!(
            resizes
                .iter()
                .all(|(_, direction)| direction == "left" || direction == "right"),
            "a right split evens widths only: {resizes:?}"
        );
        for worker in ["a", "new1", "d"] {
            assert_near(tab.rect(worker).width, 60.0, worker);
            assert_eq!(tab.rect(worker).height, 18.0, "{worker}");
        }
        for untouched in ["b", "e", "c", "f"] {
            assert_eq!(tab.rect(untouched).width, 90.0, "{untouched}");
            assert_eq!(tab.rect(untouched).height, 15.0, "{untouched}");
        }
        let caller = tab.rect("caller");
        assert_eq!(
            (caller.x, caller.y, caller.width, caller.height),
            (0.0, 0.0, 60.0, 48.0)
        );
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
    }

    /// Card `20261212-b-f5b6ea`: a down split is followed by evening out
    /// the row heights within the split pane's column. `tall` (90x36, the
    /// largest worker pane) halves to 18 + 18 above `short`'s 12, and the
    /// three are then evened to 16 each; the other worker column (`o1`,
    /// `o2`) and every width stay as they were (card `20261212-b-051b18`:
    /// a down split evens heights only), and the caller keeps its 60
    /// columns.
    #[test]
    fn dispatch_equalizes_rows_after_a_down_split() {
        let mut tab = TabFake::new(
            240.0,
            48.0,
            side_by_side(
                0.25,
                leaf("caller"),
                side_by_side(
                    0.5,
                    stacked(0.75, leaf("tall"), leaf("short")),
                    stacked(0.5, leaf("o1"), leaf("o2")),
                ),
            ),
        );
        let (_sandbox, store, pane) = place_in_tab(&mut tab);
        assert_eq!(pane, "new1");
        let split = tab.calls_to("split")[0];
        assert_eq!(flag_value(split, "--pane"), Some("tall"));
        assert_eq!(flag_value(split, "--direction"), Some("down"));
        assert_eq!(tab.resizes(), [("short".to_owned(), "down".to_owned())]);
        for row in ["tall", "new1", "short"] {
            assert_near(tab.rect(row).height, 16.0, row);
            assert_eq!(tab.rect(row).width, 90.0, "{row}");
        }
        for other in ["o1", "o2"] {
            let rect = tab.rect(other);
            assert_eq!((rect.width, rect.height), (90.0, 24.0), "{other}");
        }
        let caller = tab.rect("caller");
        assert_eq!(
            (caller.x, caller.y, caller.width, caller.height),
            (0.0, 0.0, 60.0, 48.0)
        );
        assert!(store.warnings.is_empty(), "{:?}", store.warnings);
    }

    /// Card `20261212-b-051b18`: ten dispatches in a row into a 240x48 tab
    /// whose caller keeps 60 columns. Down splits come first while a pane
    /// is 24 rows tall (three rows of 16), then right splits spread across
    /// all three rows instead of piling into one. Every dispatch before
    /// the tab is genuinely full — no worker pane 24 rows tall or 80
    /// columns wide — leaves every worker pane at least 40x12 with no
    /// warning; the crowding warning fires exactly on the dispatches made
    /// into a full tab, and only from the ninth worker on (nine 60x16
    /// panes is the first full layout).
    #[test]
    fn sequential_dispatches_spread_across_the_nexus_tab_until_it_is_full() {
        let mut tab = TabFake::new(240.0, 48.0, side_by_side(0.25, leaf("caller"), leaf("w0")));
        let workers = |tab: &TabFake| -> Vec<Rectangle> {
            tab.panes()
                .into_iter()
                .filter(|r| r.pane != "caller")
                .collect()
        };
        let mut quiet = 0;
        for dispatch in 1..=10 {
            let before = workers(&tab);
            let full = before
                .iter()
                .all(|r| r.height < 2.0 * MIN_PANE_ROWS && r.width < 2.0 * MIN_PANE_COLS);
            let (_sandbox, store, _pane) = place_in_tab(&mut tab);
            let after = workers(&tab);
            assert_eq!(after.len(), dispatch + 1, "dispatch {dispatch}");
            if full {
                assert_eq!(
                    store.warnings.len(),
                    1,
                    "dispatch {dispatch} into a full tab: {:?}",
                    store.warnings
                );
                assert!(store.warnings[0].contains("Nexus tab is crowded"));
            } else {
                quiet += 1;
                assert!(
                    store.warnings.is_empty(),
                    "dispatch {dispatch} warned before the tab was full: {:?}",
                    store.warnings
                );
                for pane in &after {
                    assert!(
                        pane.width >= MIN_PANE_COLS && pane.height >= MIN_PANE_ROWS,
                        "dispatch {dispatch} left {} at {}x{}: {after:?}",
                        pane.pane,
                        pane.width,
                        pane.height
                    );
                }
            }
            let caller = tab.rect("caller");
            assert_eq!(
                (caller.x, caller.y, caller.width, caller.height),
                (0.0, 0.0, 60.0, 48.0),
                "dispatch {dispatch}"
            );
        }
        assert_eq!(quiet, 8, "eight workers fit before the tab is full");
    }

    /// Card `20261212-b-f5b6ea`: a full worker column only 60 columns wide
    /// still splits right — 30-column halves, under `MIN_PANE_COLS` — rather
    /// than opening a tab, and dispatch prints exactly one warning naming
    /// the crowded tab and the pane sizes.
    #[test]
    fn a_crowded_nexus_tab_still_splits_right_and_warns_once() {
        let mut tab = TabFake::new(
            160.0,
            48.0,
            side_by_side(
                0.625,
                leaf("caller"),
                stacked(0.375, leaf("a"), stacked(0.5, leaf("b"), leaf("c"))),
            ),
        );
        let (_sandbox, store, pane) = place_in_tab(&mut tab);
        assert_eq!(pane, "new1");
        let split = tab.calls_to("split")[0];
        assert_eq!(flag_value(split, "--pane"), Some("a"));
        assert_eq!(flag_value(split, "--direction"), Some("right"));
        assert_eq!(store.warnings.len(), 1, "{:?}", store.warnings);
        let warning = &store.warnings[0];
        assert!(warning.contains("Nexus tab is crowded"), "{warning}");
        assert!(warning.contains("a (60x18)"), "{warning}");
        assert!(warning.contains("two 30x18 panes"), "{warning}");
        let new = tab.rect("new1");
        assert_eq!((new.x, new.width), (130.0, 30.0));
    }

    // --- teardown's equalize_row (card 20261106-b-724e9c) -----------------

    /// Both --wait and council call this teardown. Dropping its guard
    /// discards the draft; caching a keep verdict prevents the second close;
    /// reading before another Herdr call breaks the adjacency assertion.
    #[test]
    fn finished_teardown_keeps_a_draft_and_reads_again_once_it_is_cleared() {
        struct Pane {
            screen: Option<String>,
            calls: Vec<String>,
        }
        impl Herdr for Pane {
            fn call(
                &mut self,
                command: &HerdrCommand,
                _: Duration,
            ) -> Result<CommandResult, RunnerError> {
                assert_eq!(command.argv[1], "pane");
                let action = command.argv[2].as_str();
                self.calls.push(action.to_owned());
                let stdout = match action {
                    "read" => {
                        assert!(command.argv.iter().any(|arg| arg == "--ansi"));
                        self.screen
                            .clone()
                            .ok_or_else(|| RunnerError::Refused("read failed".into()))?
                    }
                    "close" => {
                        self.screen = None;
                        String::new()
                    }
                    _ => panic!("unexpected teardown call: {:?}", command.argv),
                };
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
        let (_sandbox, store, _fake) = fixture();
        fs::create_dir_all(&store.launch.cwd).unwrap();
        let (_, own_dir) = write_brief(&store.launch).unwrap();
        let brief = dispatch_brief_prompt(&task_dir(&store.launch).join("brief.md"));
        let mut dispatched = Dispatched {
            launch: store.launch,
            pane: "w1:p1".into(),
            baseline_seq: 0,
            warnings: Vec::new(),
            started_at: SystemTime::now(),
            own_dir,
        };
        let screen = |text: &str| {
            format!("Completed.\n\n› {text}\n\n  \u{1b}[2msample-model · 90% left\u{1b}[0m\n")
        };
        let draft = screen("please check one more case");
        let mut pane = Pane {
            screen: Some(draft.clone()),
            calls: Vec::new(),
        };
        teardown(&mut pane, &dispatched, "");
        assert_eq!(
            pane.screen.as_deref(),
            Some(draft.as_str()),
            "draft must survive byte for byte"
        );
        assert_eq!(pane.calls, ["read"]);
        pane.screen = Some(screen(""));
        pane.calls.clear();
        teardown(&mut pane, &dispatched, "");
        assert_eq!(pane.screen, None);
        assert_eq!(pane.calls, ["read", "close"]);
        for shown in [
            Some(screen("")),
            Some(screen("\u{1b}[2mTry another task\u{1b}[0m")),
            Some(screen(&brief)),
            None,
        ] {
            let mut pane = Pane {
                screen: shown,
                calls: Vec::new(),
            };
            teardown(&mut pane, &dispatched, "");
            assert_eq!(
                pane.screen, None,
                "empty, vendor-only, own-brief and failed-read cases must close"
            );
            assert_eq!(pane.calls, ["read", "close"]);
        }
        // Both dispatch --wait and council route successful turns through
        // teardown. Dropping its combined check closes running work; retaining
        // a keep verdict after the footer clears leaks the finished pane.
        let claude = include_str!(
            "../../../../tests/fixtures/stall-cause/claude-shell-still-running-idle.txt"
        );
        for (kind, running, clear) in [
            ("claude", claude, claude.replace(" · 1 shell", "")),
            (
                "antigravity",
                include_str!(
                    "../../../../tests/fixtures/stall-cause/agy-background-task-running.txt"
                ),
                include_str!("../../../../tests/fixtures/stall-cause/agy-idle-done-no-task.txt")
                    .to_owned(),
            ),
        ] {
            dispatched.launch.kind = kind.to_owned();
            for shown in [Some(running.to_owned()), None, Some(String::new())] {
                let mut pane = Pane {
                    screen: shown.clone(),
                    calls: Vec::new(),
                };
                teardown(&mut pane, &dispatched, "");
                assert_eq!(
                    pane.screen, shown,
                    "{kind}: running or unreadable must stay"
                );
                assert_eq!(
                    pane.calls,
                    ["read"],
                    "{kind}: no close or equalize for kept pane"
                );
                pane.screen = Some(clear.clone());
                pane.calls.clear();
                teardown(&mut pane, &dispatched, "");
                assert_eq!(
                    pane.screen, None,
                    "{kind}: clearing the footer releases the pane"
                );
                assert_eq!(
                    pane.calls,
                    ["read", "close"],
                    "{kind}: one read for both questions"
                );
            }
        }
    }

    /// A minimal in-process [`Herdr`] for [`teardown`]'s row-equalize path
    /// alone: `row` is the surviving row `anchor` sits in — by the time
    /// `teardown` reads it, the just-closed pane is already gone from
    /// Herdr's own layout, so these fixtures start from the row as it
    /// looks post-close, never modelling the close itself removing an
    /// entry. `other` sits on a different row entirely, to prove a resize
    /// never reaches outside `anchor`'s own row. `pane resize` rescales
    /// the "remainder" (every row pane right of the one being grown or
    /// shrunk) in proportion to its members' own widths — the nested,
    /// rightward-split topology `equalize_row`'s own doc comment assumes
    /// every dispatch-built row has.
    struct RowFake {
        row: Vec<(String, f64)>,
        other: (String, f64),
        closed: Vec<String>,
        resizes: Vec<(String, String, f64)>,
    }

    impl RowFake {
        fn layout(&self) -> Value {
            let mut x = 0.0;
            let mut panes = Vec::new();
            for (pane, width) in &self.row {
                panes.push(json!({
                    "pane_id": pane,
                    "rect": {"x": x, "y": 0.0, "width": width, "height": 50.0},
                }));
                x += width;
            }
            panes.push(json!({
                "pane_id": self.other.0,
                "rect": {"x": 0.0, "y": 100.0, "width": self.other.1, "height": 50.0},
            }));
            json!({"panes": panes})
        }

        fn resize(&mut self, pane: &str, direction: &str, amount: f64) -> bool {
            let Some(idx) = self.row.iter().position(|(p, _)| p == pane) else {
                return false;
            };
            let i = match (direction, idx.checked_sub(1)) {
                ("right", _) => idx,
                ("left", Some(i)) => i,
                _ => return false,
            };
            if i + 1 >= self.row.len() {
                return false;
            }
            let remainder_before: f64 = self.row[i + 1..].iter().map(|(_, w)| *w).sum();
            let span = self.row[i].1 + remainder_before;
            let delta = amount * span;
            let signed = if direction == "right" { delta } else { -delta };
            let remainder_after = remainder_before - signed;
            if remainder_after <= 0.0 || self.row[i].1 + signed <= 0.0 {
                return false;
            }
            let scale = remainder_after / remainder_before;
            self.row[i].1 += signed;
            for (_, w) in self.row[i + 1..].iter_mut() {
                *w *= scale;
            }
            true
        }
    }

    impl Herdr for RowFake {
        fn call(
            &mut self,
            command: &HerdrCommand,
            _timeout: Duration,
        ) -> Result<CommandResult, RunnerError> {
            let ok = |payload: Option<Value>| CommandResult {
                argv: command.argv.clone(),
                returncode: 0,
                stdout: String::new(),
                stderr: String::new(),
                payload,
                protocol_error: None,
            };
            let flag = |name: &str| -> String {
                command
                    .argv
                    .iter()
                    .position(|a| a == name)
                    .and_then(|i| command.argv.get(i + 1))
                    .cloned()
                    .unwrap_or_default()
            };
            match (command.argv[1].as_str(), command.argv[2].as_str()) {
                ("pane", "close") => {
                    self.closed.push(command.argv[3].clone());
                    Ok(ok(None))
                }
                ("pane", "layout") => Ok(ok(Some(json!({"result": {"layout": self.layout()}})))),
                ("pane", "resize") => {
                    let pane = flag("--pane");
                    let direction = flag("--direction");
                    let amount: f64 = flag("--amount").parse().unwrap_or(0.0);
                    self.resizes.push((pane.clone(), direction.clone(), amount));
                    let changed = self.resize(&pane, &direction, amount);
                    Ok(ok(Some(json!({"result": {"resize": {
                        "changed": changed,
                        "layout": self.layout(),
                    }}}))))
                }
                _ => panic!("unexpected herdr call in RowFake: {:?}", command.argv),
            }
        }
    }

    /// A row already within `equalize_row`'s own 1-column tolerance must
    /// come back untouched: the closed pane's row gets exactly one
    /// `pane layout` read and no `pane resize` at all.
    #[test]
    fn teardown_leaves_an_already_even_row_unresized() {
        let mut fake = RowFake {
            row: vec![
                ("left".into(), 100.0),
                ("mid".into(), 100.0),
                ("right".into(), 100.0),
            ],
            other: ("elsewhere".into(), 80.0),
            closed: Vec::new(),
            resizes: Vec::new(),
        };
        close_and_equalize(&mut fake, "closed-pane", "left");
        assert_eq!(fake.closed, vec!["closed-pane".to_string()]);
        assert!(
            fake.resizes.is_empty(),
            "a row already within tolerance must not be resized: {:?}",
            fake.resizes
        );
    }

    /// A three-pane row left uneven by a close converges toward an equal
    /// share, and a pane sharing no row with the anchor is never touched —
    /// the gap `teardown`'s own doc comment used to name (card
    /// `20261106-b-724e9c`).
    #[test]
    fn teardown_equalizes_an_uneven_three_pane_row() {
        let mut fake = RowFake {
            row: vec![
                ("left".into(), 60.0),
                ("mid".into(), 100.0),
                ("right".into(), 140.0),
            ],
            other: ("elsewhere".into(), 777.0),
            closed: Vec::new(),
            resizes: Vec::new(),
        };
        close_and_equalize(&mut fake, "closed-pane", "left");
        assert_eq!(fake.closed, vec!["closed-pane".to_string()]);
        assert!(
            !fake.resizes.is_empty(),
            "an uneven row must be resized toward an equal share"
        );
        assert!(
            fake.resizes.iter().all(|(pane, _, _)| pane != "elsewhere"),
            "never resize a pane outside the closed pane's own row: {:?}",
            fake.resizes
        );
        assert_eq!(
            fake.other.1, 777.0,
            "a pane on another row must be untouched"
        );
        let widths: Vec<f64> = fake.row.iter().map(|(_, w)| *w).collect();
        let total: f64 = widths.iter().sum();
        assert!(
            (total - 300.0).abs() <= 1e-6,
            "resizing must not change the row's total width: {widths:?}"
        );
        let min = widths.iter().cloned().fold(f64::INFINITY, f64::min);
        let max = widths.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        assert!(
            max - min <= 2.0,
            "every pane in the row should end up within an equal share: {widths:?}"
        );
    }
}
