//! What `multiverse.exe` and `multiverse-quiet.exe` must agree on. The helper
//! includes this file by its path, so keep it free of everything else.

/// The program that the helper starts, in its own folder.
pub const PROGRAM: &str = "multiverse.exe";

/// The hidden subcommand of `timer` that runs one job.
pub const RUN_JOB: &str = "run-job";

/// The names of the jobs, which are also what [`RUN_JOB`] takes.
pub const SWEEP_TICK: &str = "sweep-tick";
pub const STATUS_WRITE: &str = "status-write";
