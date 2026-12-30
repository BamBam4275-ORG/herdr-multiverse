//! Dedicated release CI runs the expensive budgets; ordinary tests use small data.
#[path = "../benches/scale_support/mod.rs"]
#[cfg_attr(windows, allow(dead_code))]
mod scale_support;

use scale_support::{
    append_versioned_workload, append_workload, history_workloads, prune_workload, History,
};
#[cfg(unix)]
use scale_support::{
    prune_archive_candidate_workload, prune_orphans_workload, prune_real_removal_workload,
    prune_recording_removal_workload,
};

/// Card `20261124-b-831813`: every prune below reads the cwd override,
/// never the host's own `lsof`/`ps` probe, which timed out under
/// full-suite load and kept lanes `prune_real_removal_workload` asserts
/// were removed. No workload here holds a lane. Edition 2021: `set_var`
/// is safe, and it runs once, before either test spawns anything.
fn no_host_cwd_probe() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var(mv_state::worktrees::CWD_PROBE_OVERRIDE_ENV, "none"));
}

#[test]
fn synthetic_history_preserves_state_read_contracts() {
    no_host_cwd_probe();
    let history = History::new(1_000, 50);
    history_workloads(&history);
    prune_workload(&history, 2);
    append_workload(&history, 5);
    append_versioned_workload(&history, 5);
    scale_support::damage_workload();
    scale_support::oversized_log_workload();
    scale_support::oversized_status_workload();
    // Unix only from here on: Windows refuses to remove a lane, and so to prune.
    #[cfg(unix)]
    lane_removal_keeps_state_read_contracts();
}

#[cfg(unix)]
fn lane_removal_keeps_state_read_contracts() {
    // A fresh history: `prune_workload` above already turned this one's
    // root into a git repo with its own (missing-status) lane directories,
    // and the archive-candidate workload needs its own branches/commits on
    // top of a clean initial commit.
    prune_archive_candidate_workload(&History::new(1_000, 50), 2);
    // Its own fresh history/root too: a real (non-dry-run) prune actually
    // removes the lanes and branches it creates, so it can't share a root
    // with either prune workload above.
    prune_real_removal_workload(&History::new(1_000, 50), 2);
    // Likewise its own: its orphan branches must be the only ones there.
    prune_orphans_workload(&History::new(1_000, 50), 2);
    // Its own too: it removes its lanes and appends to its own ledger.
    prune_recording_removal_workload(&History::new(1_000, 50), 2);
}

// Unix only: it removes lanes, which Windows refuses, and the release job that
// asks for it runs on Linux.
#[cfg(unix)]
#[test]
fn release_scale_budgets() {
    no_host_cwd_probe();
    if std::env::var("MV_STATE_SCALE").as_deref() != Ok("1") {
        assert!(
            std::env::var("MV_REQUIRE_SCALE_BUDGETS").as_deref() != Ok("1"),
            "MV_REQUIRE_SCALE_BUDGETS=1 requires MV_STATE_SCALE=1 and cargo test --release"
        );
        eprintln!("set MV_STATE_SCALE=1 and use --release to run scale budgets");
        return;
    }
    if cfg!(debug_assertions) {
        panic!("scale budgets require cargo test --release");
    }
    let mut runs = Vec::new();
    for (lines, tasks, lanes) in [(250_000, 2_000, 8), (500_000, 4_000, 16)] {
        let history = History::new(lines, tasks);
        let mut timings = history_workloads(&history);
        timings.extend(prune_workload(&history, lanes));
        timings.extend(append_workload(&history, 200));
        timings.extend(append_versioned_workload(&history, 200));
        // Its own fresh history/root: see the comment in the small test
        // above for why this can't reuse `history`.
        timings.extend(prune_archive_candidate_workload(
            &History::new(lines, tasks),
            lanes,
        ));
        timings.extend(prune_real_removal_workload(
            &History::new(lines, tasks),
            lanes,
        ));
        timings.extend(prune_orphans_workload(&History::new(lines, tasks), lanes));
        timings.extend(prune_recording_removal_workload(
            &History::new(lines, tasks),
            lanes,
        ));
        runs.push(timings);
    }
    scale_support::print_ratios(&runs[0], &runs[1]);
    // Report every workload before failing any budget.
    for timings in runs {
        scale_support::assert_budgets(&timings);
    }
}
