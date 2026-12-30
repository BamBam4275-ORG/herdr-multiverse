//! The public CLI surface. Business rules belong in the engine, not this parser.

use clap::{Arg, ArgAction, ArgGroup, Command};

/// The current (non-retired) worker role names, in the order help text and
/// validation messages list them. History readers must still accept the
/// old on-disk names; this list is only for new config/write surfaces.
pub const WORKER_ROLES: &[&str] = &[
    "scout",
    "builder",
    "archivist",
    "critic",
    "seer",
    "council",
    "artisan",
    "watcher",
];

/// Shared `after_help` for the commands that edit `config.toml` in place.
const CONFIG_EDIT_LINE_ENDINGS: &str = "Config edits preserve CRLF or LF line endings; a config file that mixes CRLF and LF is refused with exit 3.";

fn flag(name: &'static str, help: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .action(ArgAction::SetTrue)
        .help(help)
}

fn value(name: &'static str, label: &'static str, help: &'static str) -> Arg {
    Arg::new(name).long(name).value_name(label).help(help)
}

fn positional(name: &'static str, required: bool, help: &'static str) -> Arg {
    Arg::new(name).required(required).help(help)
}

fn many(name: &'static str, help: &'static str) -> Arg {
    positional(name, false, help).num_args(0..)
}

/// Trailing hidden positional that absorbs surplus tokens after a
/// single-value item positional, so they reach the friendly
/// "takes only an item id" refusal instead of clap's own usage error.
fn overflow() -> Arg {
    Arg::new("extra")
        .num_args(0..)
        .hide(true)
        .help("Surplus tokens; refused with the item-id guidance")
}

fn repeat(name: &'static str, label: &'static str, help: &'static str) -> Arg {
    value(name, label, help).action(ArgAction::Append)
}

fn role() -> Arg {
    // Validate at the exit boundary: unknown roles are needs-config (3), not usage (2).
    value(
        "role",
        "ROLE",
        "Role: scout, builder, archivist, critic, seer, council, artisan, watcher",
    )
}

fn yes() -> Arg {
    flag("yes", "Explicitly authorize the operation")
}

fn dry_run() -> Arg {
    flag("dry-run", "Show the plan without performing the operation")
}

fn json() -> Arg {
    flag("json", "Emit machine-readable JSON")
}

fn read_only() -> Arg {
    flag("read-only", "Read state without reconciling or writing it")
}

fn no_reconcile() -> Arg {
    flag("no-reconcile", "Do not reconcile task state")
}

fn timeout() -> Arg {
    value(
        "timeout",
        "SECONDS",
        "Positive, finite operation timeout in seconds",
    )
    .allow_hyphen_values(true)
}

fn projects() -> Arg {
    many(
        "projects",
        "Project names or paths (defaults to the current project)",
    )
}

fn group(name: &'static str, about: &'static str) -> Command {
    Command::new(name).about(about).subcommand_required(true)
}

