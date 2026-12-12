//! Synchronous heavy-command wrapper. Admission and FIFO rules live in
//! `mv-state`; this module owns CLI policy, subprocess lifetime and display.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::ArgMatches;
use mv_config::load::{heavy_wait_duration, Config};
use mv_state::heavy_store::{self, HeavySnapshot, TicketMeta};
use rustix::fs::{flock, FlockOperation};
use rustix::io::{fcntl_getfd, fcntl_setfd, Errno, FdFlags};
use rustix::process::{kill_process, Pid, Signal};
use serde_json::{json, Value};
use signal_hook::consts::signal::{SIGINT, SIGTERM};

use crate::exit::Failure;

const POLL: Duration = Duration::from_millis(100);
const WAIT_STEP: Duration = Duration::from_millis(20);

struct SignalFlags {
    sigint: Arc<AtomicBool>,
    sigterm: Arc<AtomicBool>,
    ids: [signal_hook::SigId; 2],
}

impl SignalFlags {
    fn install() -> std::io::Result<Self> {
        let sigint = Arc::new(AtomicBool::new(false));
        let sigterm = Arc::new(AtomicBool::new(false));
        let int_id = signal_hook::flag::register(SIGINT, Arc::clone(&sigint))?;
        let term_id = match signal_hook::flag::register(SIGTERM, Arc::clone(&sigterm)) {
            Ok(id) => id,
            Err(error) => {
                signal_hook::low_level::unregister(int_id);
                return Err(error);
            }
        };
        Ok(Self {
            sigint,
            sigterm,
            ids: [int_id, term_id],
        })
    }

    fn take(&self) -> Option<Signal> {
        if self.sigterm.swap(false, Ordering::SeqCst) {
            Some(Signal::TERM)
        } else if self.sigint.swap(false, Ordering::SeqCst) {
            Some(Signal::INT)
        } else {
            None
        }
    }
}

impl Drop for SignalFlags {
    fn drop(&mut self) {
        for id in self.ids {
            signal_hook::low_level::unregister(id);
        }
    }
}

fn signal_exit_code(signal: Signal) -> u8 {
    match signal {
        Signal::INT => 128 + SIGINT as u8,
        Signal::TERM => 128 + SIGTERM as u8,
        _ => 129,
    }
}

fn forward_signal(child_id: u32, signal: Signal) {
    // Only signal our own tracked, unreaped direct child pid (> 1).
    let Some(pid) = i32::try_from(child_id)
        .ok()
        .filter(|&pid| pid > 1)
        .and_then(Pid::from_raw)
    else {
        return;
    };
    let _ = kill_process(pid, signal);
}

fn wait_forwarding(child: &mut Child, signals: &SignalFlags) -> std::io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        while let Some(signal) = signals.take() {
            forward_signal(child.id(), signal);
        }
        std::thread::sleep(WAIT_STEP);
    }
}

fn operation(error: impl std::fmt::Display) -> Failure {
    Failure::Operation(format!("heavy: {error}"))
}

fn io_permission_denied(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
}

fn store_permission_denied(error: &heavy_store::StoreError) -> bool {
    match error {
        heavy_store::StoreError::Io(error) => io_permission_denied(error),
        heavy_store::StoreError::Lock(mv_core::lock::LockError::Io(error)) => {
            io_permission_denied(error)
        }
        _ => false,
    }
}

fn store_operation(state: &Path, error: heavy_store::StoreError) -> Failure {
    if store_permission_denied(&error) {
        operation(format!(
            "{}: the lane lacks the heavy-queue grant",
            heavy_store::heavy_dir(state).display()
        ))
    } else {
        operation(error)
    }
}

fn age(stamp: &str) -> u64 {
    mv_core::time::parse_flexible(stamp)
        .map(|then| {
            (time::OffsetDateTime::now_utc() - then)
                .whole_seconds()
                .max(0) as u64
        })
        .unwrap_or(0)
}

