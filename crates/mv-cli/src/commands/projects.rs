//! `multiverse projects [--names]` and `multiverse projects rename <old> <new> ...`.
//! Spec-cli.md §5: exit codes "OK only" for the listing happy path; config-load
//! or renamed-project lookup failures map to `EXIT_NEEDS_CONFIG` (3), and
//! operational refusals (running lanes, invalid/existing target, rollback) map
//! to `Failure::Operation` (1).

use std::path::PathBuf;

use clap::ArgMatches;
use mv_board::layout::cell_width;
use mv_config::load::{heavy_wait_duration, Project};
use mv_engine::fleet_start::project_rename::{execute_rename, RenameError, RenameRequest};
use mv_engine::runner::ProcessHerdr;

use super::doctor::{project_path, resolve_config_path, state_dir_from_config};
use crate::exit::Failure;

/// Dispatches `projects rename` or lists configured projects sorted by name.
pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    if let Some(("rename", sub)) = args.subcommand() {
        return run_rename(sub);
    }
    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    if !config_path.is_file() {
        return Err(Failure::Config(format!(
            "no config file found at {}; run `multiverse doctor`",
            config_path.display()
        )));
    }
    let config = mv_config::load::load_config(&config_path)
        .map_err(|error| Failure::Config(error.to_string()))?;

    let mut projects: Vec<&Project> = config.projects.values().collect();
    projects.sort_by(|a, b| a.name.cmp(&b.name));

    if args.get_flag("names") {
        for project in projects {
            println!("{}", project.name);
        }
        return Ok(());
    }

    // Aligned by terminal cell width (spec-cli.md §7), not `chars().count()`:
    // `{:width$}` pads by char count, so a wide CJK name or one carrying a
    // combining mark would shift its path column. Padding is computed from
    // `cell_width` and written by hand instead.
    let width = projects
        .iter()
        .map(|project| cell_width(&project.name))
        .max()
        .unwrap_or(0);
    for project in &projects {
        let location = match project_path(project) {
            Some(path) => path.display().to_string(),
            None => project.path.as_raw().to_string(),
        };
        let pad = " ".repeat(width - cell_width(&project.name));
        println!("{}{pad}  {location}", project.name);
    }
    Ok(())
}

fn run_rename(args: &ArgMatches) -> Result<(), Failure> {
    let (config_path, _source) =
        resolve_config_path(args.get_one::<String>("config").map(String::as_str))?;
    let state_dir = state_dir_from_config(&config_path);
    let old_name = args
        .get_one::<String>("old")
        .expect("clap requires OLD")
        .clone();
    let new_name = args
        .get_one::<String>("new")
        .expect("clap requires NEW")
        .clone();
    let new_path = args.get_one::<String>("path").map(PathBuf::from);
    let dry_run = args.get_flag("dry-run");
    let wait = args
        .get_one::<String>("wait")
        .map(|raw| {
            heavy_wait_duration(raw).map_err(|_| {
                Failure::Operation(format!(
                    "--wait must be a positive duration such as 30s, 5m, or 1h (at most 30d), got {raw:?}"
                ))
            })
        })
        .transpose()?;

    let request = RenameRequest {
        config_path,
        state_dir,
        old_name: old_name.clone(),
        new_name: new_name.clone(),
        new_path,
        dry_run,
        wait,
    };

    let mut herdr = ProcessHerdr;
    let outcome = execute_rename(&request, &mut herdr).map_err(|err| match err {
        RenameError::Config(msg) => Failure::Config(msg),
        RenameError::Refused(msg) => Failure::Operation(msg),
        error @ RenameError::RoutingHistoryUnreadable { .. } => {
            Failure::Operation(error.to_string())
        }
    })?;

    if outcome.dry_run {
        println!("Dry run: would rename project {old_name} -> {new_name}:");
        for line in &outcome.plan_lines {
            println!("  {line}");
        }
        return Ok(());
    }

    println!("Renamed project {old_name} -> {new_name}:");
    for line in &outcome.plan_lines {
        println!("  {line}");
    }
    if let Some(backup) = &outcome.backup_dir {
        println!("backup: {}", backup.display());
    }
    for warning in &outcome.warnings {
        eprintln!("warning: {warning}");
    }
    Ok(())
}
