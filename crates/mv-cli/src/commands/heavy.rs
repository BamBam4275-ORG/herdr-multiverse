//! Synchronous heavy-command wrapper. Admission and FIFO rules live in
//! `mv-state`; this module owns CLI policy, subprocess lifetime and display.
//!
//! What reads and changes stored tickets and grants is here. What starts,
//! signals or inspects a process is in the module `unix`; its counterpart
//! `windows` refuses all of it.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use clap::ArgMatches;
use mv_config::load::{format_heavy_size, heavy_wait_duration, Config, LaneRemote};
use mv_state::heavy_store::{self, FreeSpace};
use serde_json::{json, Value};

use crate::exit::Failure;

#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
use windows as platform;

pub(super) use platform::SignalFlags;
pub(crate) use platform::{process_group_alive, suite_request_nudges};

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
        let remote_bound = (pool.pool == "remote")
            .then_some(config.heavy.remote_max_runtime)
            .flatten();
        let holders: Vec<Value> = pool
            .holders
            .iter()
            .map(|holder| {
                let ticket = &holder.ticket;
                let age_s = age(&holder.admitted_at);
                let mut holder_json = json!({"request_id": ticket.request_id, "project": ticket.project,
                "task": ticket.task_id, "role": ticket.role,
                "label": mv_core::redact::redact(&ticket.label),
                "since": holder.admitted_at, "age_s": age_s});
                if let Some(bound) = remote_bound {
                    let status =
                        heavy_store::remote_holder_age(Duration::from_secs(age_s), bound);
                    holder_json["remote_max_runtime_s"] = json!(bound.as_secs());
                    holder_json["over_bound"] = json!(status.over_bound);
                }
                holder_json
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
        // An orphan's ticket is gone; its slot's last holder record names it.
        let orphans: Vec<Value> = pool
            .orphans
            .iter()
            .map(|orphan| {
                let holder = orphan.holder.as_ref();
                let pgid = holder.and_then(|holder| holder.pgid);
                json!({"slot": orphan.slot,
                "slot_lock": heavy_store::slot_path_at(state, pool.pool, orphan.slot),
                "request_id": holder.map(|holder| &holder.request_id),
                "project": holder.and_then(|holder| holder.project.as_ref()),
                "task": holder.and_then(|holder| holder.task_id.as_ref()),
                "role": holder.and_then(|holder| holder.role.as_ref()),
                "label": holder.and_then(|holder| holder.label.as_deref()).map(mv_core::redact::redact),
                "since": holder.map(|holder| &holder.admitted_at),
                "age_s": holder.map(|holder| age(&holder.admitted_at)),
                "pid": holder.and_then(|holder| holder.pid),
                "pgid": pgid, "pgid_alive": pgid.and_then(process_group_alive),
                "cwd": holder.and_then(|holder| holder.cwd.as_ref())})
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
        let mut pool_json = json!({
            "pool": pool.pool,
            "capacity": pool.capacity,
            "held": pool.held,
            "orphaned": pool.orphaned,
            "external": pool.external,
            "holders": holders,
            "waiting": waiting,
            "orphans": orphans,
            "projects": projects,
        });
        if pool.pool == "local" {
            if let Some(reading) = local_min_free_reading(config) {
                pool_json["local_min_free"] = json!(reading.floor);
                pool_json["local_free"] = json!(reading.available);
                pool_json["local_free_path"] = json!(reading.path);
            }
        }
        pools.push(pool_json);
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
            if let (Some(floor), Some(path)) = (
                pool.get("local_min_free").and_then(Value::as_u64),
                pool.get("local_free_path").and_then(Value::as_str),
            ) {
                match pool.get("local_free").and_then(Value::as_u64) {
                    Some(available) => println!(
                        "  local_min_free {}; {} free on {path}",
                        format_heavy_size(floor),
                        format_heavy_size(available)
                    ),
                    None => println!(
                        "  local_min_free {}; free space unread on {path}",
                        format_heavy_size(floor)
                    ),
                }
            }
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
                let age_s = holder["age_s"].as_u64().unwrap();
                let age_text = match holder.get("remote_max_runtime_s").and_then(Value::as_u64) {
                    Some(bound_s) => {
                        heavy_store::remote_holder_age_text(heavy_store::remote_holder_age(
                            Duration::from_secs(age_s),
                            Duration::from_secs(bound_s),
                        ))
                    }
                    None => format!("{age_s}s"),
                };
                println!(
                    "  holder {} ({})",
                    holder["label"].as_str().unwrap(),
                    age_text
                );
            }
            for waiter in pool["waiting"].as_array().unwrap() {
                println!(
                    "  waiting {}: {}",
                    waiter["position"],
                    waiter["label"].as_str().unwrap()
                );
            }
            for orphan in pool["orphans"].as_array().unwrap() {
                print_orphan(orphan);
            }
        }
    }
    Ok(())
}

/// Two or three lines naming an orphaned slot's last admission and where an
/// operator looks next. Read-only: the plugin never signals the holder.
fn print_orphan(orphan: &Value) {
    let text = |key: &str| orphan[key].as_str().unwrap_or("-").to_owned();
    let lock = text("slot_lock");
    if orphan["request_id"].is_null() {
        println!(
            "  orphan slot {}: no admission record; {}",
            orphan["slot"],
            platform::inspect_hint(None, &lock)
        );
        return;
    }
    println!(
        "  orphan slot {}: {} (project {}, task {}; admitted {}s ago)",
        orphan["slot"],
        orphan["label"].as_str().unwrap_or("(unlabelled)"),
        text("project"),
        text("task"),
        orphan["age_s"]
    );
    let Some(pgid) = orphan["pgid"].as_u64() else {
        println!(
            "    pgid unrecorded; {}",
            platform::inspect_hint(None, &lock)
        );
        return;
    };
    let alive = match orphan["pgid_alive"].as_bool() {
        Some(true) => "alive",
        Some(false) => "empty",
        None => "unprobed",
    };
    println!(
        "    pgid {pgid} ({alive}); wrapper pid {}; cwd {}",
        orphan["pid"]
            .as_u64()
            .map_or_else(|| "-".to_owned(), |pid| pid.to_string()),
        text("cwd")
    );
    println!("    {}", platform::inspect_hint(Some(pgid), &lock));
}

struct LocalMinFreeReading {
    floor: u64,
    available: Option<u64>,
    path: String,
}

fn local_min_free_reading(config: &Config) -> Option<LocalMinFreeReading> {
    let floor = config.heavy.local_min_free?;
    let path = std::env::current_dir().ok()?;
    let path = path.canonicalize().unwrap_or(path);
    let (available, path) = match heavy_store::free_space(&path) {
        Ok(FreeSpace { path, available }) => (Some(available), path),
        Err(_) => (None, path),
    };
    Some(LocalMinFreeReading {
        floor,
        available,
        path: path.display().to_string(),
    })
}

/// The `lane_remote` policy for a lane of `project`. Dispatch asks here too,
/// for the lane's `ssh` wrapper and deny rules. When the project is unknown,
/// a `refuse` anywhere in the config applies.
pub(super) fn lane_remote_for(config: &Config, project: Option<&str>) -> LaneRemote {
    let fleet = config.heavy.lane_remote;
    match project.and_then(|name| config.projects.get(name)) {
        Some(project) => project.lane_remote.unwrap_or(fleet),
        None if config
            .projects
            .values()
            .any(|project| project.lane_remote == Some(LaneRemote::Refuse)) =>
        {
            LaneRemote::Refuse
        }
        None => fleet,
    }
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
                eprintln!("heavy: --for is required with --slots 1..=8 and must be a positive duration at most 24h");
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
    // Everything else starts, signals or inspects processes.
    if !matches!(name, "status" | "grant") {
        return platform::run(name, args);
    }
    let config = super::load_config(args)?;
    let state = super::doctor::state_dir_from_config(&config.source_path);
    match name {
        "status" => status(args, &config, &state),
        "grant" => grant_command(args, &config, &state),
        _ => unreachable!("clap validates heavy verbs"),
    }
}