/// Builds the full clap schema for the `multiverse` binary: every
/// subcommand, its arguments, and their help text. Structure only — no
/// business-rule validation belongs here; that happens at the exit
/// boundary (see `role()`'s comment) or inside the command handlers.
pub fn command() -> Command {
    Command::new("multiverse")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Coordinates Claude, Codex, and Grok through isolated Herdr worktrees.")
        .subcommand_required(true)
        .arg(value("config", "PATH", "Use this configuration file").global(true))
        .subcommand(
            Command::new("dispatch")
                .about("Dispatch a scoped task to a worker; execution requires --yes")
                .arg(positional("path", true, "Project path"))
                .arg(
                    positional("task", false, "Task description")
                        .conflicts_with("from-revise")
                        .required_unless_present("from-revise"),
                )
                .arg(dry_run()).arg(yes())
                .arg(flag("force", "Override dispatch safeguards where permitted"))
                .arg(timeout())
                .arg(flag("wait", "Wait for the task to finish"))
                .arg(flag("wait-for-seat", "Wait for an eligible seat (does not take a value)"))
                .arg(value("wait-for-seat-seconds", "SECONDS", "Finite, non-negative seat wait limit").allow_hyphen_values(true))
                .arg(flag("no-queue", "Refuse at a fleet, project, own-queue, or seat cap, or a quota ceiling, instead of queuing ([queue] enabled)"))
                .arg(flag(
                    "covers-card",
                    "This lane covers every backlog card whose id appears in the title or goal; a merge closes those cards, except one that gained a note after the lane was linked, which is annotated and left open. Without the flag, a merge annotates each linked card and leaves it open. The same token in the title or goal also counts.",
                ))
                .arg(repeat(
                    "allow-production-host",
                    "NAME",
                    "Let this lane reach a host that its own project lists in production_hosts; repeatable. The brief names the host. A re-dispatch needs the flag again.",
                ))
                .arg(role())
                .arg(value("column", "COLUMN", "Task board column").value_parser(["Explore", "Execute", "Review"]))
                .arg(flag("full", "Include full context in the brief"))
                .arg(repeat("reviewing", "TASK_ID", "Lane to review; repeat for a batch review"))
                .arg(repeat("exclude-vendor", "VENDOR", "Vendor to exclude from selection; repeatable"))
                .arg(repeat(
                    "prefer",
                    "SEAT",
                    "Seat to try first when eligible; repeatable, ordered (overrides fleet preference)",
                ))
                .arg(repeat(
                    "commits",
                    "SHA",
                    "Exact commit to review, oldest first; repeatable. Only used with exactly one --reviewing id",
                ))
                .arg(value("title", "TITLE", "Task title"))
                .arg(repeat("input", "PATH", "Input file: copied for writers, read in place for readers; repeatable"))
                .arg(repeat("scope", "PATH", "Allowed write scope; repeatable"))
                .arg(value("into", "TASK_ID", "Adopt an existing lane"))
                .arg(
                    value(
                        "from-revise",
                        "TASK_ID",
                        "Re-dispatch a task from its original brief and revise sidecar",
                    )
                    .conflicts_with("task"),
                )
                .arg(no_reconcile()),
        )
        .subcommand(
            group("halt", "Control the fleet halt")
                .subcommand(Command::new("on").about("Halt new work").arg(value("reason", "TEXT", "Reason for halting").default_value("operator requested")))
                .subcommand(Command::new("off").about("Clear the fleet halt"))
                .subcommand(Command::new("status").about("Show fleet halt status")),
        )
        .subcommand(
            group("scratch", "Manage isolated scratch panes")
                .subcommand(Command::new("open").about("Open a scratch pane"))
                .subcommand(Command::new("read").about("Read scratch output").arg(positional("pane", false, "Scratch pane ID")))
                .subcommand(Command::new("close").about("Close a scratch pane").arg(positional("pane", false, "Scratch pane ID"))),
        )
        .subcommand(
            Command::new("start")
                .about("Start or focus Nexus for the current or selected projects")
                .arg(projects()).arg(flag("all", "Start all configured projects"))
                .arg(flag("reseed", "Reseed existing Nexus sessions"))
                .arg(flag("dashboard", "Open a dashboard watch pane")),
        )
        .subcommand(
            Command::new("down").about("Halt dispatch, ask each project's Nexus to wrap, then close its workspace")
                .arg(value("reason", "TEXT", "Reason recorded on the halt").default_value("operator requested"))
                .arg(
                    Arg::new("down-timeout")
                        .long("timeout")
                        .value_name("SECONDS")
                        .help("Seconds to wait for each project to wrap (0 means forever; default 1800)")
                        .allow_hyphen_values(true),
                )
                .arg(dry_run())
                .arg(flag(
                    "for-upgrade",
                    "Prepare the fleet for a host or binary upgrade (alias for `multiverse upgrade-prep`)",
                ))
                .arg(many("projects", "Project names (defaults to every configured project, including the hub)")),
        )
        .subcommand(
            Command::new("upgrade-prep")
                .about("Halt dispatch, wrap each open Nexus hub-last, and write the upgrade-resume manifest")
                .arg(value("reason", "TEXT", "Reason recorded on the halt").default_value("operator requested"))
                .arg(
                    Arg::new("upgrade-prep-timeout")
                        .long("timeout")
                        .value_name("SECONDS")
                        .help("Seconds to wait for each project to wrap (0 means forever; default 1800)")
                        .allow_hyphen_values(true),
                )
                .arg(dry_run())
                .arg(repeat("project", "NAME", "Project name to prepare; repeatable"))
                .arg(many("projects", "Project names (defaults to every configured project, including the hub)")),
        )
        .subcommand(
            Command::new("up").about("Start project Nexus sessions and clear a halt `down` set")
                .arg(
                    Arg::new("up-timeout")
                        .long("timeout")
                        .value_name("SECONDS")
                        .help("Seconds to wait for each pending project's bring-up (0 means forever; default 1800)")
                        .allow_hyphen_values(true),
                )
                .arg(dry_run())
                .arg(many("projects", "Project names (defaults to every configured project, including the hub)")),
        )
        .subcommand(
            Command::new("projects")
                .about("List or manage configured projects")
                .arg(flag("names", "Print only project names"))
                .subcommand(
                    Command::new("rename")
                        .about("Rename a registered project (and optionally move its repo directory)")
                        .after_help(CONFIG_EDIT_LINE_ENDINGS)
                        .arg(positional("old", true, "Current registered project name"))
                        .arg(positional("new", true, "New project name"))
                        .arg(value(
                            "path",
                            "NEW_DIR",
                            "Move the project directory to NEW_DIR and repair git worktrees",
                        ))
                        .arg(dry_run())
                        .arg(value(
                            "wait",
                            "DUR",
                            "Wait up to DUR (e.g. 30s, 5m) for running lanes to finish before renaming",
                        )),
                ),
        )
        .subcommand(
            Command::new("stop").about("Stop project sessions (all configured projects by default)")
                .arg(many("projects", "Project names (defaults to all configured projects)"))
                .arg(flag("force", "Stop even when an agent has a status other than idle or done, including unknown")),
        )
        .subcommand(
            Command::new("add").about("Register an existing project")
                .after_help(CONFIG_EDIT_LINE_ENDINGS)
                .arg(positional("path", true, "Project directory"))
                .arg(value("name", "NAME", "Configured project name"))
                .arg(value("seat", "SEAT", "Pin the project to this configured seat (writes seat = \"SEAT\")"))
                .arg(dry_run()),
        )
        .subcommand(
            Command::new("new").about("Create, register, and start a project")
                .after_help(CONFIG_EDIT_LINE_ENDINGS)
                .arg(positional("name", true, "New project name"))
                .arg(value("path", "PATH", "New project directory"))
                .arg(value("seat", "SEAT", "Pin the project to this configured seat (writes seat = \"SEAT\")"))
                .arg(yes()).arg(dry_run()),
        )
        .subcommand(
            Command::new("onboard")
                .about("Interactive first-run setup: write config, seats, chains, models, and the first project")
                .after_help(CONFIG_EDIT_LINE_ENDINGS)
                .arg(flag(
                    "non-interactive",
                    "Apply recommended defaults without prompting",
                ))
                .arg(dry_run())
                .arg(yes())
                .arg(value(
                    "project",
                    "PATH",
                    "Register this existing git repository as the first project",
                ))
                .arg(value("name", "NAME", "Configured name for --project"))
                .arg(flag(
                    "start",
                    "After adding the first project, run multiverse start",
                )),
        )
        .subcommand(tasks())
        .subcommand(board())
        .subcommand(
            Command::new("council").about("Ask Council; execution requires --yes")
                .arg(positional("path", true, "Project path"))
                .arg(positional("question", true, "Question for Council"))
                .arg(dry_run()).arg(yes()).arg(timeout()),
        )
        .subcommand(accounts())
        .subcommand(
            Command::new("seat").about("Inspect an account seat")
                .subcommand(Command::new("show").about("Show seat state").arg(positional("seat", true, "Seat name")).arg(json())),
        )
        .subcommand(
            Command::new("worktrees").about("Inspect, prune, rescue, restore, or merge task worktrees")
                .arg(positional("path", true, "Project path"))
                .arg(flag("prune", "Show which finished lanes, branches and ignored files would go; removes them only with --yes").conflicts_with("rescue"))
                // Named one by one: clap drops an unmet `requires` when the
                // required option conflicts with one that is present, so
                // `--rescue --lane X` would otherwise rescue every lane.
                .arg(repeat("lane", "TASK_ID", "With --prune, look at only this lane (repeatable); every guard still applies, and an id with no worktree here removes nothing").requires("prune").conflicts_with_all(["rescue", "restore", "merge"]))
                .arg(flag("rescue", "Rescue worktrees").conflicts_with("prune"))
                .arg(flag("force", "Override permitted prune guards; needs --yes to remove anything"))
                .arg(flag("yes", "With --prune, remove what the plan lists, ignored files included"))
                .arg(flag("dry-run", "Show the plan without performing the operation; wins over --yes"))
                .arg(flag("deep", "Inspect deeper worktree history"))
                .arg(value("restore", "TASK_ID", "Restore an archived lane branch"))
                .arg(value("merge", "TASK_ID", "Scan a lane for secrets, then merge it into this checkout; refuses on a finding or a missing required scanner").conflicts_with("prune").conflicts_with("rescue")),
        )
        .subcommand(
            Command::new("check").about("Report readiness (exit 0 ready, 1 unreadable admission store with path reported, 3 needs configuration)")
                .arg(flag("dispatch-only", "Check only dispatch readiness"))
                .arg(no_reconcile()).arg(read_only())
                .arg(flag("verbose", "Include review policy, prunable lanes, stale seeds, and scratch advisory scans")),
        )
        .subcommand(Command::new("doctor").about("Check installation prerequisites (exit 0 pass, 1 fail)"))
        .subcommand(
            Command::new("import-python")
                .about("Copy a Python install's config and fleet state into this install's config/state directories (copies only; never moves or deletes the source)")
                .arg(value("from", "DIR", "Source directory to copy from (default: $HOME/.config/multiverse)"))
                .arg(dry_run())
                .arg(flag("force", "Overwrite an existing destination file")),
        )
        .subcommand(Command::new("presence").about("Report operator presence (exit 2 if unknown)").arg(json()))
        .subcommand(Command::new("health").about("Report fleet health").arg(json()))
        .subcommand(
            Command::new("status").about("Read or atomically write the versioned fleet status feed")
                .arg(json())
                .arg(flag("write", "Write <state>/status/status.json atomically (mode 0600)"))
                .arg(value("trigger", "SOURCE", "Snapshot producer trigger")
                    .value_parser(["command", "event", "tick", "timer"])
                    .requires("write").hide(true))
                .arg(value("interval-seconds", "N", "Periodic producer's interval, recorded as producer.interval_s")
                    .value_parser(clap::value_parser!(u32).range(1..))
                    .requires("write").hide(true)),
        )
        .subcommand(Command::new("review-policy").about("Show effective review policy").arg(value("lane", "TASK_ID", "Resolve policy for this lane")))
        .subcommand(
            Command::new("sweep").about("Inspect and maintain fleet state")
                .arg(dry_run()).arg(flag("tick", "Run one maintenance tick; skip agents waiting at a menu"))
                .arg(flag("stale-only", "Process only stale tasks"))
                .arg(flag("verbose", "Include detailed diagnostics")),
        )
        .subcommand(
            group("timer", if cfg!(windows) {
                "Opt-in host timer (Task Scheduler) that runs `sweep --tick` outside any Nexus"
            } else {
                "Opt-in host timer (launchd or systemd --user) that runs `sweep --tick` outside any Nexus"
            })
                .subcommand(
                    Command::new("install").about("Write and load the host timer; --dry-run prints the files and commands and writes nothing")
                        .arg(
                            value("interval-minutes", "N", "Minutes between ticks, 1-1440")
                                .value_parser(clap::value_parser!(u32).range(1..=1440))
                                .default_value("60"),
                        )
                        .arg(
                            value("status-interval-seconds", "N", if cfg!(windows) {
                                "Also install a second job running `status --write --trigger timer` every N seconds, 60-3600"
                            } else {
                                "Also install a second job running `status --write --trigger timer` every N seconds, 10-3600"
                            })
                                .value_parser(clap::value_parser!(u32).range(10..=3600)),
                        )
                        .arg(dry_run()),
                )
                .subcommand(Command::new("uninstall").about("Unload the host timer and remove exactly the files install wrote").arg(dry_run()))
                .subcommand(
                    Command::new("refresh").about(if cfg!(windows) {
                        "Register the installed tasks again from their files, then start them; --dry-run prints the commands and runs nothing"
                    } else {
                        "Re-bootstrap installed host timers after an upgrade (macOS launchd LWCR) then kickstart; --dry-run prints the commands and runs nothing"
                    })
                        .arg(dry_run()),
                )
                .subcommand(Command::new("status").about("Report whether the host timer is installed and loaded, and its last run"))
                .subcommands(timer_run_job()),
        )
        .subcommand(
            Command::new("notify").about("Queue, flush or check operator notifications")
                .arg(value("project", "PROJECT", "Source project"))
                .arg(value("title", "TITLE", "Notification title"))
                .arg(value("message", "TEXT", "Notification message"))
                .arg(value("priority", "PRIORITY", "Delivery priority").value_parser(["low", "default", "high", "urgent"]).default_value("default"))
                .arg(repeat(
                    "tag",
                    "TAG",
                    "An ntfy tag; repeat for more than one",
                ))
                .arg(flag("flush", "Flush queued notifications"))
                .arg(
                    flag("check", "Read-only: list the messages ntfy holds for the topic and the number left today")
                        .conflicts_with_all([
                            "flush",
                            "project",
                            "title",
                            "message",
                            "tag",
                            "episode-key",
                            "episode-state",
                        ]),
                )
                .arg(value("episode-key", "KEY", "Deduplication episode key"))
                .arg(value(
                    "episode-state",
                    "PATH",
                    "JSON file holding --episode-key's {first_seen, alerted} entry; requires --episode-key",
                )),
        )
        .subcommand(
            Command::new("inspect").about("Inspect project context")
                .arg(positional("paths", true, "Paths to inspect (one or two)").num_args(1..))
                .arg(value("reason", "TEXT", "Reason for inspection").required(true))
                .arg(value(
                    "lines",
                    "START:END",
                    "Line range START:END, N, or N-M (exactly one of --lines/--match)",
                ))
                .arg(value("match", "TEXT", "Show lines containing this text (exactly one of --lines/--match)"))
                .group(ArgGroup::new("selector").args(["lines", "match"]).required(true)),
        )
        .subcommand(Command::new("result").about("Read a task result").arg(positional("task_id", true, "Task ID")))
        .subcommand(activity())
        .subcommand(backlog())
        .subcommand(
            group("directives", "Manage standing project directives")
                .subcommand(Command::new("set").about("Set a directive")
                    .arg(projects()).arg(value("body", "TEXT", "Directive body").required(true))
                    .arg(value("until", "TIMESTAMP", "Directive expiration time")))
                .subcommand(Command::new("show").about("Show project directives").arg(projects())),
        )
        .subcommand(Command::new("workers").about("List worker sessions; auto-reconciles unrecorded outcomes unless --read-only")
            .after_help("A failed or malformed Herdr `agent list` reply renders unknown (`?`) counts, never zero.")
            .arg(json()).arg(read_only()))
        .subcommand(
            Command::new("pickers")
                .about("List panes with an open picker, or the open decisions; focus a pane or pass an answer on")
                .after_help("Read-only, except --pass-on. Lists Herdr-blocked panes and panes whose visible tail is an AskUserQuestion / menu footer, including done+menu. --focus N (1-based) or --focus PANE runs herdr agent focus only — it never sends keystrokes, never dismisses the picker, and never calls agent prompt. --watch is not implemented yet.\n\n--decisions lists every project's asked backlog cards, oldest first, instead of panes: open, waiting (answered on the local page, and the hub has not passed the answer on), sent, recorded (the project recorded an answer itself), or void (the card changed after the answer from the local page, or its record is damaged; answer in the hub's pane). It only lists them; `web` takes answers to ordinary questions, and the hub's pane takes all.\n\n--pass-on CARD sends the answer that waits on CARD to the card's project, once, and prints what it sent. Only the hub's own claimed session may run it.")
                .arg(json())
                .arg(
                    value(
                        "focus",
                        "N|PANE",
                        "Focus picker N (1-based) or this pane id; never types into the pane",
                    )
                    .conflicts_with("json"),
                )
                .arg(
                    flag("decisions", "List open decision cards instead of pickers")
                        .conflicts_with("focus"),
                )
                .arg(
                    value(
                        "pass-on",
                        "CARD",
                        "Send the local page's answer on this card to its project; hub session only",
                    )
                    .conflicts_with_all(["focus", "decisions", "json"]),
                ),
        )
        .subcommand(
            Command::new("web")
                .about("Show the open decision cards on a local web page and answer ordinary ones")
                .after_help("The page shows the same cards as `pickers --decisions`. A question filed with `backlog ask --ordinary` has a button per option; one click records the answer on the card and leaves a notice for the hub, which passes it on. Every other question, and every one that mentions deleting, spending, credentials, production, a release, publishing or force, is only shown: answer it in the hub pane. An answer is recorded as `answered on the local page`. It does not prove that a person gave it and never approves a delete, spending, credentials, production or a release.\n\nThe page takes answers for 8 hours after the link was used. It only shows the cards when an agent started it (a dispatched lane, or a Herdr pane that lists an agent or cannot be checked) and under MULTIVERSE_READ_ONLY=1.\n\nRuns in the foreground until Ctrl-C, or until nobody used the page for 15 minutes. It listens on 127.0.0.1 only, on a new port at each start, and opens the browser itself. It prints the link instead with --no-open, over ssh or without a display, and as well when no browser used it within 10 seconds. The link works once, within 2 minutes. Other websites, other machines and other accounts cannot read or answer the cards. A program that runs as you can. macOS and Linux; not tested on WSL.")
                .arg(flag("no-open", "Print the link instead of opening a browser")),
        )
        .subcommand(queue())
        .subcommand(heavy())
        .subcommand(grant())
        .subcommand(plugin())
        .subcommand(
            group("config", "Manage the configuration file")
                .subcommand(
                    Command::new("migrate")
                        .about("Rewrite retired role keys to their current names in place")
                        .after_help("--backup is required to write; without it (and without --dry-run) the command exits 1. Before the first write, every changed config, project roster, and backup path is preflighted; symlinks, file modes, and CRLF/LF endings are preserved, and a changed file mixing CRLF and LF exits 3. A reported write error triggers a rollback attempt. There is no transaction journal: a crash between files can leave a partial migration, recovered from that run's backups (docs/configuration.md, Migrations).")
                        .arg(dry_run())
                        .arg(flag(
                            "backup",
                            "Required to write: back up each changed file with a timestamp, then migrate it in place",
                        )),
                ),
        )
        .subcommands(only_on_this_system())
}

#[cfg(windows)]
fn only_on_this_system() -> [Command; 1] {
    [lane_run()]
}

#[cfg(not(windows))]
fn only_on_this_system() -> [Command; 0] {
    []
}

/// What a pane runs on Windows. Hidden, because dispatch starts it and people do
/// not.
#[cfg(windows)]
fn lane_run() -> Command {
    Command::new(mv_engine::runner::LANE_RUN)
        .hide(true)
        .about("Start the program of a lane in this pane; for dispatch, not for direct use")
        .after_help("Takes no argument. MV_LANE_FILE names the private launch file. Everything the program starts ends with this command, and the exit code is the program's own. It exits 1 with a message when nothing was started.")
}

/// What a task of Task Scheduler runs. Hidden, because `timer install` writes it
/// into the task and people do not type it.
#[cfg(windows)]
fn timer_run_job() -> [Command; 1] {
    [Command::new("run-job")
        .hide(true)
        .about("Run one job of the host timer; for Task Scheduler, not for direct use")
        .after_help("Reads <job>.json in the current folder, which must be a private file, and starts the job it describes without a window. Output goes to the log that the file names. The exit code is that of the job.")
        .arg(
            positional("job", true, "Which job to run")
                .value_parser(["sweep-tick", "status-write"]),
        )]
}

#[cfg(not(windows))]
fn timer_run_job() -> [Command; 0] {
    []
}

/// `queue` defaults to list when no verb is given, matching `accounts`.
fn queue() -> Command {
    Command::new("queue")
        .about("List or cancel tickets in the fleet dispatch queue")
        .arg(json())
        .subcommand(
            Command::new("list")
                .about("List waiting tickets (the default)")
                .arg(json()),
        )
        .subcommand(
            Command::new("cancel")
                .about("Remove a waiting ticket; the task id must be exact")
                .arg(positional("task", true, "Exact task id")),
        )
}