fn status(args: &ArgMatches, config: &Config, state: &Path) -> Result<(), Failure> {
    let projected = heavy_store::project_pools(state, &config.heavy).map_err(operation)?;
    let grants = heavy_store::active_grants(state).map_err(operation)?;
    let filter = args.get_one::<String>("pool").map(String::as_str);
    let mut pools = Vec::new();
    for pool in projected {
        if filter.is_some_and(|filter| filter != pool.pool) {
            continue;
        }
        let holders: Vec<Value> = pool
            .holders
            .iter()
            .map(|holder| {
                let ticket = &holder.ticket;
                json!({"request_id": ticket.request_id, "project": ticket.project,
                "task": ticket.task_id, "role": ticket.role,
                "label": mv_core::redact::redact(&ticket.label),
                "since": holder.admitted_at, "age_s": age(&holder.admitted_at)})
            })
            .collect();
        let waiting: Vec<Value> = pool
            .waiting
            .iter()
            .map(|waiter| {
                let ticket = &waiter.ticket;
                json!({"request_id": ticket.request_id, "project": ticket.project,
                "task": ticket.task_id, "role": ticket.role,
                "label": mv_core::redact::redact(&ticket.label),
                "queued_at": ticket.queued_at, "position": waiter.position})
            })
            .collect();
        let mut names: BTreeSet<&str> = config.projects.keys().map(String::as_str).collect();
        names.extend(grants.keys().map(String::as_str));
        names.extend(
            pool.holders
                .iter()
                .filter_map(|holder| holder.ticket.project.as_deref()),
        );
        names.extend(
            pool.waiting
                .iter()
                .filter_map(|waiter| waiter.ticket.project.as_deref()),
        );
        let projects: Vec<Value> = names
            .into_iter()
            .map(|project| {
                let held = pool
                    .holders
                    .iter()
                    .filter(|holder| holder.ticket.project.as_deref() == Some(project))
                    .count();
                let waiting = pool
                    .waiting
                    .iter()
                    .filter(|waiter| waiter.ticket.project.as_deref() == Some(project))
                    .count();
                let grant = grants.get(project);
                let extra = grant.map_or(0, |grant| grant.slots(pool.pool));
                json!({"project": project, "held": held, "waiting": waiting,
                "held_cap": config.heavy.per_project_held.saturating_add(extra),
                "waiting_cap": config.heavy.per_project_waiting.saturating_add(extra),
                "grant": grant})
            })
            .collect();
        pools.push(json!({
            "pool": pool.pool,
            "capacity": pool.capacity,
            "held": pool.held,
            "orphaned": pool.orphaned,
            "external": pool.external,
            "holders": holders,
            "waiting": waiting,
            "projects": projects,
        }));
    }
    if args.get_flag("json") {
        println!("{}", json!({"pools": pools}));
    } else {
        for pool in pools {
            let note = if pool["orphaned"] == true {
                "; orphaned"
            } else if pool["external"] == true {
                "; external (outside holder)"
            } else {
                ""
            };
            println!(
                "heavy: {} held {}/{}; waiting {}{}",
                pool["pool"].as_str().unwrap(),
                pool["held"],
                pool["capacity"],
                pool["waiting"].as_array().unwrap().len(),
                note
            );
            for project in pool["projects"].as_array().unwrap() {
                println!(
                    "  project {} held {}/{}; waiting {}/{}",
                    project["project"].as_str().unwrap(),
                    project["held"],
                    project["held_cap"],
                    project["waiting"],
                    project["waiting_cap"]
                );
                if !project["grant"].is_null() {
                    let grant = &project["grant"];
                    println!(
                        "    grant local +{}, remote +{}; expires {}",
                        grant["local_slots"],
                        grant["remote_slots"],
                        grant["expires_at"].as_str().unwrap()
                    );
                }
            }
            for holder in pool["holders"].as_array().unwrap() {
                println!(
                    "  holder {} ({}s)",
                    holder["label"].as_str().unwrap(),
                    holder["age_s"]
                );
            }
            for waiter in pool["waiting"].as_array().unwrap() {
                println!(
                    "  waiting {}: {}",
                    waiter["position"],
                    waiter["label"].as_str().unwrap()
                );
            }
        }
    }
    Ok(())
}