#[cfg(unix)]
mod unix {
    use std::collections::BTreeSet;
    use std::ffi::OsString;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Seek, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::path::{Component, Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use clap::ArgMatches;
    use mv_config::load::{format_heavy_size, heavy_wait_duration, Config, LaneRemote};
    use mv_state::heavy_store::{
        self, AdmitAttempt, HeavySnapshot, LoadReading, LocalDiskGate, ProbeError,
        ResolvedBuildHost, StoreError, Ticket, TicketMeta, WaitReason,
    };
    use rustix::fs::{flock, FlockOperation};
    use rustix::io::{fcntl_getfd, fcntl_setfd, Errno, FdFlags};
    use rustix::process::{kill_process, kill_process_group, test_kill_process_group, Pid, Signal};
    use signal_hook::consts::signal::{SIGINT, SIGTERM};

    use super::{age, lane_remote_for, operation, store_operation};
    use crate::exit::Failure;

    const POLL: Duration = Duration::from_millis(100);
    const WAIT_STEP: Duration = Duration::from_millis(20);
    const REMOTE_KILL_GRACE: Duration = Duration::from_secs(5);
    /// Bound on one build-host load reading, including the SSH connection.
    const LOAD_READ_TIMEOUT: Duration = Duration::from_secs(5);
    /// How long a waiter at the head of the queue relies on one load reading.
    const LOAD_RECHECK: Duration = Duration::from_secs(15);
    /// How long a finished suite's leftover processes may keep its output open
    /// before they are stopped. The slot is held meanwhile.
    const SUITE_DRAIN_GRACE: Duration = Duration::from_secs(30);

    pub(in crate::commands) struct SignalFlags {
        sigint: Arc<AtomicBool>,
        sigterm: Arc<AtomicBool>,
        ids: [signal_hook::SigId; 2],
    }

    impl SignalFlags {
        pub(in crate::commands) fn install() -> std::io::Result<Self> {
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

        pub(in crate::commands) fn take(&self) -> Option<Signal> {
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

    fn forward_own_group(child: &Child, signal: Signal) {
        match mv_core::proc::own_group_leader_pid(child.id()) {
            Ok(pid) => {
                let _ = kill_process_group(pid, signal);
            }
            Err(_) => forward_signal(child.id(), signal),
        }
    }

    fn terminate_own_group(child: &mut Child, grace: Duration) {
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        let Ok(pid) = mv_core::proc::own_group_leader_pid(child.id()) else {
            let _ = child.kill();
            let _ = child.wait();
            return;
        };
        let _ = kill_process_group(pid, Signal::TERM);
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if test_kill_process_group(pid) == Err(Errno::SRCH) {
                break;
            }
            std::thread::sleep(WAIT_STEP);
        }
        let _ = kill_process_group(pid, Signal::KILL);
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Sleep one poll step, or TERM then KILL the child's group and return the
    /// bound error. Shared by `heavy run` and `heavy suite`.
    fn poll_runtime_bound(
        child: &mut Child,
        runtime_bound: Option<(Instant, Duration)>,
    ) -> Result<(), Failure> {
        let Some((started, bound)) = runtime_bound else {
            std::thread::sleep(WAIT_STEP);
            return Ok(());
        };
        let now = Instant::now();
        if heavy_store::remote_runtime_exceeded(started, now, bound) {
            let elapsed = heavy_store::remote_runtime_elapsed(started, now);
            terminate_own_group(child, REMOTE_KILL_GRACE);
            return Err(operation(heavy_store::remote_runtime_exceeded_message(
                bound, elapsed,
            )));
        }
        let remaining = bound.saturating_sub(heavy_store::remote_runtime_elapsed(started, now));
        std::thread::sleep(WAIT_STEP.min(remaining));
        Ok(())
    }

    fn wait_admitted_child(
        child: &mut Child,
        signals: &SignalFlags,
        runtime_bound: Option<(Instant, Duration)>,
        grouped: bool,
    ) -> Result<ExitStatus, Failure> {
        loop {
            if let Some(status) = child.try_wait().map_err(operation)? {
                return Ok(status);
            }
            while let Some(signal) = signals.take() {
                if grouped {
                    forward_own_group(child, signal);
                } else {
                    forward_signal(child.id(), signal);
                }
            }
            poll_runtime_bound(child, runtime_bound)?;
        }
    }

    fn resolve_ssh_g(alias: &str) -> Result<ResolvedBuildHost, String> {
        let output = Command::new("ssh")
            .args(["-G", alias])
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("ssh -G: {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stderr = stderr.trim();
            if stderr.is_empty() {
                return Err(format!("ssh -G exited {status}", status = output.status));
            }
            return Err(stderr.to_string());
        }
        heavy_store::parse_ssh_g(&String::from_utf8_lossy(&output.stdout))
    }

    fn refuse_unreachable_build_host(alias: &str) -> Result<(), Failure> {
        heavy_store::probe_build_host(
            alias,
            heavy_store::REMOTE_PROBE_TIMEOUT,
            resolve_ssh_g,
            heavy_store::tcp_connect,
        )
        .map(|_| ())
        .map_err(|error: ProbeError| operation(error.message()))
    }

    /// Cap one load probe at [`LOAD_READ_TIMEOUT`] and at the time left in `--wait`.
    /// `None` means the deadline has already expired: do not start SSH.
    fn load_probe_timeout(remaining: Duration) -> Option<Duration> {
        if remaining.is_zero() {
            None
        } else {
            Some(remaining.min(LOAD_READ_TIMEOUT))
        }
    }

    fn load_probe_timeout_secs(timeout: Duration) -> u64 {
        timeout
            .as_secs()
            .saturating_add(u64::from(timeout.subsec_nanos() > 0))
            .max(1)
    }

    /// The build host's 5-minute load over one short non-interactive SSH session.
    /// `remaining` is the time left in the queue-wait deadline; a zero remaining
    /// does not spawn `ssh`.
    fn read_build_host_load(alias: &str, remaining: Duration) -> LoadReading {
        let Some(timeout) = load_probe_timeout(remaining) else {
            return Err("ssh timed out after 0s".into());
        };
        let mut command = Command::new("ssh");
        // In a lane `ssh` is the guard's wrapper. `lane_remote` was applied before
        // this run queued, and this variable tells the wrapper so.
        command.env("MULTIVERSE_HEAVY_HOST", alias);
        // ControlMaster=no reuses a running master but never leaves a new one behind.
        command
            .args(["-o", "BatchMode=yes", "-o", "ControlMaster=no", "-o"])
            .arg(format!(
                "ConnectTimeout={}",
                load_probe_timeout_secs(timeout)
            ))
            .arg(alias)
            .arg("cat /proc/loadavg 2>/dev/null || LC_ALL=C sysctl -n vm.loadavg");
        match query_service_output(command, timeout) {
            Ok(Some(output)) => heavy_store::parse_load5(&output),
            Ok(None) => Err("ssh failed".into()),
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => Err(format!(
                "ssh timed out after {}s",
                load_probe_timeout_secs(timeout)
            )),
            Err(error) => Err(format!("ssh: {error}")),
        }
    }

    /// Live `[heavy] remote_slots` from the process's config file.
    ///
    /// A waiter that queued under a smaller cap can take slots added while it
    /// waits. An unreadable or invalid file keeps the value this process started
    /// with, so a mid-edit cannot strand the queue.
    fn live_remote_slots(config: &Config) -> u32 {
        mv_config::load::load_config(&config.source_path)
            .map(|reloaded| reloaded.heavy.remote_slots)
            .unwrap_or(config.heavy.remote_slots)
    }

    /// One remote admission attempt under `[heavy] remote_max_load`. `read` runs
    /// only when it is this ticket's turn and `last` is unset or older than
    /// [`LOAD_RECHECK`], and never while the queue lock is held.
    fn admit_under_load(
        ticket: &mut Ticket,
        capacity: u32,
        limit: u32,
        last: &mut Option<(Instant, LoadReading)>,
        now: Instant,
        read: impl FnOnce() -> LoadReading,
    ) -> Result<AdmitAttempt, StoreError> {
        if last
            .as_ref()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= LOAD_RECHECK)
        {
            *last = None;
        }
        let reading = last.as_ref().map(|(_, reading)| reading);
        let attempt = ticket.try_admit_under_load(capacity, limit, reading)?;
        if !matches!(attempt, AdmitAttempt::Waiting(WaitReason::LoadUnread)) {
            return Ok(attempt);
        }
        let (_, reading) = last.insert((now, read()));
        ticket.try_admit_under_load(capacity, limit, Some(reading))
    }

    /// Read-only liveness probe of a recorded process group: `kill(-pgid, 0)`
    /// checks existence and permission and delivers nothing. `EPERM` means a
    /// member exists under another user. `None` for group `0` or `1` (never a
    /// job's own group) or an unexpected probe error. Nothing in this plugin
    /// ever sends a real signal to an orphan's group.
    pub(crate) fn process_group_alive(pgid: u32) -> Option<bool> {
        let pid = i32::try_from(pgid)
            .ok()
            .filter(|raw| *raw > 1)
            .and_then(Pid::from_raw)?;
        match test_kill_process_group(pid) {
            Ok(()) | Err(Errno::PERM) => Some(true),
            Err(Errno::SRCH) => Some(false),
            Err(_) => None,
        }
    }

    fn hold_detail(hold: &WaitReason, position: usize) -> Option<String> {
        match hold {
            WaitReason::Disk {
                available,
                floor,
                path,
            } => Some(format!(
                "local free space ({} free, floor {}, path {}; position {position})",
                format_heavy_size(*available),
                format_heavy_size(*floor),
                path.display()
            )),
            WaitReason::Load { reading, limit } => {
                let load = match reading {
                    Ok(load) => format!("5-minute load {load:.2}"),
                    Err(error) => format!("load unread: {error}"),
                };
                Some(format!(
                    "build host load ({load}, limit {limit}; position {position})"
                ))
            }
            WaitReason::Queue | WaitReason::LoadUnread => None,
        }
    }

    fn wait_timeout_message(
        no_wait: bool,
        wait: Duration,
        pool: &str,
        position: usize,
        hold: Option<&WaitReason>,
        host_lock: bool,
    ) -> String {
        let waited = if no_wait {
            "0s (--no-wait)".into()
        } else {
            format!("{}s", wait.as_secs())
        };
        if host_lock {
            // The slot was already admitted; only the host lock was held.
            format!("timed out after {waited} waiting for the host lock")
        } else if let Some(detail) = hold.and_then(|hold| hold_detail(hold, position)) {
            format!("timed out after {waited} waiting for {detail}")
        } else {
            format!("timed out after {waited} waiting for {pool} slot (position {position})")
        }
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

    /// The `lane_remote` policy for the calling lane. `MULTIVERSE_PROJECT`, which
    /// the runner exports beside the task id, names the lane's own project wherever
    /// its cwd is. A lane launched by an older version has no such variable and
    /// falls back to `cwd_project`.
    fn lane_remote_policy(config: &Config, cwd_project: Option<&str>) -> LaneRemote {
        match std::env::var_os("MULTIVERSE_PROJECT") {
            Some(name) => lane_remote_for(config, name.to_str()),
            None => lane_remote_for(config, cwd_project),
        }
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
        let cwd_raw = std::env::current_dir().ok();
        let cwd = cwd_raw
            .as_ref()
            .and_then(|cwd| cwd.canonicalize().ok())
            .or_else(|| cwd_raw.clone());
        let project = cwd.as_deref().and_then(|cwd| {
            crate::commands::project_for_path(config, cwd).map(|(name, _)| name.to_owned())
        });
        let env_task =
            std::env::var_os("MULTIVERSE_TASK_ID").map(|task| task.to_string_lossy().into_owned());
        // An empty id still marks a lane; the cwd then names the task if it can.
        let lane_task = env_task
            .clone()
            .filter(|task| !task.is_empty())
            .or_else(|| cwd.as_deref().and_then(task_id_from_cwd))
            .or(env_task);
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
                        "heavy: --pool remote requires [heavy] build_host; no command was run"
                            .into(),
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
        let run_label = label(args, &argv)?;
        // Config and argument errors above keep their own exit codes. A refusal
        // comes before the probe, and the warning only once the run will queue.
        if let Some(alias) = build_host {
            if let Some(task) = &lane_task {
                if lane_remote_policy(config, project.as_deref()) == LaneRemote::Refuse {
                    return Err(operation(format!(
                    "task {task:?}: lane_remote = \"refuse\" forbids remote heavy run from a dispatched lane; list the remote check as owed in result.md for the Nexus; no command was run"
                )));
                }
            }
            if config.heavy.remote_probe {
                refuse_unreachable_build_host(alias)?;
            }
            if let Some(task) = &lane_task {
                eprintln!(
                "heavy: warning: task {task:?} is using the remote pool with lane_remote = \"allow\""
            );
            }
        }
        let task = explicit_task.or_else(|| cwd.as_deref().and_then(task_id_from_cwd));
        let role = task.as_deref().and_then(role_from_task_id);
        let disk_path = if pool == "local" && config.heavy.local_min_free.is_some() {
            Some(cwd.clone().ok_or_else(|| {
                operation("could not determine the working directory to measure free space")
            })?)
        } else {
            None
        };
        let deadline = mv_core::time::format_seconds_utc(
            time::OffsetDateTime::now_utc() + time::Duration::seconds(limit.as_secs() as i64),
        );
        let meta = TicketMeta {
            project,
            task_id: task,
            role,
            label: run_label,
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
        let mut last_hold_notice = None;
        let mut position = 1;
        let mut slot = None;
        let mut host_file = None;
        let mut hold = None;
        let mut load_reading = None;
        loop {
            if let Some(signal) = signals.take() {
                return Err(Failure::Reported(signal_exit_code(signal)));
            }
            if slot.is_none() {
                let capacity = match pool {
                    "local" => config.heavy.local_slots,
                    "remote" => live_remote_slots(config),
                    _ => unreachable!("clap validates pool values"),
                };
                let remaining = limit.saturating_sub(started.elapsed());
                let attempt = if let (Some(floor), Some(path)) =
                    (config.heavy.local_min_free, disk_path.as_deref())
                {
                    ticket
                        .try_admit_with(
                            capacity,
                            Some(LocalDiskGate {
                                floor,
                                path,
                                probe: heavy_store::free_space,
                            }),
                        )
                        .map_err(|error| store_operation(state, error))?
                } else if let (Some(alias), Some(load_limit)) =
                    (build_host, config.heavy.remote_max_load)
                {
                    admit_under_load(
                        &mut ticket,
                        capacity,
                        load_limit,
                        &mut load_reading,
                        Instant::now(),
                        || read_build_host_load(alias, remaining),
                    )
                    .map_err(|error| store_operation(state, error))?
                } else {
                    match ticket
                        .try_admit(capacity)
                        .map_err(|error| store_operation(state, error))?
                    {
                        Some(guard) => AdmitAttempt::Admitted(guard),
                        None => AdmitAttempt::Waiting(WaitReason::Queue),
                    }
                };
                match attempt {
                    AdmitAttempt::Admitted(guard) => {
                        slot = Some(guard);
                        hold = None;
                    }
                    AdmitAttempt::Waiting(reason) => hold = Some(reason),
                }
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
                if let Some(detail) = hold.as_ref().and_then(|hold| hold_detail(hold, current)) {
                    // A load hold can last long and reads a new figure each time;
                    // say so again only when the position or readability changes.
                    let notice = match &hold {
                        Some(WaitReason::Load { reading, .. }) => {
                            format!("load {} {current}", reading.is_ok())
                        }
                        _ => detail.clone(),
                    };
                    if !no_wait && last_hold_notice.as_deref() != Some(notice.as_str()) {
                        eprintln!("heavy: waiting for {detail}");
                        last_hold_notice = Some(notice);
                    }
                } else if !no_wait && last_position != Some(current) {
                    eprintln!(
                        "heavy: waiting for {pool} slot (position {current}; holder {holder})"
                    );
                    last_position = Some(current);
                }
            } else if !no_wait && last_position != Some(0) {
                eprintln!("heavy: waiting for local host lock (position 1)");
                last_position = Some(0);
                position = 1;
            }
            let remaining = limit.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(operation(wait_timeout_message(
                    no_wait,
                    wait,
                    pool,
                    position,
                    hold.as_ref(),
                    slot.is_some(),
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
        let mut slot = slot.expect("admitted before spawning");
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        if let Some(alias) = build_host {
            command.env("MULTIVERSE_HEAVY_HOST", alias);
        } else {
            command.env_remove("MULTIVERSE_HEAVY_HOST");
        }
        let remote_bound = (pool == "remote")
            .then_some(config.heavy.remote_max_runtime)
            .flatten();
        if remote_bound.is_some() {
            // Own the group so remote_max_runtime can TERM then KILL it. Unbounded
            // runs stay in the wrapper's group to avoid SIGTTIN on interactive
            // children; the wrapper opens no SSH session for the command.
            command.process_group(0);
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
        if remote_bound.is_some() {
            // The child leads its own group; attribute an orphan to that group,
            // not the wrapper's. Best effort: the slot is already held and
            // attribution failing must not abandon a running command.
            if let Err(error) = slot.record_pgid(child.id()) {
                eprintln!("heavy: could not record the command's process group: {error}");
            }
        }
        // Always reap our child before reporting a restoration error. Unbounded
        // runs stay in the wrapper's process group (no process_group(0), avoiding
        // SIGTTIN on interactive commands like ssh); SIGINT/SIGTERM received by
        // the wrapper are forwarded directly to the unreaped child pid. Bounded
        // remote runs forward to the group the wrapper started.
        let spawned = Instant::now();
        let status = wait_admitted_child(
            &mut child,
            &signals,
            remote_bound.map(|bound| (spawned, bound)),
            remote_bound.is_some(),
        )?;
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

    /// Resolve the account database, never HOME/USER or a caller-selected helper.
    /// The helper runs with an empty environment and a fixed absolute executable.
    fn operator_home() -> Result<PathBuf, Failure> {
        let uid = rustix::process::getuid().as_raw();
        #[cfg(target_os = "macos")]
        return dscl_operator_home(uid, |args| {
            Command::new("/usr/bin/dscl")
                .env_clear()
                .args(args)
                .output()
        });
        #[cfg(not(target_os = "macos"))]
        {
            getent_operator_home(uid, |args| {
                Command::new("/usr/bin/getent")
                    .env_clear()
                    .args(args)
                    .output()
            })
        }
    }

    /// The account helper is the only process boundary; tests provide its output.
    #[cfg(any(not(target_os = "macos"), test))]
    fn getent_operator_home(
        uid: u32,
        mut getent: impl FnMut(&[&str]) -> std::io::Result<std::process::Output>,
    ) -> Result<PathBuf, Failure> {
        let output = getent(&["passwd", &uid.to_string()]).map_err(operation)?;
        if !output.status.success() {
            return Err(operation(
                "could not resolve operator home from account database",
            ));
        }
        let account = String::from_utf8_lossy(&output.stdout);
        absolute_home(account.split(':').nth(5).unwrap_or(""))
    }

    fn absolute_home(home: &str) -> Result<PathBuf, Failure> {
        let home = PathBuf::from(home);
        if !home.is_absolute() {
            return Err(operation("could not resolve absolute operator home"));
        }
        Ok(home)
    }

    /// macOS account lookup through `dscl`: the UID search names the account,
    /// then that account's `NFSHomeDirectory` record names its home. `dscl` is
    /// the only process boundary, so tests can answer it with recorded output.
    #[cfg(any(target_os = "macos", test))]
    fn dscl_operator_home(
        uid: u32,
        mut dscl: impl FnMut(&[&str]) -> std::io::Result<std::process::Output>,
    ) -> Result<PathBuf, Failure> {
        let output =
            dscl(&[".", "-search", "/Users", "UniqueID", &uid.to_string()]).map_err(operation)?;
        if !output.status.success() {
            return Err(operation(
                "could not resolve operator home from account database",
            ));
        }
        let account = String::from_utf8_lossy(&output.stdout);
        let name = account
            .split_whitespace()
            .next()
            .ok_or_else(|| operation("missing operator account"))?;
        if name.contains('/') || name.starts_with('-') {
            return Err(operation("invalid operator account"));
        }
        let output = dscl(&[
            ".",
            "-read",
            &["", "Users", name].join("/"),
            "NFSHomeDirectory",
        ])
        .map_err(operation)?;
        if !output.status.success() {
            return Err(operation("could not resolve operator home"));
        }
        absolute_home(
            String::from_utf8_lossy(&output.stdout)
                .trim()
                .strip_prefix("NFSHomeDirectory: ")
                .unwrap_or(""),
        )
    }

    /// Compare raw argv before config loading or subprocess creation. The allow
    /// rule pins the *particular* canonical config/executable; this also enforces
    /// ordering and rejects every suffix that a Codex prefix rule would allow.
    fn suite_argv(argv: &[OsString]) -> Result<PathBuf, Failure> {
        let valid = || -> Option<PathBuf> {
            if argv.len() != 5 || argv[1] != "--config" || argv[3] != "heavy" || argv[4] != "suite"
            {
                return None;
            }
            let executable = std::env::current_exe().ok()?.canonicalize().ok()?;
            if Path::new(&argv[0]) != executable {
                return None;
            }
            let config = PathBuf::from(&argv[2]);
            if !config.is_absolute() || config.canonicalize().ok()? != config {
                return None;
            }
            Some(config)
        };
        valid().ok_or_else(|| {
            eprintln!("heavy: suite accepts no arguments");
            Failure::Reported(2)
        })
    }

    /// Every traversal is relative to an opened directory and refuses symlinks.
    /// Validation uses descriptor metadata, and execution keeps this same file.
    fn open_suite(root: &Path, relative: &Path) -> std::io::Result<File> {
        use rustix::fs::{openat, Mode, OFlags, CWD};
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut directory =
            File::from(openat(CWD, root, flags | OFlags::DIRECTORY, Mode::empty())?);
        let uid = rustix::process::getuid().as_raw();
        let safe = |file: &File, directory: bool| -> std::io::Result<()> {
            let meta = file.metadata()?;
            if meta.uid() != uid
                || meta.mode() & 0o022 != 0
                || (directory && !meta.is_dir())
                || (!directory && (!meta.is_file() || meta.nlink() != 1))
            {
                return Err(std::io::Error::other("unsafe suite file"));
            }
            Ok(())
        };
        safe(&directory, true)?;
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(std::io::Error::other(
                    "suite must stay beneath its main checkout",
                ));
            };
            let is_dir = parts.peek().is_some();
            let extra = if is_dir {
                OFlags::DIRECTORY
            } else {
                OFlags::empty()
            };
            let file = File::from(openat(&directory, name, flags | extra, Mode::empty())?);
            safe(&file, is_dir)?;
            if !is_dir {
                return Ok(file);
            }
            directory = file;
        }
        Err(std::io::Error::other("empty suite path"))
    }

    /// Read at offset zero without advancing the descriptor the interpreter uses.
    fn suite_interpreter(script: &File) -> std::io::Result<(&'static str, Option<String>)> {
        let mut header = [0u8; 4096];
        let n = script.read_at(&mut header, 0)?;
        let end = header[..n]
            .iter()
            .position(|&byte| byte == b'\n')
            .unwrap_or(n);
        let line = std::str::from_utf8(&header[..end]).unwrap_or("");
        let invalid = || std::io::Error::other("unsafe suite interpreter");
        let words: Vec<_> = line.split(' ').collect();
        let (interpreter, rest) = match words.as_slice() {
            ["#!/bin/sh", rest @ ..] => ("/bin/sh", rest),
            ["#!/bin/bash", rest @ ..] => ("/bin/bash", rest),
            ["#!/usr/bin/env", "bash", rest @ ..] => ("/bin/bash", rest),
            _ => return Err(invalid()),
        };
        let option = match rest {
            [] => None,
            [option]
                if option.starts_with('-')
                    && option.len() > 1
                    && option.as_bytes()[1..]
                        .iter()
                        .all(|byte| b"euxv".contains(byte)) =>
            {
                Some((*option).to_owned())
            }
            _ => return Err(invalid()),
        };
        Ok((interpreter, option))
    }

    /// Own the process group from the instant spawn succeeds. On every early error,
    /// allow cleanup on TERM, then kill resistant descendants before dropping locks.
    struct SuiteChild {
        child: Child,
        complete: bool,
    }
    impl SuiteChild {
        fn restored(child: Child, restored: Result<(), Errno>) -> std::io::Result<Self> {
            let guard = Self {
                child,
                complete: false,
            };
            restored?;
            Ok(guard)
        }

        /// `cancel` reports the lane broker's forwarded INT/TERM once. `drained`
        /// says whether both output readers have ended.
        ///
        /// The leader's exit does not end the wait: a descendant can still hold
        /// the output pipes. Until they close, signals, cancellation and the
        /// runtime bound keep being served, for at most `drain_grace`; then the
        /// rest of the group is stopped. The leader's own status is the result
        /// either way.
        fn wait_forwarding(
            &mut self,
            signals: &SignalFlags,
            cancel: &mut dyn FnMut() -> Option<Signal>,
            runtime_bound: Option<(Instant, Duration)>,
            drained: &dyn Fn() -> bool,
            drain_grace: Duration,
        ) -> Result<ExitStatus, Failure> {
            // Set once the leader has exited: when to stop its leftovers.
            let mut stop_at: Option<Instant> = None;
            loop {
                // Not `try_wait`: an unreaped leader keeps the group id ours.
                if stop_at.is_none() && mv_core::proc::has_exited(&self.child).map_err(operation)? {
                    stop_at = Some(Instant::now() + drain_grace);
                }
                if stop_at.is_some() && drained() {
                    return self.reap();
                }
                while let Some(signal) = signals.take().or_else(&mut *cancel) {
                    mv_core::proc::signal_unreaped_group(&self.child, signal);
                    stop_at = stop_at.map(|at| at.min(Instant::now() + REMOTE_KILL_GRACE));
                }
                if let Some(at) = stop_at {
                    let now = Instant::now();
                    let out_of_time = runtime_bound.is_some_and(|(started, bound)| {
                        heavy_store::remote_runtime_exceeded(started, now, bound)
                    });
                    if now >= at || out_of_time {
                        self.stop_leftovers(drained);
                        return self.reap();
                    }
                    std::thread::sleep(WAIT_STEP);
                } else if let Err(error) = poll_runtime_bound(&mut self.child, runtime_bound) {
                    // terminate_own_group already reaped; Drop must not signal that pid.
                    self.complete = true;
                    return Err(error);
                }
            }
        }

        /// TERM, then KILL, what the exited but unreaped leader left behind.
        fn stop_leftovers(&mut self, drained: &dyn Fn() -> bool) {
            mv_core::proc::signal_unreaped_group(&self.child, Signal::TERM);
            let deadline = Instant::now() + REMOTE_KILL_GRACE;
            while !drained() && Instant::now() < deadline {
                std::thread::sleep(WAIT_STEP);
            }
            mv_core::proc::kill_unreaped_group(&mut self.child);
        }

        fn reap(&mut self) -> Result<ExitStatus, Failure> {
            let status = self.child.wait().map_err(operation)?;
            self.complete = true;
            Ok(status)
        }
    }
    impl Drop for SuiteChild {
        fn drop(&mut self) {
            if !self.complete {
                if let Some(pid) = i32::try_from(self.child.id()).ok().and_then(Pid::from_raw) {
                    let _ = rustix::process::kill_process_group(pid, Signal::TERM);
                    let deadline = Instant::now() + Duration::from_secs(5);
                    // Do not reap the leader before KILL: its pid pins the group
                    // id even if it exits while descendants are still cleaning up.
                    while Instant::now() < deadline {
                        if rustix::process::test_kill_process_group(pid) == Err(Errno::SRCH) {
                            break;
                        }
                        std::thread::sleep(WAIT_STEP);
                    }
                    let _ = rustix::process::kill_process_group(pid, Signal::KILL);
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    const SUITE_OUTPUT_LIMIT: usize = 1024 * 1024;

    const SUITE_MESSAGE_LIMIT: usize = 4096;
    const SUITE_LINE_LIMIT: usize = 16384;

    /// The same boundary applies to stream lines, queue notices and exit messages.
    #[derive(Clone, Default)]
    struct SuiteRedaction {
        replacements: Vec<(String, &'static str)>,
    }

    impl SuiteRedaction {
        fn add(&mut self, value: impl Into<String>, replacement: &'static str) {
            let value = value.into();
            if !value.is_empty() {
                self.replacements.push((value, replacement));
                self.replacements
                    .sort_by_key(|(value, _)| std::cmp::Reverse(value.len()));
            }
        }

        fn text(&self, text: &str, limit: usize) -> String {
            let clean = |text: &str| {
                text.chars()
                    .filter(|c| !c.is_control() && !unicode_format(*c))
                    .collect::<String>()
            };
            let mut text = clean(text);
            loop {
                text = mv_core::redact::redact_text(&text);
                for (value, replacement) in &self.replacements {
                    let value = clean(value);
                    if !value.is_empty() {
                        text = text.replace(&value, replacement);
                    }
                }
                if text.len() <= limit {
                    return text;
                }
                // Drop the whole word that crosses the boundary, including an
                // unrecognized credential. Re-check after cutting: a new end of
                // string can itself make a credential pattern match.
                let end = text
                    .char_indices()
                    .take_while(|(index, _)| *index <= limit)
                    .filter(|(_, c)| c.is_whitespace())
                    .map(|(index, _)| index)
                    .last()
                    .unwrap_or(0);
                text.truncate(end);
            }
        }

        fn result(&self, outcome: Result<(), Failure>, truncated: bool) -> SuiteResult {
            match outcome {
                Ok(()) => SuiteResult {
                    code: 0,
                    message: None,
                    truncated,
                },
                Err(failure) => SuiteResult {
                    code: failure.code(),
                    message: Some(self.text(&failure.to_string(), SUITE_MESSAGE_LIMIT))
                        .filter(|text| !text.is_empty()),
                    truncated,
                },
            }
        }
    }

    /// A suite output pipe that reads as ended once the broker gave up on it, so
    /// a descendant outside the suite's group cannot write into a finished run.
    struct SuitePipe<R> {
        pipe: R,
        abandoned: Arc<AtomicBool>,
    }

    impl<R: Read> Read for SuitePipe<R> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let count = self.pipe.read(buffer)?;
            Ok(if self.abandoned.load(Ordering::SeqCst) {
                0
            } else {
                count
            })
        }
    }

    /// Join one [`suite_output`] reader, or abandon it at `deadline`: only a
    /// process outside the suite's group can hold its pipe by then. Whatever it
    /// still had to say is lost, so that counts as truncated.
    fn join_suite_output(
        reader: std::thread::JoinHandle<bool>,
        abandoned: &AtomicBool,
        deadline: Instant,
    ) -> bool {
        while !reader.is_finished() {
            if Instant::now() >= deadline {
                abandoned.store(true, Ordering::SeqCst);
                return true;
            }
            std::thread::sleep(WAIT_STEP);
        }
        reader.join().unwrap_or(false)
    }

    /// Drain after truncation so output cannot wedge the slot holder. Return one
    /// flag to the broker, which prints a single notice after both readers finish.
    fn suite_output(
        mut input: impl Read,
        mut output: impl Write,
        redaction: &SuiteRedaction,
    ) -> bool {
        let mut remaining = SUITE_OUTPUT_LIMIT;
        let mut truncated = false;
        let mut buffer = [0; 4096];
        let mut line = Vec::new();
        let mut oversized = false;
        let mut emit = |line: &[u8], newline: bool, oversized: bool| {
            if oversized {
                truncated = true;
                return;
            }
            let mut text = redaction.text(&String::from_utf8_lossy(line), SUITE_LINE_LIMIT);
            if newline {
                text.push('\n');
            }
            let bounded = if text.len() > remaining {
                redaction.text(&text, remaining)
            } else {
                text.clone()
            };
            let count = bounded.len();
            let _ = output.write_all(bounded.as_bytes());
            let _ = output.flush();
            truncated |= count < text.len();
            remaining -= count;
        };
        loop {
            let n = match input.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            for &byte in &buffer[..n] {
                if byte == b'\n' {
                    emit(&line, true, oversized);
                    line.clear();
                    oversized = false;
                } else if line.len() < SUITE_LINE_LIMIT {
                    line.push(byte);
                } else {
                    oversized = true;
                }
            }
        }
        if !line.is_empty() || oversized {
            emit(&line, false, oversized);
        }
        truncated
    }

    // Unicode General_Category=Cf, including bidi controls and tag characters.
    fn unicode_format(c: char) -> bool {
        matches!(c as u32,
        0x00ad | 0x0600..=0x0605 | 0x061c | 0x06dd | 0x070f |
        0x0890..=0x0891 | 0x08e2 | 0x180e | 0x200b..=0x200f |
        0x202a..=0x202e | 0x2060..=0x2064 | 0x2066..=0x206f |
        0xfeff | 0xfff9..=0xfffb | 0x110bd | 0x110cd |
        0x13430..=0x1343f | 0x1bca0..=0x1bca3 | 0x1d173..=0x1d17a |
        0xe0001 | 0xe0020..=0xe007f)
    }

    const CALLER_DEPTH: usize = 64;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct CallerProcess {
        pid: u32,
        parent: u32,
        uid: u32,
        comm: PathBuf,
    }

    fn caller_refusal() -> Failure {
        Failure::Config(
            "heavy: suite requires its calling Codex session's own lane; no command was run".into(),
        )
    }

    fn decimal(text: &str) -> Option<u32> {
        (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten()
    }

    #[cfg(target_os = "linux")]
    fn caller_process(pid: u32) -> Option<CallerProcess> {
        read_caller_proc_status(pid, |path| std::fs::read_to_string(path))
    }

    #[cfg(any(target_os = "linux", test))]
    fn read_caller_proc_status(
        pid: u32,
        mut read: impl FnMut(&str) -> std::io::Result<String>,
    ) -> Option<CallerProcess> {
        parse_caller_proc_status(pid, &read(&format!("/proc/{pid}/status")).ok()?)
    }

    #[cfg(any(target_os = "linux", test))]
    fn parse_caller_proc_status(pid: u32, text: &str) -> Option<CallerProcess> {
        let field = |key: &str| -> Option<&str> {
            let mut values = text.lines().filter_map(|line| line.strip_prefix(key));
            let value = values.next()?.trim();
            values.next().is_none().then_some(value)
        };
        let comm = field("Name:")?;
        if comm.is_empty() || comm.chars().any(char::is_control) {
            return None;
        }
        let found_pid = decimal(field("Pid:")?)?;
        let parent = decimal(field("PPid:")?)?;
        let uids = field("Uid:")?
            .split_whitespace()
            .map(decimal)
            .collect::<Option<Vec<_>>>()?;
        if found_pid != pid || uids.len() != 4 || uids.iter().any(|uid| *uid != uids[0]) {
            return None;
        }
        Some(CallerProcess {
            pid,
            parent,
            uid: uids[0],
            comm: comm.into(),
        })
    }

    /// One `lsof -FpRuc` process record: `p`, `R` (parent), `c` and `u` fields
    /// in lsof's fixed order, then the `fcwd` file set selected by `-d cwd`.
    #[cfg(any(target_os = "macos", test))]
    fn parse_caller_lsof_process(pid: u32, text: &str) -> Option<CallerProcess> {
        let lines: Vec<_> = text.split_terminator('\n').collect();
        let [process, parent, comm, uid, "fcwd"] = lines.as_slice() else {
            return None;
        };
        if !text.ends_with('\n') || *process != format!("p{pid}") {
            return None;
        }
        let comm = comm.strip_prefix('c')?;
        if comm.is_empty() || comm.chars().any(char::is_control) {
            return None;
        }
        Some(CallerProcess {
            pid,
            parent: decimal(parent.strip_prefix('R')?)?,
            uid: decimal(uid.strip_prefix('u')?)?,
            comm: PathBuf::from(comm),
        })
    }

    /// The Codex seatbelt denies `/bin/ps` (exit 126) but allows `lsof`, so the
    /// ancestor walk uses the same fixed helper as `caller_cwd`. An in-process
    /// `proc_pidinfo` read would need `unsafe`, which the workspace forbids.
    #[cfg(target_os = "macos")]
    fn caller_process(pid: u32) -> Option<CallerProcess> {
        parse_caller_lsof_process(pid, &lsof_cwd_record(pid, "-FpRuc", lsof)?)
    }

    #[cfg(target_os = "macos")]
    fn lsof(args: &[&str]) -> std::io::Result<std::process::Output> {
        Command::new("/usr/sbin/lsof")
            .env_clear()
            .args(args)
            .output()
    }

    /// Run the fixed `lsof` query for one process's cwd file set through `run`.
    /// Only a clean exit with no diagnostics and UTF-8 output yields a record;
    /// a failed, noisy or unreadable answer is no observation at all.
    #[cfg(any(target_os = "macos", test))]
    fn lsof_cwd_record(
        pid: u32,
        fields: &str,
        run: impl FnOnce(&[&str]) -> std::io::Result<std::process::Output>,
    ) -> Option<String> {
        let output = run(&["-w", "-a", "-p", &pid.to_string(), "-d", "cwd", fields]).ok()?;
        if !output.status.success() || !output.stderr.is_empty() {
            return None;
        }
        String::from_utf8(output.stdout).ok()
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn caller_process(_: u32) -> Option<CallerProcess> {
        None
    }

    #[cfg(any(target_os = "macos", test))]
    fn parse_caller_lsof(pid: u32, text: &str) -> Option<PathBuf> {
        let lines: Vec<_> = text.split_terminator('\n').collect();
        let [process, "fcwd", name] = lines.as_slice() else {
            return None;
        };
        if !text.ends_with('\n') || *process != format!("p{pid}") {
            return None;
        }
        let path = name.strip_prefix('n')?;
        if path.chars().any(char::is_control) || !Path::new(path).is_absolute() {
            return None;
        }
        Some(path.into())
    }

    fn caller_cwd(pid: u32) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_link(format!("/proc/{pid}/cwd"))
                .ok()?
                .canonicalize()
                .ok()
        }
        #[cfg(target_os = "macos")]
        {
            parse_caller_lsof(pid, &lsof_cwd_record(pid, "-Fn", lsof)?)?
                .canonicalize()
                .ok()
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = pid;
            None
        }
    }

    /// Reach init without a worker ancestor, missing observation, cycle or changed
    /// link. No caller-controlled environment or cwd participates in this decision.
    fn supervisor_caller_allowed(
        mut read: impl FnMut(u32) -> Option<CallerProcess>,
        own: u32,
    ) -> bool {
        let mut pid = own;
        let mut chain = Vec::new();
        for _ in 0..CALLER_DEPTH {
            if pid == 1 {
                return chain
                    .iter()
                    .all(|info: &CallerProcess| read(info.pid).as_ref() == Some(info));
            }
            if pid == 0 || chain.iter().any(|info: &CallerProcess| info.pid == pid) {
                return false;
            }
            let Some(info) = read(pid).filter(|info| info.pid == pid) else {
                return false;
            };
            if info.comm.file_name().is_some_and(|name| {
                ["codex", "claude", "gemini", "grok"]
                    .iter()
                    .any(|worker| name == *worker)
            }) {
                return false;
            }
            pid = info.parent;
            chain.push(info);
        }
        false
    }

    const SUITE_SERVICE_LABEL: &str = "com.multiverse.heavy-suite-serve";
    const SUITE_SERVICE_UNIT: &str = "multiverse-heavy-suite.service";
    const SUITE_SERVICE_TIMER: &str = "multiverse-heavy-suite.timer";
    const SERVICE_QUERY_TIMEOUT: Duration = Duration::from_secs(2);
    /// launchctl bootstrap/bootout and systemctl enable may take longer than a query.
    const SERVICE_MANAGER_TIMEOUT: Duration = Duration::from_secs(30);
    /// Seconds between periodic starts of the one-shot job.
    const SUITE_SERVICE_INTERVAL: u32 = 60;
    /// Ownership requires the versioned header, body checksum and fixed job shape.
    const SUITE_SERVICE_MARKER: &str = "Generated by `multiverse heavy suite-service install`";
    const SUITE_SERVICE_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
    /// dyld path, insertion, cache and closure overrides. Empty job values replace
    /// launchd-domain values before exec, rather than trying to scrub them in main.
    const SUITE_DYLD_VARIABLES: &[&str] = &[
        "DYLD_INSERT_LIBRARIES",
        "DYLD_LIBRARY_PATH",
        "DYLD_FRAMEWORK_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "DYLD_FALLBACK_FRAMEWORK_PATH",
        "DYLD_VERSIONED_LIBRARY_PATH",
        "DYLD_VERSIONED_FRAMEWORK_PATH",
        "DYLD_IMAGE_SUFFIX",
        "DYLD_ROOT_PATH",
        "DYLD_OVERLAY_PATH",
        "DYLD_SHARED_REGION",
        "DYLD_SHARED_CACHE_DIR",
        "DYLD_SHARED_CACHE_DONT_VALIDATE",
        "DYLD_SHARED_CACHE_PATH",
        "DYLD_USE_CLOSURES",
        "DYLD_CLOSURE_MODE",
        "DYLD_CLOSURE_DIR",
        "DYLD_PRINT_TO_FILE",
    ];
    /// glibc ld.so variables (including older releases), musl's LD_* controls and
    /// glibc tunables. UnsetEnvironment runs after manager environment inheritance.
    const SUITE_LD_VARIABLES: &[&str] = &[
        "LD_AUDIT",
        "LD_ASSUME_KERNEL",
        "LD_BIND_NOT",
        "LD_BIND_NOW",
        "LD_DEBUG",
        "LD_DEBUG_OUTPUT",
        "LD_DYNAMIC_WEAK",
        "LD_HWCAP_MASK",
        "LD_LIBRARY_PATH",
        "LD_ORIGIN_PATH",
        "LD_PRELOAD",
        "LD_PROFILE",
        "LD_PROFILE_OUTPUT",
        "LD_SHOW_AUXV",
        "LD_TRACE_LOADED_OBJECTS",
        "LD_TRACE_PRELINKING",
        "LD_USE_LOAD_BIAS",
        "LD_VERBOSE",
        "LD_WARN",
        "LD_PREFER_MAP_32BIT_EXEC",
        "GLIBC_TUNABLES",
    ];
    /// A pending, unclaimed request older than this earns the Nexus one nudge line.
    const SUITE_NUDGE_AGE: Duration = Duration::from_secs(90);

    /// What the fixed job must run, and the operator-owned file that defines it.
    /// `arguments[0]` is the canonical executable and also the job's program.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct SuiteJobSpec {
        arguments: Vec<String>,
        definition: PathBuf,
    }

    impl SuiteJobSpec {
        /// `None` when a path cannot be written into the definition and read back
        /// from the service manager unambiguously. systemd prints `argv[]` joined
        /// by spaces and expands `%`/`$` in unit files, so Linux refuses those too.
        fn new(executable: &Path, config: &Path, home: &Path, launchd: bool) -> Option<Self> {
            let safe = |path: &Path| -> Option<String> {
                let text = path.to_str()?;
                let plain = path.is_absolute()
                    && text.trim() == text
                    && !text.chars().any(char::is_control)
                    && (launchd
                        || !text.chars().any(|c| {
                            c.is_whitespace()
                                || matches!(c, '"' | '\'' | '\\' | ';' | '%' | '$' | '{' | '}')
                        }));
                plain.then(|| text.to_owned())
            };
            let home = safe(home)?;
            let definition = if launchd {
                mv_core::path::join(Path::new(&home), "Library/LaunchAgents")
                    .join(format!("{SUITE_SERVICE_LABEL}.plist"))
            } else {
                mv_core::path::join(Path::new(&home), ".config/systemd/user")
                    .join(SUITE_SERVICE_UNIT)
            };
            Some(Self {
                arguments: vec![
                    safe(executable)?,
                    "--config".into(),
                    safe(config)?,
                    "heavy".into(),
                    "suite-serve".into(),
                ],
                definition,
            })
        }
    }

    /// One job as the service manager reports it. `definition` is launchd's
    /// `path` or systemd's `FragmentPath`; `kind` is launchd's `type`.
    #[derive(Debug, Default, PartialEq, Eq)]
    struct ServiceJob {
        running: bool,
        pid: Option<u32>,
        program: String,
        arguments: Vec<String>,
        definition: String,
        kind: Option<String>,
    }

    impl ServiceJob {
        /// Program, argv and defining file all equal the operator's installed
        /// definition. A submitted job, a plist bootstrapped from another path or
        /// a transient systemd unit never matches.
        fn matches(&self, spec: &SuiteJobSpec, launchd: bool) -> bool {
            self.program == spec.arguments[0]
                && self.arguments == spec.arguments
                && Path::new(&self.definition) == spec.definition
                && (!launchd || self.kind.as_deref() == Some("LaunchAgent"))
        }
    }

    /// Parse `launchctl print gui/<uid>/<label>`. The root line must name the
    /// fixed job label in a per-user GUI domain, so output describing any other
    /// job never matches. Only the job's own top-level fields count: nested
    /// blocks (such as a resource coalition's own `state`) are skipped. Repeated
    /// top-level fields fail closed, so argument bytes cannot add a second `pid`,
    /// `path` or `program` line.
    fn parse_launchd_job(text: &str) -> Option<ServiceJob> {
        let mut lines = text.lines();
        let (domain, label) = lines.next()?.strip_suffix(" = {")?.rsplit_once('/')?;
        if label != SUITE_SERVICE_LABEL || decimal(domain.strip_prefix("gui/")?).is_none() {
            return None;
        }
        let mut depth = 1usize;
        let mut fields = std::collections::BTreeMap::new();
        let mut arguments: Option<Vec<String>> = None;
        let mut in_arguments = false;
        for line in lines {
            let line = line.trim();
            if depth == 0 {
                if !line.is_empty() {
                    return None;
                }
                continue;
            }
            if line == "}" {
                depth -= 1;
                in_arguments &= depth > 1;
                continue;
            }
            if in_arguments {
                arguments.as_mut()?.push(line.to_owned());
                continue;
            }
            if let Some(name) = line.strip_suffix(" = {") {
                if depth == 1 && name == "arguments" {
                    if arguments.replace(Vec::new()).is_some() {
                        return None;
                    }
                    in_arguments = true;
                }
                depth += 1;
                continue;
            }
            if depth == 1 {
                if let Some((key, value)) = line.split_once(" = ") {
                    if ["state", "pid", "program", "path", "type", "arguments"].contains(&key)
                        && fields.insert(key, value).is_some()
                    {
                        return None;
                    }
                }
            }
        }
        if depth != 0 {
            return None;
        }
        let pid = match fields.get("pid") {
            Some(pid) => Some(decimal(pid)?),
            None => None,
        };
        Some(ServiceJob {
            running: *fields.get("state")? == "running",
            pid,
            program: fields.get("program")?.to_string(),
            arguments: arguments?,
            definition: fields.get("path")?.to_string(),
            kind: fields.get("type").map(|kind| kind.to_string()),
        })
    }

    /// Parse `systemctl --user show -p MainPID -p ExecStart -p FragmentPath`.
    /// Exactly those three properties, once each, and exactly one ExecStart
    /// command; anything else fails closed.
    fn parse_systemd_job(text: &str) -> Option<ServiceJob> {
        let mut fields = std::collections::BTreeMap::new();
        for line in text.strip_suffix('\n')?.split('\n') {
            let (key, value) = line.split_once('=')?;
            if !["MainPID", "ExecStart", "FragmentPath"].contains(&key)
                || fields.insert(key, value).is_some()
            {
                return None;
            }
        }
        let pid = decimal(fields.get("MainPID")?)?;
        let exec = fields
            .get("ExecStart")?
            .strip_prefix("{ ")?
            .strip_suffix(" }")?;
        if exec.contains(['{', '}']) {
            return None;
        }
        let (mut program, mut argv) = (None, None);
        for part in exec.split(" ; ") {
            if let Some(path) = part.strip_prefix("path=") {
                if program.replace(path).is_some() {
                    return None;
                }
            } else if let Some(words) = part.strip_prefix("argv[]=") {
                if argv.replace(words).is_some() {
                    return None;
                }
            }
        }
        let arguments: Vec<String> = argv?.split(' ').map(str::to_owned).collect();
        if arguments.iter().any(String::is_empty) {
            return None;
        }
        let definition = fields.get("FragmentPath")?.to_string();
        if definition.is_empty() {
            return None;
        }
        Some(ServiceJob {
            running: pid != 0,
            pid: (pid != 0).then_some(pid),
            program: program?.to_owned(),
            arguments,
            definition,
            kind: None,
        })
    }

    /// Read only a running job's single decimal main PID, and only when the job
    /// runs exactly the expected program and argv from the operator's definition.
    /// Duplicate or surprising fields fail closed, including launchctl's
    /// non-running job descriptions.
    fn service_main_pid(text: &str, launchd: bool, spec: &SuiteJobSpec) -> Option<u32> {
        let job = if launchd {
            parse_launchd_job(text)?
        } else {
            parse_systemd_job(text)?
        };
        if !job.running || !job.matches(spec, launchd) {
            return None;
        }
        job.pid.filter(|pid| *pid != 0)
    }

    /// The command path is fixed in production. Do not inherit a caller's bus
    /// address, search path, service-manager options or loader env.
    fn service_manager(args: &[&str]) -> Option<(Command, bool)> {
        let uid = rustix::process::getuid().as_raw();
        let (mut command, launchd) = if cfg!(target_os = "macos") {
            (Command::new("/bin/launchctl"), true)
        } else if cfg!(target_os = "linux") {
            (Command::new("/usr/bin/systemctl"), false)
        } else {
            return None;
        };
        command.args(args).env_clear().env("LC_ALL", "C");
        if !launchd {
            command.env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"));
            command.env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path=/run/user/{uid}/bus"),
            );
        }
        // Fixture-only injection is absent from ordinary builds. Even test builds
        // keep the worker walk and own-PID comparison. The fake gets the same
        // arguments the real service manager would.
        #[cfg(feature = "test-heavy-suite")]
        if let Some(path) = std::env::var_os("MV_TEST_SUITE_SERVICE_QUERY") {
            let mut fake = Command::new(path);
            fake.env_clear().args(args);
            command = fake;
        }
        Some((command, launchd))
    }

    /// The fixed job's query. The job name is never caller-selected.
    fn service_query_command() -> Option<(Command, bool)> {
        let target = format!(
            "gui/{}/{SUITE_SERVICE_LABEL}",
            rustix::process::getuid().as_raw()
        );
        if cfg!(target_os = "macos") {
            service_manager(&["print", &target])
        } else {
            service_manager(&[
                "--user",
                "show",
                "-p",
                "MainPID",
                "-p",
                "ExecStart",
                "-p",
                "FragmentPath",
                SUITE_SERVICE_UNIT,
            ])
        }
    }

    /// Where the operator's definitions live. Production reads the account
    /// database; only a fixture build with an injected service manager uses HOME.
    fn service_home() -> Result<PathBuf, Failure> {
        #[cfg(feature = "test-heavy-suite")]
        if std::env::var_os("MV_TEST_SUITE_SERVICE_QUERY").is_some() {
            let home = mv_config::load::home_dir_from_env();
            return if home.is_absolute() {
                Ok(home)
            } else {
                Err(operation("could not resolve absolute operator home"))
            };
        }
        operator_home()
    }

    /// The supervisor's own expected job: the raw argv must be exactly the
    /// canonical executable, `--config <absolute canonical path>` and
    /// `heavy suite-serve`, as the installer writes it.
    fn own_suite_job_spec(launchd: bool) -> Option<SuiteJobSpec> {
        let argv = std::env::args_os()
            .map(|arg| arg.into_string().ok())
            .collect::<Option<Vec<_>>>()?;
        if argv.len() != 5
            || argv[1] != "--config"
            || argv[3] != "heavy"
            || argv[4] != "suite-serve"
        {
            return None;
        }
        let executable = std::env::current_exe().ok()?.canonicalize().ok()?;
        let config = PathBuf::from(&argv[2]);
        if !config.is_absolute() || config.canonicalize().ok()? != config {
            return None;
        }
        let home = service_home().ok()?;
        let spec = SuiteJobSpec::new(&executable, &config, &home, launchd)?;
        (spec.arguments == argv).then_some(spec)
    }

    /// Poll both the child and its bounded, nonblocking output. A stuck query or
    /// inherited pipe cannot stall identity validation. Kill timed-out queries and
    /// their helpers before reaping the leader. `Ok(None)` is a failed exit or
    /// non-UTF-8 output.
    fn query_service_output(
        mut command: Command,
        timeout: Duration,
    ) -> std::io::Result<Option<String>> {
        use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = command.spawn()?;
        let mut reaped = false;
        let result = (|| {
            let mut stdout = child.stdout.take().expect("piped service query stdout");
            fcntl_setfl(&stdout, fcntl_getfl(&stdout)? | OFlags::NONBLOCK)?;
            let started = Instant::now();
            let mut output = Vec::new();
            loop {
                let mut buffer = [0; 4096];
                match stdout.read(&mut buffer) {
                    Ok(0) => {
                        if let Some(status) = child.try_wait()? {
                            reaped = true;
                            return Ok(status
                                .success()
                                .then(|| String::from_utf8(output).ok())
                                .flatten());
                        }
                    }
                    Ok(n) => output.extend_from_slice(&buffer[..n]),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error),
                }
                if output.len() > 64 * 1024 {
                    return Err(std::io::Error::other("service query output too large"));
                }
                if started.elapsed() >= timeout {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "service query timed out",
                    ));
                }
                std::thread::sleep(WAIT_STEP);
            }
        })();
        if !reaped {
            if let Some(pid) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            let _ = child.kill();
        }
        let _ = child.wait();
        result
    }

    fn query_service_pid(
        command: Command,
        launchd: bool,
        spec: &SuiteJobSpec,
        timeout: Duration,
    ) -> std::io::Result<Option<u32>> {
        Ok(query_service_output(command, timeout)?
            .and_then(|text| service_main_pid(&text, launchd, spec)))
    }

    fn supervisor_identity_allowed(
        own: u32,
        query: impl FnOnce() -> std::io::Result<Option<u32>>,
    ) -> bool {
        matches!(query(), Ok(Some(pid)) if pid == own && pid != 0)
    }

    /// The read-only command that starts the installed job now.
    fn suite_kickstart_command() -> String {
        kickstart_command(
            cfg!(target_os = "macos"),
            rustix::process::getuid().as_raw(),
        )
    }

    fn kickstart_command(launchd: bool, uid: u32) -> String {
        if launchd {
            format!("/bin/launchctl kickstart gui/{uid}/{SUITE_SERVICE_LABEL}")
        } else {
            format!("/usr/bin/systemctl --user start {SUITE_SERVICE_UNIT}")
        }
    }

    fn xml_text(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    /// The exact files `install` writes, in write order.
    fn suite_service_files(
        spec: &SuiteJobSpec,
        home: &Path,
        launchd: bool,
    ) -> Vec<(PathBuf, String)> {
        let home = home.to_string_lossy();
        if launchd {
            let arguments: String = spec
                .arguments
                .iter()
                .map(|arg| format!("\t\t<string>{}</string>\n", xml_text(arg)))
                .collect();
            let loader_environment: String = SUITE_DYLD_VARIABLES
                .iter()
                .map(|key| format!("\t\t<key>{key}</key>\n\t\t<string></string>\n"))
                .collect();
            let text = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
\t<key>Label</key>\n\t<string>{SUITE_SERVICE_LABEL}</string>\n\
\t<key>ProgramArguments</key>\n\t<array>\n{arguments}\t</array>\n\
\t<key>WorkingDirectory</key>\n\t<string>/</string>\n\
\t<key>EnvironmentVariables</key>\n\t<dict>\n\
\t\t<key>HOME</key>\n\t\t<string>{home}</string>\n\
\t\t<key>LC_ALL</key>\n\t\t<string>C</string>\n\
\t\t<key>PATH</key>\n\t\t<string>{SUITE_SERVICE_PATH}</string>\n\
{loader_environment}\t</dict>\n\
\t<key>StartInterval</key>\n\t<integer>{SUITE_SERVICE_INTERVAL}</integer>\n\
\t<key>ProcessType</key>\n\t<string>Background</string>\n\
</dict>\n\
</plist>\n",
            home = xml_text(&home),
        );
            return vec![(
                spec.definition.clone(),
                seal_service_definition(&text, "plist"),
            )];
        }
        let service = format!(
            "[Unit]\n\
Description=Serve one pending multiverse registered heavy suite request\n\
\n\
[Service]\n\
Type=exec\n\
ExecStart={exec}\n\
WorkingDirectory=/\n\
Environment=HOME={home} LC_ALL=C PATH={SUITE_SERVICE_PATH}\n\
UnsetEnvironment={loader_variables}\n",
            loader_variables = SUITE_LD_VARIABLES.join(" "),
            exec = spec.arguments.join(" "),
        );
        let timer = format!(
            "[Unit]\n\
Description=Start {SUITE_SERVICE_UNIT} every {SUITE_SERVICE_INTERVAL} seconds\n\
\n\
[Timer]\n\
OnActiveSec={SUITE_SERVICE_INTERVAL}s\n\
OnUnitInactiveSec={SUITE_SERVICE_INTERVAL}s\n\
AccuracySec=10s\n\
Unit={SUITE_SERVICE_UNIT}\n\
\n\
[Install]\n\
WantedBy=timers.target\n"
        );
        let timer_path = spec.definition.with_file_name(SUITE_SERVICE_TIMER);
        vec![
            (
                spec.definition.clone(),
                seal_service_definition(&service, "service"),
            ),
            (timer_path, seal_service_definition(&timer, "timer")),
        ]
    }

    #[derive(Debug, PartialEq, Eq)]
    enum ServiceDefinition {
        Absent,
        Generated(String),
        Foreign,
    }

    /// A complete versioned header binds the job kind and checksum to its body.
    /// This detects edits, not malicious forgery by an unrestricted same-UID user.
    fn service_definition_header(body: &str, kind: &str) -> String {
        use sha2::{Digest, Sha256};
        let digest: String = Sha256::digest(body.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let metadata = format!("{SUITE_SERVICE_MARKER}; format=1; kind={kind}; sha256={digest}");
        if kind == "plist" {
            format!("<!-- {metadata} -->\n")
        } else {
            format!("# {metadata}\n")
        }
    }

    fn seal_service_definition(text: &str, kind: &str) -> String {
        if kind == "plist" {
            // XML declaration and doctype stay first; the header is exactly line 3.
            let offset = text.match_indices('\n').nth(1).unwrap().0 + 1;
            let (preamble, body) = text.split_at(offset);
            format!("{preamble}{}{body}", service_definition_header(body, kind))
        } else {
            format!("{}{text}", service_definition_header(text, kind))
        }
    }

    fn owned_service_definition(path: &Path, text: &str) -> bool {
        let (kind, content) = match path.file_name().and_then(|name| name.to_str()) {
            Some(name) if name == format!("{SUITE_SERVICE_LABEL}.plist") => {
                let preamble = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n";
                let Some(content) = text.strip_prefix(preamble) else {
                    return false;
                };
                ("plist", content)
            }
            Some(SUITE_SERVICE_UNIT) => ("service", text),
            Some(SUITE_SERVICE_TIMER) => ("timer", text),
            _ => return false,
        };
        let Some((header, body)) = content.split_once('\n') else {
            return false;
        };
        if format!("{header}\n") != service_definition_header(body, kind) {
            return false;
        }
        // Require the fixed job identity in addition to an intact header/body.
        match kind {
        "plist" => body.starts_with(&format!("<plist version=\"1.0\">\n<dict>\n\t<key>Label</key>\n\t<string>{SUITE_SERVICE_LABEL}</string>\n\t<key>ProgramArguments</key>\n\t<array>\n"))
            && body.matches("<key>Label</key>").count() == 1
            && body.contains("\t\t<string>heavy</string>\n\t\t<string>suite-serve</string>\n\t</array>\n")
            && body.ends_with("</dict>\n</plist>\n"),
        "service" => body.starts_with("[Unit]\nDescription=Serve one pending multiverse registered heavy suite request\n\n[Service]\nType=exec\nExecStart=")
            && body.lines().filter(|line| line.starts_with("ExecStart=")).count() == 1
            && body.lines().any(|line| line.starts_with("ExecStart=/") && line.ends_with(" heavy suite-serve"))
            && body.matches("[Service]").count() == 1,
        "timer" => body == format!("[Unit]\nDescription=Start {SUITE_SERVICE_UNIT} every {SUITE_SERVICE_INTERVAL} seconds\n\n[Timer]\nOnActiveSec={SUITE_SERVICE_INTERVAL}s\nOnUnitInactiveSec={SUITE_SERVICE_INTERVAL}s\nAccuracySec=10s\nUnit={SUITE_SERVICE_UNIT}\n\n[Install]\nWantedBy=timers.target\n"),
        _ => false,
    }
    }

    /// Never follows symlinks. Only intact versioned definitions of the fixed job
    /// are eligible for replacement or removal; marker substrings prove nothing.
    fn read_service_definition(path: &Path) -> std::io::Result<ServiceDefinition> {
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ServiceDefinition::Absent);
            }
            Err(error) => return Err(error),
            Ok(meta) if !meta.is_file() => return Ok(ServiceDefinition::Foreign),
            Ok(_) => {}
        }
        let text = std::fs::read_to_string(path)?;
        Ok(if owned_service_definition(path, &text) {
            ServiceDefinition::Generated(text)
        } else {
            ServiceDefinition::Foreign
        })
    }

    /// Stage beside the target and rename over it, mode 0644 (launchd refuses
    /// group/world-writable agents).
    fn write_service_definition(path: &Path, text: &str) -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other("definition has no parent directory"))?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(parent)?;
        path.file_name()
            .ok_or_else(|| std::io::Error::other("definition has no file name"))?;
        mv_core::atomic::write_atomic_with_mode(path, text.as_bytes(), 0o644)
    }

    /// Runs one service-manager command; `Ok(None)` is a failed exit.
    type ServiceManager<'a> = dyn FnMut(&[&str]) -> std::io::Result<Option<String>> + 'a;

    struct SuiteService {
        launchd: bool,
        uid: u32,
        spec: SuiteJobSpec,
        files: Vec<(PathBuf, String)>,
    }

    impl SuiteService {
        fn new(
            executable: &Path,
            config: &Path,
            home: &Path,
            launchd: bool,
            uid: u32,
        ) -> Result<Self, String> {
            let spec = SuiteJobSpec::new(executable, config, home, launchd).ok_or_else(|| {
            "heavy: suite-service needs absolute UTF-8 executable, config and home paths without control characters (on Linux also without whitespace, quotes, backslashes, `;`, `%`, `$` or braces)".to_owned()
        })?;
            let files = suite_service_files(&spec, home, launchd);
            Ok(Self {
                launchd,
                uid,
                spec,
                files,
            })
        }

        fn for_operator(
            executable: &Path,
            config: &Path,
            launchd: bool,
            uid: u32,
            home: impl FnOnce() -> Result<PathBuf, Failure>,
        ) -> Result<Self, Failure> {
            Self::new(executable, config, &home()?, launchd, uid).map_err(Failure::Config)
        }

        fn target(&self) -> String {
            format!("gui/{}/{SUITE_SERVICE_LABEL}", self.uid)
        }

        fn query(&self, manager: &mut ServiceManager) -> Option<ServiceJob> {
            let text = if self.launchd {
                manager(&["print", &self.target()])
            } else {
                manager(&[
                    "--user",
                    "show",
                    "-p",
                    "MainPID",
                    "-p",
                    "ExecStart",
                    "-p",
                    "FragmentPath",
                    SUITE_SERVICE_UNIT,
                ])
            };
            let text = text.ok().flatten()?;
            if self.launchd {
                parse_launchd_job(&text)
            } else {
                parse_systemd_job(&text)
            }
        }

        fn definitions(&self) -> Result<Vec<ServiceDefinition>, String> {
            let mut found = Vec::new();
            for (path, _) in &self.files {
                let definition = read_service_definition(path)
                    .map_err(|error| format!("heavy: cannot read {}: {error}", path.display()))?;
                if definition == ServiceDefinition::Foreign {
                    return Err(format!(
                    "heavy: {} exists and was not written by `heavy suite-service install`; nothing was changed. Move it aside, then run install again.",
                    path.display()
                ));
                }
                found.push(definition);
            }
            Ok(found)
        }

        fn run(&self, manager: &mut ServiceManager, args: &[&str]) -> Result<(), String> {
            let allowed = if self.launchd {
                args == ["bootout", self.target().as_str()]
                    || args
                        == [
                            "bootstrap",
                            format!("gui/{}", self.uid).as_str(),
                            self.spec.definition.to_string_lossy().as_ref(),
                        ]
            } else {
                matches!(
                    args,
                    ["--user", "daemon-reload"]
                        | ["--user", "enable" | "disable", "--now", SUITE_SERVICE_TIMER]
                        | [
                            "--user",
                            "start" | "stop",
                            SUITE_SERVICE_UNIT | SUITE_SERVICE_TIMER
                        ]
                )
            };
            if !allowed {
                return Err(
                    "heavy: refused service-manager arguments outside the fixed job allow-list"
                        .into(),
                );
            }
            let program = self.program();
            match manager(args) {
                Ok(Some(_)) => Ok(()),
                Ok(None) => Err(format!("heavy: `{program} {}` failed", args.join(" "))),
                Err(error) => Err(format!("heavy: `{program} {}`: {error}", args.join(" "))),
            }
        }

        fn program(&self) -> &'static str {
            if self.launchd {
                "launchctl"
            } else {
                "systemctl"
            }
        }

        fn install(
            &self,
            yes: bool,
            manager: &mut ServiceManager,
            out: &mut dyn Write,
        ) -> Result<(), String> {
            let found = self.definitions()?;
            let changed: Vec<bool> = found
                .iter()
                .zip(&self.files)
                .map(|(found, (_, text))| *found != ServiceDefinition::Generated(text.clone()))
                .collect();
            let plist = self.spec.definition.to_string_lossy().into_owned();
            let domain = format!("gui/{}", self.uid);
            let target = self.target();
            let loaded = self.launchd.then(|| self.query(manager)).flatten();
            let current = loaded
                .as_ref()
                .is_some_and(|job| Path::new(&job.definition) == self.spec.definition);
            let mut commands: Vec<Vec<&str>> = Vec::new();
            if self.launchd {
                if !(current && !changed.contains(&true)) {
                    if loaded.is_some() {
                        commands.push(vec!["bootout", &target]);
                    }
                    commands.push(vec!["bootstrap", &domain, &plist]);
                }
            } else {
                commands.push(vec!["--user", "daemon-reload"]);
                commands.push(vec!["--user", "enable", "--now", SUITE_SERVICE_TIMER]);
            }
            let say = |out: &mut dyn Write, text: String| {
                let _ = writeln!(out, "{text}");
            };
            for ((path, text), changed) in self.files.iter().zip(&changed) {
                say(
                    out,
                    format!(
                        "Target: {} ({})\n{text}",
                        path.display(),
                        if *changed { "write" } else { "unchanged" }
                    ),
                );
            }
            say(out, format!("Program: {}", self.spec.arguments.join(" ")));
            for command in &commands {
                say(
                    out,
                    format!("Then: {} {}", self.program(), command.join(" ")),
                );
            }
            if commands.is_empty() {
                say(
                    out,
                    "Already installed and loaded from this definition.".into(),
                );
            }
            say(
                out,
                format!("Start now: {}", kickstart_command(self.launchd, self.uid)),
            );
            if !yes {
                say(
                    out,
                    "Nothing was written or loaded; run again with --yes to install.".into(),
                );
                return Ok(());
            }
            for ((path, text), changed) in self.files.iter().zip(&changed) {
                if *changed {
                    write_service_definition(path, text).map_err(|error| {
                        format!("heavy: cannot write {}: {error}", path.display())
                    })?;
                }
            }
            for command in &commands {
                self.run(manager, command)?;
            }
            say(out, "Installed the suite-serve host job.".into());
            Ok(())
        }

        fn uninstall(
            &self,
            yes: bool,
            manager: &mut ServiceManager,
            out: &mut dyn Write,
        ) -> Result<(), String> {
            let found = self.definitions()?;
            let say = |out: &mut dyn Write, text: String| {
                let _ = writeln!(out, "{text}");
            };
            let present: Vec<&PathBuf> = found
                .iter()
                .zip(&self.files)
                .filter(|(found, _)| **found != ServiceDefinition::Absent)
                .map(|(_, (path, _))| path)
                .collect();
            if present.is_empty() {
                say(
                    out,
                    "No generated suite-serve host job definition is installed; nothing to remove."
                        .into(),
                );
                return Ok(());
            }
            let target = self.target();
            let mut commands: Vec<Vec<&str>> = Vec::new();
            let mut after: Vec<Vec<&str>> = Vec::new();
            if self.launchd {
                // Boot out only the job loaded from this definition; a job
                // loaded from anywhere else is not something install wrote.
                if self
                    .query(manager)
                    .is_some_and(|job| Path::new(&job.definition) == self.spec.definition)
                {
                    commands.push(vec!["bootout", &target]);
                }
            } else {
                if found
                    .get(1)
                    .is_some_and(|found| *found != ServiceDefinition::Absent)
                {
                    commands.push(vec!["--user", "disable", "--now", SUITE_SERVICE_TIMER]);
                }
                commands.push(vec!["--user", "stop", SUITE_SERVICE_UNIT]);
                after.push(vec!["--user", "daemon-reload"]);
            }
            for command in &commands {
                say(
                    out,
                    format!("Run: {} {}", self.program(), command.join(" ")),
                );
            }
            for path in &present {
                say(out, format!("Remove: {}", path.display()));
            }
            for command in &after {
                say(
                    out,
                    format!("Then: {} {}", self.program(), command.join(" ")),
                );
            }
            if !yes {
                say(
                    out,
                    "Nothing was removed; run again with --yes to uninstall.".into(),
                );
                return Ok(());
            }
            for command in &commands {
                self.run(manager, command)?;
            }
            for path in &present {
                std::fs::remove_file(path)
                    .map_err(|error| format!("heavy: cannot remove {}: {error}", path.display()))?;
            }
            for command in &after {
                self.run(manager, command)?;
            }
            say(out, "Removed the suite-serve host job.".into());
            Ok(())
        }

        fn status(&self, manager: &mut ServiceManager, out: &mut dyn Write) -> Result<(), String> {
            let say = |out: &mut dyn Write, text: String| {
                let _ = writeln!(out, "{text}");
            };
            let job = if self.launchd {
                format!("launchd {}", self.target())
            } else {
                format!("systemd --user {SUITE_SERVICE_UNIT} (timer {SUITE_SERVICE_TIMER})")
            };
            say(out, format!("Job: {job}"));
            for (path, text) in &self.files {
                let state = match read_service_definition(path) {
                    Ok(ServiceDefinition::Absent) => "not installed",
                    Ok(ServiceDefinition::Generated(found)) if found == *text => {
                        "installed, current"
                    }
                    Ok(ServiceDefinition::Generated(_)) => {
                        "installed, differs from this binary/config; run install again"
                    }
                    Ok(ServiceDefinition::Foreign) => "not written by suite-service install",
                    Err(_) => "unreadable",
                };
                say(out, format!("Definition: {} ({state})", path.display()));
            }
            say(out, format!("Program: {}", self.spec.arguments.join(" ")));
            let manager_state = match self.query(manager) {
            None if self.launchd => "not loaded".to_owned(),
            None => "not loaded or unreadable".to_owned(),
            Some(job) if !job.matches(&self.spec, self.launchd) => format!(
                "loaded from {} but program, arguments or definition differ; suite-serve will refuse",
                if job.definition.is_empty() {
                    "an unknown definition"
                } else {
                    &job.definition
                }
            ),
            Some(ServiceJob {
                pid: Some(pid),
                running: true,
                ..
            }) => {
                format!("loaded, running pid {pid}")
            }
            Some(_) => "loaded, idle".to_owned(),
        };
            say(out, format!("Service manager: {manager_state}"));
            say(
                out,
                format!("Start now: {}", kickstart_command(self.launchd, self.uid)),
            );
            Ok(())
        }
    }

    /// Operator-only: print, install or remove the fixed host job definition.
    /// Nothing is written or loaded without `--yes`.
    fn suite_service(args: &ArgMatches) -> Result<(), Failure> {
        let (verb, args) = args.subcommand().expect("required suite-service verb");
        if std::env::var_os("MULTIVERSE_TASK_ID").is_some()
            || std::env::current_dir()
                .ok()
                .and_then(|p| p.canonicalize().ok())
                .as_deref()
                .and_then(task_id_from_cwd)
                .is_some()
        {
            return Err(operation("suite-service cannot run from a dispatched lane"));
        }
        let yes = verb != "status" && args.get_flag("yes");
        #[cfg(feature = "test-heavy-suite")]
        if yes && std::env::var_os("MV_TEST_SUITE_SERVICE_QUERY").is_none() {
            return Err(operation(
                "test-feature builds never install or remove the host job; use the normal binary",
            ));
        }
        let launchd = if cfg!(target_os = "macos") {
            true
        } else if cfg!(target_os = "linux") {
            false
        } else {
            return Err(operation(
                "suite-service supports only macOS launchd and Linux systemd",
            ));
        };
        let config = crate::commands::load_config(args)?;
        let config_path = config.source_path.canonicalize().map_err(operation)?;
        let executable = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .map_err(operation)?;
        if verb == "install" {
            suite_state_dir(&config)?;
            mv_engine::codex_execpolicy::validate_broker_locations(
                &executable,
                &config_path,
                &config,
            )
            .map_err(operation)?;
        }
        let uid = rustix::process::getuid().as_raw();
        let service =
            SuiteService::for_operator(&executable, &config_path, launchd, uid, service_home)?;
        let mut manager = |words: &[&str]| -> std::io::Result<Option<String>> {
            let (command, _) = service_manager(words)
                .ok_or_else(|| std::io::Error::other("unsupported service manager"))?;
            query_service_output(command, SERVICE_MANAGER_TIMEOUT)
        };
        let mut out = std::io::stdout();
        match verb {
            "install" => service.install(yes, &mut manager, &mut out),
            "uninstall" => service.uninstall(yes, &mut manager, &mut out),
            "status" => service.status(&mut manager, &mut out),
            _ => unreachable!("clap validates suite-service verbs"),
        }
        .map_err(|message| {
            eprintln!("{message}");
            Failure::Reported(1)
        })
    }

    /// Read-only nudge for the Nexus: one line per lane whose suite request has
    /// waited unclaimed past [`SUITE_NUDGE_AGE`]. Never follows a symlinked
    /// request, never blocks on a FIFO and never takes a lock or starts the job.
    pub(crate) fn suite_request_nudges(
        config: &Config,
        only: Option<&[String]>,
        now: std::time::SystemTime,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        for project in config.heavy.suites.keys() {
            if only.is_some_and(|only| !only.iter().any(|name| name == project)) {
                continue;
            }
            let Some(root) = config
                .projects
                .get(project)
                .and_then(|project| project.path.value())
                .map(Path::new)
                .filter(|path| path.is_absolute())
            else {
                continue;
            };
            let Ok(entries) = std::fs::read_dir(mv_core::path::join(root, ".multiverse/worktrees"))
            else {
                continue;
            };
            let mut tasks: Vec<String> = entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|task| mv_core::id::is_valid_identifier(task))
                .collect();
            tasks.sort();
            for task in tasks {
                let dir = SUITE_EXCHANGE.iter().fold(
                    mv_core::path::join(root, ".multiverse/worktrees").join(&task),
                    |path, part| path.join(part),
                );
                let Some(waited) = pending_suite_request_age(&dir, now) else {
                    continue;
                };
                if waited >= SUITE_NUDGE_AGE {
                    lines.push(format!(
                    "heavy: lane {task} (project {project}) has waited {}s for its suite request to be served; start the host job: {}",
                    waited.as_secs(),
                    suite_kickstart_command()
                ));
                }
            }
        }
        lines
    }

    /// Age of a well-formed request with no `<id>.out` yet (unclaimed).
    fn pending_suite_request_age(dir: &Path, now: std::time::SystemTime) -> Option<Duration> {
        let path = dir.join(SUITE_REQUEST);
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > SUITE_REQUEST_LIMIT {
            return None;
        }
        let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32;
        let mut text = String::new();
        File::options()
            .read(true)
            .custom_flags(flags)
            .open(&path)
            .ok()?
            .take(SUITE_REQUEST_LIMIT)
            .read_to_string(&mut text)
            .ok()?;
        let id = text.strip_suffix('\n')?;
        if !valid_suite_request_id(id) {
            return None;
        }
        if std::fs::symlink_metadata(dir.join(format!("{id}.out"))).is_ok() {
            return None;
        }
        now.duration_since(meta.modified().ok()?).ok()
    }

    #[derive(Clone)]
    struct CallerIdentity {
        own: CallerProcess,
        chain: Vec<CallerProcess>,
        cwd: Option<PathBuf>,
        rechecked_own: Option<CallerProcess>,
        rechecked: Option<Vec<CallerProcess>>,
    }

    fn calling_codex() -> Option<CallerIdentity> {
        let own = caller_process(std::process::id())?;
        let mut pid = own.parent;
        let mut chain = Vec::new();
        for _ in 0..CALLER_DEPTH {
            if pid == 0 || chain.iter().any(|info: &CallerProcess| info.pid == pid) {
                return None;
            }
            let info = caller_process(pid)?;
            let codex = info.comm.file_name().is_some_and(|name| name == "codex");
            pid = info.parent;
            chain.push(info);
            if codex {
                let pid = chain.last()?.pid;
                let cwd = caller_cwd(pid);
                // Re-read every link after cwd, including the broker's parent.
                // Refuse disappearing or changed records anywhere in the chain.
                let rechecked_own = caller_process(own.pid);
                let rechecked = chain.iter().map(|info| caller_process(info.pid)).collect();
                return Some(CallerIdentity {
                    own,
                    chain,
                    cwd,
                    rechecked_own,
                    rechecked,
                });
            }
        }
        None
    }

    /// Pure admission decision. All paths supplied here have been canonicalized.
    /// The ancestor must be at the exact lane root; the broker may be below it.
    fn caller_lane(
        caller: &CallerIdentity,
        broker_cwd: &Path,
        projects: &[PathBuf],
    ) -> Option<(usize, String, PathBuf)> {
        if caller.chain.is_empty()
            || caller.chain.len() > CALLER_DEPTH
            || caller.rechecked_own.as_ref() != Some(&caller.own)
            || caller.rechecked.as_ref() != Some(&caller.chain)
        {
            return None;
        }
        let mut expected = caller.own.parent;
        let mut seen = BTreeSet::new();
        for (index, info) in caller.chain.iter().enumerate() {
            if info.pid == 0
                || info.pid != expected
                || info.uid != caller.own.uid
                || !seen.insert(info.pid)
            {
                return None;
            }
            expected = info.parent;
            if info.comm.file_name().is_some_and(|name| name == "codex") {
                if index + 1 != caller.chain.len() {
                    return None;
                }
                let lane = caller.cwd.as_ref()?;
                if !broker_cwd.starts_with(lane) {
                    return None;
                }
                for (project, root) in projects.iter().enumerate() {
                    let worktrees = mv_core::path::join(root, ".multiverse/worktrees");
                    let relative = lane.strip_prefix(&worktrees).ok();
                    let Some(relative) = relative else {
                        continue;
                    };
                    let mut parts = relative.components();
                    let Component::Normal(task) = parts.next()? else {
                        return None;
                    };
                    let task = task.to_str()?;
                    if parts.next().is_none() && mv_core::id::is_valid_identifier(task) {
                        return Some((project, task.to_owned(), lane.clone()));
                    }
                }
                return None;
            }
        }
        None
    }

    /// Shared by the lane broker (an early refusal) and `suite-serve` (the
    /// authority): the project's registered script and the remote host.
    fn suite_registration<'a>(
        config: &'a Config,
        project: &str,
    ) -> Result<(&'a Path, &'a str), Failure> {
        let relative = config.heavy.suites.get(project).ok_or_else(|| {
            Failure::Config(format!(
                "heavy: no suite is registered for project {project:?}; no command was run"
            ))
        })?;
        let host = config
            .heavy
            .build_host
            .as_deref()
            .filter(|_| config.heavy.remote_slots > 0)
            .ok_or_else(|| {
                Failure::Config(
                "heavy: suite requires [heavy] build_host and remote_slots > 0; no command was run"
                    .into(),
            )
            })?;
        Ok((relative, host))
    }