/// What the Herdr plugin manifest will start instead of the shell scripts.
/// Hidden, because Herdr calls it and people do not.
fn plugin() -> Command {
    group("plugin", "Commands for the Herdr plugin manifest, not for direct use")
        .hide(true)
        .after_help("Each command except open uses the configuration in HERDR_PLUGIN_CONFIG_DIR and the state in HERDR_PLUGIN_STATE_DIR. When one of them is missing or not absolute it exits 3; pane reports that and still leaves a shell.")
        .subcommand(
            Command::new("action")
                .about("Run one multiverse command with the plugin's configuration and state; read-only unless it is start or import-python")
                .arg(
                    Arg::new("words")
                        .value_name("WORD")
                        .num_args(0..)
                        .trailing_var_arg(true)
                        .allow_hyphen_values(true)
                        .value_parser(clap::value_parser!(std::ffi::OsString))
                        .help("The command and its arguments, passed on unchanged"),
                ),
        )
        .subcommand(
            Command::new("inspect-task")
                .about("Show the task of the pane in HERDR_PLUGIN_CONTEXT_JSON; read-only"),
        )
        .subcommand(
            Command::new("reclaim-preview")
                .about("Preview reclaimable panes of every configured project; closes nothing"),
        )
        .subcommand(
            Command::new("event")
                .about("Record the outcome of the task whose pane an event names, if its status file has one")
                .after_help("For the events pane.agent_status_changed and pane.exited. Looks for the pane in HERDR_PLUGIN_EVENT_JSON, HERDR_PANE_ID and HERDR_PLUGIN_CONTEXT_JSON. When the status file of its task holds an outcome that is not recorded yet, it runs tasks --reconcile for that project and then status --write --trigger event; the first of the two that fails gives the exit code. In every other case it prints nothing and exits 0, also without a config.toml. A second event for the same task within 5 seconds does nothing; MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS changes that time, and 0 turns it off."),
        )
        .subcommand(
            Command::new("open")
                .about("Focus a pane of the plugin, or open it if it is not open")
                .after_help("Needs no configuration. Takes the pane in the workspace HERDR_WORKSPACE_ID first, then one in any other. Gives `herdr pane list` 30 seconds, and exits 1 when that fails; otherwise the output and the exit code are Herdr's own.")
                .arg(plugin_pane()),
        )
        .subcommand(
            Command::new("pane")
                .about("Print the report of a pane once, then leave an interactive shell in it")
                .after_help("dashboard prints the board of all projects. pickers prints the open pickers; at a terminal it adds the open decisions and asks which picker to focus. The shell is SHELL, or /bin/sh when that cannot be run, and gets none of the variables set for the report. Not on Windows yet.")
                .arg(plugin_pane()),
        )
}

fn plugin_pane() -> Arg {
    positional("pane", true, "Which pane of the plugin")
        .value_name("PANE")
        .value_parser(mv_engine::plugin::Pane::ALL.map(mv_engine::plugin::Pane::entrypoint))
}

fn heavy() -> Command {
    group("heavy", "Serialize heavy commands through FIFO job slots")
        .subcommand(Command::new("suite")
            .about("Run this project's registered trusted remote suite; off by default, opt-in only through a heavy.suites entry; accepts no arguments")
            // Collect suffixes only to give the broker its exact usage refusal.
            // The raw argv gate runs before any config load or process spawn.
            // Plain --help is answered by clap, also before any config load.
            .arg(Arg::new("rejected-suite-args").num_args(0..).trailing_var_arg(true)
                .hide(true).help("Not accepted; any argument is refused")
                .allow_hyphen_values(true).value_parser(clap::value_parser!(std::ffi::OsString))))
        .subcommand(Command::new("suite-serve")
            .about("Outside any lane: serve one pending registered-suite request from a Codex lane, then exit")
            .after_help("Takes no options. Runs only as the main process of the fixed host job that `heavy suite-service install` defines; the service manager must report this executable and exactly `--config <path> heavy suite-serve` from the operator's definition file. Never from a lane. Re-validates the lane as a registered worktree on multiverse/<task>, runs only the project's registered main-checkout script through the remote FIFO pool, and returns sanitized output and the exit code to the waiting lane broker. Prints `no pending registered suite request` and exits 0 when there is nothing to serve."))
        .subcommand(group("suite-service", "Print, install or remove the fixed host job that runs suite-serve; nothing changes without --yes")
            .after_help("Operator-only, never from a lane. macOS writes ~/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist and loads it in gui/<uid> with launchctl bootstrap; Linux writes multiverse-heavy-suite.service and multiverse-heavy-suite.timer under ~/.config/systemd/user and enables the timer. The job runs this canonical executable with --config <canonical config> heavy suite-serve from / every 60 seconds. Without --yes, install and uninstall print the exact files and commands and change nothing. Uninstall removes only files install generated.")
            .subcommand(Command::new("install")
                .about("Print the job definition; write and load it only with --yes")
                .arg(flag("yes", "Write the definition and load it with the service manager")))
            .subcommand(Command::new("uninstall")
                .about("Print what would be removed; unload and remove it only with --yes")
                .arg(flag("yes", "Unload the job and remove the generated definition")))
            .subcommand(Command::new("status")
                .about("Show the definition and what the service manager reports; read-only")))
        .subcommand(Command::new("suite-rule")
            .about("Print the exact Codex broker rule; install only with --install --yes")
            .arg(flag("install", "Install the generated rule in the selected Codex home"))
            .arg(flag("yes", "Confirm rule installation"))
            .arg(value("codex-home", "PATH", "Operator-selected CODEX_HOME (default active CODEX_HOME)"))
            .arg(value("codex-bin", "PATH", "Codex executable used for execpolicy check (default codex)")))
        .subcommand(Command::new("run")
            .about("Hold a slot until the wrapped command and its inheriting descendants exit")
            .after_help("Use the slot for targeted checks as well as full suites. Run long waits in the background and wait for that job. Busy/timeout exits 1, usage exits 2, configuration exits 3; child exit codes pass through (signals: 128+n). Descendants that daemonize retain the slot until they exit. State must be on a local filesystem. [heavy]: local_slots=0..=8 (default 1), build_host=SSH alias, remote_slots=0..=8 (default 1), per_project_held=0..=8 (default 1), per_project_waiting=0..=8 (default 1), host_lock=absolute path (default off), default_wait=30m, local_min_free=positive 1024-based size such as 20G (default off), remote_max_runtime=positive duration such as 2h (default off), remote_probe=true|false (default false), remote_max_load=positive whole number such as 48 (default off). Only the local pool honours local_min_free: below the floor a waiter keeps its FIFO position without taking a slot. With --pool remote (or --pool auto when build_host is set), the wrapper admits against the remote pool and exports MULTIVERSE_HEAVY_HOST=<alias> to the child without opening an SSH session for it. When remote_max_load is set, a remote waiter whose turn it is first reads the build host's 5-minute load over a short ssh command bounded by the time left in --wait (and not started once that budget is zero); above the limit, or when the load cannot be read, it keeps its FIFO position without taking a slot and reads again every 15s until the load drops or --wait expires. When remote_max_runtime is set, an admitted remote run that exceeds it is sent TERM then KILL after a 5s grace and exits 1, naming the bound and elapsed time. When remote_probe is true, the wrapper runs ssh -G <alias> (prints config, never connects) and TCP-connects to the resolved host:port with a 3s timeout before enqueueing; failure exits 1 with build_host <alias> unreachable (<host>:<port>: <error>) and takes no slot. Project caps apply separately per pool to runs from configured project roots, including lanes and Nexus runs; other working directories are uncapped. Raise caps temporarily with multiverse heavy grant <project> --slots N --for DURATION (at most 24h).")
            .arg(value("pool", "POOL", "Pool to admit against; auto selects remote when configured").value_parser(["local", "remote", "auto"]).default_value("local"))
            .arg(value("task", "ID", "Optional task ID for status attribution"))
            .arg(value("label", "TEXT", "Short display label; redacted before storing"))
            .arg(value("wait", "DURATION", "Maximum queue wait, e.g. 30m or 1h30m (default [heavy] default_wait)").conflicts_with("no-wait"))
            .arg(flag("no-wait", "Refuse immediately if the slot is busy (exit 1)"))
            .arg(Arg::new("command").value_name("CMD").required(true).num_args(1..).last(true).value_parser(clap::value_parser!(std::ffi::OsString)).help("Command and arguments after --; default label uses only executable and first non-flag argument")))
        .subcommand(Command::new("grant")
            .about("Temporarily add per-project held and waiting slots; replacements affect both pools")
            .arg(positional("project", true, "Configured project name"))
            .arg(value("slots", "N", "Extra held and waiting slots (1..=8); 0 revokes")
                .required_unless_present("revoke").conflicts_with("revoke")
                .value_parser(clap::value_parser!(u32).range(0..=8)))
            .arg(value("pool", "POOL", "Pool receiving extra slots").value_parser(["local", "remote", "all"]).default_value("all"))
            .arg(value("for", "DURATION", "Grant lifetime, positive and at most 24h; required unless revoking"))
            .arg(flag("revoke", "Remove the project's grant").conflicts_with("for")))
        .subcommand(Command::new("status")
            .about("Read holder, waiter, per-project count and grant snapshots")
            .after_help("Queue snapshots are lock-free and may be stale immediately. A read-only lock probe can delay an admission attempt by one poll interval. Expired grants are removed under the queue mutex when seen.")
            .arg(json())
            .arg(value("pool", "POOL", "Restrict status to one pool").value_parser(["local", "remote"])))
}

/// `grant`: reserve fleet lanes for one project. `--list`, `--revoke`, and
/// `--notify` are separate modes; the create-only flags conflict with all
/// three. Values are validated in `commands::grant`, not here.
fn grant() -> Command {
    const CREATE_ONLY: [&str; 7] = ["lanes", "seat", "for", "role", "reason", "card", "brief"];
    Command::new("grant")
        .about("Reserve fleet lanes for a project and tell its Nexus; --list, --revoke, or --notify manage grants")
        .arg(
            positional("project", false, "Project name or path (with --list, only that project's grants)")
                .required_unless_present_any(["list", "revoke", "notify"]),
        )
        .arg(value("lanes", "N", "Lanes to reserve, a positive whole number (default 1)").allow_hyphen_values(true))
        .arg(value("seat", "SEAT", "Only dispatches on this seat may use the grant"))
        .arg(value("for", "DURATION", "How long the grant lasts, e.g. 30m, 2h, 1h30m, 1d (default 2h, at most 30d)").allow_hyphen_values(true))
        .arg(role())
        .arg(value("reason", "TEXT", "Why the lanes are granted (redacted before it is stored)"))
        .arg(value("card", "CARD_ID", "Open backlog card ID (or unique prefix) to name in the grant notice"))
        .arg(value("brief", "PATH", "Brief path to name in the grant notice"))
        .arg(
            flag("list", "List grants without changing them")
                .conflicts_with_all(CREATE_ONLY)
                .conflicts_with_all(["revoke", "notify"]),
        )
        .arg(
            value("revoke", "GRANT_ID", "Revoke a grant, releasing its unused lanes; running workers are not stopped")
                .conflicts_with_all(CREATE_ONLY)
                .conflicts_with_all(["project", "notify"]),
        )
        .arg(
            value("notify", "GRANT_ID", "Send a grant's pending notices, or retry a failed one once")
                .conflicts_with_all(CREATE_ONLY)
                .conflicts_with("project"),
        )
}

fn tasks() -> Command {
    Command::new("tasks")
        .about("Inspect or update project tasks")
        .arg(projects())
        .arg(flag("reconcile", "Reconcile task state").conflicts_with("no-reconcile"))
        .arg(no_reconcile())
        .arg(read_only())
        .arg(
            value(
                "for-pane",
                "PANE_OR_AGENT",
                "Read-only task details for an exact pane ID or agent name",
            )
            .conflicts_with_all([
                "projects",
                "acknowledged",
                "reconcile",
                "close-stranded",
                "reclaimable",
                "supersede",
                "acknowledge",
                "task",
                "yes",
            ]),
        )
        .arg(value("task", "TASK_ID", "Select one task"))
        .arg(
            flag(
                "acknowledged",
                "List only the acknowledged outcomes the board counts (read-only)",
            )
            .conflicts_with_all([
                "reconcile",
                "close-stranded",
                "reclaimable",
                "supersede",
                "acknowledge",
            ]),
        )
        .arg(flag("close-stranded", "Close stranded tasks"))
        .arg(flag("reclaimable", "Show reclaimable tasks"))
        .arg(value("supersede", "TASK_ID", "Task to supersede"))
        .arg(
            value(
                "supersedes",
                "ORDINAL",
                "The target outcome record's 1-based routing-log line ordinal",
            )
            .value_parser(clap::value_parser!(i64)),
        )
        .arg(value("status", "STATUS", "--supersede's corrected status"))
        .arg(value(
            "state",
            "STATE",
            "--supersede's corrected outcome state label",
        ))
        .arg(value(
            "reason",
            "TEXT",
            "--supersede's evidence for the correction",
        ))
        .arg(
            value(
                "revisions",
                "N",
                "--supersede's revision count to record on the correction",
            )
            .value_parser(clap::value_parser!(i64))
            .default_value("0"),
        )
        .arg(value("acknowledge", "TASK_ID", "Task to acknowledge"))
        .arg(
            value(
                "acknowledges",
                "ORDINAL",
                "The target outcome record's 1-based routing-log line ordinal",
            )
            .value_parser(clap::value_parser!(i64)),
        )
        .arg(yes())
}

