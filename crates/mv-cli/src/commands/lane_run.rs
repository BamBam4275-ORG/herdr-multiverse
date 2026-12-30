//! `lane-run`: what a pane runs on Windows. It starts the program of the launch
//! file in a job that ends with this process. The file and its rules are in
//! `mv_engine::runner`, the job in `mv_core::proc::lane`.

use std::path::Path;

use anyhow::Context;
use mv_core::proc::lane::Lane;
use mv_engine::runner::{LaneLaunch, LaneProcess, LANE_FILE_ENV, LANE_RUN};

use crate::exit::Failure;

/// Ends this process with the program's own exit code, which can be larger than
/// what the exit boundary carries. Returns only if there is none.
pub(super) fn run() -> Result<(), Failure> {
    match run_program() {
        Ok(code) => std::process::exit(code as i32),
        Err(error) => Err(Failure::Operation(format!("{LANE_RUN}: {error:#}"))),
    }
}

fn run_program() -> anyhow::Result<u32> {
    let file = std::env::var_os(LANE_FILE_ENV)
        .filter(|file| !file.is_empty())
        .with_context(|| {
            format!("{LANE_FILE_ENV} is not set; dispatch starts this command, nobody else")
        })?;
    let launch = LaneLaunch::read(Path::new(&file))?;
    let command = launch.command()?;
    let lane = Lane::new().context("cannot make the job, so nothing was started")?;
    // Before the program starts, so that no program runs without a record.
    LaneProcess::current()
        .context("cannot ask Windows about this process, so nothing was started")?
        .write(&launch.record)?;
    lane.run(&command)
        .with_context(|| format!("running {}", launch.program.display()))
}