    fn suite_state_dir(config: &Config) -> Result<&Path, Failure> {
        config.heavy.suite_state_dir.as_deref().ok_or_else(|| {
            Failure::Config(
                "heavy: suite requires [heavy] suite_state_dir; no command was run".into(),
            )
        })
    }

    /// The lane broker runs inside the Codex sandbox, which confines its queue,
    /// HOME and network access. It only files a request in its own lane; the
    /// outside `heavy suite-serve` re-validates it and runs the suite.
    fn run_suite(config_path: &Path) -> Result<(), Failure> {
        // Raw argv has already been checked. Scrub *before* parsing, whose default
        // project paths may otherwise consult HOME/config/state environment.
        // Detection only: a dynamic loader may have acted before main entered.
        use std::os::unix::ffi::OsStrExt;
        if std::env::vars_os().any(|(key, _)| {
            key.as_bytes().starts_with(b"DYLD_") || key.as_bytes().starts_with(b"LD_")
        }) {
            return Err(Failure::Config(
                "heavy: loader environment is forbidden; no command was run".into(),
            ));
        }
        let executable = std::env::current_exe().map_err(|_| caller_refusal())?;
        mv_engine::codex_execpolicy::validate_broker_paths(&executable, config_path).map_err(
            |_| {
                Failure::Config(
                    "heavy: unsafe broker executable/config location; no command was run".into(),
                )
            },
        )?;
        let caller = calling_codex().ok_or_else(caller_refusal)?;
        // No HOME: the account database is unreachable inside the sandbox, and
        // the lane's HOME must not select config or state.
        for (key, _) in std::env::vars_os() {
            std::env::remove_var(key);
        }
        std::env::set_var("PATH", "/usr/bin:/bin");
        let config = mv_config::load::load_config(config_path)
            .map_err(|e| Failure::Config(e.to_string()))?;
        suite_state_dir(&config)?;
        mv_engine::codex_execpolicy::validate_broker_locations(&executable, config_path, &config)
            .map_err(|_| {
            Failure::Config(
                "heavy: unsafe broker executable/config location; no command was run".into(),
            )
        })?;
        let cwd = std::env::current_dir()
            .and_then(|path| path.canonicalize())
            .map_err(|_| caller_refusal())?;
        let projects: Vec<_> = config
            .projects
            .iter()
            .filter_map(|(name, project)| {
                let path = Path::new(project.path.value()?);
                if !path.is_absolute() {
                    return None;
                }
                Some((name, path.canonicalize().ok()?))
            })
            .collect();
        let roots: Vec<_> = projects.iter().map(|(_, root)| root.clone()).collect();
        let (index, _task, lane) = caller_lane(&caller, &cwd, &roots).ok_or_else(caller_refusal)?;
        suite_registration(&config, projects[index].0)?;
        let signals = SignalFlags::install().map_err(operation)?;
        file_suite_request(
            &lane,
            config.heavy.default_wait,
            suite_completion_wait(config.heavy.default_wait, config.heavy.remote_max_runtime),
            &signals,
        )
    }