/// `--watch [SECONDS]`: omitted flag is off; bare `--watch` uses `[board].refresh_seconds`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum WatchArg {
    FromConfig,
    Seconds(f64),
}

fn parse_watch_arg(value: &str) -> Result<WatchArg, String> {
    if value == "__from_config__" {
        return Ok(WatchArg::FromConfig);
    }
    let seconds: f64 = value
        .parse()
        .map_err(|_| format!("--watch: not a number: {value:?}"))?;
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err(format!(
            "--watch must be a finite, positive number of seconds, got {value:?}"
        ));
    }
    Ok(WatchArg::Seconds(seconds))
}

/// `--limit {auto,N}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BoardLimitArg {
    Auto,
    Count(u32),
}

fn parse_board_limit(value: &str) -> Result<BoardLimitArg, String> {
    if value == "auto" {
        return Ok(BoardLimitArg::Auto);
    }
    value
        .parse::<u32>()
        .map(BoardLimitArg::Count)
        .map_err(|_| format!("--limit must be 'auto' or an integer, got {value:?}"))
}

fn board() -> Command {
    Command::new("board")
        .about("Show the task board")
        .after_help("A failed or malformed Herdr `agent list` reply shows a \"herdr unavailable\" banner with the reason, renders recorded state unchanged, and skips reconciliation.")
        .arg(projects())
        .arg(flag("all", "Show all projects"))
        .arg(flag("here", "Show the current project"))
        .arg(flag("active", "Show active work"))
        .arg(flag("by-project", "Group cards by project"))
        .arg(
            repeat(
                "status",
                "{blocked,in-progress,backlog}",
                "Show only this column; repeatable. A single selected column uses the full width",
            )
            .value_parser(["blocked", "in-progress", "backlog"]),
        )
        .arg(
            value("limit", "{auto,N}", "Cards shown per column before '+N more' (default auto)")
                .value_parser(parse_board_limit)
                .default_value("auto"),
        )
        .arg(
            value(
                "color",
                "{always,auto,never}",
                "When to emit ANSI color (default auto: only a confirmed color terminal, including a Herdr pane)",
            )
            .value_parser(["always", "auto", "never"])
            .default_value("auto"),
        )
        .arg(flag("no-color", "Disable ANSI color (same as --color never)"))
        .arg(
            value(
                "cards-per-row",
                "{auto,1,2}",
                "Cards placed side by side within a column (default auto)",
            )
            .value_parser(["auto", "1", "2"])
            .default_value("auto"),
        )
        .arg(no_reconcile())
        .arg(read_only())
        .arg(
            value(
                "watch",
                "SECONDS",
                "Redraw in place until q or Ctrl-C; omitted value uses [board].refresh_seconds (default 300s)",
            )
            .num_args(0..=1)
            .default_missing_value("__from_config__")
            .value_parser(parse_watch_arg),
        )
}

fn accounts() -> Command {
    // A bare `accounts` invocation lists seats, so its subcommand is optional.
    Command::new("accounts")
        .about("List accounts or manage seat availability")
        .subcommand(
            Command::new("trip")
                .about("Trip a pool breaker")
                .arg(positional("pool", true, "Pool name"))
                .arg(
                    value("kind", "KIND", "Breaker kind")
                        .value_parser(["rolling", "weekly", "budget"])
                        .default_value("rolling"),
                )
                .arg(value("until", "TIMESTAMP", "Breaker expiration")),
        )
        .subcommand(
            Command::new("reset")
                .about("Reset a pool breaker")
                .arg(positional("pool", true, "Pool name")),
        )
        .subcommand(
            Command::new("limit")
                .about("Set a seat capacity limit")
                .arg(positional("seat", true, "Seat name"))
                .arg(
                    positional("cap", false, "Capacity limit")
                        .value_parser(clap::value_parser!(u32))
                        .required_unless_present("off"),
                )
                .arg(flag("off", "Clear the capacity limit")),
        )
        .subcommand(
            Command::new("usage")
                .about("Show account usage")
                .arg(value(
                    "detail",
                    "ACCOUNT",
                    "Per-day and per-project usage tables for one account",
                ))
                .arg(json()),
        )
        .subcommand(
            Command::new("lend")
                .about("Set interactive seat lending")
                .arg(positional("seat", true, "Seat name"))
                .arg(positional("state", true, "Lending state")),
        )
        .subcommand(
            Command::new("prefer")
                .about("Set the preferred seat")
                .arg(
                    positional("seat", false, "Seat name(s) in preference order")
                        .num_args(1..)
                        .required_unless_present("clear")
                        .conflicts_with("clear"),
                )
                .arg(flag("clear", "Clear the preferred seat")),
        )
        .subcommand(
            Command::new("statusline")
                .about("Install or remove a claude seat's usage statusLine")
                .arg(value(
                    "install",
                    "ACCOUNT",
                    "Set statusLine in the seat's settings.json to report its usage",
                ))
                .arg(value(
                    "uninstall",
                    "ACCOUNT",
                    "Remove the usage statusLine from the seat's settings.json",
                ))
                .arg(flag(
                    "dry-run",
                    "Print the settings.json diff; write nothing",
                ))
                .arg(flag(
                    "force",
                    "Replace or remove a statusLine Multiverse did not write",
                ))
                // The command the install writes: Claude Code runs it with
                // statusLine JSON on stdin. Not for people to type.
                .arg(value("emit", "POOL", "Read statusLine stdin for POOL").hide(true))
                .arg(
                    value("state-dir", "DIR", "Where --emit writes its sidecar")
                        .hide(true)
                        .requires("emit"),
                )
                .group(
                    ArgGroup::new("statusline-mode")
                        .args(["install", "uninstall", "emit"])
                        .required(true),
                ),
        )
}

fn activity() -> Command {
    group("activity", "Send messages and inspect task activity")
        .subcommand(
            Command::new("send")
                .about("Send a project message")
                .arg(positional("project", true, "Recipient project"))
                .arg(positional("message", true, "Message body"))
                .arg(value("id", "ID", "Message ID"))
                .arg(flag("ask", "Request a reply"))
                .arg(value("re", "SEQ", "Sequence being replied to"))
                .arg(flag("not-a-reply", "Send without reply semantics")),
        )
        .subcommand(
            Command::new("reply")
                .about("Reply to a message")
                .arg(positional("seq", true, "Message sequence or Project#SEQ"))
                .arg(positional("message", true, "Reply body"))
                .arg(value("id", "ID", "Reply ID")),
        )
        .subcommand(
            Command::new("close")
                .about("Close a message thread")
                .arg(positional("seq", true, "Message sequence or Project#SEQ"))
                .arg(value("reason", "TEXT", "Reason for closing").required(true)),
        )
        .subcommand(
            Command::new("show")
                .about("Print one message in full, read-only")
                .arg(json())
                .arg(positional("seq", true, "Message sequence or Project#SEQ")),
        )
        .subcommand(
            Command::new("broadcast")
                .about("Broadcast a message")
                .arg(positional("message", true, "Message body"))
                .arg(value("id", "ID", "Message ID"))
                .arg(flag("ask", "Request a reply from each recipient")),
        )
        .subcommand(
            Command::new("nudge")
                .about("Nudge project coordinators")
                .arg(projects()),
        )
        .subcommand(
            Command::new("inbox")
                .about("Read the activity inbox")
                .arg(json())
                .arg(
                    flag("peek", "Read without advancing the cursor")
                        .conflicts_with("replay-since")
                        .conflicts_with("replay-last"),
                )
                .arg(flag("as-nexus", "Authorize acknowledging as the Nexus"))
                .arg(value("limit", "N", "Maximum messages").value_parser(clap::value_parser!(u32)))
                .arg(
                    value(
                        "replay-since",
                        "SEQ",
                        "Re-show every message from this event forward, without acknowledging",
                    )
                    .value_parser(clap::value_parser!(u64))
                    .conflicts_with("replay-last")
                    .conflicts_with("peek"),
                )
                .arg(
                    value(
                        "replay-last",
                        "N",
                        "Re-show the last N messages, without acknowledging",
                    )
                    .value_parser(clap::value_parser!(u32))
                    .conflicts_with("replay-since")
                    .conflicts_with("peek"),
                ),
        )
        .subcommand(
            Command::new("update")
                .about("Update card progress")
                .arg(positional("card", true, "Card ID"))
                .arg(
                    value("phase", "PHASE", "Current work phase")
                        .required(true)
                        .value_parser(["working", "finding", "wait"]),
                )
                .arg(value("note", "TEXT", "Progress note")),
        )
}

/// Shared `after_help` for the backlog commands that write a `--role`.
const BACKLOG_ROLE_HELP: &str = "--role takes a current worker role name; a retired role name is rejected before anything is written, naming its replacement.";