fn queue_position(snapshot: &HeavySnapshot, pool_name: &str, request: &str) -> (usize, String) {
    let Some(pool) = snapshot.pools.iter().find(|pool| pool.pool == pool_name) else {
        return (1, "none".into());
    };
    let position = pool
        .waiting
        .iter()
        .find(|waiter| waiter.ticket.request_id == request)
        .map_or(1, |waiter| waiter.position);
    let holder = pool.holders.first().map_or_else(
        || {
            if pool.orphaned {
                "orphaned".into()
            } else {
                "none".into()
            }
        },
        |holder| {
            format!(
                "{}, {}s",
                mv_core::redact::redact(&holder.ticket.label),
                age(&holder.admitted_at)
            )
        },
    );
    (position, holder)
}

fn label(args: &ArgMatches, argv: &[OsString]) -> Result<String, Failure> {
    let raw = args.get_one::<String>("label").cloned().unwrap_or_else(|| {
        let executable = Path::new(&argv[0])
            .file_name()
            .unwrap_or(&argv[0])
            .to_string_lossy();
        // Only the first argument can be a subcommand. Never scan past flags
        // into their values (notably a shell's -c script or credential args).
        match argv
            .get(1)
            .map(|arg| arg.to_string_lossy())
            .filter(|arg| !arg.starts_with('-'))
        {
            Some(first) => format!("{executable} {first}"),
            None => executable.into_owned(),
        }
    });
    let clean = mv_core::redact::redact(&raw);
    if clean.trim().is_empty() || clean.chars().any(char::is_control) {
        eprintln!("heavy: --label must be nonempty and contain no control characters");
        return Err(Failure::Reported(2));
    }
    Ok(clean)
}