    /// Exchange directory beneath the lane root. The fleet permission profile
    /// lets only this lane (and the operator) write there; sibling lanes are
    /// denied. Files: `broker.lock` (held by the waiting broker), `request`
    /// (its id; `suite-serve` holds an exclusive lock on it while serving),
    /// `<id>.out`/`<id>.err` (sanitized output, `.out` marks the claim),
    /// `<id>.cancel` (the broker's INT/TERM), and `<id>.exit` (the result).
    const SUITE_EXCHANGE: [&str; 2] = [".multiverse", "heavy-suite"];
    const SUITE_REQUEST: &str = "request";
    const SUITE_BROKER_LOCK: &str = "broker.lock";
    const SUITE_REQUEST_LIMIT: u64 = 128;

    fn suite_request_id() -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        format!(
            "{:x}{:08x}-{:x}",
            now.as_secs(),
            now.subsec_nanos(),
            std::process::id()
        )
    }

    fn valid_suite_request_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte) || byte == b'-')
    }

    #[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    struct SuiteResult {
        code: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default)]
        truncated: bool,
    }

    fn signal_name(signal: Signal) -> &'static str {
        if signal == Signal::INT {
            "INT"
        } else {
            "TERM"
        }
    }

    /// Copy whatever the supervisor has appended since the last call.
    fn relay(file: &mut Option<File>, output: &mut dyn Write) {
        if let Some(file) = file {
            let mut buffer = [0; 8192];
            while let Ok(n @ 1..) = file.read(&mut buffer) {
                let _ = output.write_all(&buffer[..n]);
            }
            let _ = output.flush();
        }
    }

    // Allow queue pickup, bounded execution, and probe/termination/publication time.
    // An explicitly unbounded suite still cannot park its lane broker forever.
    fn suite_completion_wait(queue: Duration, runtime: Option<Duration>) -> Duration {
        queue
            .saturating_add(runtime.unwrap_or(Duration::from_secs(24 * 60 * 60)))
            .saturating_add(Duration::from_secs(60))
    }

    fn file_suite_request(
        lane: &Path,
        pickup: Duration,
        completion: Duration,
        signals: &SignalFlags,
    ) -> Result<(), Failure> {
        use std::os::unix::fs::DirBuilderExt;
        let dir = SUITE_EXCHANGE
            .iter()
            .fold(lane.to_path_buf(), |path, part| path.join(part));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(operation)?;
        let nofollow = rustix::fs::OFlags::NOFOLLOW.bits() as i32;
        let broker_lock = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .mode(0o600)
            .custom_flags(nofollow)
            .open(dir.join(SUITE_BROKER_LOCK))
            .map_err(operation)?;
        match flock(&broker_lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::AGAIN) => {
                return Err(operation(
                    "a registered suite request is already active in this lane",
                ));
            }
            Err(error) => return Err(operation(error)),
        }
        // Leftovers belong to an earlier broker that no longer holds the lock.
        let clear = || {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if entry.file_name() != SUITE_BROKER_LOCK {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        };
        clear();
        let id = suite_request_id();
        let staged = dir.join(format!(".{id}.request"));
        std::fs::write(&staged, format!("{id}\n")).map_err(operation)?;
        std::fs::rename(&staged, dir.join(SUITE_REQUEST)).map_err(operation)?;
        let request = File::open(dir.join(SUITE_REQUEST)).map_err(operation)?;
        let named = |suffix: &str| dir.join(format!("{id}.{suffix}"));
        let finish = |result: Result<(), Failure>| {
            clear();
            let _ = std::fs::remove_file(dir.join(SUITE_BROKER_LOCK));
            let _ = std::fs::remove_dir(&dir);
            result
        };
        eprintln!(
            "heavy: suite request filed; waiting for the operator's `multiverse heavy suite-serve`"
        );
        let started = Instant::now();
        let (mut out, mut err) = (None::<File>, None::<File>);
        let mut cancelled = None;
        let mut claimed = None;
        loop {
            let signal = signals.take();
            if out.is_none() {
                err = File::open(named("err")).ok();
                out = File::open(named("out")).ok();
                if out.is_none() && (signal.is_some() || started.elapsed() >= pickup) {
                    // Withdraw only while no supervisor holds the request.
                    if flock(&request, FlockOperation::NonBlockingLockExclusive).is_ok()
                        && !named("out").exists()
                    {
                        return finish(Err(match signal {
                        Some(signal) => Failure::Reported(signal_exit_code(signal)),
                        None => operation(format!(
                            "timed out after {}s waiting for `multiverse heavy suite-serve` to take the request",
                            pickup.as_secs()
                        )),
                    }));
                    }
                }
            }
            if let Some(signal) = signal.filter(|_| cancelled.is_none()) {
                cancelled = Some(signal);
                let _ = std::fs::write(named("cancel"), signal_name(signal));
            }
            if out.is_none() {
                std::thread::sleep(WAIT_STEP);
                continue;
            }
            relay(&mut out, &mut std::io::stdout());
            relay(&mut err, &mut std::io::stderr());
            // A lane can plant an exit file while the suite is running. Only
            // read it after the supervisor has published and released its lock.
            let done = flock(&request, FlockOperation::NonBlockingLockShared).is_ok();
            if !done {
                let claimed = claimed.get_or_insert_with(Instant::now);
                if claimed.elapsed() >= completion {
                    return finish(Err(operation(format!(
                    "timed out after {}s waiting for the suite supervisor to finish a claimed request",
                    completion.as_secs()
                ))));
                }
                std::thread::sleep(WAIT_STEP);
                continue;
            }
            relay(&mut out, &mut std::io::stdout());
            relay(&mut err, &mut std::io::stderr());
            let result = std::fs::read(named("exit"))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<SuiteResult>(&bytes).ok());
            let Some(result) = result else {
                return finish(Err(operation(
                    "the suite supervisor stopped before reporting a result",
                )));
            };
            if let Some(message) = &result.message {
                eprintln!("{message}");
            }
            if result.truncated {
                eprintln!(
                    "heavy: suite output truncated (1 MiB per stream; oversized lines discarded)"
                );
            }
            return finish(if result.code == 0 {
                Ok(())
            } else {
                Err(Failure::Reported(result.code))
            });
        }
    }

    /// A request the supervisor locked, plus the output files it created.
    struct SuiteClaim {
        dir: File,
        request: File,
        id: String,
        out: File,
        err: File,
        result: File,
    }

    fn open_beneath(
        dir: &File,
        name: &str,
        flags: rustix::fs::OFlags,
        mode: rustix::fs::Mode,
    ) -> std::io::Result<File> {
        use rustix::fs::OFlags;
        Ok(File::from(rustix::fs::openat(
            dir,
            name,
            flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        )?))
    }

    /// Lock and claim `<lane>/.multiverse/heavy-suite/request`. Every lane path
    /// component is opened without following symlinks, relative to the trusted
    /// main root. `None` means nothing servable: missing, already being served,
    /// withdrawn, malformed, or abandoned by its broker.
    fn claim_suite_request(root: &Path, task: &str) -> std::io::Result<Option<SuiteClaim>> {
        use rustix::fs::{fstat, statat, AtFlags, Mode, OFlags};
        let directory = OFlags::RDONLY | OFlags::DIRECTORY;
        let missing = |error: &std::io::Error| {
            error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(Errno::LOOP.raw_os_error())
                || error.raw_os_error() == Some(Errno::NOTDIR.raw_os_error())
        };
        let mut dir = File::from(rustix::fs::openat(
            rustix::fs::CWD,
            root,
            directory | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        for part in [".multiverse", "worktrees", task]
            .into_iter()
            .chain(SUITE_EXCHANGE)
        {
            dir = match open_beneath(&dir, part, directory, Mode::empty()) {
                Ok(next) => next,
                Err(error) if missing(&error) => return Ok(None),
                Err(error) => return Err(error),
            };
        }
        let uid = rustix::process::getuid().as_raw();
        if dir.metadata()?.uid() != uid {
            return Ok(None);
        }
        let request = match open_beneath(
            &dir,
            SUITE_REQUEST,
            OFlags::RDONLY | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(file) => file,
            Err(error) if missing(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        let meta = request.metadata()?;
        if !meta.is_file() || meta.uid() != uid || meta.len() > SUITE_REQUEST_LIMIT {
            return Ok(None);
        }
        match flock(&request, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(Errno::AGAIN) => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        // The broker may have withdrawn and refiled between open and lock.
        let held = fstat(&request)?;
        match statat(&dir, SUITE_REQUEST, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(named) if named.st_dev == held.st_dev && named.st_ino == held.st_ino => {}
            _ => return Ok(None),
        }
        let mut text = String::new();
        (&request)
            .take(SUITE_REQUEST_LIMIT)
            .read_to_string(&mut text)?;
        let Some(id) = text
            .strip_suffix('\n')
            .filter(|id| valid_suite_request_id(id))
        else {
            return Ok(None);
        };
        // A request without a waiting broker has nobody to report to.
        let broker = match open_beneath(
            &dir,
            SUITE_BROKER_LOCK,
            OFlags::RDONLY | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(file) => file,
            Err(error) if missing(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        if !broker.metadata()?.is_file()
            || flock(&broker, FlockOperation::NonBlockingLockShared).is_ok()
        {
            return Ok(None);
        }
        drop(broker);
        let create = |suffix: &str| {
            open_beneath(
                &dir,
                &format!("{id}.{suffix}"),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
                Mode::from_raw_mode(0o600),
            )
        };
        // Reserve and retain the staging inode before exposing the claim. A lane
        // precreating either result name cannot spend a remote slot.
        if !matches!(
            statat(&dir, format!("{id}.exit"), AtFlags::SYMLINK_NOFOLLOW),
            Err(Errno::NOENT)
        ) {
            return Ok(None);
        }
        let Ok(result) = open_beneath(
            &dir,
            &format!(".{id}.exit"),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            Mode::from_raw_mode(0o600),
        ) else {
            return Ok(None);
        };
        // `.out` is the claim the broker waits for, so create it last.
        let Ok(err) = create("err") else {
            return Ok(None);
        };
        let Ok(out) = create("out") else {
            return Ok(None);
        };
        Ok(Some(SuiteClaim {
            id: id.to_owned(),
            dir,
            request,
            out,
            err,
            result,
        }))
    }

    impl SuiteClaim {
        /// One-shot: the broker's INT/TERM, at most once per serve.
        fn cancel(&self) -> Option<Signal> {
            use rustix::fs::{Mode, OFlags};
            let file = open_beneath(
                &self.dir,
                &format!("{}.cancel", self.id),
                OFlags::RDONLY | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .ok()?;
            let mut text = String::new();
            let _ = file.take(8).read_to_string(&mut text);
            Some(if text == "INT" {
                Signal::INT
            } else {
                Signal::TERM
            })
        }

        /// Publish atomically within the claimed directory descriptor, then
        /// release the request lock the broker watches.
        fn publish(mut self, result: &SuiteResult) -> std::io::Result<()> {
            use rustix::fs::{fstat, renameat, statat, AtFlags};
            let staged = format!(".{}.exit", self.id);
            let final_name = format!("{}.exit", self.id);
            let publication = (|| {
                self.result.write_all(&serde_json::to_vec(result)?)?;
                self.result.flush()?;
                let held = fstat(&self.result)?;
                let matches = |name: &str| -> std::io::Result<()> {
                    let named = statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
                    if named.st_dev != held.st_dev || named.st_ino != held.st_ino {
                        return Err(std::io::Error::other("suite result inode was replaced"));
                    }
                    Ok(())
                };
                matches(&staged)?;
                // Replace a hostile final directory entry without following it.
                // Renaming needs no additional hard link on the exchange filesystem.
                renameat(&self.dir, &staged, &self.dir, &final_name)?;
                matches(&final_name)?;
                Ok(())
            })();
            if publication.is_err() {
                // Unlink the entry itself, never a symlink target, before unlocking.
                // If cleanup is unavailable retain the lock until process exit.
                // In particular, never drop it onto an attacker-planted success.
                if let Err(error) = rustix::fs::unlinkat(&self.dir, &final_name, AtFlags::empty()) {
                    if error != Errno::NOENT {
                        std::mem::forget(self.request);
                        return publication;
                    }
                }
            }
            drop(self.request);
            publication
        }
    }

    /// The lane must be a registered worktree of the trusted main checkout on its
    /// own `multiverse/<task>` branch, read through the main repository.
    fn registered_lane(root: &Path, lane: &Path, task: &str) -> bool {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["worktree", "list", "--porcelain", "-z"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let Some(output) = output.ok().filter(|output| output.status.success()) else {
            return false;
        };
        let branch = format!("branch refs/heads/multiverse/{task}");
        let text = String::from_utf8_lossy(&output.stdout);
        let mut current = None;
        for field in text.split('\0') {
            if let Some(path) = field.strip_prefix("worktree ") {
                current = Path::new(path).canonicalize().ok();
            } else if field == branch && current.as_deref() == Some(lane) {
                return true;
            }
        }
        false
    }

    /// Supervisor side, outside the sandbox: serve one pending request from a
    /// registered project's lane, then exit. Not a daemon and no extra rights:
    /// it is the operator's own `heavy run --pool remote` queue and slot path.
    fn suite_serve(args: &ArgMatches) -> Result<(), Failure> {
        suite_serve_with_caller(args, caller_process)
    }

    fn suite_serve_with_caller(
        args: &ArgMatches,
        read: impl FnMut(u32) -> Option<CallerProcess>,
    ) -> Result<(), Failure> {
        if !supervisor_caller_allowed(read, std::process::id())
            || std::env::var_os("MULTIVERSE_TASK_ID").is_some()
            || std::env::current_dir()
                .ok()
                .and_then(|p| p.canonicalize().ok())
                .as_deref()
                .and_then(task_id_from_cwd)
                .is_some()
        {
            return Err(operation("suite-serve cannot run from a dispatched lane"));
        }
        // The service manager must report this PID as the fixed job's main
        // process, running exactly this executable and argv from the operator's
        // own definition file.
        if !supervisor_identity_allowed(std::process::id(), || {
            let Some((command, launchd)) = service_query_command() else {
                return Ok(None);
            };
            let Some(spec) = own_suite_job_spec(launchd) else {
                return Ok(None);
            };
            query_service_pid(command, launchd, &spec, SERVICE_QUERY_TIMEOUT)
        }) {
            return Err(operation(
                "suite-serve requires the fixed host service job's main PID",
            ));
        }
        let config = crate::commands::load_config(args)?;
        let state = suite_state_dir(&config)?;
        let signals = SignalFlags::install().map_err(operation)?;
        let home = operator_home()?;
        let mut candidates = Vec::new();
        for project in config.heavy.suites.keys() {
            let Some(root) = config
                .projects
                .get(project)
                .and_then(|project| project.path.value())
                .map(Path::new)
                .filter(|path| path.is_absolute())
                .and_then(|path| path.canonicalize().ok())
            else {
                continue;
            };
            let Ok(entries) =
                std::fs::read_dir(mv_core::path::join(&root, ".multiverse/worktrees"))
            else {
                continue;
            };
            for task in entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|task| mv_core::id::is_valid_identifier(task))
            {
                candidates.push((project.clone(), task, root.clone()));
            }
        }
        let mut cursor = SuiteCursor::open(state).map_err(operation)?;
        cursor.rotate(&mut candidates);
        for (project, task, root) in candidates {
            let mut claim = match claim_suite_request(&root, &task) {
                Ok(Some(claim)) => claim,
                Ok(None) => continue,
                Err(_) => {
                    eprintln!("heavy: skipped unavailable lane exchange");
                    continue;
                }
            };
            // Persist progress before validation/execution/publication can fail.
            cursor.advance(&project, &task).map_err(operation)?;
            drop(cursor);
            let lane = mv_core::path::join(&root, ".multiverse/worktrees").join(&task);
            let mut redaction = SuiteRedaction::default();
            redaction.add(state.to_string_lossy(), "[state]");
            redaction.add(home.to_string_lossy(), "[home]");
            redaction.add(root.to_string_lossy(), "[project]");
            redaction.add(config.source_path.to_string_lossy(), "[config]");
            if let Some(host) = config.heavy.build_host.as_deref() {
                redaction.add(host, "[host]");
            }
            let (outcome, truncated) = serve_suite(
                &config,
                state,
                &project,
                &root,
                &lane,
                &task,
                &mut claim,
                &signals,
                &home,
                &mut redaction,
            );
            let result = redaction.result(outcome, truncated);
            if claim.publish(&result).is_err() {
                eprintln!("heavy: skipped lane with unavailable result publication");
                cursor = SuiteCursor::open(state).map_err(operation)?;
                continue;
            }
            println!(
                "heavy: served registered suite for project {project} lane {task}: exit {}",
                result.code
            );
            return Ok(());
        }
        println!("heavy: no pending registered suite request");
        Ok(())
    }

    /// Trusted fleet state, locked only through selection and cursor advancement.
    /// Keep the same inode so concurrent one-shot supervisors share one lock.
    struct SuiteCursor {
        file: File,
        last: Option<(String, String)>,
    }

    impl SuiteCursor {
        fn open(state: &Path) -> std::io::Result<Self> {
            std::fs::create_dir_all(state)?;
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
                .open(state.join("heavy-suite-cursor"))?;
            flock(&file, FlockOperation::LockExclusive)?;
            let mut text = Vec::new();
            (&mut file).take(4096).read_to_end(&mut text)?;
            let last = if text.is_empty() {
                None
            } else {
                match serde_json::from_slice(&text) {
                    Ok(last) => Some(last),
                    Err(_) => {
                        eprintln!("heavy: invalid suite cursor; starting with an empty cursor");
                        None
                    }
                }
            };
            Ok(Self { file, last })
        }

        fn rotate(&self, candidates: &mut [(String, String, PathBuf)]) {
            candidates.sort();
            if let Some(last) = self.last.as_ref() {
                let split = candidates
                    .partition_point(|(project, task, _)| (project, task) <= (&last.0, &last.1));
                candidates.rotate_left(split);
            }
        }

        fn advance(&mut self, project: &str, task: &str) -> std::io::Result<()> {
            self.file.rewind()?;
            self.file.set_len(0)?;
            self.file
                .write_all(&serde_json::to_vec(&(project, task))?)?;
            self.file.sync_data()
        }
    }

    /// Resolve once for both the bounded probe and redaction, so the IPs used
    /// by the probe cannot differ from a second DNS lookup for the output filter.
    fn suite_probe_connect(
        host: &str,
        port: u16,
        timeout: Duration,
        redaction: &mut SuiteRedaction,
    ) -> Result<(), String> {
        let host = host.to_owned();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("heavy-suite-probe".into())
            .spawn(move || {
                let addresses = (host.as_str(), port)
                    .to_socket_addrs()
                    .map(|addresses| addresses.collect::<Vec<_>>());
                let (addresses, result) = match addresses {
                    Ok(addresses) => {
                        let result = addresses
                            .first()
                            .ok_or_else(|| "no addresses".to_owned())
                            .and_then(|address| {
                                TcpStream::connect_timeout(address, timeout)
                                    .map(|_| ())
                                    .map_err(|error| error.to_string())
                            });
                        (addresses, result)
                    }
                    Err(error) => (Vec::new(), Err(error.to_string())),
                };
                let _ = tx.send((addresses, result));
            })
            .map_err(|error| error.to_string())?;
        let (addresses, result) = rx
            .recv_timeout(timeout)
            .map_err(|_| "timed out".to_owned())?;
        for address in addresses {
            redaction.add(address.ip().to_string(), "[host]");
        }
        result
    }

    /// Re-validate and run one claimed request through the remote FIFO pool.
    /// Every value comes from trusted config; the request supplies none.
    #[allow(clippy::too_many_arguments)]
    fn serve_suite(
        config: &Config,
        state: &Path,
        project: &str,
        root: &Path,
        lane: &Path,
        task: &str,
        claim: &mut SuiteClaim,
        signals: &SignalFlags,
        home: &Path,
        redaction: &mut SuiteRedaction,
    ) -> (Result<(), Failure>, bool) {
        let mut truncated = false;
        let outcome = (|| {
            if !registered_lane(root, lane, task) {
                return Err(Failure::Config(format!(
                "heavy: lane {task} is not a registered worktree on multiverse/{task}; no command was run"
            )));
            }
            let (relative, host) = suite_registration(config, project)?;
            let unsafe_suite = || {
                Failure::Config(format!(
                "heavy: registered suite for project {project:?} is not a safe regular file beneath {}; no command was run",
                root.display()
            ))
            };
            let script = open_suite(root, relative).map_err(|_| unsafe_suite())?;
            let (interpreter, option) = suite_interpreter(&script).map_err(|_| unsafe_suite())?;
            if config.heavy.remote_probe {
                let resolved = heavy_store::probe_build_host(
                    host,
                    heavy_store::REMOTE_PROBE_TIMEOUT,
                    resolve_ssh_g,
                    |host, port, timeout| suite_probe_connect(host, port, timeout, redaction),
                )
                .map_err(|_| operation("registered build host unreachable; no command was run"))?;
                redaction.add(resolved.hostname, "[host]");
            }
            let limit = config.heavy.default_wait;
            let meta = TicketMeta {
                project: Some(project.to_owned()),
                role: role_from_task_id(task),
                task_id: Some(task.to_owned()),
                label: "registered remote suite".into(),
                deadline: Some(mv_core::time::format_seconds_utc(
                    time::OffsetDateTime::now_utc()
                        + time::Duration::seconds(limit.as_secs() as i64),
                )),
            };
            let started = Instant::now();
            let mut ticket = heavy_store::enqueue_capped(
                state,
                "remote",
                meta,
                config.heavy.per_project_held,
                config.heavy.per_project_waiting,
            )
            .map_err(|e| store_operation(state, e))?;
            let mut last_position = None;
            let mut last_hold_notice = None;
            let mut load_reading = None;
            let mut hold;
            let mut position;
            let mut slot = loop {
                if let Some(signal) = signals.take().or_else(|| claim.cancel()) {
                    return Err(Failure::Reported(signal_exit_code(signal)));
                }
                let capacity = live_remote_slots(config);
                let remaining = limit.saturating_sub(started.elapsed());
                let attempt = if let Some(load_limit) = config.heavy.remote_max_load {
                    admit_under_load(
                        &mut ticket,
                        capacity,
                        load_limit,
                        &mut load_reading,
                        Instant::now(),
                        || read_build_host_load(host, remaining),
                    )
                    .map_err(|e| store_operation(state, e))?
                } else {
                    match ticket
                        .try_admit(capacity)
                        .map_err(|e| store_operation(state, e))?
                    {
                        Some(guard) => AdmitAttempt::Admitted(guard),
                        None => AdmitAttempt::Waiting(WaitReason::Queue),
                    }
                };
                match attempt {
                    AdmitAttempt::Admitted(guard) => break guard,
                    AdmitAttempt::Waiting(reason) => hold = Some(reason),
                }
                let snapshot =
                    heavy_store::snapshot(state).map_err(|e| store_operation(state, e))?;
                let (current, holder) = queue_position(&snapshot, "remote", ticket.request_id());
                position = current;
                if let Some(detail) = hold.as_ref().and_then(|hold| hold_detail(hold, current)) {
                    let notice = match &hold {
                        Some(WaitReason::Load { reading, .. }) => {
                            format!("load {} {current}", reading.is_ok())
                        }
                        _ => detail.clone(),
                    };
                    if last_hold_notice.as_deref() != Some(notice.as_str()) {
                        let text = redaction
                            .text(&format!("heavy: waiting for {detail}"), SUITE_MESSAGE_LIMIT);
                        let _ = writeln!(claim.err, "{text}");
                        last_hold_notice = Some(notice);
                    }
                } else if last_position != Some(current) {
                    let notice = redaction.text(
                        &format!(
                            "heavy: waiting for remote slot (position {current}; holder {holder})"
                        ),
                        SUITE_MESSAGE_LIMIT,
                    );
                    let _ = writeln!(claim.err, "{notice}");
                    last_position = Some(current);
                }
                let remaining = limit.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(operation(wait_timeout_message(
                        false,
                        limit,
                        "remote",
                        position,
                        hold.as_ref(),
                        false,
                    )));
                }
                std::thread::sleep(WAIT_STEP.min(remaining));
            };
            if let Some(signal) = signals.take().or_else(|| claim.cancel()) {
                return Err(Failure::Reported(signal_exit_code(signal)));
            }
            let mut command = Command::new(interpreter);
            if let Some(option) = option {
                command.arg(option);
            }
            command.arg(format!("/dev/fd/{}", script.as_raw_fd()));
            command
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("MULTIVERSE_HEAVY_HOST", host)
                .env("MULTIVERSE_HEAVY_MAIN_ROOT", root)
                .env("MULTIVERSE_HEAVY_LANE_ROOT", lane)
                .env("MULTIVERSE_TASK_ID", task)
                .env("MULTIVERSE_HEAVY_JOB_ID", ticket.request_id())
                .current_dir(root)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0);
            // This CLI is single-threaded until after this spawn. Restore both
            // descriptors before starting the output readers; no unsafe pre_exec.
            let fd = slot.inheritable_fd().map_err(operation)?;
            let flags = fcntl_getfd(&script).map_err(operation)?;
            fcntl_setfd(&script, flags.difference(FdFlags::CLOEXEC)).map_err(operation)?;
            let child = command.spawn();
            let restored_script = fcntl_setfd(&script, flags);
            let restored_slot = fcntl_setfd(fd, FdFlags::CLOEXEC);
            let mut child = SuiteChild::restored(
                child.map_err(|_| operation("could not start registered suite"))?,
                restored_script.and(restored_slot),
            )
            .map_err(operation)?;
            // The suite leads its own group. Attribution is best effort and
            // never fails a running suite.
            let _ = slot.record_pgid(child.child.id());
            let stdout = child.child.stdout.take().expect("piped suite stdout");
            let stderr = child.child.stderr.take().expect("piped suite stderr");
            let out_file = claim.out.try_clone().map_err(operation)?;
            let err_file = claim.err.try_clone().map_err(operation)?;
            let out_redaction = redaction.clone();
            let err_redaction = redaction.clone();
            let abandoned = Arc::new(AtomicBool::new(false));
            let stdout = SuitePipe {
                pipe: stdout,
                abandoned: Arc::clone(&abandoned),
            };
            let stderr = SuitePipe {
                pipe: stderr,
                abandoned: Arc::clone(&abandoned),
            };
            let out = std::thread::spawn(move || suite_output(stdout, out_file, &out_redaction));
            let err = std::thread::spawn(move || suite_output(stderr, err_file, &err_redaction));
            let spawned = Instant::now();
            let mut cancelled = false;
            let mut cancel = || {
                if cancelled {
                    return None;
                }
                let signal = claim.cancel();
                cancelled = signal.is_some();
                signal
            };
            let status = child.wait_forwarding(
                signals,
                &mut cancel,
                config
                    .heavy
                    .remote_max_runtime
                    .map(|bound| (spawned, bound)),
                &|| out.is_finished() && err.is_finished(),
                SUITE_DRAIN_GRACE,
            );
            let deadline = Instant::now() + REMOTE_KILL_GRACE;
            truncated = join_suite_output(out, &abandoned, deadline)
                | join_suite_output(err, &abandoned, deadline);
            let status = status?;
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
            if code == 0 {
                Ok(())
            } else {
                Err(Failure::Reported(code as u8))
            }
        })();
        (outcome, truncated)
    }

    fn suite_rule(args: &ArgMatches) -> Result<(), Failure> {
        if std::env::var_os("MULTIVERSE_TASK_ID").is_some()
            || std::env::current_dir()
                .ok()
                .and_then(|p| p.canonicalize().ok())
                .as_deref()
                .and_then(task_id_from_cwd)
                .is_some()
        {
            return Err(operation("suite-rule cannot run from a dispatched lane"));
        }
        let config = crate::commands::load_config(args)?;
        let state = crate::commands::doctor::state_dir_from_config(&config.source_path);
        if config.heavy.suite_state_dir.as_deref() != Some(state.as_path()) {
            return Err(operation(
            "suite-rule requires [heavy] suite_state_dir to equal the state directory ordinary commands currently resolve",
        ));
        }
        let codex_home = args
            .get_one::<String>("codex-home")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
            .unwrap_or_else(|| mv_config::load::home_dir_from_env().join(".codex"));
        let executable = std::env::current_exe().map_err(operation)?;
        let rule = mv_engine::codex_execpolicy::SuiteRule::new(
            &executable,
            &config.source_path,
            &codex_home,
        )
        .map_err(operation)?;
        rule.validate_locations(&config).map_err(operation)?;
        println!("Target: {}\n{}", rule.target.display(), rule.text);
        println!("Broker: {}", rule.command());
        if args.get_flag("install") && args.get_flag("yes") {
            let codex = args
                .get_one::<String>("codex-bin")
                .map(Path::new)
                .unwrap_or(Path::new("codex"));
            rule.install(codex).map_err(operation)?;
        }
        Ok(())
    }

    /// Where an operator looks for the process that holds an orphaned slot.
    pub(super) fn inspect_hint(pgid: Option<u64>, lock: &str) -> String {
        match pgid {
            Some(pgid) => {
                format!("inspect: ps -g {pgid}; lsof {lock} (never signalled by the plugin)")
            }
            None => format!("inspect: lsof {lock}"),
        }
    }

    /// Every heavy command that starts, signals or inspects processes.
    pub(super) fn run(name: &str, args: &ArgMatches) -> Result<(), Failure> {
        if name == "suite" {
            let config_path = suite_argv(&std::env::args_os().collect::<Vec<_>>())?;
            return run_suite(&config_path);
        }
        if name == "suite-rule" {
            return suite_rule(args);
        }
        if name == "suite-serve" {
            return suite_serve(args);
        }
        if name == "suite-service" {
            return suite_service(args);
        }
        let config = crate::commands::load_config(args)?;
        let state = crate::commands::doctor::state_dir_from_config(&config.source_path);
        match name {
            "run" => run_command(args, &config, &state),
            _ => unreachable!("clap validates heavy verbs"),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{hold_detail, role_from_task_id, task_id_from_cwd, wait_timeout_message};
        use std::io::{Error, ErrorKind};
        use std::path::{Path, PathBuf};
        use std::time::{Duration, Instant};

        use mv_state::heavy_store::WaitReason;

        fn suite_test_temp() -> tempfile::TempDir {
            use mv_core::test_support::{private_dir_all, private_tempdir_in};
            // Cargo supplies CARGO_TARGET_TMPDIR for integration tests, but not
            // always for binary unit tests. Their executable is also in target.
            let root = option_env!("CARGO_TARGET_TMPDIR")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    std::env::current_exe()
                        .unwrap()
                        .parent()
                        .unwrap()
                        .join("heavy-suite-unit")
                });
            private_dir_all(&root).unwrap();
            private_tempdir_in(root)
        }

        fn identity() -> super::CallerIdentity {
            let process = super::CallerProcess {
                pid: 20,
                parent: 1,
                uid: 1000,
                comm: "codex".into(),
            };
            let own = super::CallerProcess {
                pid: 22,
                parent: 21,
                uid: 1000,
                comm: "multiverse".into(),
            };
            let chain = vec![
                super::CallerProcess {
                    pid: 21,
                    parent: 20,
                    uid: 1000,
                    comm: "sh".into(),
                },
                process,
            ];
            super::CallerIdentity {
                rechecked_own: Some(own.clone()),
                own,
                rechecked: Some(chain.clone()),
                chain,
                cwd: Some("/project/.multiverse/worktrees/20260101-builder-aaaaaa".into()),
            }
        }

        #[test]
        fn caller_identity_refuses_every_unbound_or_changed_observation() {
            use super::{caller_lane, CallerProcess};
            use std::path::PathBuf;
            let caller = identity();
            let roots = vec![PathBuf::from("/project"), PathBuf::from("/other")];
            let lane = caller.cwd.as_deref().unwrap();
            let admit =
                |caller: &super::CallerIdentity, cwd: &Path| caller_lane(caller, cwd, &roots);
            assert_eq!(admit(&caller, lane).unwrap().1, "20260101-builder-aaaaaa");
            assert!(admit(&caller, &lane.join("src")).is_some());
            for cwd in [
                "/project",
                "/project/.multiverse/worktrees/20260101-builder-bbbbbb",
                "/other/.multiverse/worktrees/20260101-builder-cccccc",
                "/unregistered",
            ] {
                assert!(admit(&caller, Path::new(cwd)).is_none(), "{cwd}");
            }
            for cwd in [
                "/project",
                "/project/.multiverse/worktrees",
                "/project/.multiverse/worktrees/20260101-builder-aaaaaa/src",
                "/unregistered/.multiverse/worktrees/20260101-builder-aaaaaa",
            ] {
                let mut changed = caller.clone();
                changed.cwd = Some(cwd.into());
                assert!(admit(&changed, Path::new(cwd)).is_none(), "{cwd}");
            }
            let mut changed = caller.clone();
            changed.cwd = None;
            assert!(admit(&changed, lane).is_none());
            changed = caller.clone();
            changed.chain.clear();
            changed.rechecked = Some(changed.chain.clone());
            assert!(admit(&changed, lane).is_none());
            changed = caller.clone();
            changed.chain[1].comm = "codex-helper".into();
            changed.rechecked = Some(changed.chain.clone());
            assert!(admit(&changed, lane).is_none());
            changed = caller.clone();
            changed.chain[1].uid += 1;
            changed.rechecked = Some(changed.chain.clone());
            assert!(admit(&changed, lane).is_none());
            changed = caller.clone();
            changed.chain[0].uid += 1;
            changed.rechecked = Some(changed.chain.clone());
            assert!(admit(&changed, lane).is_none());
            changed = caller.clone();
            changed.chain[0].parent = 22;
            changed.rechecked = Some(changed.chain.clone());
            assert!(admit(&changed, lane).is_none());
            changed = caller.clone();
            changed.rechecked = None;
            assert!(admit(&changed, lane).is_none());
            changed = caller.clone();
            changed.rechecked_own = None;
            assert!(admit(&changed, lane).is_none());
            for observation in ["broker", "middle", "codex"] {
                for field in ["parent", "uid", "pid", "comm"] {
                    let mut changed = caller.clone();
                    let process = match observation {
                        "broker" => changed.rechecked_own.as_mut().unwrap(),
                        "middle" => &mut changed.rechecked.as_mut().unwrap()[0],
                        _ => changed.rechecked.as_mut().unwrap().last_mut().unwrap(),
                    };
                    match field {
                        "parent" => process.parent += 1,
                        "uid" => process.uid += 1,
                        "pid" => process.pid += 1,
                        _ => process.comm = "other".into(),
                    }
                    assert!(admit(&changed, lane).is_none(), "{observation} {field}");
                }
            }
            changed = caller.clone();
            changed.chain[1].comm = "/fixed/bin/codex".into();
            changed.rechecked = Some(changed.chain.clone());
            assert!(admit(&changed, lane).is_some(), "executable basename");
            changed = caller.clone();
            changed.chain[1].pid = 21;
            changed.chain[0].parent = 21;
            changed.rechecked = Some(changed.chain.clone());
            assert!(admit(&changed, lane).is_none(), "cycle");
            changed = caller.clone();
            changed.chain[0].comm = "codex".into();
            changed.rechecked = Some(changed.chain.clone());
            assert!(admit(&changed, lane).is_none(), "must use nearest ancestor");
            changed = caller.clone();
            changed.chain = (0..=super::CALLER_DEPTH)
                .map(|i| CallerProcess {
                    pid: 100 + i as u32,
                    parent: 101 + i as u32,
                    uid: 1000,
                    comm: "sh".into(),
                })
                .collect();
            changed.own.parent = 100;
            changed.rechecked_own = Some(changed.own.clone());
            changed.rechecked = Some(changed.chain.clone());
            assert!(admit(&changed, lane).is_none(), "bounded depth");
        }

        #[test]
        fn process_helpers_refuse_surprising_records() {
            use super::{parse_caller_lsof, parse_caller_lsof_process};
            let record = |comm: &str| format!("p20\nR1\nc{comm}\nu1000\nfcwd\n");
            let process = parse_caller_lsof_process(20, &record("codex")).unwrap();
            assert_eq!((process.pid, process.parent, process.uid), (20, 1, 1000));
            assert_eq!(process.comm, Path::new("codex"));
            for comm in ["/Library/Application Support/bin/codex", "codex extra"] {
                assert_eq!(
                    parse_caller_lsof_process(20, &record(comm)).unwrap().comm,
                    Path::new(comm)
                );
            }
            for text in [
                "p20\nR1\nccodex\nu1000\nfcwd",
                "p20\nR1\nccodex\nu1000\nfcwd\n\n",
                "p20\nR1\nc\nu1000\nfcwd\n",
                "p20\nR1\nu1000\nfcwd\n",
                "p21\nR1\nccodex\nu1000\nfcwd\n",
                "p20\nR-1\nccodex\nu1000\nfcwd\n",
                "p20\nR1\nccodex\nux\nfcwd\n",
                "p20\nc codex\nR1\nu1000\nfcwd\n",
                "p20\nR1\nccodex\r\nu1000\nfcwd\n",
                "p20\nR1\nc/path/with\tcontrol/codex\nu1000\nfcwd\n",
                "p20\nR1\nccodex\nu1000\nfcwd\nn/lane\n",
            ] {
                assert!(parse_caller_lsof_process(20, text).is_none(), "{text:?}");
            }
            assert_eq!(
                parse_caller_lsof(20, "p20\nfcwd\nn/lane with spaces\n").unwrap(),
                Path::new("/lane with spaces")
            );
            for text in [
                "p21\nfcwd\nn/lane\n",
                "p20\nn/lane\n",
                "p20\nfcwd\nnrelative\n",
                "p20\nfcwd\nn/lane",
                "p20\nfcwd\nn/lane\nn/extra\n",
                "p20\nfcwd\nn/lane\r\n",
            ] {
                assert!(parse_caller_lsof(20, text).is_none(), "{text:?}");
            }
        }

        fn command_output(code: i32, stdout: &[u8], stderr: &[u8]) -> std::process::Output {
            use std::os::unix::process::ExitStatusExt;
            std::process::Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: stdout.to_vec(),
                stderr: stderr.to_vec(),
            }
        }

        #[test]
        fn operator_home_reads_getent_passwd_and_fails_closed() {
            const PASSWD: &[u8] = b"op:x:1000:1000:Operator:/home/op:/bin/sh\n";
            let lookup = |output: std::process::Output| {
                let mut calls = Vec::new();
                let home = super::getent_operator_home(1000, |args| {
                    calls.push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
                    Ok(output.clone())
                });
                assert_eq!(calls, [vec!["passwd", "1000"]]);
                home
            };
            assert_eq!(
                lookup(command_output(0, PASSWD, b"")).unwrap(),
                Path::new("/home/op")
            );
            for output in [
                command_output(1, PASSWD, b""),
                command_output(0, b"", b""),
                command_output(0, b"op:x:1000:1000:Operator\n", b""),
                command_output(0, b"not a passwd record\n", b""),
                command_output(0, b"op:x:1000:1000:Operator::/bin/sh\n", b""),
                command_output(0, b"op:x:1000:1000:Operator:home/op:/bin/sh\n", b""),
            ] {
                assert!(lookup(output).is_err());
            }
            for kind in [ErrorKind::NotFound, ErrorKind::PermissionDenied] {
                assert!(super::getent_operator_home(1000, |args| {
                    assert_eq!(args, ["passwd", "1000"]);
                    Err(Error::from(kind))
                })
                .is_err());
            }
        }

        #[test]
        fn getent_failure_prevents_service_files_and_manager_calls() {
            use super::{getent_operator_home, SuiteService};
            use crate::exit::Failure;
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();
            let passwd = format!("op:x:1000:1000:Operator:{}:/bin/sh\n", home.display());
            let mut calls = Vec::new();
            let error = SuiteService::for_operator(
                Path::new("/opt/mv/multiverse"),
                Path::new("/etc/mv/config.toml"),
                false,
                1000,
                || getent_operator_home(1000, |_| Ok(command_output(1, passwd.as_bytes(), b""))),
            )
            .and_then(|service| {
                service
                    .install(
                        true,
                        &mut |args| {
                            calls.push(args.join(" "));
                            Ok(None)
                        },
                        &mut Vec::new(),
                    )
                    .map_err(Failure::Config)
            })
            .unwrap_err();
            assert!(
                matches!(error, Failure::Operation(message) if message.contains("from account database"))
            );
            assert!(calls.is_empty());
            assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
        }

        const PROC_STATUS: &str = "Name:\tmultiverse\nState:\tR (running)\nPid:\t22\nPPid:\t1\nUid:\t1000\t1000\t1000\t1000\n";

        #[test]
        fn caller_proc_status_requires_each_unambiguous_well_formed_field() {
            use super::{parse_caller_proc_status, CallerProcess};
            assert_eq!(
                parse_caller_proc_status(22, PROC_STATUS),
                Some(CallerProcess {
                    pid: 22,
                    parent: 1,
                    uid: 1000,
                    comm: "multiverse".into(),
                })
            );
            for field in [
                "Name:\tmultiverse\n",
                "Pid:\t22\n",
                "PPid:\t1\n",
                "Uid:\t1000\t1000\t1000\t1000\n",
            ] {
                for replacement in [String::new(), field.repeat(2), field.replacen(':', "=", 1)] {
                    let text = PROC_STATUS.replace(field, &replacement);
                    assert_eq!(parse_caller_proc_status(22, &text), None, "{text:?}");
                }
            }
            for (from, to) in [
                ("multiverse", ""),
                ("multiverse", "multi\tverse"),
                ("multiverse", "multi\0verse"),
                ("Pid:\t22", "Pid:\t23"),
                ("Pid:\t22", "Pid:\tx"),
                ("Pid:\t22", "Pid:\t+22"),
                ("Pid:\t22", "Pid:\t4294967296"),
                ("PPid:\t1", "PPid:\t"),
                ("PPid:\t1", "PPid:\tx"),
                ("PPid:\t1", "PPid:\t-1"),
                ("PPid:\t1", "PPid:\t+1"),
                ("PPid:\t1", "PPid:\t4294967296"),
            ] {
                let text = PROC_STATUS.replace(from, to);
                assert_eq!(parse_caller_proc_status(22, &text), None, "{text:?}");
            }
            let uids = "1000\t1000\t1000\t1000";
            for value in ["", "1000", "1000 1000 1000", "1000 1000 1000 1000 1000"] {
                let text = PROC_STATUS.replace(uids, value);
                assert_eq!(parse_caller_proc_status(22, &text), None, "{text:?}");
            }
            for index in 0..4 {
                for value in ["1001", "x", "-1000", "+1000", "4294967296"] {
                    let mut fields = ["1000"; 4];
                    fields[index] = value;
                    let text = PROC_STATUS.replace(uids, &fields.join("\t"));
                    assert_eq!(parse_caller_proc_status(22, &text), None, "{text:?}");
                }
            }
        }

        #[test]
        fn caller_proc_reader_failures_refuse_before_supervisor_service_config_or_state() {
            use super::{
                read_caller_proc_status, suite_serve_with_caller, supervisor_caller_allowed,
            };
            use crate::exit::Failure;
            let mut paths = Vec::new();
            let observed = read_caller_proc_status(22, |path| {
                paths.push(path.to_owned());
                Ok(PROC_STATUS.to_owned())
            });
            assert_eq!(paths, ["/proc/22/status"]);
            assert_eq!(observed.unwrap().parent, 1);
            assert!(supervisor_caller_allowed(
                |pid| read_caller_proc_status(pid, |_| Ok(PROC_STATUS.to_owned())),
                22
            ));
            for kind in [ErrorKind::NotFound, ErrorKind::PermissionDenied] {
                assert!(read_caller_proc_status(22, |_| Err(Error::from(kind))).is_none());
                let mut calls = 0;
                // Empty matches deliberately cannot supply config arguments. The
                // caller refusal must precede that access and the manager query.
                let error = suite_serve_with_caller(&clap::ArgMatches::default(), |pid| {
                    calls += 1;
                    read_caller_proc_status(pid, |path| {
                        assert_eq!(path, format!("/proc/{pid}/status"));
                        Err(Error::from(kind))
                    })
                })
                .unwrap_err();
                assert!(
                    matches!(error, Failure::Operation(message) if message.contains("cannot run from a dispatched lane"))
                );
                assert_eq!(calls, 1, "{kind:?}");
            }
        }

        /// Answer the two `dscl` lookups in order, recording each argv.
        fn dscl_lookup(
            search: std::process::Output,
            read: std::process::Output,
        ) -> (Result<PathBuf, crate::exit::Failure>, Vec<Vec<String>>) {
            let mut calls = Vec::new();
            let mut answers = vec![read, search];
            let home = super::dscl_operator_home(501, |args| {
                calls.push(args.iter().map(|arg| (*arg).to_owned()).collect());
                answers
                    .pop()
                    .ok_or_else(|| Error::other("unexpected dscl call"))
            });
            (home, calls)
        }

        #[test]
        fn operator_home_reads_dscl_account_records_and_fails_closed() {
            use crate::exit::Failure;
            // Written from dscl(1)'s documented output, not captured from a
            // host: `dscl . -search /Users UniqueID 501` prints the record name,
            // then the matched attribute; `dscl . -read <account-record>
            // NFSHomeDirectory` prints `<key>: <value>`.
            const SEARCH: &[u8] = b"op\t\tUniqueID = (\n    501\n)\n\n";
            const READ: &[u8] = b"NFSHomeDirectory: /home/op\n";
            let (home, calls) =
                dscl_lookup(command_output(0, SEARCH, b""), command_output(0, READ, b""));
            assert_eq!(home.unwrap(), Path::new("/home/op"));
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0], [".", "-search", "/Users", "UniqueID", "501"]);
            let record = Path::new(&calls[1][2]);
            assert_eq!(record.parent(), Some(Path::new("/Users")));
            assert_eq!(record.file_name().unwrap(), "op");
            assert_eq!(
                calls[1],
                [".", "-read", record.to_str().unwrap(), "NFSHomeDirectory"]
            );
            let refused = |home: &Result<PathBuf, Failure>, why: &str| {
                assert!(
                    matches!(home, Err(Failure::Operation(message)) if message.contains(why)),
                    "{home:?}"
                );
            };
            // A failed, empty or unsafe account search never reaches a second
            // lookup, whatever the home record would have said.
            for (search, why) in [
                (command_output(1, SEARCH, b""), "from account database"),
                (command_output(0, b"", b""), "missing operator account"),
                (
                    command_output(0, b" \n\t\n", b""),
                    "missing operator account",
                ),
                (
                    command_output(0, b"../op\t\tUniqueID = (\n    501\n)\n", b""),
                    "invalid operator account",
                ),
                (
                    command_output(0, b"-op\t\tUniqueID = (\n    501\n)\n", b""),
                    "invalid operator account",
                ),
            ] {
                let (home, calls) = dscl_lookup(search, command_output(0, READ, b""));
                refused(&home, why);
                assert_eq!(calls.len(), 1, "{why}");
            }
            // The second lookup must succeed and name one absolute home.
            for (read, why) in [
                (
                    command_output(1, READ, b""),
                    "could not resolve operator home",
                ),
                (
                    command_output(70, b"", b"Data source (.) is not valid.\n"),
                    "could not resolve operator home",
                ),
                (command_output(0, b"", b""), "absolute operator home"),
                (
                    command_output(0, b"No such key: NFSHomeDirectory\n", b""),
                    "absolute operator home",
                ),
                (
                    command_output(0, b"HomeDirectory: /home/op\n", b""),
                    "absolute operator home",
                ),
                (
                    command_output(0, b"NFSHomeDirectory: home/op\n", b""),
                    "absolute operator home",
                ),
            ] {
                let (home, calls) = dscl_lookup(command_output(0, SEARCH, b""), read);
                refused(&home, why);
                assert_eq!(calls.len(), 2, "{why}");
            }
            let mut calls = 0;
            let home = super::dscl_operator_home(501, |_| {
                calls += 1;
                Err(Error::from(ErrorKind::NotFound))
            });
            assert!(home.is_err());
            assert_eq!(calls, 1);
        }

        #[test]
        fn lsof_answers_need_a_clean_exit_and_never_admit_an_unobserved_caller() {
            use super::{
                lsof_cwd_record, parse_caller_lsof, parse_caller_lsof_process,
                supervisor_caller_allowed, CallerProcess,
            };
            use std::collections::BTreeMap;
            // Written from lsof(8)'s "OUTPUT FOR OTHER PROGRAMS" field format,
            // not captured from a host: `-FpRuc` gives the process set (p, R,
            // c, u in lsof's order) then the cwd file set; `-Fn` adds its name.
            let record = |pid: u32, parent: u32, comm: &str| {
                format!("p{pid}\nR{parent}\nc{comm}\nu501\nfcwd\n").into_bytes()
            };
            let mut seen = Vec::new();
            let text = lsof_cwd_record(22, "-FpRuc", |args| {
                seen.push(args.join(" "));
                Ok(command_output(0, &record(22, 21, "multiverse"), b""))
            })
            .unwrap();
            assert_eq!(seen, ["-w -a -p 22 -d cwd -FpRuc"]);
            assert_eq!(
                parse_caller_lsof_process(22, &text),
                Some(CallerProcess {
                    pid: 22,
                    parent: 21,
                    uid: 501,
                    comm: "multiverse".into(),
                })
            );
            let cwd = lsof_cwd_record(22, "-Fn", |args| {
                assert_eq!(args, ["-w", "-a", "-p", "22", "-d", "cwd", "-Fn"]);
                Ok(command_output(0, b"p22\nfcwd\nn/home/op/project\n", b""))
            })
            .unwrap();
            assert_eq!(
                parse_caller_lsof(22, &cwd).unwrap(),
                Path::new("/home/op/project")
            );
            // Failed, noisy or non-UTF-8 answers are no observation, even with a
            // well-formed record on stdout.
            let mut non_utf8 = record(22, 21, "multiverse");
            non_utf8[7] = 0xff;
            let failures = [
                command_output(1, &record(22, 21, "multiverse"), b""),
                command_output(
                    0,
                    &record(22, 21, "multiverse"),
                    b"lsof: WARNING: can't stat() nfs file system /net\n",
                ),
                command_output(1, b"", b"lsof: no process ID specified\n"),
                command_output(0, &non_utf8, b""),
            ];
            for output in &failures {
                assert!(
                    lsof_cwd_record(22, "-FpRuc", |_| Ok(output.clone())).is_none(),
                    "{output:?}"
                );
            }
            assert!(
                lsof_cwd_record(22, "-Fn", |_| Err(Error::from(ErrorKind::NotFound))).is_none()
            );
            // Clean but malformed records still observe nothing.
            for text in [
                "",
                "p22\n",
                "p22\nR21\ncmultiverse\nu501\n",
                "p22\nR21\ncmultiverse\nu501\nfcwd\np23\nR1\ncsh\nu501\nfcwd\n",
                "p22\nR21\ncmultiverse\nu501\nfcwd\nn/home/op\n",
            ] {
                let answer = lsof_cwd_record(22, "-FpRuc", |_| {
                    Ok(command_output(0, text.as_bytes(), b""))
                });
                assert!(
                    answer
                        .and_then(|text| parse_caller_lsof_process(22, &text))
                        .is_none(),
                    "{text:?}"
                );
            }
            // The supervisor admission walk sees only what the answers allow:
            // a clean chain to init passes, and any one failed answer refuses.
            let chain = BTreeMap::from([
                (22, record(22, 21, "multiverse")),
                (21, record(21, 1, "launchd-helper")),
            ]);
            let walk = |broken: Option<(u32, &std::process::Output)>| {
                supervisor_caller_allowed(
                    |pid| {
                        let answer = match broken {
                            Some((at, output)) if at == pid => output.clone(),
                            _ => command_output(0, chain.get(&pid)?, b""),
                        };
                        let text = lsof_cwd_record(pid, "-FpRuc", |_| Ok(answer))?;
                        parse_caller_lsof_process(pid, &text)
                    },
                    22,
                )
            };
            assert!(walk(None));
            for output in &failures {
                for pid in [22, 21] {
                    assert!(!walk(Some((pid, output))), "{pid} {output:?}");
                }
            }
        }

        #[test]
        fn suite_cursor_rotates_projects_and_lanes_with_continuously_pending_requests() {
            use super::SuiteCursor;
            let temp = suite_test_temp();
            // Keep every request pending, including the lexically first project
            // and task, and reopen trusted state for every one-shot invocation.
            let pending = vec![
                ("a".to_owned(), "a".to_owned(), temp.path().join("first")),
                ("a".to_owned(), "b".to_owned(), temp.path().join("second")),
                ("b".to_owned(), "a".to_owned(), temp.path().join("third")),
            ];
            for invocation in 0..9 {
                let mut cursor = SuiteCursor::open(temp.path()).unwrap();
                let mut candidates = pending.clone();
                cursor.rotate(&mut candidates);
                let (project, task, _) = &candidates[0];
                assert_eq!(
                    (project, task),
                    (&pending[invocation % 3].0, &pending[invocation % 3].1)
                );
                // This commit precedes execution and publication in suite_serve.
                // No publication is needed to advance the next invocation.
                cursor.advance(project, task).unwrap();
            }
            let mut cursor = SuiteCursor::open(temp.path()).unwrap();
            cursor.advance("removed", "removed").unwrap();
            drop(cursor);
            let cursor = SuiteCursor::open(temp.path()).unwrap();
            let mut candidates = pending.clone();
            cursor.rotate(&mut candidates);
            assert_eq!(
                candidates[0], pending[0],
                "removed cursor lane wraps to first pending lane"
            );
        }

        #[test]
        fn waiting_broker_waits_for_request_lock_before_reading_exit() {
            use super::{claim_suite_request, file_suite_request, SignalFlags, SuiteResult};
            use std::time::{Duration, Instant};
            let temp = suite_test_temp();
            let root = temp.path().to_owned();
            let lane = root.join(".multiverse/worktrees/task");
            let signals = SignalFlags::install().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let broker = std::thread::spawn(move || {
                let result = file_suite_request(
                    &lane,
                    Duration::from_secs(5),
                    Duration::from_secs(5),
                    &signals,
                );
                tx.send(result).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            let claim = loop {
                if let Some(claim) = claim_suite_request(&root, "task").unwrap() {
                    break claim;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            };
            let final_name = root
                .join(".multiverse/worktrees/task/.multiverse/heavy-suite")
                .join(format!("{}.exit", claim.id));
            std::fs::write(&final_name, r#"{"code":0}"#).unwrap();
            assert!(matches!(
                rx.recv_timeout(Duration::from_millis(200)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            claim
                .publish(&SuiteResult {
                    code: 7,
                    message: None,
                    truncated: false,
                })
                .unwrap();
            assert!(matches!(
                rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                Err(crate::exit::Failure::Reported(7))
            ));
            broker.join().unwrap();
        }

        #[test]
        fn suite_cursor_recovers_corrupt_json_and_persists_next_selection() {
            use super::SuiteCursor;
            let temp = suite_test_temp();
            let path = temp.path().join("heavy-suite-cursor");
            for corrupt in [
                b"{".as_slice(),
                b"null",
                b"[1, 2]",
                b"[\"a\"]",
                b"[\"a\",\"b\"] garbage",
                b"\xff",
            ] {
                std::fs::write(&path, corrupt).unwrap();
                let mut cursor = SuiteCursor::open(temp.path()).unwrap();
                assert!(cursor.last.is_none(), "{corrupt:?}");
                cursor.advance("project", "task").unwrap();
                drop(cursor);
                assert_eq!(
                    SuiteCursor::open(temp.path()).unwrap().last,
                    Some(("project".into(), "task".into()))
                );
            }
        }

        #[test]
        fn suite_probe_redacts_every_dns_address_from_the_same_lookup() {
            use std::net::ToSocketAddrs;
            let addresses: Vec<_> = ("localhost", 0).to_socket_addrs().unwrap().collect();
            let listener = std::net::TcpListener::bind(addresses[0]).unwrap();
            let mut redaction = super::SuiteRedaction::default();
            super::suite_probe_connect(
                "localhost",
                listener.local_addr().unwrap().port(),
                std::time::Duration::from_secs(3),
                &mut redaction,
            )
            .unwrap();
            for address in addresses {
                let ip = address.ip().to_string();
                assert_eq!(redaction.text(&ip, 4096), "[host]", "{ip}");
            }
        }

        #[test]
        fn suite_redaction_never_truncates_a_word_into_a_secret_prefix() {
            let mut redaction = super::SuiteRedaction::default();
            // A non-pattern value is fully replaced even when it spans the cap.
            let secret = "unrecognized-secret".repeat(500);
            redaction.add(&secret, "[host]");
            assert_eq!(redaction.text(&format!("ok {secret}"), 4096), "ok [host]");
            // An unknown word crossing either cap is discarded, never sliced.
            let input = format!("ok {}", "unrecognized-value".repeat(500));
            assert_eq!(redaction.text(&input, 4096), "ok");
            // Truncation can create a credential boundary that needs a re-check.
            let input = "ok AKIA1234567890ABCDEF word";
            assert!(!redaction.text(input, 22).contains("1234567890"));
            let mut output = Vec::new();
            let mut prefix = vec![b'x'; super::SUITE_OUTPUT_LIMIT - 6];
            for chunk in prefix.chunks_mut(4096) {
                *chunk.last_mut().unwrap() = b'\n';
            }
            let input = [prefix.as_slice(), b"ok unrecognized-value\n"].concat();
            assert!(super::suite_output(
                input.as_slice(),
                &mut output,
                &redaction
            ));
            assert!(!String::from_utf8(output).unwrap().contains("unrec"));
        }

        fn launchd_spec() -> super::SuiteJobSpec {
            super::SuiteJobSpec::new(
                Path::new("/opt/mv/multiverse"),
                Path::new("/etc/mv/config.toml"),
                Path::new("/home/op"),
                true,
            )
            .unwrap()
        }

        fn systemd_spec() -> super::SuiteJobSpec {
            super::SuiteJobSpec::new(
                Path::new("/opt/mv/multiverse"),
                Path::new("/etc/mv/config.toml"),
                Path::new("/home/op"),
                false,
            )
            .unwrap()
        }

        /// Shaped like a live `launchctl print` of a running LaunchAgent,
        /// including a nested block with its own `state` line.
        const LAUNCHD_RUNNING: &str = "gui/501/com.multiverse.heavy-suite-serve = {
\tactive count = 1
\tpath = /home/op/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist
\ttype = LaunchAgent
\tstate = running

\tprogram = /opt/mv/multiverse
\targuments = {
\t\t/opt/mv/multiverse
\t\t--config
\t\t/etc/mv/config.toml
\t\theavy
\t\tsuite-serve
\t}

\tdefault environment = {
\t\tPATH => /usr/bin:/bin:/usr/sbin:/sbin
\t}

\tpid = 30
\tresource coalition = {
\t\tID = 41743
\t\ttype = resource
\t\tstate = active
\t}

\tproperties = inferred program
}
";

        const SYSTEMD_RUNNING: &str = "MainPID=30
ExecStart={ path=/opt/mv/multiverse ; argv[]=/opt/mv/multiverse --config /etc/mv/config.toml heavy suite-serve ; ignore_errors=no ; start_time=[Thu 2026-12-17 10:00:00 UTC] ; stop_time=[n/a] ; pid=30 ; code=(null) ; status=0/0 }
FragmentPath=/home/op/.config/systemd/user/multiverse-heavy-suite.service
";

        #[test]
        fn systemd_query_requests_the_fixed_unit_and_all_identity_properties() {
            let service = super::SuiteService::new(
                Path::new("/opt/mv/multiverse"),
                Path::new("/etc/mv/config.toml"),
                Path::new("/home/op"),
                false,
                1000,
            )
            .unwrap();
            let mut calls = Vec::new();
            let job = service
                .query(&mut |args| {
                    calls.push(args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>());
                    Ok(Some(SYSTEMD_RUNNING.to_owned()))
                })
                .unwrap();
            assert_eq!(
                calls,
                [vec![
                    "--user",
                    "show",
                    "-p",
                    "MainPID",
                    "-p",
                    "ExecStart",
                    "-p",
                    "FragmentPath",
                    "multiverse-heavy-suite.service",
                ]]
            );
            assert!(job.running);
            assert_eq!(job.pid, Some(30));
            assert_eq!(job.program, "/opt/mv/multiverse");
            assert_eq!(
                job.arguments,
                [
                    "/opt/mv/multiverse",
                    "--config",
                    "/etc/mv/config.toml",
                    "heavy",
                    "suite-serve"
                ]
            );
            assert_eq!(
                job.definition,
                "/home/op/.config/systemd/user/multiverse-heavy-suite.service"
            );
        }

        #[test]
        fn supervisor_identity_requires_the_service_managers_main_pid() {
            use super::{service_main_pid, supervisor_identity_allowed};
            assert!(supervisor_identity_allowed(30, || Ok(Some(30))));
            for pid in [None, Some(0), Some(1), Some(31)] {
                assert!(!supervisor_identity_allowed(30, || Ok(pid)));
            }
            assert!(!supervisor_identity_allowed(30, || Err(
                std::io::Error::other("query failed")
            )));
            let systemd = systemd_spec();
            assert_eq!(service_main_pid(SYSTEMD_RUNNING, false, &systemd), Some(30));
            for text in [
                "",
                "30\n",
                "MainPID=30\n",
                &SYSTEMD_RUNNING.replace("MainPID=30", "MainPID=0"),
                &SYSTEMD_RUNNING.replace("MainPID=30", "MainPID= 30"),
                &SYSTEMD_RUNNING.replace("MainPID=30", "MainPID=-30"),
                &SYSTEMD_RUNNING.replace("MainPID=30\n", "MainPID=30\nMainPID=31\n"),
                SYSTEMD_RUNNING.trim_end(),
                &format!("{SYSTEMD_RUNNING}ActiveState=active\n"),
                &format!("{SYSTEMD_RUNNING}\n"),
            ] {
                assert_eq!(service_main_pid(text, false, &systemd), None, "{text:?}");
            }
            let launchd = launchd_spec();
            assert_eq!(service_main_pid(LAUNCHD_RUNNING, true, &launchd), Some(30));
            for text in [
                "state = running\npid = 30\n",
                &LAUNCHD_RUNNING.replace("state = running", "state = waiting"),
                &LAUNCHD_RUNNING.replace("\tpid = 30\n", ""),
                &LAUNCHD_RUNNING.replace("pid = 30", "pid = 0"),
                &LAUNCHD_RUNNING.replace("pid = 30", "pid = garbage"),
                &LAUNCHD_RUNNING.replace("pid = 30", "pid = 30 extra"),
                &LAUNCHD_RUNNING.replace("\tpid = 30\n", "\tpid = 30\n\tpid = 31\n"),
                &LAUNCHD_RUNNING.replace(
                    "\tstate = running\n",
                    "\tstate = running\n\tstate = running\n",
                ),
                &LAUNCHD_RUNNING.replace("\n}\n", "\n"),
                &format!("{LAUNCHD_RUNNING}trailing\n"),
            ] {
                assert_eq!(service_main_pid(text, true, &launchd), None, "{text:?}");
            }
            // The root line names the job launchctl described. Another label,
            // even one running the same program and argv from the same plist,
            // or a job outside a per-user GUI domain, is not the fixed job.
            let root = "gui/501/com.multiverse.heavy-suite-serve = {\n";
            for other in [
                "gui/501/com.example.other = {\n",
                "gui/501/com.multiverse.heavy-suite-serve.extra = {\n",
                "gui/501/x.com.multiverse.heavy-suite-serve = {\n",
                "gui/501/com.multiverse/heavy-suite-serve = {\n",
                "system/com.multiverse.heavy-suite-serve = {\n",
                "user/501/com.multiverse.heavy-suite-serve = {\n",
                "gui/x/com.multiverse.heavy-suite-serve = {\n",
                "gui//com.multiverse.heavy-suite-serve = {\n",
                "com.multiverse.heavy-suite-serve = {\n",
                "gui/501/com.multiverse.heavy-suite-serve {\n",
            ] {
                let text = LAUNCHD_RUNNING.replacen(root, other, 1);
                assert_ne!(text, LAUNCHD_RUNNING, "{other:?}");
                assert_eq!(service_main_pid(&text, true, &launchd), None, "{other:?}");
            }
        }

        #[test]
        fn service_job_pin_refuses_other_programs_argv_definitions_and_job_kinds() {
            use super::service_main_pid;
            let launchd = launchd_spec();
            for (from, to) in [
                // A different program or argv: wrong binary, extra, missing,
                // reordered or relative arguments, another config.
                ("program = /opt/mv/multiverse", "program = /tmp/evil"),
                ("\t\t/opt/mv/multiverse\n", "\t\t/tmp/evil\n"),
                ("\t\tsuite-serve\n", "\t\tsuite-serve\n\t\t--task\n\t\tx\n"),
                ("\t\tsuite-serve\n", ""),
                (
                    "\t\theavy\n\t\tsuite-serve\n",
                    "\t\tsuite-serve\n\t\theavy\n",
                ),
                ("\t\t/etc/mv/config.toml\n", "\t\tconfig.toml\n"),
                ("\t\t/etc/mv/config.toml\n", "\t\t/tmp/lane/config.toml\n"),
                // Not the operator's file: a lane plist, a submitted job.
                (
                    "path = /home/op/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist",
                    "path = /work/lane/com.multiverse.heavy-suite-serve.plist",
                ),
                (
                    "path = /home/op/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist",
                    "path = (submitted by launchctl[76917])",
                ),
                ("type = LaunchAgent", "type = Submitted"),
                ("\ttype = LaunchAgent\n", ""),
                // Argument bytes cannot forge a second top-level field.
                (
                    "\t\tsuite-serve\n\t}\n",
                    "\t\tsuite-serve\n\t}\n\tpath = /x\n",
                ),
                ("\targuments = {", "\targuments = {\n\t}\n\targuments = {"),
            ] {
                let text = LAUNCHD_RUNNING.replace(from, to);
                assert_ne!(text, LAUNCHD_RUNNING, "{from:?}");
                assert_eq!(service_main_pid(&text, true, &launchd), None, "{to:?}");
            }
            let systemd = systemd_spec();
            for (from, to) in [
                ("path=/opt/mv/multiverse", "path=/tmp/evil"),
                ("argv[]=/opt/mv/multiverse", "argv[]=/tmp/evil"),
                ("suite-serve ;", "suite-serve --task x ;"),
                ("suite-serve ;", "suite-serve  ;"),
                ("heavy suite-serve", "suite-serve heavy"),
                // A transient unit from systemd-run lives under /run/user.
                (
                    "FragmentPath=/home/op/.config/systemd/user/multiverse-heavy-suite.service",
                    "FragmentPath=/run/user/1000/systemd/transient/multiverse-heavy-suite.service",
                ),
                (
                    "FragmentPath=/home/op/.config/systemd/user/multiverse-heavy-suite.service",
                    "FragmentPath=",
                ),
                (
                    "status=0/0 }",
                    "status=0/0 } ; { path=/tmp/evil ; argv[]=/tmp/evil }",
                ),
                ("; pid=30 ;", "; path=/tmp/evil ;"),
            ] {
                let text = SYSTEMD_RUNNING.replace(from, to);
                assert_ne!(text, SYSTEMD_RUNNING, "{from:?}");
                assert_eq!(service_main_pid(&text, false, &systemd), None, "{to:?}");
            }
            // Paths that would be ambiguous in a unit file or systemd's argv[].
            for path in [
                "/opt/m v/multiverse",
                "/opt/%h/multiverse",
                "/opt/$X",
                "/opt/a;b",
            ] {
                assert!(super::SuiteJobSpec::new(
                    Path::new(path),
                    Path::new("/etc/c.toml"),
                    Path::new("/home/op"),
                    false
                )
                .is_none());
            }
            assert!(super::SuiteJobSpec::new(
                Path::new("/Applications/M V/multiverse"),
                Path::new("/etc/c.toml"),
                Path::new("/home/op"),
                true
            )
            .is_some());
            for path in ["relative/multiverse", "/opt/a\nb", " /opt/x"] {
                assert!(super::SuiteJobSpec::new(
                    Path::new(path),
                    Path::new("/etc/c.toml"),
                    Path::new("/home/op"),
                    true
                )
                .is_none());
            }
        }

        #[test]
        fn service_query_fails_closed_on_exit_garbage_missing_output_and_timeout() {
            use super::query_service_pid;
            use std::process::Command;
            use std::time::Instant;
            let spec = systemd_spec();
            let running = format!("printf '%s' '{SYSTEMD_RUNNING}'");
            let other = format!("printf '%s' '{}'", SYSTEMD_RUNNING.replace("=30", "=31"));
            for (body, expected) in [
                (running.clone(), Some(30)),
                (other, Some(31)),
                (format!("{running}; exit 1"), None),
                ("printf garbage".to_owned(), None),
                ("exit 0".to_owned(), None),
                ("printf '30\\n'".to_owned(), None),
            ] {
                let mut command = Command::new("/bin/sh");
                command.env_clear().args(["-c", &body]);
                assert_eq!(
                    query_service_pid(command, false, &spec, Duration::from_secs(2)).unwrap(),
                    expected,
                    "{body}"
                );
            }
            // A child holding the output pipe open must be bounded too.
            let mut command = Command::new("/bin/sh");
            command.env_clear().args(["-c", "/bin/sleep 30 & wait"]);
            let started = Instant::now();
            let error =
                query_service_pid(command, false, &spec, Duration::from_millis(100)).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            assert!(started.elapsed() < Duration::from_secs(3));
            assert!(query_service_pid(
                Command::new("/does-not-exist"),
                false,
                &spec,
                Duration::from_secs(1)
            )
            .is_err());
        }

        #[test]
        fn service_query_rejects_oversized_output_and_kills_its_process_group() {
            use super::query_service_pid;
            use std::process::Command;
            use std::time::Instant;
            let temp = suite_test_temp();
            let marker = temp.path().join("late-helper-write");
            // A background helper holds stdout open and would write the marker
            // after 3s if it outlived the query. The leader writes 20 * 4096
            // bytes, past the 64 KiB cap, long before the 10s timeout.
            let mut command = Command::new("/bin/sh");
            command
                .env_clear()
                .args([
                    "-c",
                    "( /bin/sleep 3; : > \"$1\" ) &\n\
                 i=0\n\
                 while [ \"$i\" -lt 20 ]; do printf '%4096s' x; i=$((i + 1)); done\n\
                 wait",
                    "sh",
                ])
                .arg(&marker);
            let started = Instant::now();
            let error = query_service_pid(command, false, &systemd_spec(), Duration::from_secs(10))
                .unwrap_err();
            assert_eq!(error.to_string(), "service query output too large");
            assert_ne!(error.kind(), ErrorKind::TimedOut);
            let rejected = started.elapsed();
            assert!(rejected < Duration::from_secs(3), "{rejected:?}");
            // The whole query process group was killed with the rejection, so
            // the helper never reaches its write.
            std::thread::sleep(Duration::from_secs(4).saturating_sub(rejected));
            assert!(!marker.exists(), "query helper outlived the rejection");
        }

        /// Records every service-manager call; `print`/`show` answers `job`.
        fn recording_manager<'a>(
            calls: &'a std::cell::RefCell<Vec<String>>,
            job: &'a std::cell::RefCell<Option<String>>,
        ) -> impl FnMut(&[&str]) -> std::io::Result<Option<String>> + 'a {
            move |args: &[&str]| {
                calls.borrow_mut().push(args.join(" "));
                Ok(if args.contains(&"print") || args.contains(&"show") {
                    job.borrow().clone()
                } else {
                    Some(String::new())
                })
            }
        }

        #[test]
        fn service_manager_boundary_rejects_invalid_targets_without_calling_manager() {
            use super::{SuiteService, SUITE_SERVICE_TIMER, SUITE_SERVICE_UNIT};
            for launchd in [true, false] {
                let service = SuiteService::new(
                    Path::new("/opt/mv/multiverse"),
                    Path::new("/etc/mv/config.toml"),
                    Path::new("/home/op"),
                    launchd,
                    501,
                )
                .unwrap();
                let mut calls = 0;
                let mut manager = |_: &[&str]| {
                    calls += 1;
                    Ok(Some(String::new()))
                };
                let plist = service.spec.definition.to_str().unwrap();
                let invalid: &[&[&str]] = if launchd {
                    &[
                        &[],
                        &["bootout"],
                        &["bootout", ""],
                        &["bootout", "gui/501/"],
                        &["bootout", "gui/501"],
                        &["bootout", "com.multiverse.heavy-suite-serve"],
                        &["bootout", "gui/502/com.multiverse.heavy-suite-serve"],
                        &["bootout", "gui/501/another-job"],
                        &[
                            "bootout",
                            "gui/501/com.multiverse.heavy-suite-serve",
                            "extra",
                        ],
                        &["bootstrap", "", plist],
                        &["bootstrap", "gui/501/", plist],
                        &["bootstrap", "gui/502", plist],
                        &["bootstrap", "gui/501", plist, "extra"],
                        &["bootstrap", "gui/501", "relative.plist"],
                        &["bootstrap", "gui/501", "/tmp/foreign.plist"],
                        &["kickstart", "gui/501/com.multiverse.heavy-suite-serve"],
                    ]
                } else {
                    &[
                        &[],
                        &["--user", "stop"],
                        &["--user", "stop", ""],
                        &["--user", "stop", "gui/501/"],
                        &["--user", "stop", "./multiverse-heavy-suite.service"],
                        &["--user", "stop", "foreign.service"],
                        &["--user", "start", "foreign.service"],
                        &["--user", "enable", "--now", "foreign.timer"],
                        &["--user", "disable", "--now", "foreign.timer"],
                        &["--user", "stop", SUITE_SERVICE_UNIT, "foreign.service"],
                        &["--user", "daemon-reload", "extra"],
                        &["stop", SUITE_SERVICE_UNIT],
                    ]
                };
                for args in invalid {
                    assert!(service.run(&mut manager, args).is_err(), "{args:?}");
                }
                assert_eq!(calls, 0);
                let mut manager = |_: &[&str]| {
                    calls += 1;
                    Ok(Some(String::new()))
                };
                let target = service.target();
                let valid: &[&[&str]] = if launchd {
                    &[&["bootout", &target], &["bootstrap", "gui/501", plist]]
                } else {
                    &[
                        &["--user", "daemon-reload"],
                        &["--user", "enable", "--now", SUITE_SERVICE_TIMER],
                        &["--user", "disable", "--now", SUITE_SERVICE_TIMER],
                        &["--user", "start", SUITE_SERVICE_UNIT],
                        &["--user", "stop", SUITE_SERVICE_UNIT],
                        &["--user", "start", SUITE_SERVICE_TIMER],
                        &["--user", "stop", SUITE_SERVICE_TIMER],
                    ]
                };
                for args in valid {
                    service.run(&mut manager, args).unwrap();
                }
                assert_eq!(calls, valid.len());
            }
        }

        #[test]
        fn service_definitions_block_hostile_manager_loader_environment_before_exec() {
            use std::collections::BTreeMap;
            // Model only the managers' documented merge/unset semantics. Never set
            // real loader variables or launch a service manager or injected library.
            for launchd in [true, false] {
                let service = super::SuiteService::new(
                    Path::new("/opt/mv/multiverse"),
                    Path::new("/etc/mv/config.toml"),
                    Path::new("/home/op"),
                    launchd,
                    501,
                )
                .unwrap();
                let hostile: &[&str] = if launchd {
                    &[
                        "DYLD_INSERT_LIBRARIES",
                        "DYLD_LIBRARY_PATH",
                        "DYLD_FRAMEWORK_PATH",
                        "DYLD_FALLBACK_LIBRARY_PATH",
                        "DYLD_FALLBACK_FRAMEWORK_PATH",
                        "DYLD_VERSIONED_LIBRARY_PATH",
                        "DYLD_VERSIONED_FRAMEWORK_PATH",
                        "DYLD_IMAGE_SUFFIX",
                        "DYLD_ROOT_PATH",
                        "DYLD_OVERLAY_PATH",
                        "DYLD_SHARED_REGION",
                        "DYLD_SHARED_CACHE_DIR",
                        "DYLD_SHARED_CACHE_PATH",
                        "DYLD_SHARED_CACHE_DONT_VALIDATE",
                        "DYLD_USE_CLOSURES",
                        "DYLD_CLOSURE_MODE",
                        "DYLD_CLOSURE_DIR",
                        "DYLD_PRINT_TO_FILE",
                    ]
                } else {
                    &[
                        "LD_PRELOAD",
                        "LD_LIBRARY_PATH",
                        "LD_AUDIT",
                        "LD_ASSUME_KERNEL",
                        "LD_BIND_NOW",
                        "LD_BIND_NOT",
                        "LD_DEBUG",
                        "LD_DEBUG_OUTPUT",
                        "LD_DYNAMIC_WEAK",
                        "LD_HWCAP_MASK",
                        "LD_ORIGIN_PATH",
                        "LD_PROFILE",
                        "LD_PROFILE_OUTPUT",
                        "LD_SHOW_AUXV",
                        "LD_TRACE_LOADED_OBJECTS",
                        "LD_TRACE_PRELINKING",
                        "LD_USE_LOAD_BIAS",
                        "LD_VERBOSE",
                        "LD_WARN",
                        "LD_PREFER_MAP_32BIT_EXEC",
                        "GLIBC_TUNABLES",
                    ]
                };
                let mut environment: BTreeMap<&str, &str> = hostile
                    .iter()
                    .map(|key| (*key, "/untrusted/injection"))
                    .collect();
                let text = &service.files[0].1;
                if launchd {
                    let (_, environment_xml) = text
                        .split_once("<key>EnvironmentVariables</key>\n\t<dict>\n")
                        .unwrap();
                    let (environment_xml, _) = environment_xml.split_once("\t</dict>").unwrap();
                    let mut lines = environment_xml.lines();
                    while let Some(key) = lines.next() {
                        let key = key
                            .trim()
                            .strip_prefix("<key>")
                            .unwrap()
                            .strip_suffix("</key>")
                            .unwrap();
                        let value = lines
                            .next()
                            .unwrap()
                            .trim()
                            .strip_prefix("<string>")
                            .unwrap()
                            .strip_suffix("</string>")
                            .unwrap();
                        environment.insert(key, value);
                    }
                    for key in hostile {
                        assert_eq!(environment.get(key), Some(&""), "{key}");
                    }
                    assert!(text.contains(
                        "<string>/opt/mv/multiverse</string>\n\t\t<string>--config</string>"
                    ));
                } else {
                    let unset = text
                        .lines()
                        .find_map(|line| line.strip_prefix("UnsetEnvironment="))
                        .unwrap();
                    for key in unset.split_whitespace() {
                        environment.remove(key);
                    }
                    for key in hostile {
                        assert!(!environment.contains_key(key), "{key}");
                    }
                    assert!(text.contains(
                    "ExecStart=/opt/mv/multiverse --config /etc/mv/config.toml heavy suite-serve\n"
                ));
                }
            }
        }

        #[test]
        fn service_definition_ignores_pid_leftovers_and_cleans_failed_staging() {
            use std::os::unix::fs::PermissionsExt;

            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let path = root.join("multiverse.service");
            let leftover = root.join(format!(".multiverse.service.{}.tmp", std::process::id()));
            std::fs::write(&leftover, "left by a previous process").unwrap();
            super::write_service_definition(&path, "complete definition").unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "complete definition"
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o644
            );
            assert_eq!(
                std::fs::read_to_string(&leftover).unwrap(),
                "left by a previous process"
            );
            let blocked = root.join("blocked.service");
            std::fs::create_dir(&blocked).unwrap();
            assert!(super::write_service_definition(&blocked, "new definition").is_err());
            assert!(blocked.is_dir());
            let mut names: Vec<_> = std::fs::read_dir(&root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            names.sort();
            let mut expected = vec![
                leftover.file_name().unwrap().to_os_string(),
                path.file_name().unwrap().to_os_string(),
                blocked.file_name().unwrap().to_os_string(),
            ];
            expected.sort();
            assert_eq!(
                names, expected,
                "failed staging must leave no new temp files"
            );
        }

        #[test]
        fn service_ownership_requires_exact_header_checksum_and_fixed_job_structure() {
            use super::{
                seal_service_definition, ServiceDefinition, SuiteService, SUITE_SERVICE_MARKER,
            };
            for launchd in [true, false] {
                let home = tempfile::tempdir().unwrap();
                let home = home.path().canonicalize().unwrap();
                let service = SuiteService::new(
                    Path::new("/opt/mv/multiverse"),
                    Path::new("/etc/mv/config.toml"),
                    &home,
                    launchd,
                    501,
                )
                .unwrap();
                let older_binding = SuiteService::new(
                    Path::new("/opt/older/multiverse"),
                    Path::new("/etc/older/config.toml"),
                    &home,
                    launchd,
                    501,
                )
                .unwrap();
                for ((path, generated), (_, old)) in service.files.iter().zip(&older_binding.files)
                {
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, old).unwrap();
                    assert_eq!(
                        super::read_service_definition(path).unwrap(),
                        ServiceDefinition::Generated(old.clone())
                    );
                    let kind = if launchd {
                        "plist"
                    } else if path == &service.spec.definition {
                        "service"
                    } else {
                        "timer"
                    };
                    let raw = if launchd {
                        generated
                            .lines()
                            .filter(|line| !line.starts_with("<!--"))
                            .collect::<Vec<_>>()
                            .join("\n")
                            + "\n"
                    } else {
                        generated.split_once('\n').unwrap().1.to_owned()
                    };
                    let foreign = if launchd {
                        raw.replace(super::SUITE_SERVICE_LABEL, "foreign.job")
                    } else if kind == "service" {
                        raw.replace("heavy suite-serve", "other command")
                    } else {
                        raw.replace(super::SUITE_SERVICE_UNIT, "foreign.service")
                    };
                    let legacy_header = format!("{SUITE_SERVICE_MARKER}; remove it with `multiverse heavy suite-service uninstall --yes`.");
                    let legacy = if launchd {
                        raw.replacen("<plist", &format!("<!-- {legacy_header} -->\n<plist"), 1)
                    } else {
                        format!("# {legacy_header}\n{raw}")
                    };
                    let cases = [
                        format!("operator comment: {SUITE_SERVICE_MARKER}\nforeign content\n"),
                        legacy, // Unversioned files need explicit operator migration.
                        raw,
                        format!("\n{generated}"),
                        generated.replace("format=1", "format=2"),
                        generated.replace("sha256=", "sha256=0"),
                        format!("{generated}# operator edit\n"),
                        seal_service_definition(&foreign, kind),
                    ];
                    for text in cases {
                        std::fs::write(path, &text).unwrap();
                        assert_eq!(
                            super::read_service_definition(path).unwrap(),
                            ServiceDefinition::Foreign,
                            "{kind}"
                        );
                        let mut calls = 0;
                        let mut manager = |_: &[&str]| {
                            calls += 1;
                            Ok(None)
                        };
                        for yes in [false, true] {
                            assert!(service.install(yes, &mut manager, &mut Vec::new()).is_err());
                            assert!(service
                                .uninstall(yes, &mut manager, &mut Vec::new())
                                .is_err());
                        }
                        assert_eq!(calls, 0);
                        assert_eq!(std::fs::read_to_string(path).unwrap(), text);
                    }
                    std::fs::remove_file(path).unwrap();
                }
                // A genuine older binary/config definition can still be upgraded.
                let mut manager = |_: &[&str]| Ok(None);
                for (path, text) in &older_binding.files {
                    super::write_service_definition(path, text).unwrap();
                }
                let mut manager_ok = |args: &[&str]| {
                    if args.first() == Some(&"print") {
                        Ok(None)
                    } else {
                        Ok(Some(String::new()))
                    }
                };
                service
                    .install(true, &mut manager_ok, &mut Vec::new())
                    .unwrap();
                for (path, text) in &service.files {
                    assert_eq!(std::fs::read_to_string(path).unwrap(), *text);
                }
                service.status(&mut manager, &mut Vec::new()).unwrap();
            }
        }

        #[test]
        fn launchd_install_previews_then_writes_bootstraps_and_uninstall_removes_only_its_file() {
            use super::SuiteService;
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();
            let service = SuiteService::new(
                Path::new("/opt/mv/multiverse"),
                Path::new("/etc/mv/config.toml"),
                &home,
                true,
                501,
            )
            .unwrap();
            let plist = home.join("Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist");
            assert_eq!(service.spec.definition, plist);
            let calls = std::cell::RefCell::new(Vec::new());
            let job = std::cell::RefCell::new(None);
            let mut out = Vec::new();
            // Preview: queries, prints, writes and loads nothing.
            service
                .install(false, &mut recording_manager(&calls, &job), &mut out)
                .unwrap();
            let preview = String::from_utf8(out).unwrap();
            assert!(!plist.exists());
            assert_eq!(
                *calls.borrow(),
                ["print gui/501/com.multiverse.heavy-suite-serve"]
            );
            for needle in [
            "<string>/opt/mv/multiverse</string>\n\t\t<string>--config</string>\n\t\t<string>/etc/mv/config.toml</string>\n\t\t<string>heavy</string>\n\t\t<string>suite-serve</string>",
            "<key>WorkingDirectory</key>\n\t<string>/</string>",
            "<key>StartInterval</key>\n\t<integer>60</integer>",
            "<key>PATH</key>\n\t\t<string>/usr/bin:/bin:/usr/sbin:/sbin</string>",
            "Then: launchctl bootstrap gui/501 ",
            "Start now: /bin/launchctl kickstart gui/",
            "Nothing was written or loaded",
        ] {
            assert!(preview.contains(needle), "{needle}\n{preview}");
        }
            assert!(!preview.contains("MULTIVERSE_TASK_ID"));
            // --yes writes the plist (0644) and bootstraps it.
            calls.borrow_mut().clear();
            service
                .install(true, &mut recording_manager(&calls, &job), &mut Vec::new())
                .unwrap();
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&plist).unwrap().permissions().mode() & 0o777,
                0o644
            );
            assert_eq!(std::fs::read_to_string(&plist).unwrap(), service.files[0].1);
            assert_eq!(
                *calls.borrow(),
                [
                    "print gui/501/com.multiverse.heavy-suite-serve".to_owned(),
                    format!("bootstrap gui/501 {}", plist.display()),
                ]
            );
            // Loaded from this file and unchanged: nothing to do.
            let loaded = LAUNCHD_RUNNING.replace(
                "/home/op/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist",
                &plist.to_string_lossy(),
            );
            *job.borrow_mut() = Some(loaded.clone());
            calls.borrow_mut().clear();
            service
                .install(true, &mut recording_manager(&calls, &job), &mut Vec::new())
                .unwrap();
            assert_eq!(calls.borrow().len(), 1);
            // A job loaded under the label from elsewhere is booted out first.
            *job.borrow_mut() = Some(LAUNCHD_RUNNING.to_owned());
            calls.borrow_mut().clear();
            service
                .install(true, &mut recording_manager(&calls, &job), &mut Vec::new())
                .unwrap();
            assert_eq!(
                calls.borrow()[1..],
                [
                    "bootout gui/501/com.multiverse.heavy-suite-serve".to_owned(),
                    format!("bootstrap gui/501 {}", plist.display()),
                ]
            );
            // Uninstall preview changes nothing; --yes boots out only the job
            // loaded from this file, then removes exactly that file.
            *job.borrow_mut() = Some(loaded);
            calls.borrow_mut().clear();
            service
                .uninstall(false, &mut recording_manager(&calls, &job), &mut Vec::new())
                .unwrap();
            assert!(plist.exists());
            assert_eq!(calls.borrow().len(), 1);
            calls.borrow_mut().clear();
            service
                .uninstall(true, &mut recording_manager(&calls, &job), &mut Vec::new())
                .unwrap();
            assert!(!plist.exists());
            assert!(plist.parent().unwrap().exists());
            assert_eq!(
                calls.borrow()[1..],
                ["bootout gui/501/com.multiverse.heavy-suite-serve"]
            );
            // Nothing installed: nothing to do, no service-manager call.
            calls.borrow_mut().clear();
            service
                .uninstall(true, &mut recording_manager(&calls, &job), &mut Vec::new())
                .unwrap();
            assert!(calls.borrow().is_empty());
        }

        #[test]
        fn install_and_uninstall_refuse_operator_files_and_symlinks_without_changes() {
            use super::SuiteService;
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();
            let service = SuiteService::new(
                Path::new("/opt/mv/multiverse"),
                Path::new("/etc/mv/config.toml"),
                &home,
                true,
                501,
            )
            .unwrap();
            let plist = service.spec.definition.clone();
            std::fs::create_dir_all(plist.parent().unwrap()).unwrap();
            let calls = std::cell::RefCell::new(Vec::new());
            let job = std::cell::RefCell::new(None);
            std::fs::write(&plist, "<plist>operator's own</plist>\n").unwrap();
            for yes in [false, true] {
                let error = service
                    .install(yes, &mut recording_manager(&calls, &job), &mut Vec::new())
                    .unwrap_err();
                assert!(error.contains("was not written by"), "{error}");
                assert!(service
                    .uninstall(yes, &mut recording_manager(&calls, &job), &mut Vec::new())
                    .is_err());
            }
            assert_eq!(
                std::fs::read_to_string(&plist).unwrap(),
                "<plist>operator's own</plist>\n"
            );
            std::fs::remove_file(&plist).unwrap();
            let victim = home.join("victim");
            std::fs::write(&victim, "keep").unwrap();
            std::os::unix::fs::symlink(&victim, &plist).unwrap();
            assert!(service
                .install(true, &mut recording_manager(&calls, &job), &mut Vec::new())
                .is_err());
            assert!(service
                .uninstall(true, &mut recording_manager(&calls, &job), &mut Vec::new())
                .is_err());
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
            assert!(calls
                .borrow()
                .iter()
                .all(|call| !call.contains("bootstrap") && !call.contains("bootout")));
        }

        #[test]
        fn systemd_install_writes_service_and_timer_then_uninstall_disables_and_removes_both() {
            use super::SuiteService;
            let home = tempfile::tempdir().unwrap();
            let home = home.path().canonicalize().unwrap();
            let service = SuiteService::new(
                Path::new("/opt/mv/multiverse"),
                Path::new("/etc/mv/config.toml"),
                &home,
                false,
                1000,
            )
            .unwrap();
            let unit = home.join(".config/systemd/user/multiverse-heavy-suite.service");
            let timer = home.join(".config/systemd/user/multiverse-heavy-suite.timer");
            let calls = std::cell::RefCell::new(Vec::new());
            let job = std::cell::RefCell::new(None);
            let mut out = Vec::new();
            service
                .install(false, &mut recording_manager(&calls, &job), &mut out)
                .unwrap();
            assert!(calls.borrow().is_empty());
            assert!(!unit.exists() && !timer.exists());
            let preview = String::from_utf8(out).unwrap();
            for needle in [
                "ExecStart=/opt/mv/multiverse --config /etc/mv/config.toml heavy suite-serve\n",
                "WorkingDirectory=/\n",
                "Type=exec\n",
                "OnUnitInactiveSec=60s\n",
                "Unit=multiverse-heavy-suite.service\n",
                "Then: systemctl --user enable --now multiverse-heavy-suite.timer",
                "Start now: /usr/bin/systemctl --user start multiverse-heavy-suite.service",
            ] {
                assert!(preview.contains(needle), "{needle}\n{preview}");
            }
            service
                .install(true, &mut recording_manager(&calls, &job), &mut Vec::new())
                .unwrap();
            assert!(unit.is_file() && timer.is_file());
            assert_eq!(
                *calls.borrow(),
                [
                    "--user daemon-reload",
                    "--user enable --now multiverse-heavy-suite.timer"
                ]
            );
            // status reports a matching running job only from this unit file.
            *job.borrow_mut() = Some(SYSTEMD_RUNNING.replace("/home/op", &home.to_string_lossy()));
            let mut out = Vec::new();
            service
                .status(&mut recording_manager(&calls, &job), &mut out)
                .unwrap();
            let status = String::from_utf8(out).unwrap();
            assert!(status.contains("(installed, current)"), "{status}");
            assert!(
                status.contains("Service manager: loaded, running pid 30"),
                "{status}"
            );
            *job.borrow_mut() = Some(SYSTEMD_RUNNING.to_owned());
            let mut out = Vec::new();
            service
                .status(&mut recording_manager(&calls, &job), &mut out)
                .unwrap();
            assert!(String::from_utf8(out)
                .unwrap()
                .contains("suite-serve will refuse"));
            calls.borrow_mut().clear();
            service
                .uninstall(true, &mut recording_manager(&calls, &job), &mut Vec::new())
                .unwrap();
            assert!(!unit.exists() && !timer.exists());
            assert_eq!(
                *calls.borrow(),
                [
                    "--user disable --now multiverse-heavy-suite.timer",
                    "--user stop multiverse-heavy-suite.service",
                    "--user daemon-reload"
                ]
            );
        }

        #[test]
        fn nudge_names_only_old_unclaimed_well_formed_requests() {
            use super::{suite_request_nudges, SUITE_NUDGE_AGE};
            let root = tempfile::tempdir().unwrap();
            let main = root.path().canonicalize().unwrap().join("main");
            let config_path = root.path().join("config.toml");
            std::fs::write(
            &config_path,
            format!(
                "[projects.fixture]\npath = {main:?}\n[projects.other]\npath = {:?}\n[heavy.suites.fixture]\nscript = 'suite.sh'\n",
                root.path().join("other")
            ),
        )
        .unwrap();
            let config = mv_config::load::load_config(&config_path).unwrap();
            let exchange = |task: &str| {
                let dir = main
                    .join(".multiverse/worktrees")
                    .join(task)
                    .join(".multiverse/heavy-suite");
                std::fs::create_dir_all(&dir).unwrap();
                dir
            };
            let pending = exchange("20260101-builder-aaaaaa");
            std::fs::write(pending.join("request"), "abc-1\n").unwrap();
            let claimed = exchange("20260101-builder-bbbbbb");
            std::fs::write(claimed.join("request"), "abc-2\n").unwrap();
            std::fs::write(claimed.join("abc-2.out"), "").unwrap();
            let malformed = exchange("20260101-builder-cccccc");
            std::fs::write(malformed.join("request"), "../x\n").unwrap();
            let linked = exchange("20260101-builder-dddddd");
            std::os::unix::fs::symlink(pending.join("request"), linked.join("request")).unwrap();
            let fifo = exchange("20260101-builder-eeeeee");
            assert!(std::process::Command::new("/usr/bin/mkfifo")
                .arg(fifo.join("request"))
                .status()
                .unwrap()
                .success());
            let filed = std::fs::metadata(pending.join("request"))
                .unwrap()
                .modified()
                .unwrap();
            assert!(
                suite_request_nudges(&config, None, filed + Duration::from_secs(89)).is_empty()
            );
            let lines = suite_request_nudges(&config, None, filed + SUITE_NUDGE_AGE);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].starts_with(
                "heavy: lane 20260101-builder-aaaaaa (project fixture) has waited 90s"
            ));
            assert!(lines[0].contains(&super::suite_kickstart_command()));
            let scoped = ["other".to_owned()];
            assert!(
                suite_request_nudges(&config, Some(&scoped), filed + SUITE_NUDGE_AGE).is_empty()
            );
            // Nothing in the exchange was changed or locked.
            assert_eq!(
                std::fs::read_to_string(pending.join("request")).unwrap(),
                "abc-1\n"
            );
            assert_eq!(std::fs::read_dir(&pending).unwrap().count(), 1);
        }

        #[test]
        fn waiting_broker_rejects_success_when_staging_publication_fails() {
            use super::{claim_suite_request, file_suite_request, SignalFlags, SuiteResult};
            use std::time::Instant;
            for symlink_final in [false, true] {
                let temp = suite_test_temp();
                let root = temp.path().to_owned();
                let lane = root.join(".multiverse/worktrees/task");
                let signals = SignalFlags::install().unwrap();
                let (tx, rx) = std::sync::mpsc::channel();
                let broker = std::thread::spawn(move || {
                    tx.send(file_suite_request(
                        &lane,
                        Duration::from_secs(5),
                        Duration::from_secs(5),
                        &signals,
                    ))
                    .unwrap();
                });
                let deadline = Instant::now() + Duration::from_secs(5);
                let claim = loop {
                    if let Some(claim) = claim_suite_request(&root, "task").unwrap() {
                        break claim;
                    }
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(10));
                };
                let dir = root.join(".multiverse/worktrees/task/.multiverse/heavy-suite");
                std::fs::remove_file(dir.join(format!(".{}.exit", claim.id))).unwrap();
                let victim = root.join("forged-success");
                std::fs::write(&victim, r#"{"code":0}"#).unwrap();
                let final_name = dir.join(format!("{}.exit", claim.id));
                if symlink_final {
                    std::os::unix::fs::symlink(&victim, &final_name).unwrap();
                } else {
                    std::fs::write(&final_name, r#"{"code":0}"#).unwrap();
                }
                assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
                assert!(claim
                    .publish(&SuiteResult {
                        code: 7,
                        message: None,
                        truncated: false
                    })
                    .is_err());
                let result = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(
                    matches!(result, Err(crate::exit::Failure::Operation(ref message)) if message.contains("stopped before reporting")),
                    "{result:?}"
                );
                assert_eq!(std::fs::read_to_string(victim).unwrap(), r#"{"code":0}"#);
                broker.join().unwrap();
            }
        }

        #[test]
        fn waiting_broker_times_out_while_supervisor_keeps_claim_locked() {
            use super::{claim_suite_request, file_suite_request, SignalFlags};
            use std::time::Instant;
            let temp = suite_test_temp();
            let root = temp.path().to_owned();
            let lane = root.join(".multiverse/worktrees/task");
            let signals = SignalFlags::install().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let broker = std::thread::spawn(move || {
                tx.send(file_suite_request(
                    &lane,
                    Duration::from_secs(5),
                    Duration::from_millis(150),
                    &signals,
                ))
                .unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            let claim = loop {
                if let Some(claim) = claim_suite_request(&root, "task").unwrap() {
                    break claim;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            };
            let result = rx.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(
                matches!(result, Err(crate::exit::Failure::Operation(ref message)) if message.contains("finish a claimed request")),
                "{result:?}"
            );
            drop(claim);
            broker.join().unwrap();
            assert_eq!(
                super::suite_completion_wait(
                    Duration::from_secs(10),
                    Some(Duration::from_secs(30))
                ),
                Duration::from_secs(100)
            );
            assert_eq!(
                super::suite_completion_wait(Duration::ZERO, None),
                Duration::from_secs(86460)
            );
        }

        #[test]
        fn suite_claim_retains_staging_inode_and_rejects_publication_tampering() {
            use super::{claim_suite_request, SuiteResult};
            use std::os::unix::fs::symlink;
            for attack in [
                "none",
                "stage-precreate",
                "final-precreate",
                "stage-unlink",
                "stage-replace",
                "stage-symlink",
                "final-create",
                "final-replace",
                "final-unlink",
            ] {
                let temp = suite_test_temp();
                let dir = temp
                    .path()
                    .join(".multiverse/worktrees/task/.multiverse/heavy-suite");
                std::fs::create_dir_all(&dir).unwrap();
                let broker = std::fs::File::create(dir.join("broker.lock")).unwrap();
                super::flock(&broker, super::FlockOperation::NonBlockingLockExclusive).unwrap();
                std::fs::write(dir.join("request"), "abc-1\n").unwrap();
                let staged = dir.join(".abc-1.exit");
                let final_name = dir.join("abc-1.exit");
                if attack.ends_with("precreate") {
                    let name = if attack == "stage-precreate" {
                        &staged
                    } else {
                        &final_name
                    };
                    std::fs::write(name, "precreated").unwrap();
                    assert!(claim_suite_request(temp.path(), "task").unwrap().is_none());
                    assert!(!dir.join("abc-1.out").exists());
                    continue;
                }
                let claim = claim_suite_request(temp.path(), "task").unwrap().unwrap();
                assert!(
                    staged.is_file(),
                    "staging must be reserved before the out claim"
                );
                let victim = temp.path().join("untouched");
                std::fs::write(&victim, "unchanged").unwrap();
                match attack {
                    "stage-unlink" => std::fs::remove_file(&staged).unwrap(),
                    "stage-replace" | "stage-symlink" => {
                        std::fs::remove_file(&staged).unwrap();
                        if attack == "stage-replace" {
                            std::fs::write(&staged, "replacement").unwrap();
                        } else {
                            symlink(&victim, &staged).unwrap();
                        }
                    }
                    "final-create" | "final-replace" | "final-unlink" => {
                        std::fs::write(&final_name, "precreated").unwrap();
                        if attack != "final-create" {
                            std::fs::remove_file(&final_name).unwrap();
                        }
                        if attack == "final-replace" {
                            symlink(&victim, &final_name).unwrap();
                        }
                    }
                    _ => {}
                }
                let result = SuiteResult {
                    code: 0,
                    message: Some("sanitized result".into()),
                    truncated: false,
                };
                let publication = claim.publish(&result);
                if matches!(
                    attack,
                    "none" | "final-create" | "final-replace" | "final-unlink"
                ) {
                    publication.unwrap();
                    assert_eq!(
                        serde_json::from_slice::<SuiteResult>(&std::fs::read(final_name).unwrap())
                            .unwrap(),
                        result
                    );
                } else {
                    assert!(publication.is_err(), "{attack}");
                }
                assert_eq!(
                    std::fs::read_to_string(victim).unwrap(),
                    "unchanged",
                    "{attack}"
                );
            }
        }

        #[test]
        fn suite_claim_refuses_fifo_directory_and_symlink_request_entries() {
            use super::claim_suite_request;
            use std::io::Write as _;
            for entry in ["file", "fifo", "directory", "symlink"] {
                let temp = suite_test_temp();
                let dir = temp
                    .path()
                    .join(".multiverse/worktrees/task/.multiverse/heavy-suite");
                std::fs::create_dir_all(&dir).unwrap();
                // A waiting broker, so only the request entry decides.
                let broker = std::fs::File::create(dir.join("broker.lock")).unwrap();
                super::flock(&broker, super::FlockOperation::NonBlockingLockExclusive).unwrap();
                let request = dir.join("request");
                let target = temp.path().join("valid-request");
                std::fs::write(&target, "abc-1\n").unwrap();
                let mut _fifo_ends = None;
                match entry {
                    "file" => std::fs::write(&request, "abc-1\n").unwrap(),
                    "fifo" => {
                        assert!(std::process::Command::new("/usr/bin/mkfifo")
                            .arg(&request)
                            .status()
                            .unwrap()
                            .success());
                        // Buffer a valid request in the FIFO, so only the type
                        // check stands between it and a claim.
                        let reader = rustix::fs::open(
                            &request,
                            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
                            rustix::fs::Mode::empty(),
                        )
                        .unwrap();
                        let mut writer = std::fs::OpenOptions::new()
                            .write(true)
                            .open(&request)
                            .unwrap();
                        writer.write_all(b"abc-1\n").unwrap();
                        _fifo_ends = Some((reader, writer));
                    }
                    "directory" => std::fs::create_dir(&request).unwrap(),
                    _ => std::os::unix::fs::symlink(&target, &request).unwrap(),
                }
                let claim = claim_suite_request(temp.path(), "task").unwrap();
                if entry == "file" {
                    // Control: the same exchange with a regular request is servable.
                    assert_eq!(claim.unwrap().id, "abc-1");
                    continue;
                }
                assert!(claim.is_none(), "{entry}");
                let mut names: Vec<_> = std::fs::read_dir(&dir)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                    .collect();
                names.sort();
                assert_eq!(names, ["broker.lock", "request"], "{entry}");
                assert_eq!(std::fs::read_to_string(&target).unwrap(), "abc-1\n");
                if entry == "symlink" {
                    assert_eq!(std::fs::read_link(&request).unwrap(), target);
                }
            }
        }

        #[test]
        fn suite_result_and_stream_share_bounded_redaction() {
            use super::{SuiteRedaction, SUITE_MESSAGE_LIMIT};
            let mut redaction = SuiteRedaction::default();
            for (value, replacement) in [
                ("fixture-host", "[host]"),
                ("internal.invalid", "[host]"),
                ("192.0.2.17", "[host]"),
                ("/operator/home", "[home]"),
                ("/private/fleet-state", "[state]"),
            ] {
                redaction.add(value, replacement);
            }
            let input = "fixture-host internal.invalid 192.0.2.17 /operator/home /private/fleet-state api_key=secretvalue123 \u{1b}\u{202e}in\u{2066}ternal.invalid";
            for failure in [
                super::operation(input),
                crate::exit::Failure::Config(input.into()),
            ] {
                let result = redaction.result(Err(failure), false);
                let message = result.message.unwrap();
                for forbidden in [
                    "fixture-host",
                    "internal.invalid",
                    "192.0.2.17",
                    "/operator/home",
                    "/private/fleet-state",
                    "secretvalue123",
                ] {
                    assert!(!message.contains(forbidden), "{message}");
                }
                assert!(!message
                    .chars()
                    .any(|c| c.is_control() || super::unicode_format(c)));
                assert!(message.contains("[host]"));
                assert!(message.contains("[home]"));
                assert!(message.contains("[state]"));
            }
            let mut output = Vec::new();
            super::suite_output(input.as_bytes(), &mut output, &redaction);
            assert_eq!(
                String::from_utf8(output).unwrap(),
                redaction.text(input, super::SUITE_LINE_LIMIT)
            );
            let result = redaction.result(
                Err(super::operation("é".repeat(SUITE_MESSAGE_LIMIT))),
                false,
            );
            assert!(result.message.unwrap().len() <= SUITE_MESSAGE_LIMIT);
        }

        #[test]
        fn supervisor_ancestry_fails_closed_on_workers_incomplete_or_changed_walks() {
            use super::{supervisor_caller_allowed, CallerProcess, CALLER_DEPTH};
            let own = CallerProcess {
                pid: 30,
                parent: 20,
                uid: 1000,
                comm: "multiverse".into(),
            };
            let parent = CallerProcess {
                pid: 20,
                parent: 1,
                uid: 1000,
                comm: "sh".into(),
            };
            let read = |pid| match pid {
                30 => Some(own.clone()),
                20 => Some(parent.clone()),
                _ => None,
            };
            assert!(supervisor_caller_allowed(read, 30));
            for worker in ["codex", "/fixed/bin/codex", "claude", "gemini", "grok"] {
                let mut worker_parent = parent.clone();
                worker_parent.comm = worker.into();
                assert!(!supervisor_caller_allowed(
                    |pid| if pid == 20 {
                        Some(worker_parent.clone())
                    } else {
                        read(pid)
                    },
                    30
                ));
            }
            assert!(!supervisor_caller_allowed(|_| None, 30));
            assert!(!supervisor_caller_allowed(
                |pid| if pid == 20 { None } else { read(pid) },
                30
            ));
            for end in [0, 20, 30] {
                let mut changed = parent.clone();
                changed.parent = end;
                assert!(!supervisor_caller_allowed(
                    |pid| if pid == 20 {
                        Some(changed.clone())
                    } else {
                        read(pid)
                    },
                    30
                ));
            }
            let mut calls = 0;
            assert!(!supervisor_caller_allowed(
                |pid| {
                    calls += 1;
                    if calls > 2 {
                        None
                    } else {
                        read(pid)
                    }
                },
                30
            ));
            assert!(!supervisor_caller_allowed(
                |pid| Some(CallerProcess {
                    pid,
                    parent: pid + 1,
                    uid: 1000,
                    comm: "sh".into(),
                }),
                30
            ));
            assert_eq!(CALLER_DEPTH, 64);
        }

        #[test]
        fn output_strips_format_and_bidi_controls() {
            let mut output = Vec::new();
            super::suite_output(
                "a\u{202e}b\u{2066}c\u{200b}d\u{feff}e\u{e0001}f\n".as_bytes(),
                &mut output,
                &super::SuiteRedaction::default(),
            );
            assert_eq!(output, b"abcdef\n");
        }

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
        fn wait_timeout_names_free_space_floor_and_path() {
            let hold = WaitReason::Disk {
                available: 1 << 30,
                floor: 20 << 30,
                path: PathBuf::from("/measured"),
            };
            assert_eq!(
                hold_detail(&hold, 1).as_deref(),
                Some("local free space (1G free, floor 20G, path /measured; position 1)")
            );
            let message = wait_timeout_message(
                false,
                Duration::from_secs(1),
                "local",
                1,
                Some(&hold),
                false,
            );
            assert!(message.contains("timed out after 1s"), "{message}");
            assert!(message.contains("1G free"), "{message}");
            assert!(message.contains("floor 20G"), "{message}");
            assert!(message.contains("path /measured"), "{message}");
            assert!(message.contains("position 1"), "{message}");
            let queue =
                wait_timeout_message(true, Duration::from_secs(30), "local", 2, None, false);
            assert_eq!(
                queue,
                "timed out after 0s (--no-wait) waiting for local slot (position 2)"
            );
        }

        #[test]
        fn wait_timeout_names_the_build_host_load_and_its_limit() {
            let mut hold = WaitReason::Load {
                reading: Ok(53.9),
                limit: 48,
            };
            assert_eq!(
                wait_timeout_message(true, Duration::ZERO, "remote", 1, Some(&hold), false),
                "timed out after 0s (--no-wait) waiting for build host load \
             (5-minute load 53.90, limit 48; position 1)"
            );
            hold = WaitReason::Load {
                reading: Err("ssh failed".into()),
                limit: 48,
            };
            assert_eq!(
                hold_detail(&hold, 2).as_deref(),
                Some("build host load (load unread: ssh failed, limit 48; position 2)")
            );
        }

        #[test]
        fn load_probe_timeout_is_the_remaining_wait_capped_at_five_seconds() {
            use super::{load_probe_timeout, LOAD_READ_TIMEOUT};
            assert_eq!(load_probe_timeout(Duration::ZERO), None);
            assert_eq!(
                load_probe_timeout(Duration::from_millis(250)),
                Some(Duration::from_millis(250))
            );
            assert_eq!(
                load_probe_timeout(Duration::from_secs(1)),
                Some(Duration::from_secs(1))
            );
            assert_eq!(
                load_probe_timeout(Duration::from_secs(30)),
                Some(LOAD_READ_TIMEOUT)
            );
        }

        #[test]
        fn a_load_read_is_not_started_after_the_wait_deadline() {
            let started = Instant::now();
            let reading = super::read_build_host_load("fixture-host", Duration::ZERO);
            assert!(
                started.elapsed() < Duration::from_millis(200),
                "zero-budget probe started ssh: {:?}",
                started.elapsed()
            );
            assert_eq!(reading.unwrap_err(), "ssh timed out after 0s");
        }

        #[test]
        fn live_remote_slots_rereads_the_config_file() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            std::fs::write(&path, "[heavy]\nbuild_host = 'h'\nremote_slots = 4\n").unwrap();
            let config = mv_config::load::load_config(&path).unwrap();
            assert_eq!(super::live_remote_slots(&config), 4);
            std::fs::write(&path, "[heavy]\nbuild_host = 'h'\nremote_slots = 6\n").unwrap();
            assert_eq!(super::live_remote_slots(&config), 6);
            std::fs::write(&path, "not = [valid\n").unwrap();
            assert_eq!(
                super::live_remote_slots(&config),
                4,
                "an unreadable edit must keep the process's original cap"
            );
        }

        /// The load is read only at the head of the queue, once per recheck
        /// interval, and an over-limit reading never costs the head its place.
        #[test]
        fn a_load_hold_rereads_after_the_interval_and_admits_the_head() {
            use super::{admit_under_load, LOAD_RECHECK};
            use mv_state::heavy_store::{self, AdmitAttempt, LoadReading, TicketMeta};
            use std::time::Instant;

            let dir = tempfile::tempdir().unwrap();
            let enqueue = |label: &str| {
                let meta = TicketMeta {
                    project: None,
                    task_id: None,
                    role: None,
                    label: label.into(),
                    deadline: None,
                };
                heavy_store::enqueue(dir.path(), "remote", meta).unwrap()
            };
            let mut head = enqueue("head");
            let mut behind = enqueue("behind");
            let start = Instant::now();
            let mut last = None;
            let mut behind_last = None;
            let over = |attempt: AdmitAttempt| {
                matches!(
                    attempt,
                    AdmitAttempt::Waiting(WaitReason::Load { limit: 48, .. })
                )
            };
            let unexpected = || -> LoadReading { panic!("unexpected load reading") };
            assert!(over(
                admit_under_load(&mut head, 1, 48, &mut last, start, || Ok(53.9)).unwrap()
            ));
            let before = start + LOAD_RECHECK - Duration::from_millis(1);
            assert!(over(
                admit_under_load(&mut head, 1, 48, &mut last, before, unexpected).unwrap()
            ));
            let due = start + LOAD_RECHECK;
            assert!(over(
                admit_under_load(
                    &mut head,
                    1,
                    48,
                    &mut last,
                    due,
                    || Err("ssh failed".into())
                )
                .unwrap()
            ));
            assert!(matches!(
                admit_under_load(&mut behind, 1, 48, &mut behind_last, due, unexpected).unwrap(),
                AdmitAttempt::Waiting(WaitReason::Queue)
            ));
            assert!(matches!(
                admit_under_load(&mut head, 1, 48, &mut last, due + LOAD_RECHECK, || Ok(12.0))
                    .unwrap(),
                AdmitAttempt::Admitted(_)
            ));
        }

        /// Revert: route a held host lock through the slot text and this reads
        /// "waiting for local slot" although slot admission already succeeded.
        #[test]
        fn wait_timeout_names_the_host_lock_when_the_slot_was_admitted() {
            let message =
                wait_timeout_message(false, Duration::from_secs(5), "local", 1, None, true);
            assert_eq!(message, "timed out after 5s waiting for the host lock");
            assert!(!message.contains("slot"), "{message}");
            let no_wait =
                wait_timeout_message(true, Duration::from_secs(30), "local", 1, None, true);
            assert_eq!(
                no_wait,
                "timed out after 0s (--no-wait) waiting for the host lock"
            );
        }

        #[test]
        fn suite_output_has_one_budget_for_newlines_and_unterminated_tail() {
            use super::{suite_output, SUITE_OUTPUT_LIMIT};
            let mut prefix = vec![b'a'; SUITE_OUTPUT_LIMIT - 1];
            for chunk in prefix.chunks_mut(4096) {
                *chunk.last_mut().unwrap() = b'\n';
            }
            let exact = [prefix.as_slice(), b"\n"].concat();
            for (input, expected, truncated) in [
                (b"tail".to_vec(), b"tail".to_vec(), false),
                (exact.clone(), exact.clone(), false),
                ([exact.as_slice(), b"\n"].concat(), exact, true),
                ([prefix.as_slice(), b"tail"].concat(), prefix.clone(), true),
                (
                    [prefix.as_slice(), b"x\n"].concat(),
                    [prefix.as_slice(), b"x"].concat(),
                    true,
                ),
            ] {
                let mut output = Vec::new();
                assert_eq!(
                    suite_output(
                        input.as_slice(),
                        &mut output,
                        &super::SuiteRedaction::default()
                    ),
                    truncated
                );
                assert_eq!(output, expected);
                assert!(output.len() <= SUITE_OUTPUT_LIMIT);
            }
            let mut output = Vec::new();
            assert!(suite_output(
                vec![b'x'; 16385].as_slice(),
                &mut output,
                &super::SuiteRedaction::default()
            ));
            assert!(output.is_empty());
        }

        #[test]
        fn restoration_error_allows_term_cleanup_before_kill() {
            use std::os::unix::process::CommandExt;
            use std::process::{Command, Stdio};
            let temp = suite_test_temp();
            let ready = temp.path().join("ready");
            let cleaned = temp.path().join("cleaned");
            let child = Command::new("/bin/sh").env_clear()
            .args(["-c", "trap '/bin/sleep 1; printf cleaned > \"$2\"; exit 0' TERM; printf ready > \"$1\"; while :; do /bin/sleep 0.01; done", "fixture"])
            .arg(&ready).arg(&cleaned).process_group(0)
            .stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !ready.exists() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(super::SuiteChild::restored(child, Err(rustix::io::Errno::IO)).is_err());
            assert!(ready.exists(), "fixture never started");
            assert!(cleaned.exists(), "TERM trap had no opportunity to clean up");
        }

        /// A suite whose leader exits 7 at once while a TERM-resistant (or not)
        /// descendant holds its stdout, waited for as `serve_suite` does. Returns
        /// the exit code, whether the pipe closed, and how long that took.
        fn wait_for_leftover_suite(
            trap: &str,
            signals: &super::SignalFlags,
            cancel: Option<rustix::process::Signal>,
            runtime_bound: Option<Duration>,
            drain_grace: Duration,
        ) -> (Option<i32>, bool, Duration) {
            use std::io::Read;
            use std::os::unix::process::CommandExt;
            use std::process::{Command, Stdio};
            use std::time::Instant;
            let mut child = Command::new("/bin/sh")
                .env_clear()
                .args([
                    "-c",
                    &format!("{trap} (while :; do /bin/sleep 1; done) & exit 7"),
                ])
                .process_group(0)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdout = child.stdout.take().unwrap();
            let reader = std::thread::spawn(move || {
                let _ = stdout.read_to_end(&mut Vec::new());
            });
            let mut suite = super::SuiteChild::restored(child, Ok(())).unwrap();
            let started = Instant::now();
            // Reported only after the leader is gone, as in the finding.
            let mut cancel = cancel;
            let status = suite.wait_forwarding(
                signals,
                &mut || {
                    (started.elapsed() > Duration::from_secs(2))
                        .then(|| cancel.take())
                        .flatten()
                },
                runtime_bound.map(|bound| (started, bound)),
                &|| reader.is_finished(),
                drain_grace,
            );
            let elapsed = started.elapsed();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !reader.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            (
                status.ok().and_then(|status| status.code()),
                reader.is_finished(),
                elapsed,
            )
        }

        /// Finding C2: every way the drain after the leader's exit must end.
        /// Before, each of these waited for the descendant itself, which never
        /// exits.
        #[test]
        fn a_leftover_descendant_cannot_hold_a_finished_suite() {
            use rustix::process::Signal;
            let signals = super::SignalFlags::install().unwrap();
            let long = Duration::from_secs(600);
            for (name, trap, cancel, bound, grace) in [
                ("cancel", "", Some(Signal::TERM), None, long),
                (
                    "ignored cancel",
                    "trap '' TERM;",
                    Some(Signal::TERM),
                    None,
                    long,
                ),
                ("bound", "", None, Some(Duration::from_secs(2)), long),
                ("grace", "", None, None, Duration::from_secs(1)),
            ] {
                let (code, closed, elapsed) =
                    wait_for_leftover_suite(trap, &signals, cancel, bound, grace);
                assert_eq!(code, Some(7), "{name}: the leader's own status is kept");
                assert!(closed, "{name}: the descendant still holds the pipe");
                assert!(
                    elapsed < Duration::from_secs(120),
                    "{name}: took {elapsed:?}"
                );
            }
        }

        /// Finding C2: a descendant that left the suite's group survives its
        /// kill, so the reader is abandoned rather than joined.
        #[test]
        fn an_unreachable_pipe_holder_is_abandoned_at_the_deadline() {
            use std::io::Write;
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::Arc;
            let (pipe, mut holder) = std::os::unix::net::UnixStream::pair().unwrap();
            let abandoned = Arc::new(AtomicBool::new(false));
            let pipe = super::SuitePipe {
                pipe,
                abandoned: Arc::clone(&abandoned),
            };
            let output = suite_test_temp();
            let path = output.path().join("out");
            let file = std::fs::File::create(&path).unwrap();
            let reader = std::thread::spawn(move || {
                super::suite_output(pipe, file, &super::SuiteRedaction::default())
            });
            assert!(super::join_suite_output(
                reader,
                &abandoned,
                std::time::Instant::now() + Duration::from_millis(100)
            ));
            assert!(abandoned.load(Ordering::SeqCst));
            // The reader hangs up on the late write instead of recording it.
            holder.write_all(b"too late\n").unwrap();
            holder
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let closed = std::io::Read::read(&mut holder, &mut [0u8; 1]);
            assert_eq!(closed.expect("reader never hung up"), 0);
            assert_eq!(std::fs::read(&path).unwrap(), b"");
        }

        #[test]
        fn restoration_error_skips_grace_when_process_group_is_absent() {
            use std::process::{Command, Stdio};
            // This child inherits our group, so no group has the child's pid.
            let child = Command::new("/bin/sleep")
                .env_clear()
                .arg("60")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let started = std::time::Instant::now();
            assert!(super::SuiteChild::restored(child, Err(rustix::io::Errno::IO)).is_err());
            assert!(
                started.elapsed() < std::time::Duration::from_secs(3),
                "waited for the five-second grace without a process group"
            );
        }

        #[test]
        fn restoration_error_kills_process_group_and_reaps_child() {
            use super::SuiteChild;
            use rustix::io::Errno;
            use rustix::process::{kill_process_group, test_kill_process, Pid, Signal};
            use std::io::Read;
            use std::os::unix::process::CommandExt;
            use std::process::{Command, Stdio};
            use std::time::{Duration, Instant};

            let temp = suite_test_temp();
            let ready = temp.path().join("ready");
            // Both processes retain stdout. EOF proves the descendant also died.
            let mut child = Command::new("/bin/sh")
                .env_clear()
                .args([
                    "-c",
                    "trap '' TERM; /bin/sleep 60 & echo ready > \"$1\"; wait",
                    "fixture",
                ])
                .arg(&ready)
                .process_group(0)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let pid = Pid::from_raw(child.id() as i32).unwrap();
            let deadline = Instant::now() + Duration::from_secs(3);
            while !ready.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let mut stdout = child.stdout.take().unwrap();
            let (sender, receiver) = std::sync::mpsc::channel();
            let reader = std::thread::spawn(move || {
                let mut output = Vec::new();
                let _ = sender.send(stdout.read_to_end(&mut output));
            });
            let result = SuiteChild::restored(child, Err(Errno::IO));
            let eof = receiver.recv_timeout(Duration::from_secs(3));
            if eof.is_err() {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            reader.join().unwrap();
            assert!(ready.exists(), "fixture never started");
            assert!(result.is_err());
            assert!(eof.is_ok(), "descendant outlived the broker error");
            assert!(
                test_kill_process(pid).is_err(),
                "direct child was not reaped"
            );
        }
    }
}

/// Each command that starts, signals or inspects processes is refused as a
/// whole, before it reads its config.
#[cfg(windows)]
mod windows {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::SystemTime;

    use clap::ArgMatches;
    use mv_config::load::Config;
    use signal_hook::consts::signal::{SIGBREAK, SIGINT};

    use crate::exit::Failure;

    /// Notes Ctrl-C and Ctrl+Break instead of ending the program.
    pub(in crate::commands) struct SignalFlags {
        sigint: Arc<AtomicBool>,
        ids: [signal_hook::SigId; 2],
    }

    impl SignalFlags {
        pub(in crate::commands) fn install() -> std::io::Result<Self> {
            let sigint = Arc::new(AtomicBool::new(false));
            let id = signal_hook::flag::register(SIGINT, Arc::clone(&sigint))?;
            let break_id = match signal_hook::flag::register(SIGBREAK, Arc::clone(&sigint)) {
                Ok(id) => id,
                Err(error) => {
                    signal_hook::low_level::unregister(id);
                    return Err(error);
                }
            };
            Ok(Self {
                sigint,
                ids: [id, break_id],
            })
        }

        pub(in crate::commands) fn take(&self) -> Option<()> {
            self.sigint.swap(false, Ordering::SeqCst).then_some(())
        }
    }

    impl Drop for SignalFlags {
        fn drop(&mut self) {
            for id in self.ids {
                signal_hook::low_level::unregister(id);
            }
        }
    }

    pub(super) fn run(name: &str, _args: &ArgMatches) -> Result<(), Failure> {
        Err(Failure::Operation(format!(
            "heavy {name} is not supported on Windows yet"
        )))
    }

    /// Windows has no process groups, so nothing is known about one.
    pub(crate) fn process_group_alive(_pgid: u32) -> Option<bool> {
        None
    }

    pub(super) fn inspect_hint(_pgid: Option<u64>, lock: &str) -> String {
        format!("which process holds {lock} cannot be determined on Windows yet")
    }

    /// No lane can file a suite request here. A registered suite is still named,
    /// so that nobody waits for one that is never served.
    pub(crate) fn suite_request_nudges(
        config: &Config,
        only: Option<&[String]>,
        _now: SystemTime,
    ) -> Vec<String> {
        config
            .heavy
            .suites
            .keys()
            .filter(|project| only.is_none_or(|only| only.contains(project)))
            .map(|project| {
                format!(
                    "heavy: the suite of project {project} is not served: \
                     heavy suite is not supported on Windows yet"
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::store_operation;
    use std::io::{Error, ErrorKind};
    use std::path::Path;

    #[test]
    fn permission_denied_on_the_state_dir_names_the_heavy_queue_grant() {
        let state = Path::new("/isolated/state");
        let refused = mv_state::heavy_store::heavy_dir(state)
            .display()
            .to_string();
        // EPERM and EACCES; ERROR_ACCESS_DENIED.
        let codes: &[i32] = if cfg!(windows) { &[5] } else { &[1, 13] };
        let mut errors: Vec<_> = codes
            .iter()
            .map(|code| mv_state::heavy_store::StoreError::Io(Error::from_raw_os_error(*code)))
            .collect();
        errors.push(mv_state::heavy_store::StoreError::Io(Error::from(
            ErrorKind::PermissionDenied,
        )));
        errors.push(mv_state::heavy_store::StoreError::Lock(
            mv_core::lock::LockError::Io(Error::from(ErrorKind::PermissionDenied)),
        ));
        for error in errors {
            let message = store_operation(state, error).to_string();
            assert!(message.contains(&refused), "{message}");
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

    /// Fails if a command that needs processes gets as far as its config, or
    /// if a process group that nobody can look up reads as an empty one.
    #[cfg(windows)]
    #[test]
    fn windows_refuses_every_command_that_needs_processes() {
        for name in ["run", "suite", "suite-rule", "suite-serve", "suite-service"] {
            let error = super::platform::run(name, &clap::ArgMatches::default()).unwrap_err();
            assert_eq!(error.code(), 1);
            assert_eq!(
                error.to_string(),
                format!("heavy {name} is not supported on Windows yet")
            );
        }
        assert_eq!(super::process_group_alive(4242), None);
    }
}
