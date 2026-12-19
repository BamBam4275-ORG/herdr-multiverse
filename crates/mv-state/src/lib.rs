//! The on-disk `.multiverse/` tree.
//!
//! No `herdr agent start` here — that belongs to `mv-engine`, which
//! calls back into `mv-herdr`.

pub mod activity;
pub mod backlog;
pub mod breaker_store;
pub mod gauge;
pub mod github_freshness;
pub mod grant_store;
pub mod halt;
mod heavy_dir;
pub mod heavy_store;
pub mod hostsleep_store;
pub mod index;
pub mod lifecycle;
pub mod log;
pub mod mail;
pub mod nexus_claim;
pub mod notify;
pub mod notify_episodes;
pub mod nudge_memory;
pub mod pane_watch_store;
pub mod paths;
pub mod queue_store;
pub mod scratch;
pub mod seatstate_store;
pub mod tasks;
pub mod worktrees;