fn run_command(args: &ArgMatches, config: &Config, state: &Path) -> Result<(), Failure> {
    let requested_pool = args
        .get_one::<String>("pool")
        .expect("default pool")
        .as_str();
    let pool = if requested_pool == "auto" {
        if config.heavy.build_host.is_some() {
            "remote"
        } else {
            "local"
        }
    } else {
        requested_pool
    };
    let build_host = match pool {
        "local" => {
            if config.heavy.local_slots == 0 {
                return Err(Failure::Config(
                    "heavy: local_slots = 0 disables local builds; configure [heavy] build_host and use --pool remote or --pool auto".into(),
                ));
            }
            None
        }
        "remote" => {
            let Some(alias) = config.heavy.build_host.as_deref() else {
                return Err(Failure::Config(
                    "heavy: --pool remote requires [heavy] build_host; no command was run".into(),
                ));
            };
            if config.heavy.remote_slots == 0 {
                return Err(Failure::Config(
                    "heavy: remote_slots = 0 disables remote builds; no command was run".into(),
                ));
            }
            Some(alias)
        }
        _ => unreachable!("clap validates pool values"),
    };
    let capacity = match pool {
        "local" => config.heavy.local_slots,
        "remote" => config.heavy.remote_slots,
        _ => unreachable!("clap validates pool values"),
    };
    let no_wait = args.get_flag("no-wait");
    let wait = args
        .get_one::<String>("wait")
        .map(|raw| heavy_wait_duration(raw))
        .transpose()
        .map_err(|error| {
            eprintln!("heavy: --wait: {error}");
            Failure::Reported(2)
        })?
        .unwrap_or(config.heavy.default_wait);
    let limit = if no_wait { Duration::ZERO } else { wait };
    let argv: Vec<OsString> = args
        .get_many::<OsString>("command")
        .expect("required command")
        .cloned()
        .collect();
    let explicit_task = args.get_one::<String>("task").cloned();
    if explicit_task
        .as_deref()
        .is_some_and(|task| !mv_core::id::is_valid_identifier(task))
    {
        eprintln!("heavy: --task must be a valid task identifier");
        return Err(Failure::Reported(2));
    }
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|cwd| cwd.canonicalize().ok());
    let task = explicit_task.or_else(|| cwd.as_deref().and_then(task_id_from_cwd));
    let role = task.as_deref().and_then(role_from_task_id);
    let project = cwd
        .as_deref()
        .and_then(|cwd| super::project_for_path(config, cwd).map(|(name, _)| name.to_owned()));
    let deadline = mv_core::time::format_seconds_utc(
        time::OffsetDateTime::now_utc() + time::Duration::seconds(limit.as_secs() as i64),
    );
    let meta = TicketMeta {
        project,
        task_id: task,
        role,
        label: label(args, &argv)?,
        deadline: Some(deadline),
    };
    let signals = SignalFlags::install().map_err(operation)?;
    let started = Instant::now();
    let mut ticket = heavy_store::enqueue_capped(
        state,
        pool,
        meta,
        config.heavy.per_project_held,
        config.heavy.per_project_waiting,
    )
    .map_err(|error| store_operation(state, error))?;
    let mut last_position = None;
    let mut position = 1;
    let mut slot = None;
    let mut host_file = None;
    loop {
        if let Some(signal) = signals.take() {
            return Err(Failure::Reported(signal_exit_code(signal)));
        }
        if slot.is_none() {
            slot = ticket
                .try_admit(capacity)
                .map_err(|error| store_operation(state, error))?;
        }
        if slot.is_some() {
            if pool == "local" {
                if let Some(path) = &config.heavy.host_lock {
                    if host_file.is_none() {
                        host_file = Some(
                            OpenOptions::new()
                                .create(true)
                                .read(true)
                                .append(true)
                                .mode(0o600)
                                .open(path)
                                .map_err(operation)?,
                        );
                    }
                    match flock(
                        host_file.as_ref().unwrap(),
                        FlockOperation::NonBlockingLockExclusive,
                    ) {
                        Ok(()) => break,
                        Err(Errno::AGAIN) | Err(Errno::ACCESS) => {}
                        Err(error) => return Err(operation(error)),
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        if slot.is_none() {
            let snapshot =
                heavy_store::snapshot(state).map_err(|error| store_operation(state, error))?;
            let (current, holder) = queue_position(&snapshot, pool, ticket.request_id());
            position = current;
            if !no_wait && last_position != Some(current) {
                eprintln!("heavy: waiting for {pool} slot (position {current}; holder {holder})");
                last_position = Some(current);
            }
        } else if !no_wait && last_position != Some(0) {
            eprintln!("heavy: waiting for local host lock (position 1)");
            last_position = Some(0);
            position = 1;
        }
        let remaining = limit.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(operation(format!(
                "timed out after {} waiting for {pool} slot (position {position})",
                if no_wait {
                    "0s (--no-wait)".into()
                } else {
                    format!("{}s", wait.as_secs())
                }
            )));
        }
        let sleep_until = Instant::now() + POLL.min(remaining);
        while Instant::now() < sleep_until {
            if let Some(signal) = signals.take() {
                return Err(Failure::Reported(signal_exit_code(signal)));
            }
            let left = sleep_until.saturating_duration_since(Instant::now());
            std::thread::sleep(WAIT_STEP.min(left));
        }
    }
    if let Some(signal) = signals.take() {
        return Err(Failure::Reported(signal_exit_code(signal)));
    }
    let slot = slot.expect("admitted before spawning");
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    if let Some(alias) = build_host {
        command.env("MULTIVERSE_HEAVY_HOST", alias);
    } else {
        command.env_remove("MULTIVERSE_HEAVY_HOST");
    }
    // This production CLI is single-threaded and spawns no other process in
    // this window. The workspace forbids unsafe pre_exec; temporarily clear
    // CLOEXEC immediately around this sole spawn, then restore it in the
    // parent even on spawn failure. Ticket/mutex descriptors remain CLOEXEC.
    let fd = slot.inheritable_fd().map_err(operation)?;
    let host_flags = host_file
        .as_ref()
        .map(fcntl_getfd)
        .transpose()
        .map_err(operation)?;
    if let (Some(file), Some(flags)) = (&host_file, host_flags) {
        fcntl_setfd(file, flags.difference(FdFlags::CLOEXEC)).map_err(operation)?;
    }
    let child = command.spawn();
    let restored = fcntl_setfd(fd, FdFlags::CLOEXEC);
    let host_restored = host_file
        .as_ref()
        .zip(host_flags)
        .map(|(file, flags)| fcntl_setfd(file, flags))
        .transpose();
    let mut child =
        child.map_err(|error| operation(format!("could not start command: {error}")))?;
    // Always reap our child before reporting a restoration error. The child
    // stays in the wrapper's process group (no process_group(0), avoiding
    // SIGTTIN on interactive commands like ssh); SIGINT/SIGTERM received by
    // the wrapper are forwarded directly to the unreaped child pid.
    let status = wait_forwarding(&mut child, &signals).map_err(operation)?;
    restored.map_err(operation)?;
    host_restored.map_err(operation)?;
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
    if code == 0 {
        Ok(())
    } else {
        Err(Failure::Reported(code as u8))
    }
}

/// When `--task` is absent, the ticket's task id is the worktree directory
/// name: `<project>/.multiverse/worktrees/<id>` or anything below it, if
/// `<id>` is a valid identifier. The first such segment wins, so a nested
/// `.multiverse` inside the lane does not replace the lane id.
fn task_id_from_cwd(cwd: &Path) -> Option<String> {
    let parts: Vec<_> = cwd.components().collect();
    for window in parts.windows(3) {
        if window[0].as_os_str() != ".multiverse" || window[1].as_os_str() != "worktrees" {
            continue;
        }
        let id = window[2].as_os_str().to_str()?;
        if mv_core::id::is_valid_identifier(id) {
            return Some(id.to_owned());
        }
        return None;
    }
    None
}

fn role_from_task_id(task: &str) -> Option<String> {
    task.split('-')
        .nth(1)
        .and_then(|key| mv_config::roles::Role::from_any_config_key(key).ok())
        .map(|role| role.config_key().to_owned())
}

fn grant_command(args: &ArgMatches, config: &Config, state: &Path) -> Result<(), Failure> {
    let project = args.get_one::<String>("project").expect("required project");
    if !mv_core::id::is_valid_identifier(project) {
        eprintln!("heavy: invalid project name");
        return Err(Failure::Reported(2));
    }
    // Resolve from loaded config; do not derive the grant's project from cwd.
    super::project_root_by_name(config, project)?;
    let slots = args.get_one::<u32>("slots").copied().unwrap_or(0);
    let revoke = args.get_flag("revoke") || slots == 0;
    let pool = args.get_one::<String>("pool").expect("default pool");
    let grant = if revoke {
        heavy_store::revoke_grant(state, project).map_err(|error| store_operation(state, error))?;
        None
    } else {
        let duration = args.get_one::<String>("for")
            .and_then(|raw| heavy_wait_duration(raw).ok())
            .filter(|duration| duration.as_secs() <= 86_400)
            .ok_or_else(|| {
                eprintln!("heavy: --for is required with --slots 1..=4 and must be a positive duration at most 24h");
                Failure::Reported(2)
            })?;
        let local = if pool == "local" || pool == "all" {
            slots
        } else {
            0
        };
        let remote = if pool == "remote" || pool == "all" {
            slots
        } else {
            0
        };
        Some(
            heavy_store::set_grant(state, project, local, remote, duration)
                .map_err(|error| store_operation(state, error))?,
        )
    };
    // Grant state is durable before audit is attempted. Never nest the hub's
    // routing-log lock inside heavy.lock, and never roll back on log failure.
    let action = if revoke { "revoke" } else { "grant" };
    let expires = grant.as_ref().map_or("", |grant| grant.expires_at.as_str());
    let slots_text = slots.to_string();
    let audit = super::project_root_by_name(config, mv_state::activity::HUB_PROJECT_NAME)
        .map_err(|error| error.to_string())
        .and_then(|root| {
            if !root.is_dir() {
                return Err("hub directory is unavailable".to_string());
            }
            mv_state::log::ProjectLog::new_for_project(root, true)
                .append_versioned(
                    &mv_core::time::now_stamp(),
                    "heavy-grant",
                    &[
                        ("project", project.as_str()),
                        ("action", action),
                        ("pool", pool.as_str()),
                        ("slots", slots_text.as_str()),
                        ("expires_at", expires),
                    ],
                )
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
    if let Err(error) = audit {
        eprintln!("heavy: warning: {action} applied, but hub routing log is unavailable: {error}");
    }
    if revoke {
        println!("heavy: revoked grant for {project}");
    } else {
        println!(
            "heavy: granted {project} +{slots} held and waiting slots in {pool} until {expires}"
        );
    }
    Ok(())
}

pub(crate) fn run(args: &ArgMatches) -> Result<(), Failure> {
    let (name, args) = args.subcommand().expect("required heavy verb");
    let config = super::load_config(args)?;
    let state = super::doctor::state_dir_from_config(&config.source_path);
    match name {
        "run" => run_command(args, &config, &state),
        "status" => status(args, &config, &state),
        "grant" => grant_command(args, &config, &state),
        _ => unreachable!("clap validates heavy verbs"),
    }
}

#[cfg(test)]
mod tests {
    use super::{role_from_task_id, store_operation, task_id_from_cwd};
    use std::io::{Error, ErrorKind};
    use std::path::Path;

    #[test]
    fn a_cwd_inside_a_worktree_records_the_lane_id_and_role() {
        for cwd in [
            "/project/.multiverse/worktrees/20260101-builder-aaaaaa/sub",
            "/project/.multiverse/worktrees/20260101-builder-aaaaaa",
        ] {
            let task = task_id_from_cwd(Path::new(cwd)).expect(cwd);
            assert_eq!(task, "20260101-builder-aaaaaa");
            assert_eq!(role_from_task_id(&task).as_deref(), Some("builder"));
        }
    }

    #[test]
    fn a_cwd_outside_any_worktree_records_no_task_id() {
        assert_eq!(task_id_from_cwd(Path::new("/project/src")), None);
        assert_eq!(
            task_id_from_cwd(Path::new(
                "/project/.multiverse/tasks/20260101-builder-aaaaaa"
            )),
            None
        );
    }

    #[test]
    fn permission_denied_on_the_state_dir_names_the_heavy_queue_grant() {
        let state = Path::new("/isolated/state");
        let eperm = mv_state::heavy_store::StoreError::Io(Error::from_raw_os_error(1));
        let eacces = mv_state::heavy_store::StoreError::Io(Error::from_raw_os_error(13));
        let mapped =
            mv_state::heavy_store::StoreError::Io(Error::from(ErrorKind::PermissionDenied));
        let lock = mv_state::heavy_store::StoreError::Lock(mv_core::lock::LockError::Io(
            Error::from(ErrorKind::PermissionDenied),
        ));
        for error in [eperm, eacces, mapped, lock] {
            let message = store_operation(state, error).to_string();
            assert!(message.contains("/isolated/state/heavy"), "{message}");
            assert!(
                message.contains("the lane lacks the heavy-queue grant"),
                "{message}"
            );
        }
        let other = mv_state::heavy_store::StoreError::Io(Error::other("disk full"));
        let message = store_operation(state, other).to_string();
        assert!(message.contains("disk full"), "{message}");
        assert!(!message.contains("heavy-queue grant"), "{message}");
    }
}