fn backlog() -> Command {
    group("backlog", "Manage durable project backlog cards")
        .subcommand(
            Command::new("add")
                .about("Add a backlog card")
                .after_help(BACKLOG_ROLE_HELP)
                .arg(positional("title", true, "Card title").num_args(1..))
                .arg(value("why", "TEXT", "Evidence and cost of the issue"))
                .arg(value("due", "DATE", "Due date"))
                .arg(value(
                    "source",
                    "SOURCE",
                    "Source reference (e.g. PROJECT#SEQ)",
                ))
                .arg(role())
                .arg(value("priority", "PRIORITY", "Card priority")),
        )
        .subcommand(
            Command::new("list")
                .about("List backlog cards")
                .arg(projects())
                .arg(
                    flag(
                        "open",
                        "Show unfinished items (open and asked); this is the default",
                    )
                    .conflicts_with("done")
                    .conflicts_with("all"),
                )
                .arg(
                    flag("done", "Show only items that are closed")
                        .conflicts_with("open")
                        .conflicts_with("all"),
                )
                .arg(
                    flag("all", "Show both open and closed items")
                        .conflicts_with("open")
                        .conflicts_with("done"),
                ),
        )
        .subcommand(
            Command::new("done")
                .about("Complete a backlog card")
                .arg(positional("item", true, "Card ID"))
                .arg(overflow())
                .arg(value("evidence", "TEXT", "Completion evidence")),
        )
        .subcommand(
            Command::new("reopen")
                .about("Reopen a backlog card")
                .arg(positional("item", true, "Card ID"))
                .arg(overflow()),
        )
        .subcommand(
            Command::new("annotate")
                .about("Annotate a backlog card")
                .arg(positional("item", true, "Card ID"))
                .arg(overflow())
                .arg(value("note", "TEXT", "Annotation").required(true)),
        )
        .subcommand(
            Command::new("reprioritize")
                .about("Change card priority")
                .arg(positional("item", true, "Card ID"))
                .arg(overflow())
                .arg(value("priority", "PRIORITY", "New priority").required(true)),
        )
        .subcommand(
            Command::new("retitle")
                .about("Change card title")
                .arg(positional("item", true, "Card ID"))
                .arg(positional("title", true, "New card title").num_args(1..)),
        )
        .subcommand(
            Command::new("show")
                .about("Show a backlog card")
                .arg(positional("item", true, "Card ID"))
                .arg(overflow()),
        )
        .subcommand(
            Command::new("ask")
                .about("Record a question for the operator")
                .after_help(BACKLOG_ROLE_HELP)
                .arg(positional("question", true, "Question").num_args(1..))
                .arg(repeat(
                    "option",
                    "TEXT",
                    "Suggested answer; repeat for alternatives",
                ))
                .arg(
                    value(
                        "recommend",
                        "N",
                        "1-based index into --option marking the recommended choice",
                    )
                    .required(true)
                    .value_parser(clap::value_parser!(u32)),
                )
                .arg(flag(
                    "ordinary",
                    "Every option can be undone and none deletes, spends, touches credentials, or changes production or a release; lets the local page (`web`) take the answer",
                ))
                .arg(value("why", "TEXT", "Why a decision is needed"))
                .arg(value(
                    "source",
                    "SOURCE",
                    "Source reference (e.g. PROJECT#SEQ)",
                ))
                .arg(role())
                .arg(value("priority", "PRIORITY", "Card priority")),
        )
        .subcommand(
            Command::new("mark-asked")
                .about("Mark a card as asked")
                .arg(positional("item", true, "Card ID"))
                .arg(overflow())
                .arg(repeat(
                    "option",
                    "TEXT",
                    "Suggested answer; repeat for alternatives",
                ))
                .arg(
                    value(
                        "recommend",
                        "N",
                        "1-based index into --option marking the recommended choice",
                    )
                    .required(true)
                    .value_parser(clap::value_parser!(i64))
                    .allow_negative_numbers(true),
                ),
        )
        .subcommand(
            Command::new("answer")
                .about("Record an answer")
                .arg(positional("item", true, "Card ID"))
                .arg(overflow())
                .arg(value("note", "TEXT", "Answer note").required(true)),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::worktrees::herdr_env::HerdrEnvGuard;

    /// Card `20261110-b-e592db`: `["tasks", "--no-reconcile"]` below reaches
    /// `mv_config::load::config_state_dir_from_env` (via
    /// `commands::tasks::list`/`probe_blocking_prompt`) with nothing
    /// overriding `MULTIVERSE_STATE_DIR`, same failure mode as
    /// `commands::dispatch`'s own `StateDirEnvGuard` (`dispatch.rs` line
    /// ~4272) exists to close. Wraps [`HerdrEnvGuard`] for the one
    /// process-wide lock, same shape as that guard.
    struct StateDirEnvGuard {
        _herdr: HerdrEnvGuard,
        _dir: tempfile::TempDir,
        previous_state_dir: Option<std::ffi::OsString>,
        previous_plugin_state_dir: Option<std::ffi::OsString>,
        previous_config: Option<std::ffi::OsString>,
    }

    impl StateDirEnvGuard {
        fn new() -> Self {
            let herdr = HerdrEnvGuard::unreachable();
            let dir = mv_core::test_support::private_tempdir();
            let previous_state_dir = std::env::var_os("MULTIVERSE_STATE_DIR");
            let previous_plugin_state_dir = std::env::var_os("HERDR_PLUGIN_STATE_DIR");
            let previous_config = std::env::var_os("MULTIVERSE_CONFIG");
            std::env::set_var("MULTIVERSE_STATE_DIR", dir.path());
            std::env::set_var("HERDR_PLUGIN_STATE_DIR", dir.path());
            std::env::remove_var("MULTIVERSE_CONFIG");
            Self {
                _herdr: herdr,
                _dir: dir,
                previous_state_dir,
                previous_plugin_state_dir,
                previous_config,
            }
        }
    }

    impl Drop for StateDirEnvGuard {
        fn drop(&mut self) {
            match self.previous_state_dir.take() {
                Some(value) => std::env::set_var("MULTIVERSE_STATE_DIR", value),
                None => std::env::remove_var("MULTIVERSE_STATE_DIR"),
            }
            match self.previous_plugin_state_dir.take() {
                Some(value) => std::env::set_var("HERDR_PLUGIN_STATE_DIR", value),
                None => std::env::remove_var("HERDR_PLUGIN_STATE_DIR"),
            }
            match self.previous_config.take() {
                Some(value) => std::env::set_var("MULTIVERSE_CONFIG", value),
                None => std::env::remove_var("MULTIVERSE_CONFIG"),
            }
        }
    }

    // Every command and documented option from spec-cli.md sections 2 and 3.
    // Each row must parse, route to its own stub, and accept global config at
    // both the root and the leaf. No command is allowed to silently succeed.
    const INVOCATIONS: &[&[&str]] = &[
        &[
            "dispatch",
            "project",
            "task",
            "--dry-run",
            "--yes",
            "--force",
            "--timeout",
            "2",
            "--wait",
            "--wait-for-seat",
            "--wait-for-seat-seconds",
            "1",
            "--role",
            "builder",
            "--column",
            "Execute",
            "--full",
            "--reviewing",
            "lane-a",
            "--reviewing",
            "lane-b",
            "--exclude-vendor",
            "claude",
            "--commits",
            "abc123",
            "--commits",
            "def456",
            "--title",
            "title",
            "--input",
            "input-a",
            "--input",
            "input-b",
            "--scope",
            "src",
            "--scope",
            "tests",
            "--into",
            "lane",
            "--no-reconcile",
            "--covers-card",
            "--allow-production-host",
            "db-prod",
            "--allow-production-host",
            "web-prod",
        ],
        &["halt", "on", "--reason", "maintenance"],
        &["halt", "off"],
        &["halt", "status"],
        &["scratch", "open"],
        &["scratch", "read"],
        &["scratch", "read", "pane"],
        &["scratch", "close"],
        &["scratch", "close", "pane"],
        &["start", "one", "two", "--all", "--reseed", "--dashboard"],
        &[
            "down",
            "one",
            "two",
            "--reason",
            "reason",
            "--timeout",
            "60",
            "--dry-run",
        ],
        &[
            "down",
            "one",
            "two",
            "--for-upgrade",
            "--reason",
            "upgrade",
            "--timeout",
            "60",
            "--dry-run",
        ],
        &[
            "upgrade-prep",
            "--project",
            "one",
            "--project",
            "two",
            "--reason",
            "upgrade",
            "--timeout",
            "60",
            "--dry-run",
        ],
        &["up", "one", "two", "--timeout", "60", "--dry-run"],
        &["projects", "--names"],
        &[
            "projects",
            "rename",
            "alpha",
            "beta",
            "--path",
            "/tmp/beta",
            "--dry-run",
            "--wait",
            "30s",
        ],
        &["stop", "one", "two", "--force"],
        &[
            "add",
            "project",
            "--name",
            "name",
            "--seat",
            "seat",
            "--dry-run",
        ],
        &[
            "new",
            "name",
            "--path",
            "project",
            "--seat",
            "seat",
            "--yes",
            "--dry-run",
        ],
        &[
            "onboard",
            "--non-interactive",
            "--dry-run",
            "--yes",
            "--project",
            "project",
            "--name",
            "name",
            "--start",
        ],
        &[
            "tasks",
            "one",
            "two",
            "--reconcile",
            "--read-only",
            "--task",
            "lane",
            "--close-stranded",
            "--reclaimable",
            "--supersede",
            "old",
            "--supersedes",
            "7",
            "--status",
            "done",
            "--state",
            "settled",
            "--reason",
            "reason",
            "--revisions",
            "2",
            "--acknowledge",
            "lane",
            "--acknowledges",
            "9",
            "--yes",
        ],
        &["tasks", "--no-reconcile"],
        &["tasks", "one", "--acknowledged"],
        &[
            "board",
            "one",
            "two",
            "--all",
            "--here",
            "--active",
            "--by-project",
            "--status",
            "blocked",
            "--status",
            "backlog",
            "--limit",
            "10",
            "--color",
            "always",
            "--no-color",
            "--cards-per-row",
            "2",
            "--no-reconcile",
            "--read-only",
            "--watch",
        ],
        &[
            "council",
            "project",
            "question",
            "--dry-run",
            "--yes",
            "--timeout",
            "5",
        ],
        &["accounts"],
        &[
            "accounts",
            "trip",
            "pool",
            "--kind",
            "rolling",
            "--until",
            "2030-01-01T00:00:00Z",
        ],
        &["accounts", "reset", "pool"],
        &["accounts", "limit", "seat", "2"],
        &["accounts", "limit", "seat", "--off"],
        &["accounts", "usage", "--detail", "grok"],
        &["accounts", "lend", "seat", "on"],
        &["accounts", "prefer", "seat"],
        &["accounts", "prefer", "--clear"],
        &[
            "accounts",
            "statusline",
            "--install",
            "seat",
            "--dry-run",
            "--force",
        ],
        &["accounts", "statusline", "--uninstall", "seat"],
        &["seat", "show", "seat", "--json"],
        &[
            "worktrees",
            "project",
            "--prune",
            "--force",
            "--yes",
            "--dry-run",
            "--deep",
            "--restore",
            "lane",
        ],
        &[
            "worktrees",
            "project",
            "--prune",
            "--lane",
            "one",
            "--lane",
            "two",
        ],
        &["worktrees", "project", "--rescue"],
        &[
            "check",
            "--dispatch-only",
            "--no-reconcile",
            "--read-only",
            "--verbose",
        ],
        &["doctor"],
        &[
            "import-python",
            "--from",
            "does-not-exist",
            "--dry-run",
            "--force",
        ],
        &["presence", "--json"],
        &["health", "--json"],
        &["status", "--json"],
        &["review-policy", "--lane", "lane"],
        &["sweep", "--dry-run", "--tick", "--stale-only", "--verbose"],
        &["timer", "install", "--interval-minutes", "30", "--dry-run"],
        &[
            "timer",
            "install",
            "--status-interval-seconds",
            "30",
            "--dry-run",
        ],
        &["timer", "uninstall", "--dry-run"],
        &["timer", "refresh", "--dry-run"],
        &["timer", "status"],
        &[
            "notify",
            "--project",
            "one",
            "--title",
            "title",
            "--message",
            "message",
            "--priority",
            "high",
            "--tag",
            "tag",
            "--tag",
            "warning",
            "--flush",
            "--episode-key",
            "episode",
            "--episode-state",
            "state.json",
        ],
        &[
            "inspect", "one", "two", "--reason", "reason", "--lines", "1:2",
        ],
        &["result", "lane"],
        &[
            "activity",
            "send",
            "one",
            "message",
            "--id",
            "id",
            "--ask",
            "--re",
            "1",
            "--not-a-reply",
        ],
        &["activity", "reply", "1", "message", "--id", "id"],
        &["activity", "reply", "one#1", "message", "--id", "id"],
        &["activity", "close", "1", "--reason", "reason"],
        &["activity", "show", "1"],
        &["activity", "show", "one#1"],
        &["activity", "broadcast", "message", "--id", "id"],
        &["activity", "nudge", "one", "two"],
        &["activity", "inbox", "--peek", "--as-nexus", "--limit", "10"],
        &["activity", "inbox", "--replay-since", "1"],
        &["activity", "inbox", "--replay-last", "5"],
        &[
            "activity", "update", "card", "--phase", "working", "--note", "note",
        ],
        &[
            "backlog",
            "add",
            "title",
            "--why",
            "why",
            "--due",
            "2030-01-01",
            "--source",
            "source",
            "--role",
            "scout",
            "--priority",
            "high",
        ],
        &["backlog", "list", "one", "two"],
        &["backlog", "done", "card", "--evidence", "evidence"],
        &["backlog", "reopen", "card"],
        &["backlog", "annotate", "card", "--note", "note"],
        &["backlog", "reprioritize", "card", "--priority", "high"],
        &["backlog", "retitle", "card", "new", "title"],
        &["backlog", "show", "card"],
        &[
            "backlog",
            "ask",
            "question",
            "--option",
            "first",
            "--option",
            "second",
            "--recommend",
            "1",
            "--ordinary",
            "--why",
            "why",
            "--source",
            "source",
            "--role",
            "seer",
            "--priority",
            "high",
        ],
        &[
            "backlog",
            "mark-asked",
            "card",
            "--option",
            "first",
            "--option",
            "second",
            "--recommend",
            "1",
        ],
        &["backlog", "answer", "card", "--note", "note"],
        &[
            "directives",
            "set",
            "one",
            "two",
            "--body",
            "body",
            "--until",
            "2030-01-01T00:00:00Z",
        ],
        &["directives", "show", "one", "two"],
        &["workers", "--json", "--read-only"],
        &["pickers"],
        &["pickers", "--json"],
        &["pickers", "--focus", "1"],
        &["pickers", "--decisions", "--json"],
        &["web"],
        &["web", "--no-open"],
        &["queue"],
        &["queue", "--json"],
        &["queue", "list", "--json"],
        &["queue", "cancel", "20261209-builder-aaaaaa"],
        &[
            "grant",
            "project",
            "--lanes",
            "2",
            "--seat",
            "seat",
            "--for",
            "2h",
            "--role",
            "builder",
            "--reason",
            "release",
            "--card",
            "20261206-b-abc123",
            "--brief",
            "docs/brief.md",
        ],
        &["heavy", "status", "--json"],
        &["grant", "--list"],
        &["grant", "--list", "project"],
        &["grant", "--revoke", "20261206-grant-abc123"],
        &["grant", "--notify", "20261206-grant-abc123"],
    ];

    // Commands wired to a real handler no longer return the generic "not
    // implemented" stub. Commands with one reliable exit code regardless of
    // filesystem/config state go in `WIRED`, each with the code its command
    // family documents in spec-cli.md/architecture.md (see those modules'
    // doc comments for why each code was chosen). `presence` moved to
    // `IMPLEMENTED` (task `20261102-fixer-c0b2dc`): it now probes the real
    // macOS HID idle timer, so its exit code (0/1/2) depends on live
    // operator-idle state, not a fixed stub answer.
    const WIRED: &[(&str, u8)] = &[
        ("board", 1),
        ("accounts", 3),
        ("seat", 1),
        ("health", 3),
        ("status", 3),
        ("review-policy", 3),
        ("sweep", 3),
        // Refuses on the missing scratch config before resolving HOME,
        // the binary, or any launchctl/systemctl call.
        ("timer", 3),
        // Loads config before validating anything else or touching grant
        // state, so the missing scratch config refuses every mode.
        ("grant", 3),
        ("heavy", 3),
        // Loads config before snapshot or cancel, so the missing scratch
        // config refuses every mode.
        ("queue", 3),
        // Loads config first, so the missing scratch config refuses before
        // any port is opened or browser started.
        ("web", 3),
    ];

    /// Commands whose outcome (and so exit code) genuinely depends on
    /// filesystem/config state under this test's scratch config path —
    /// still routed and parsed here, but no longer expected to answer
    /// "not implemented" literally. `tasks`/`scratch`/`worktrees`/`result`/
    /// `activity`/`backlog` are wired to `mv-state`; `mv_state::backlog`
    /// is a real, fully implemented module (`crates/mv-state/src/backlog.rs`)
    /// backing `commands::backlog`'s add/list/done/reopen/annotate/
    /// reprioritize/retitle/show/ask/mark-asked/answer subcommands, not a stub.
    /// Their actual behavior is covered by their own modules' unit tests
    /// and, for `doctor`/`check`, by
    /// `conformance/scenarios/{doctor,check}-missing-accounts.json`.
    ///
    /// `dispatch` joined this list in task `20261102-fixer-d5b3b8`: its
    /// `--dry-run` planner/renderer is real now (`commands::dispatch`'s
    /// `RealEngine`), covered by its own module's tests and by
    /// `conformance/scenarios/dispatch-*.json`. `INVOCATIONS`' `dispatch`
    /// entry names a project path ("project") that does not exist on
    /// disk, so every call here fails on that alone — before `--config`'s
    /// (also nonexistent) file is ever read — with a message naming the
    /// path, never the stub's literal wording.
    ///
    /// `presence` joined this list in task `20261102-fixer-c0b2dc`: it
    /// now probes the real macOS HID idle timer (`commands::presence`),
    /// so its exit code depends on live operator-idle state rather than
    /// a fixed stub answer; covered by that module's own unit tests and
    /// `conformance/scenarios/presence-json-shape.json`.
    ///
    /// `council` joined this list in task `20261102-fixer-62c3b7`: its own
    /// `RealEngine` (`commands::council`, wiring `mv_engine::council`) now
    /// resolves the project path for real, same as `dispatch`'s entry
    /// above. `INVOCATIONS`' `council` entry names a project path
    /// ("project") that does not exist on disk, so — same as `dispatch` —
    /// every call here fails on that alone, with a message naming the
    /// path, never the old `"council: not implemented"` stub text.
    const IMPLEMENTED: &[&str] = &[
        "halt",
        "start",
        "down",
        "upgrade-prep",
        "up",
        "projects",
        "stop",
        "add",
        "new",
        "onboard",
        "check",
        "doctor",
        "tasks",
        "scratch",
        "worktrees",
        "result",
        "activity",
        "backlog",
        "workers",
        "pickers",
        "notify",
        "inspect",
        "directives",
        "dispatch",
        "presence",
        "council",
        "import-python",
    ];

    #[test]
    fn every_documented_invocation_parses_and_reaches_its_stub() {
        // `["tasks", "--no-reconcile"]` below resolves no project from
        // `--config` (the scratch path is never a real config file), so
        // `commands::tasks::run_with` falls through to
        // `current_project_root()` — a bare cwd walk for an ancestor
        // `.multiverse/`, which this crate's own source tree satisfies
        // (this repo manages itself). That reaches `list()`'s
        // unconditional `agents.list_checked()` through the real
        // `mv_state::tasks::HerdrAgents`, which reads process-wide
        // `HERDR_BIN_PATH` outside any test-only seam (task
        // `20261105-fixer-e1b6cc`: this raced
        // `accounts::tests::listing_a_capped_seat_calls_herdr_agent_list_exactly_once`,
        // which holds `herdr_env`'s lock while pointing `HERDR_BIN_PATH`
        // at a script that counts calls — this test's own unguarded read
        // of that same process-wide var, mid-window, was the second
        // caller inflating that count). Held for the whole loop since
        // several of its other invocations reach `mv-herdr` the same way.
        //
        // Card `20261110-b-e592db`: the same `["tasks", "--no-reconcile"]`
        // invocation also reaches `mv_config::load::config_state_dir_from_env`
        // (via `commands::tasks::list`/`probe_blocking_prompt`) with
        // nothing overriding `MULTIVERSE_STATE_DIR` — `StateDirEnvGuard`
        // below wraps the same `HerdrEnvGuard` lock, so one guard now
        // covers both reads for the whole loop.
        let _state = StateDirEnvGuard::new();

        // A config path under a scratch temp dir, not the literal relative
        // "alternate.toml" previously used here:
        // several of the now-implemented commands (`halt` in particular)
        // perform real file I/O relative to wherever `--config` resolves,
        // and a relative path resolves against this test's cwd — which is
        // this crate's own source tree, not a throwaway location. Routing
        // through an isolated temp dir keeps this test's side effects out
        // of the working tree. An earlier version of this change actually
        // wrote a stray state file into a
        // developer's real `~/.config/multiverse` before this existed.
        // `tempfile::tempdir()` removes this on drop, including on panic
        // (card `20261115-b-3e0fde`: the plain `create_dir_all` this
        // replaced only cleaned up at the test's own trailing
        // `remove_dir_all`, so a failure partway through the loop below
        // left it behind in `TMPDIR`).
        let scratch = mv_core::test_support::private_tempdir();
        let scratch = scratch.path();
        let config_arg = scratch
            .join("alternate.toml")
            .to_string_lossy()
            .into_owned();

        let mut covered = std::collections::BTreeSet::new();
        // `config migrate` is real — `mv_config::migrate` already exists —
        // so it cannot share the blanket "not implemented" assertion below.
        // Its own parsing and runtime behavior are covered by
        // `commands::migrate`'s tests; this only confirms the global
        // `--config` flag still reaches its leaf matches.
        covered.insert("config");
        let m = command()
            .try_get_matches_from([
                "multiverse",
                "config",
                "migrate",
                "--dry-run",
                "--backup",
                "--config",
                "alternate.toml",
            ])
            .unwrap();
        assert_eq!(m.get_one::<String>("config").unwrap(), "alternate.toml");
        let migrate = m
            .subcommand_matches("config")
            .unwrap()
            .subcommand_matches("migrate")
            .unwrap();
        assert_eq!(
            migrate.get_one::<String>("config").unwrap(),
            "alternate.toml"
        );

        for words in INVOCATIONS {
            covered.insert(words[0]);
            for config_first in [false, true] {
                let mut argv = vec!["multiverse"];
                if config_first {
                    argv.extend(["--config", &config_arg]);
                }
                argv.extend_from_slice(words);
                if !config_first {
                    argv.extend(["--config", &config_arg]);
                }
                let m = command()
                    .try_get_matches_from(&argv)
                    .unwrap_or_else(|e| panic!("{argv:?}: {e}"));
                assert_eq!(m.get_one::<String>("config").unwrap(), &config_arg);
                let mut leaf = &m;
                while let Some((_, next)) = leaf.subcommand() {
                    leaf = next;
                }
                assert_eq!(leaf.get_one::<String>("config").unwrap(), &config_arg);
                let result = crate::commands::run(&m);
                // What Windows cannot do yet is refused before the config is read.
                if let Err(err) = &result {
                    if cfg!(windows) && err.to_string().ends_with("is not supported on Windows yet")
                    {
                        assert_eq!(err.code(), 1, "{argv:?}: {err}");
                        continue;
                    }
                }
                if let Some((_, code)) = WIRED.iter().find(|(name, _)| *name == words[0]) {
                    let err = result.unwrap_err();
                    assert_eq!(err.code(), *code, "{argv:?}: {err}");
                    assert!(
                        !err.to_string().contains("not implemented"),
                        "{argv:?}: {err}"
                    );
                } else if IMPLEMENTED.contains(&words[0]) {
                    // Routed to real behavior: never the stub's exact
                    // wording, whatever the outcome (most of these fail
                    // against a config path that deliberately doesn't
                    // exist — that is a config error, not "not
                    // implemented").
                    if let Err(err) = result {
                        assert_ne!(err.to_string(), format!("{}: not implemented", words[0]));
                    }
                } else {
                    let err = result.unwrap_err();
                    assert_eq!(err.code(), 1);
                    assert_eq!(err.to_string(), format!("{}: not implemented", words[0]));
                }
            }
        }

        let expected: std::collections::BTreeSet<_> = command()
            .get_subcommands()
            .filter(|cmd| !cmd.is_hide_set())
            .map(Command::get_name)
            .filter(|name| *name != "help")
            .map(str::to_owned)
            .collect();
        assert_eq!(
            covered
                .into_iter()
                .map(str::to_owned)
                .collect::<std::collections::BTreeSet<_>>(),
            expected
        );
        assert_eq!(expected.len(), 40);
    }

    /// The plugin group is for Herdr's manifest, and `lane-run` for a pane on
    /// Windows: `--help` and the inventory above leave them out, so nothing else
    /// may be hidden there unnoticed.
    #[test]
    fn plugin_is_the_only_hidden_command_and_help_does_not_list_it() {
        let hidden: Vec<_> = command()
            .get_subcommands()
            .filter(|cmd| cmd.is_hide_set())
            .map(|cmd| cmd.get_name().to_owned())
            .collect();
        let expected: &[&str] = if cfg!(windows) {
            &["plugin", "lane-run"]
        } else {
            &["plugin"]
        };
        assert_eq!(hidden, expected);
        let help = command().render_long_help().to_string();
        assert!(help.contains("\n  pickers"), "{help}");
        assert!(!help.contains("\n  plugin"), "{help}");
        assert!(!help.contains("lane-run"), "{help}");
    }

    #[test]
    fn plugin_action_passes_every_word_on() {
        for words in [
            &[][..],
            &["doctor"],
            &["tasks", "--read-only", "--reclaimable", "--", "sandbox"],
            &["tasks", "--config", "other.toml", "--help"],
            &["--read-only", "tasks"],
            &["no-such-word", "-x", "--yes"],
        ] {
            let mut argv = vec!["plugin", "action"];
            argv.extend_from_slice(words);
            let matches = parse(&argv);
            let action = matches
                .subcommand_matches("plugin")
                .unwrap()
                .subcommand_matches("action")
                .unwrap();
            let got: Vec<_> = action
                .get_many::<std::ffi::OsString>("words")
                .into_iter()
                .flatten()
                .map(|word| word.to_str().unwrap())
                .collect();
            assert_eq!(got, words);
            assert!(action.get_one::<String>("config").is_none(), "{words:?}");
        }
    }

    #[test]
    fn plugin_open_and_pane_take_exactly_one_known_pane() {
        for verb in ["open", "pane"] {
            for pane in ["dashboard", "pickers"] {
                assert!(command()
                    .try_get_matches_from(["multiverse", "plugin", verb, pane])
                    .is_ok());
            }
            for words in [&[][..], &["board"], &["dashboard", "pickers"]] {
                let argv = ["multiverse", "plugin", verb];
                let argv = argv.iter().chain(words);
                assert!(command().try_get_matches_from(argv).is_err(), "{words:?}");
            }
        }
    }

    /// Card `20261110-b-d73da7`: council takes the same global `--config
    /// PATH` every other subcommand does (`command()`'s `.global(true)`
    /// arg). Dispatch/check/start do not redeclare it locally; neither
    /// does council. Pins that the council leaf still sees the value —
    /// the same capture `commands::council::request_from` threads into
    /// `RealEngine`.
    #[test]
    fn council_accepts_the_global_config_flag() {
        let m = command()
            .try_get_matches_from([
                "multiverse",
                "council",
                "project",
                "question",
                "--dry-run",
                "--config",
                "alternate.toml",
            ])
            .unwrap();
        assert_eq!(m.get_one::<String>("config").unwrap(), "alternate.toml");
        let council = m.subcommand_matches("council").unwrap();
        assert_eq!(
            council.get_one::<String>("config").unwrap(),
            "alternate.toml"
        );
    }

    #[test]
    fn every_command_and_option_has_help() {
        fn check(cmd: &Command, path: Vec<String>) {
            assert!(cmd.get_about().is_some(), "{path:?}");
            for arg in cmd.get_arguments() {
                assert!(arg.get_help().is_some(), "{path:?}: {}", arg.get_id());
            }
            let mut argv = vec!["multiverse".to_owned()];
            argv.extend(path.iter().cloned());
            argv.push("--help".to_owned());
            let error = command().try_get_matches_from(argv).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
            let help = error.to_string();
            assert!(help.contains("--config"), "{path:?}: {help}");
            for sub in cmd.get_subcommands() {
                let mut next = path.clone();
                next.push(sub.get_name().to_owned());
                check(sub, next);
            }
        }
        check(&command(), Vec::new());
    }

    /// Release policy: retired role names are read from on-disk history
    /// and translated, never written or shown in new output — `--help` is
    /// new output on every invocation, so it must never name one. Guards
    /// the whole CLI surface the way `dispatch.rs`'s own `legacy_display_name`
    /// removal (task `20261103-fixer-fa9c70`) guards the dry-run card: a
    /// word-boundary check (not a bare substring one), so `--reviewing`'s
    /// help text ("review...") and `review-policy`'s name don't false-positive
    /// against the retired `reviewer`.
    #[test]
    fn help_text_never_shows_a_retired_role_name() {
        const RETIRED_ROLE_NAMES: &[&str] = &[
            "orchestrator",
            "explorer",
            "fixer",
            "librarian",
            "reviewer",
            "oracle",
            "designer",
            "observer",
        ];
        fn retired_word_in(haystack: &str) -> Option<&'static str> {
            let lower = haystack.to_ascii_lowercase();
            let tokens: std::collections::HashSet<&str> =
                lower.split(|c: char| !c.is_ascii_alphanumeric()).collect();
            RETIRED_ROLE_NAMES
                .iter()
                .copied()
                .find(|word| tokens.contains(word))
        }
        fn check(cmd: &Command, path: Vec<String>) {
            let mut argv = vec!["multiverse".to_owned()];
            argv.extend(path.iter().cloned());
            argv.push("--help".to_owned());
            let error = command().try_get_matches_from(argv).unwrap_err();
            let help = error.to_string();
            assert_eq!(
                retired_word_in(&help),
                None,
                "{path:?}: retired role name in --help:\n{help}"
            );
            for sub in cmd.get_subcommands() {
                let mut next = path.clone();
                next.push(sub.get_name().to_owned());
                check(sub, next);
            }
        }
        check(&command(), Vec::new());
    }

    #[test]
    fn as_nexus_is_accepted() {
        let m = command()
            .try_get_matches_from(["multiverse", "activity", "inbox", "--as-nexus"])
            .unwrap();
        let inbox = m
            .subcommand_matches("activity")
            .unwrap()
            .subcommand_matches("inbox")
            .unwrap();
        assert!(inbox.get_flag("as-nexus"));
    }

    /// Release policy: no old role names and no aliases for them anywhere in
    /// new input. `--as-orchestrator` was `--as-nexus`'s alias; it must now
    /// be rejected outright, not silently accepted.
    #[test]
    fn as_orchestrator_is_rejected() {
        let error = command()
            .try_get_matches_from(["multiverse", "activity", "inbox", "--as-orchestrator"])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::UnknownArgument);
    }

    #[test]
    fn replay_since_and_replay_last_are_mutually_exclusive() {
        let error = command()
            .try_get_matches_from([
                "multiverse",
                "activity",
                "inbox",
                "--replay-since",
                "1",
                "--replay-last",
                "5",
            ])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn replay_since_and_replay_last_conflict_with_peek() {
        for replay in [
            ["--replay-since", "1"].as_slice(),
            ["--replay-last", "1"].as_slice(),
        ] {
            let mut argv = vec!["multiverse", "activity", "inbox"];
            argv.extend_from_slice(replay);
            argv.push("--peek");
            let error = command().try_get_matches_from(argv).unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    /// Card `20261115-b-2a0f8f`: `--as-nexus` only authorizes acknowledging
    /// past a dispatched task id, and a replay never acknowledges — so the
    /// combination is read-only and harmless, not a conflict. Previously
    /// `--replay-since`/`--replay-last` each declared `conflicts_with
    /// ("as-nexus")`, which refused this with "cannot be used with" even
    /// though `inbox()` (`commands/activity.rs`) returns from its replay
    /// branch before either flag is ever consulted.
    #[test]
    fn replay_since_and_replay_last_allow_as_nexus() {
        for replay in [
            ["--replay-since", "1"].as_slice(),
            ["--replay-last", "1"].as_slice(),
        ] {
            let mut argv = vec!["multiverse", "activity", "inbox"];
            argv.extend_from_slice(replay);
            argv.push("--as-nexus");
            command()
                .try_get_matches_from(argv.clone())
                .unwrap_or_else(|e| panic!("{argv:?} must be accepted: {e}"));
        }
    }

    #[test]
    fn repeated_context_options_retain_all_values() {
        let m = command()
            .try_get_matches_from(
                std::iter::once("multiverse").chain(INVOCATIONS[0].iter().copied()),
            )
            .unwrap();
        let d = m.subcommand_matches("dispatch").unwrap();
        for (name, values) in [
            ("reviewing", vec!["lane-a", "lane-b"]),
            ("input", vec!["input-a", "input-b"]),
            ("scope", vec!["src", "tests"]),
            ("commits", vec!["abc123", "def456"]),
        ] {
            assert_eq!(
                d.get_many::<String>(name)
                    .unwrap()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                values
            );
        }
    }

    fn parse(argv: &[&str]) -> clap::ArgMatches {
        command()
            .try_get_matches_from(std::iter::once("multiverse").chain(argv.iter().copied()))
            .unwrap_or_else(|e| panic!("{argv:?}: {e}"))
    }

    fn parse_err(argv: &[&str]) -> clap::Error {
        command()
            .try_get_matches_from(std::iter::once("multiverse").chain(argv.iter().copied()))
            .expect_err("expected a usage error")
    }

    /// `--lane` narrows `--prune` and nothing else. Fails when `requires` is
    /// dropped (the first case parses) or one of the conflicts is (that mode
    /// then runs over the whole project and ignores the name).
    #[test]
    fn worktrees_lane_is_a_usage_error_without_prune() {
        for mode in [
            &[][..],
            &["--rescue"],
            &["--restore", "other"],
            &["--merge", "other"],
            &["--prune", "--restore", "other"],
        ] {
            let mut argv = vec!["worktrees", "project", "--lane", "one"];
            argv.extend_from_slice(mode);
            assert_eq!(parse_err(&argv).exit_code(), 2, "{mode:?}");
        }
        let error = parse_err(&["worktrees", "project", "--lane", "one"]);
        assert!(error.to_string().contains("--prune"), "{error}");
    }

    #[test]
    fn activity_close_requires_a_reason_at_parse_time() {
        let error = parse_err(&["activity", "close", "1"]);
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains("--reason"));
        parse(&["activity", "close", "1", "--reason", "withdrawn"]);
    }

    #[test]
    fn activity_update_requires_one_of_the_python_phases() {
        let error = parse_err(&["activity", "update", "card"]);
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(error.exit_code(), 2);
        for phase in ["working", "finding", "wait"] {
            parse(&["activity", "update", "card", "--phase", phase]);
        }
        for phase in ["Working", "unknown"] {
            let error = parse_err(&["activity", "update", "card", "--phase", phase]);
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
            assert_eq!(error.exit_code(), 2);
        }
    }

    #[test]
    fn inspect_requires_paths_reason_and_exactly_one_selector() {
        for words in [
            vec!["inspect", "--reason", "checking", "--lines", "1:2"],
            vec!["inspect", "README.md", "--lines", "1:2"],
            vec!["inspect", "README.md", "--reason", "checking"],
        ] {
            let error = parse_err(&words);
            assert_eq!(
                error.kind(),
                clap::error::ErrorKind::MissingRequiredArgument
            );
            assert_eq!(error.exit_code(), 2);
        }
        let error = parse_err(&[
            "inspect",
            "README.md",
            "--reason",
            "checking",
            "--lines",
            "1:2",
            "--match",
            "text",
        ]);
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert_eq!(error.exit_code(), 2);
        for selector in ["--lines", "--match"] {
            let matches = parse(&[
                "inspect", "one", "two", "three", "--reason", "checking", selector, "1",
            ]);
            let inspect = matches.subcommand_matches("inspect").unwrap();
            assert_eq!(inspect.get_many::<String>("paths").unwrap().len(), 3);
        }
    }

    #[test]
    fn dispatch_column_choices_are_case_sensitive() {
        for column in ["Explore", "Execute", "Review"] {
            parse(&["dispatch", "project", "task", "--column", column]);
        }
        for column in ["explore", "execute", "review", "Other"] {
            let error = parse_err(&["dispatch", "project", "task", "--column", column]);
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
            assert_eq!(error.exit_code(), 2);
        }
    }

    #[test]
    fn notify_priority_choices_and_default_match_python() {
        let matches = parse(&["notify"]);
        assert_eq!(
            matches
                .subcommand_matches("notify")
                .unwrap()
                .get_one::<String>("priority")
                .map(String::as_str),
            Some("default")
        );
        for priority in ["low", "default", "high", "urgent"] {
            parse(&["notify", "--priority", priority]);
        }
        for priority in ["normal", "Urgent"] {
            let error = parse_err(&["notify", "--priority", priority]);
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
            assert_eq!(error.exit_code(), 2);
        }
    }

    #[test]
    fn accounts_trip_kind_choices_and_default_match_python() {
        let matches = parse(&["accounts", "trip", "pool"]);
        let trip = matches
            .subcommand_matches("accounts")
            .unwrap()
            .subcommand_matches("trip")
            .unwrap();
        assert_eq!(
            trip.get_one::<String>("kind").map(String::as_str),
            Some("rolling")
        );
        for kind in ["rolling", "weekly", "budget"] {
            parse(&["accounts", "trip", "pool", "--kind", kind]);
        }
        for kind in ["usage", "Rolling"] {
            let error = parse_err(&["accounts", "trip", "pool", "--kind", kind]);
            assert_eq!(error.kind(), clap::error::ErrorKind::InvalidValue);
            assert_eq!(error.exit_code(), 2);
        }
    }

    #[test]
    fn backlog_cwd_values_capture_overflow_but_remain_required() {
        // `add`/`ask` keep a plain multi-value positional: overflow lands in
        // the same field clap reports.
        for (command, field, options) in [
            ("add", "title", vec![]),
            ("ask", "question", vec!["--recommend", "1"]),
        ] {
            let mut argv = vec!["backlog", command, "sandbox", "actual value"];
            argv.extend(&options);
            let matches = parse(&argv);
            let args = matches
                .subcommand_matches("backlog")
                .unwrap()
                .subcommand_matches(command)
                .unwrap();
            assert_eq!(
                args.get_many::<String>(field)
                    .unwrap()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["sandbox", "actual value"]
            );
            let mut missing = vec!["backlog", command];
            missing.extend(options);
            assert_eq!(
                parse_err(&missing).kind(),
                clap::error::ErrorKind::MissingRequiredArgument
            );
        }

        // Every other single-item verb takes `item` as a single value, with
        // overflow captured by the hidden `extra` positional instead, so
        // clap's own usage never shows `<item>...`.
        for (command, options) in [
            ("done", vec![]),
            ("reopen", vec![]),
            ("annotate", vec!["--note", "note"]),
            ("reprioritize", vec!["--priority", "P2"]),
            ("show", vec![]),
            ("mark-asked", vec!["--recommend", "1"]),
            ("answer", vec!["--note", "note"]),
        ] {
            let mut argv = vec!["backlog", command, "sandbox", "actual value"];
            argv.extend(&options);
            let matches = parse(&argv);
            let args = matches
                .subcommand_matches("backlog")
                .unwrap()
                .subcommand_matches(command)
                .unwrap();
            assert_eq!(args.get_one::<String>("item").unwrap(), "sandbox");
            assert_eq!(
                args.get_many::<String>("extra")
                    .unwrap()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                ["actual value"]
            );
            let mut missing = vec!["backlog", command];
            missing.extend(options);
            assert_eq!(
                parse_err(&missing).kind(),
                clap::error::ErrorKind::MissingRequiredArgument
            );
        }
    }

    #[test]
    fn backlog_item_usage_hides_the_overflow_positional() {
        for sub in [
            "done",
            "reopen",
            "annotate",
            "reprioritize",
            "show",
            "mark-asked",
            "answer",
        ] {
            let error = command()
                .try_get_matches_from(["multiverse", "backlog", sub, "--help"])
                .unwrap_err();
            assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
            let help = error.to_string();
            assert!(
                help.contains("<item>") && !help.contains("<item>..."),
                "{sub}: {help}"
            );
            assert!(!help.contains("extra"), "{sub}: {help}");
        }
    }

    #[test]
    fn backlog_retitle_accepts_single_or_multi_word_titles_and_requires_both_args() {
        let quoted = parse(&["backlog", "retitle", "20261204-b-ed95d8", "New title"]);
        let args = quoted
            .subcommand_matches("backlog")
            .unwrap()
            .subcommand_matches("retitle")
            .unwrap();
        assert_eq!(args.get_one::<String>("item").unwrap(), "20261204-b-ed95d8");
        assert_eq!(
            args.get_many::<String>("title")
                .unwrap()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["New title"]
        );

        let multi = parse(&[
            "backlog",
            "retitle",
            "20261204-b-ed95d8",
            "Decided:",
            "ship",
            "it",
        ]);
        let args = multi
            .subcommand_matches("backlog")
            .unwrap()
            .subcommand_matches("retitle")
            .unwrap();
        assert_eq!(args.get_one::<String>("item").unwrap(), "20261204-b-ed95d8");
        assert_eq!(
            args.get_many::<String>("title")
                .unwrap()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["Decided:", "ship", "it"]
        );

        for missing in [
            &["backlog", "retitle"][..],
            &["backlog", "retitle", "20261204-b-ed95d8"][..],
        ] {
            assert_eq!(
                parse_err(missing).kind(),
                clap::error::ErrorKind::MissingRequiredArgument
            );
        }
    }

    #[test]
    fn backlog_mark_asked_requires_an_integer_recommendation() {
        let error = parse_err(&["backlog", "mark-asked", "card"]);
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(error.exit_code(), 2);
        for value in ["first", "1.5"] {
            let error = parse_err(&["backlog", "mark-asked", "card", "--recommend", value]);
            assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
            assert_eq!(error.exit_code(), 2);
        }
        // Like argparse's int, parsing accepts negatives; range validation belongs to the handler.
        for value in ["-1", "0", "1", "2"] {
            let matches = parse(&["backlog", "mark-asked", "card", "--recommend", value]);
            let mark = matches
                .subcommand_matches("backlog")
                .unwrap()
                .subcommand_matches("mark-asked")
                .unwrap();
            assert_eq!(
                *mark.get_one::<i64>("recommend").unwrap(),
                value.parse::<i64>().unwrap()
            );
        }
    }

    #[test]
    fn bare_seat_reaches_the_handler_and_exits_one() {
        let matches = parse(&["seat"]);
        let error = crate::commands::run(&matches).unwrap_err();
        assert!(matches!(error, crate::exit::Failure::Reported(1)));
    }

    #[test]
    fn board_watch_limit_cards_per_row_and_status_match_python_shapes() {
        let board = parse(&["board", "--watch"])
            .subcommand_matches("board")
            .unwrap()
            .clone();
        assert_eq!(
            board.get_one::<WatchArg>("watch"),
            Some(&WatchArg::FromConfig)
        );

        let board = parse(&["board", "--watch", "60"])
            .subcommand_matches("board")
            .unwrap()
            .clone();
        assert_eq!(
            board.get_one::<WatchArg>("watch"),
            Some(&WatchArg::Seconds(60.0))
        );

        assert!(
            parse_err(&["board", "--watch", "0"]).kind() != clap::error::ErrorKind::DisplayHelp
        );
        assert!(parse_err(&["board", "--watch", "nope"])
            .to_string()
            .contains("--watch"));

        let board = parse(&["board"])
            .subcommand_matches("board")
            .unwrap()
            .clone();
        assert_eq!(
            board.get_one::<BoardLimitArg>("limit"),
            Some(&BoardLimitArg::Auto)
        );
        assert_eq!(
            board.get_one::<String>("cards-per-row").map(String::as_str),
            Some("auto")
        );

        let board = parse(&["board", "--limit", "auto", "--cards-per-row", "1"])
            .subcommand_matches("board")
            .unwrap()
            .clone();
        assert_eq!(
            board.get_one::<BoardLimitArg>("limit"),
            Some(&BoardLimitArg::Auto)
        );
        assert_eq!(
            board.get_one::<String>("cards-per-row").map(String::as_str),
            Some("1")
        );

        let board = parse(&[
            "board", "--limit", "7", "--status", "blocked", "--status", "backlog",
        ])
        .subcommand_matches("board")
        .unwrap()
        .clone();
        assert_eq!(
            board.get_one::<BoardLimitArg>("limit"),
            Some(&BoardLimitArg::Count(7))
        );
        assert_eq!(
            board
                .get_many::<String>("status")
                .unwrap()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["blocked", "backlog"]
        );

        assert!(parse_err(&["board", "--limit", "nope"])
            .to_string()
            .contains("--limit"));
        assert!(parse_err(&["board", "--cards-per-row", "3"])
            .to_string()
            .contains("cards-per-row"));
        assert!(parse_err(&["board", "--status", "done"])
            .to_string()
            .contains("status"));
    }

    #[test]
    fn board_color_flag_accepts_always_auto_never_and_keeps_no_color() {
        let board = parse(&["board"])
            .subcommand_matches("board")
            .unwrap()
            .clone();
        assert_eq!(
            board.get_one::<String>("color").map(String::as_str),
            Some("auto")
        );
        assert!(!board.get_flag("no-color"));

        let board = parse(&["board", "--color", "always"])
            .subcommand_matches("board")
            .unwrap()
            .clone();
        assert_eq!(
            board.get_one::<String>("color").map(String::as_str),
            Some("always")
        );

        let board = parse(&["board", "--color", "never", "--watch"])
            .subcommand_matches("board")
            .unwrap()
            .clone();
        assert_eq!(
            board.get_one::<String>("color").map(String::as_str),
            Some("never")
        );
        assert_eq!(
            board.get_one::<WatchArg>("watch"),
            Some(&WatchArg::FromConfig)
        );

        // Both flags parse together; `--no-color` still wins in board.rs.
        let board = parse(&["board", "--color", "always", "--no-color"])
            .subcommand_matches("board")
            .unwrap()
            .clone();
        assert_eq!(
            board.get_one::<String>("color").map(String::as_str),
            Some("always")
        );
        assert!(board.get_flag("no-color"));

        assert!(parse_err(&["board", "--color", "yes"])
            .to_string()
            .contains("color"));

        let help = parse_err(&["board", "--help"]).to_string();
        assert!(help.contains("--color"), "{help}");
        assert!(help.contains("always"), "{help}");
        assert!(help.contains("same as --color never"), "{help}");
    }

    #[test]
    fn accounts_usage_detail_takes_an_account_value() {
        let usage = parse(&["accounts", "usage", "--detail", "grok"])
            .subcommand_matches("accounts")
            .unwrap()
            .subcommand_matches("usage")
            .unwrap()
            .clone();
        assert_eq!(
            usage.get_one::<String>("detail").map(String::as_str),
            Some("grok")
        );
        assert!(parse_err(&["accounts", "usage", "--detail"])
            .to_string()
            .contains("detail"));
    }

    #[test]
    fn notify_tag_is_repeatable_and_episode_state_is_a_path() {
        let notify = parse(&[
            "notify",
            "--tag",
            "a",
            "--tag",
            "b",
            "--episode-key",
            "k",
            "--episode-state",
            "episodes.json",
        ])
        .subcommand_matches("notify")
        .unwrap()
        .clone();
        assert_eq!(
            notify
                .get_many::<String>("tag")
                .unwrap()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(
            notify
                .get_one::<String>("episode-state")
                .map(String::as_str),
            Some("episodes.json")
        );
    }

    #[test]
    fn dispatch_from_revise_is_mutually_exclusive_with_task_description() {
        let m = parse(&[
            "dispatch",
            "project",
            "--from-revise",
            "20261204-builder-3bb0f7",
            "--dry-run",
        ]);
        let d = m.subcommand_matches("dispatch").unwrap();
        assert_eq!(
            d.get_one::<String>("path").map(String::as_str),
            Some("project")
        );
        assert_eq!(d.get_one::<String>("task"), None);
        assert_eq!(
            d.get_one::<String>("from-revise").map(String::as_str),
            Some("20261204-builder-3bb0f7")
        );

        let conflict = parse_err(&[
            "dispatch",
            "project",
            "positional task",
            "--from-revise",
            "20261204-builder-3bb0f7",
            "--dry-run",
        ]);
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert_eq!(conflict.exit_code(), 2);

        let missing = parse_err(&["dispatch", "project", "--dry-run"]);
        assert_eq!(
            missing.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        assert_eq!(missing.exit_code(), 2);
    }

    #[test]
    fn upgrade_prep_and_down_for_upgrade_parse_expected_flags() {
        let m = parse(&[
            "upgrade-prep",
            "--project",
            "alpha",
            "--project",
            "beta",
            "--timeout",
            "0",
            "--reason",
            "host patch",
            "--dry-run",
        ]);
        let prep = m.subcommand_matches("upgrade-prep").unwrap();
        assert_eq!(
            prep.get_many::<String>("project")
                .unwrap()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["alpha", "beta"]
        );
        assert_eq!(
            prep.get_one::<String>("upgrade-prep-timeout")
                .map(String::as_str),
            Some("0")
        );
        assert_eq!(
            prep.get_one::<String>("reason").map(String::as_str),
            Some("host patch")
        );
        assert!(prep.get_flag("dry-run"));

        let alias = parse(&["down", "--for-upgrade", "--timeout", "120", "alpha"]);
        let down = alias.subcommand_matches("down").unwrap();
        assert!(down.get_flag("for-upgrade"));
        assert_eq!(
            down.get_one::<String>("down-timeout").map(String::as_str),
            Some("120")
        );
        assert_eq!(
            down.get_many::<String>("projects")
                .unwrap()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["alpha"]
        );

        let bad = parse_err(&["upgrade-prep", "--bogus"]);
        assert_eq!(bad.exit_code(), 2);
    }

    #[test]
    fn dispatch_prefer_is_repeatable_and_ordered() {
        let m = parse(&[
            "dispatch",
            "project",
            "ship fix",
            "--prefer",
            "agy",
            "--prefer",
            "claude",
            "--dry-run",
        ]);
        let d = m.subcommand_matches("dispatch").unwrap();
        let preferred: Vec<&str> = d
            .get_many::<String>("prefer")
            .unwrap()
            .map(String::as_str)
            .collect();
        assert_eq!(preferred, vec!["agy", "claude"]);
    }

    #[test]
    fn accounts_prefer_accepts_multiple_seats_and_conflicts_with_clear() {
        let m = parse(&["accounts", "prefer", "agy", "claude"]);
        let accounts = m.subcommand_matches("accounts").unwrap();
        let prefer = accounts.subcommand_matches("prefer").unwrap();
        let seats: Vec<&str> = prefer
            .get_many::<String>("seat")
            .unwrap()
            .map(String::as_str)
            .collect();
        assert_eq!(seats, vec!["agy", "claude"]);
        assert!(!prefer.get_flag("clear"));

        let conflict = parse_err(&["accounts", "prefer", "--clear", "agy"]);
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert_eq!(conflict.exit_code(), 2);
    }
}
