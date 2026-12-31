# Architecture

Herdr Multiverse is a single, sync Rust binary (`multiverse`) that replaces
a Python reference implementation while keeping its on-disk formats and exit
codes byte-stable. This page describes the workspace layout, the runtime
model, the CLI surface as it exists in this tree, and the design decisions
that shape it.

The rewrite is pre-1.0. Clap parsing, library modules, packaging, and the
conformance harness are present, and most command handlers are real.
Live (`--yes`) `dispatch`, a live Nexus-pane launch for `start`, and
live (`--yes`) `council` all now drive the real `mv-engine::runner`
against Herdr, each with documented scope cuts short of full Python
parity (see each command's own module doc and the table below). See the
README's [Status](../README.md#status) section for the exact boundary.
Treat the module and command tables below as a map of what is on disk,
not a promise that every command runs a fleet end to end.

## Workspace layout

The workspace is split into eight crates, chosen to isolate *dependencies*
(`toml_edit`, `ratatui`, `clap`, subprocess handling) rather than to mirror
the Python module boundaries one-to-one. Parallel contributors own *files
inside* a crate; none of them need to edit another crate's public module
list to add their own code.

```mermaid
graph TD
    win["mv-win (Windows only)"]
    core["mv-core"]
    config["mv-config"]
    herdr["mv-herdr"]
    state["mv-state"]
    engine["mv-engine"]
    board["mv-board"]
    cli["mv-cli / multiverse"]

    win -.-> core
    core --> config
    core --> herdr
    config --> state
    herdr --> state
    state --> engine
    engine --> board
    engine --> cli
    board --> cli
```

Arrows are the one-way crate DAG. Crates also depend on lower layers
directly: `mv-engine` on `mv-config` and `mv-herdr`; `mv-board` on
`mv-state` and `mv-core`; `mv-cli` on `mv-board`, `mv-engine`, `mv-config`,
and `mv-core`. There is no `tokio` dependency.
The dotted arrow exists only on Windows: `mv-core` depends on `mv-win` under
`cfg(windows)`. No other crate does.

| Crate | Owns | Does not own |
|---|---|---|
| `mv-win` | Safe wrappers for Windows calls, and all `unsafe` code in the workspace | Policy: it reports facts, and callers decide what to refuse. It refuses by itself only where no use would be safe: creating something private on a volume that could not keep it private, and starting a batch file |
| `mv-core` | Exit codes, typed-error leaves, task identifiers, file locking, atomic write-then-rename, timestamp formatting, redaction, CRC32 checksums | Herdr client code, TOML schema, CLI parsing |
| `mv-config` | Loading and validating `config.toml`/`roster.toml`, placeholder handling, config append semantics, one-shot role-key migrations | Dispatch policy |
| `mv-herdr` | Argv construction for every Herdr subcommand, JSON envelope parsing, subprocess execution, the `HERDR_BIN_PATH` override, a `fake-herdr` binary for tests | Fleet locking, task records |
| `mv-state` | Everything under a project's `.multiverse/` directory: routing log and fingerprint, task directories, worktrees, scratch panes, activity, backlog, mail | Starting Herdr agents directly |
| `mv-engine` | Role selection, dispatch planning, the task runner, council coordination, prompt/skill embedding, usage and quota tracking | CLI argument parsing, terminal rendering |
| `mv-board` | The plain-text board renderer and the `ratatui`-based `--watch` view | Writing files |
| `mv-cli` | `clap` argument parsing, command dispatch, the single exception-to-exit-code boundary | Business logic |

### Module layout

Wave 0 closed each crate's `lib.rs` module list. Implementations fill those
files; they do not add new modules by editing another lane's `lib.rs`. Every
module below is implemented today — none of the eight crates has a
remaining module-list-only stub.

| Crate | Modules (`src/*.rs`) | Notes |
|---|---|---|
| `mv-win` | `file`, `host`, `job`, `list`, `lock`, `open`, `private`, `process`, `rename`, `session`, `table`, `this_process`, `time` | Windows only; the crate is empty elsewhere. `file` opens a file or folder for questions only, without following a final reparse point, and reports its identity, link count, reparse tag, times, and whether its volume enforces access lists. `host` gives random bytes and the free space of a volume. `open` opens or creates one child relative to a held directory handle, by a checked name or by one that Windows listed. `list` reads the names in a held folder. The pure tests of these two also run off Windows. `rename` creates a private file below such a handle and gives it its name in one step (see [Atomic replacement on Windows](#atomic-replacement-on-windows)). `lock` holds the byte-range locks (see [Windows file locks](#windows-file-locks)) and removes an open entry at once (see [Guarded folders on Windows](#guarded-folders-on-windows)). `private` creates private files and folders and reports the owner of an open one and whether it is private (see [Private files on Windows](#private-files-on-windows)). `process` starts a program inside its own job object with an explicit list of inherited handles, waits for it with a deadline, and kills the whole job. `job` holds that job object and open processes. `session` names the sign-in this process belongs to. `table` lists the running processes with their creation times, so that a parent is never a stranger with a reused number, and ends one process only if number and time both match. `this_process` gives this process's own creation time and keeps Ctrl+C from ending it |
| `mv-core` | `atomic`, `crc32`, `error`, `exit`, `folder` (Windows only), `host`, `id`, `in_use` (Windows only), `lock`, `path`, `private`, `proc`, `redact`, `secure_open`, `time` | Implemented |
| `mv-config` | `edit`, `error`, `load`, `migrate`, `placeholder`, `roles`, `roster` | Implemented (including single-seat placement keys on `[projects.<name>]` and `[seats.<seat>]`, `[heavy]`, `[accounts.<name>.usage]` validation for `kind = "file" \| "command" \| "http-json"`, `auth_env`/`auth_file`, and RFC 6901 `map` pointers) |
| `mv-herdr` | `argv`, `envelope`, `error`, `run`, `shapes`, plus `bin/fake-herdr.rs` | Implemented |
| `mv-state` | `activity`, `backlog`, `breaker_store`, `gauge`, `grant_store`, `halt`, `heavy_store`, `hostsleep_store`, `index`, `lifecycle`, `log`, `mail`, `notify`, `notify_episodes`, `nudge_memory`, `pane_watch_store`, `paths`, `scratch`, `seatstate_store`, `tasks`, `worktrees` | Implemented (`grant_store` persists fleet reservations in `<state>/grant-state.json` under `dispatch.lock` for mutations and exposes lock-free `load_snapshot` for `workers`, `accounts`, `board`, and `status`; `heavy_store` is the FIFO heavy-job slot queue under `<state>/heavy/`, a slot being an inherited `flock` on `<pool>.slot.lock` that the kernel frees when the job's last process exits, with a lock-free `snapshot` for `heavy status` and `status --json`; `worktrees` truncates `.multiverse/worktrees.lock`'s diagnostic PID to 0 bytes on clean release while still holding `flock`, preserving the inode) |
| `mv-engine` | `blocking_prompt`, `breaker`, `brief`, `codex_trust`, `codex_worktree_permissions`, `council`, `directives`, `dispatch`, `dockerreport`, `fleet_start`, `gateway`, `grok_trust`, `grok_usage`, `health`, `hostdisk`, `hostsleep`, `input_line`, `lane_diff`, `limits`, `nexus_seed`, `plugin`, `prompts`, `risk_paths`, `runner`, `seatstate`, `selector`, `skills`, `sweep_nudges`, `trust`, `usage` | Implemented as libraries. `runner`/`council`/`fleet_start` are all now called from `mv-cli` (`dispatch --yes`, `council --yes`/`--dry-run`, `start`/`stop`) — see [Commands](#commands) below. `input_line` is the one path an automatic prompt takes to `agent prompt`: `send_prompt` reads the styled screen, refuses when the input box holds text, and sends in the very next Herdr call (see [Input line check](configuration.md#input-line-check)). `usage` implements configured provider normalization (`normalize_usage_provider`) and explicit refresh (`refresh_usage_provider` for `file`, `command`, and bounded `curl` `http-json` with bearer auth on stdin only) via `refresh_configured_usage_providers`, called only from `status --write`, `sweep --tick` and non-dry-run `dispatch` |
| `mv-board` | `accounts`, `card`, `columns`, `layout`, `render`, `status_cards`, `watch` | Implemented |
| `mv-cli` | `args`, `commands`, `exit`, `main`, plus `bin/multiverse-quiet.rs` | Parsing, authorization, and exit mapping implemented. Every command handler calls real library code, each with its own documented scope cuts short of full Python parity (see the table below and each handler's own module doc) |

The Herdr client's Windows contracts and tests are documented in
[Herdr client on Windows](windows-herdr.md).

Mail `events` and dispatch-queue `telemetry.jsonl` use the routing log's
shared append recovery. Mail holds `events.lock` and syncs all file metadata;
telemetry holds `queue.lock` and uses `sync_data`. A failed write or sync
truncates the attempted append back to its starting offset. Before appending,
an unterminated checksummed `v=1` routing record or a complete telemetry
JSON object is completed with a newline before appending. Every unterminated
legacy routing or mail-event TSV tail is quarantined, even when its prefix
looks readable: checksum-free TSV cannot prove that later fields were not
lost. Unknown routing schemas are quarantined too. Quarantine writes the
exact fragment to a mode `0600` temporary file in the same directory, syncs
it, atomically publishes a `<file>.torn-<timestamp>` hard link without replacing
an existing sidecar, and syncs the parent directory before truncating and
syncing the source. Temporary files are removed best effort on failure. If
publication or the directory sync fails, the source stays unchanged and the
append is refused; an already published sidecar may remain as duplicate
evidence. Successful quarantine emits one stderr warning. The next record
always starts on a fresh line.
Telemetry errors remain warnings to queue operations, so a committed ticket
survives. The routing log and its lock are opened with
`O_NOFOLLOW`, so a symlinked `routing.log` is never appended through.

Before telemetry append recovery, while holding `queue.lock`, a current
`telemetry.jsonl` larger than the fixed 4 MiB limit is renamed to
`telemetry.jsonl.1`, replacing the previous generation. The parent directory
is fsynced after the rename, and an empty mode `0600` current file is
published with the atomic-write helper and directory fsync. Only one previous
generation is retained; the event being appended goes into the current file.
The size check precedes the append, so an append may take the current file
over the limit before the next append rotates it. There is no config key.

Telemetry readers use the current file by default. Queue list and drain's
unchanged-skip lookup also read `.1` for tickets still waiting that have no
valid event in the current file. They use only archived Skip events, keeping
the last skip reason visible and avoiding a duplicate Skip for an unchanged
reason after rotation. Archived Start events do not contribute to ETA or
per-project wait aggregates; those samples come only from the current file,
alongside live ticket waits. Status reads only the current file. Both files
skip damaged, non-UTF-8, or unknown-kind lines and report the path and line
numbers in a warning when read. Missing files are silent, and readers never
rewrite either generation.

Every append to `routing.log` updates `routing.log.index.fp`, a fingerprint
that lets the next writer allocate a `seq` without scanning the whole log. It
is one JSON object:

| Field | Meaning |
|---|---|
| `dev`, `ino` | Device and inode of `routing.log` |
| `boundary` | Log length in bytes that the fingerprint covers |
| `hash` | `crlf-v2:` plus the SHA-1 of the first and last 4096 bytes up to `boundary` |
| `high_water_seq` | Highest `seq` up to `boundary` |

A missing, damaged or non-matching fingerprint causes a full scan, and the
next append rewrites it. Earlier versions also wrote `routing.log.index`, one
JSON line per record, and four more fingerprint fields: `index_len`,
`index_mtime_secs`, `index_mtime_nanos` and `count`. The index is no longer
written or read, and those fields are ignored. A leftover index file is
harmless and can be deleted. An earlier version that needs the four fields
rejects the new fingerprint and does a full scan.

Routing-log readers decode a `\r\n` line as its `\n` equivalent. The scan
normalizes all metadata fields, including `seq`, while preserving the source
bytes and byte offsets. The `crlf-v2:` prefix rejects fingerprints made by
the earlier CRLF parser before allocating a sequence. A versioned record
whose `v` is an integer above 1 comes from a newer schema. Readers skip it
without failing, and its `seq` still counts toward the next sequence. The
other damaged lines (a bad checksum, invalid UTF-8, a torn tail) are skipped
the same way, so the good records around them stay usable. `tasks` and
`backlog list` name each skipped line on stderr
(`warning: routing log <path> line <n>: ...`) and word newer-schema records
differently from damage. The board counts both in its header. A
`routing.log` that exists but cannot be read is never treated as an empty
history. A scoped `tasks --reconcile` exits 1 immediately. A fleet pass
(outside-project cwd, hub cwd, or several named projects) names each failed
project on stderr, skips its reconciliation and queued starts, continues the
healthy projects, then exits 1. Unreadable histories include a directory, a
symlink (refused without being followed,
whatever its target), another non-regular file, or a failed open such as
mode 000. `tasks`, `tasks --reconcile`, `backlog list` and backlog item
lookup fail with exit 1 and `routing history unreadable: <path>: <reason>`
followed by the recovery text in the reader-policy table, as `activity`
already does. The board still renders (exit 0) with that line
plus `reconcile skipped` in its header and does not reconcile that project,
the same posture as `herdr unavailable`. `sweep` (bare and `--tick`) prints
`<project>: degraded: routing history unreadable: <path>: <reason>; <recovery text>; reconcile skipped`
in place of that project's summary line, skips its pass, leaves its queued
tickets waiting, sweeps the other projects, and exits 0 for routing damage
alone. Admission-store, passdown-sidecar, and quota-record failures can
still make the same sweep exit 1, as the reader-policy table below
describes. `status --json` gives that project an `error` string naming
the file relative to the project (`.multiverse/routing.log`) with a fixed
reason, and nulls every history-derived field; plain `status` prints the same
text as a `degraded:` line. Dispatch and council admission refuse unreadable
project or required fleet history, including during seat waits. Own queues
on their pinned seat can proceed despite unreadable foreign history when no
shared seat cap requires it; fleet queues, off-pin seats, and shared caps
still require readable fleet history ([capacity readers (`fleet_histories`)][fleet-history]).
Dispatch's `--reviewing` lane resolution, author-vendor exclusion, and
reviewer budget also refuse.
[Queue cancellation (`already_started`)][queue-history] checks only the ticket's project and
skips damaged lines; a genuinely unreadable history still refuses
cancellation. The queue drain's already-started check reads history the
same way: damaged lines are skipped, and an unreadable log keeps the ticket
queued with that refusal as its visible skip reason.
If a ticket's project is no longer configured, the drain also leaves it waiting
and records ``project <name> is not configured; restore it in the config or run
`multiverse queue cancel <task-id>` to remove the ticket`` as its skip reason.
`queue` lists that reason. Restoring the project makes the ticket eligible on
the next drain; `queue cancel <task-id>` still removes it without checking
history and prints a note saying so. Closed-card and already-started tickets
are still dropped.
Grant card selection and notices, reset targeting, scratch ownership, and
task correction also refuse unknown history rather than infer an absent
record. See the [admission and lookup readers (`plan_dispatch_checked_with_quota_and_grants`, `resolve_reviewing_lane`)][routing-decisions],
[council counts (`live_open_counts`)][council-history], [grant readers (`resolve_open_card`, `resolve_notice_text`)][grant-history],
[reset targeting (`snapshot_stranded_panes`)][reset-history], [scratch ownership (`resolve_context`)][scratch-history], and
[task corrections (`supersede`, `acknowledge`)][correction-history]. The history reader
opens the log once (`O_NOFOLLOW`, non-blocking), `fstat`s that descriptor,
and reads the same descriptor, so a path swapped after the check is never
followed. A missing `routing.log` is still a project with no history.

### Task directory layout

Each dispatched task has one directory, `.multiverse/tasks/<task-id>/`. It is
in the lane's worktree for a role that writes, and in the project checkout
for a read-only role. Dispatch creates it exclusively and never reuses one.

| File | Written by | Contents |
|---|---|---|
| `launch-id` | Dispatch, before the brief | Random id of the run that created the directory: 32 lowercase hex digits, no newline, mode 0600 |
| `brief.md` | Dispatch | The assignment |
| `cited/<task-id>.result.md` | Dispatch | Read-only copies of cited tasks' results, if any |
| `launch.sh` | Dispatch | The launch line, for seats with a configured command, or with vendor args Herdr cannot safely type |
| `result.md` | The agent | Findings |
| `status` | The agent, last | `done`, `blocked` or `failed`; no file means still running |
| `revise`, `retire` | The agent, optional | Files it asks others to change; branches an assessment allows archiving |

The run's `event=dispatch` line in `routing.log` repeats the id as
`launch_id=`. Commands that read recorded history (`tasks`, `sweep`, `board`,
`status`) accept a `status` file as the current run's when either of these
holds:

- Its mtime is no more than two seconds before the run's `event=started`
  time (or its `event=dispatch` time, if it never started).
- The `launch-id` beside it matches the task's newest `event=dispatch` line.
  This keeps a status written after the host clock stepped back.

Without a matching id only the mtime counts. That covers a directory left by
an earlier run of the same task id, and tasks dispatched by versions that
wrote no id. Agents never need to read or write `launch-id`.

## Commands

`multiverse` requires a subcommand. Global `--config PATH` is accepted on
the root command and on every leaf. `dispatch` and `council` refuse to run
without `--yes` or `--dry-run` (exit 1, naming the flag) in
`commands::authorization` before reaching their main execution handlers:
`dispatch` returns the generic refusal immediately, while `council`
deliberately seats the real council and prints its roster via
`council::refuse_without_yes` before refusing. Unknown `--role` values,
including the retired names and `nexus`, exit 3. Usage errors from clap
exit 2. Help and `--version` exit 0.

`--role` accepts the worker keys `scout`, `builder`, `archivist`, `critic`,
`seer`, `council`, `artisan`, `watcher`. Nexus is launched by `start`, not
by `--role`. `council` is also a dedicated subcommand.

The table below is the clap surface and what each handler actually does
today. "Real" means the handler reads/writes real state and is covered by
its own module's tests (several also have a pinned conformance scenario);
it does not mean every flag of that command is implemented, only that the
command is not a blanket stub. Every command below is real; several rows
note scope cuts short of full Python parity rather than a missing CLI
binding — see each one's own module doc for the complete list.

| Command | Purpose | Status |
|---|---|---|
| `dispatch` | Scoped task to a worker; execution requires `--yes` | Real: `--dry-run` reports the plan (seat selection, breaker/degrade policy); `--yes` drives the real `mv-engine::runner::dispatch` against `ProcessHerdr`, including `--into` lane adoption, a bounded `lane_setup` timeout, and real breaker trial claims (agent names use the shared naming budget, a task-id collision rebind supersedes its predecessor, and `--into` / `--from-revise` rebind failed-to-start leftovers in task dirs, evidence captures, or the routing log with a `-N` suffix; a dispatch that fails before its routing-log record rolls back only what that attempt created under a task id it proved unused beforehand — its task directory and, for a writer, the fresh lane, branch, and base ref — keeping, with a warning, a lane holding commits, tracked or staged changes, or untracked or ignored files other than its own unchanged ones, a lane a live pane is inside or one Herdr cannot list panes for, and everything when the routing log is unreadable; a live dispatch links every known backlog id named in the title or goal, and a merge closes those cards only with `--covers-card` or a standalone `covers-card` token in the title or goal — otherwise it annotates each linked card with the merge commit and leaves it open; see `commands::dispatch`'s own module doc for what is not yet ported to full Python parity: Python's race-narrowing second dirty check immediately before the predecessor's pane close) |
| `halt on\|off\|status` | Fleet halt | Real |
| `scratch open\|read\|close` | Isolated scratch panes | Real; a pane record is published complete and never replaces an existing record, with a fallback on filesystems without no-replace rename |
| `start` | Start or focus Nexus for the current or selected projects | Real: opens a live Nexus pane through `mv-engine::fleet_start`, bare `start` resolves the registered project for `cwd` (including the `multiverse` hub from its home dir), focusing its open Nexus pane or starting it when closed (and falling back to the project listing plus a hint outside any registered project), and `--reseed` on an already-open project now re-points its live session (dialog/blocked detection, agent-identity-by-name matching, retry-with-probe landing confirmation). Also ported: the project-level concurrency lock around check-then-create, the Claude deny-list launch wrapper (`mv-engine::trust::claude_orchestrator_launch`), the `--dashboard` tab, the seed's per-role dispatch-availability table (each configured chain walked through the same selector a real dispatch uses), and Python's agent-naming budget (with the current `nexu` role code; a lookup also matches Python's `orch` panes) (`commands::start`'s own module doc) |
| `down` | Halt dispatch, ask each project's Nexus to wrap, then close its workspace | Real, Rust-only: thin CLI orchestration over `halt on` (reason prefixed `fleet down: `), a wrap prompt delivered to each open project's live Nexus through the same `deliver_prompt_to` path `start --reseed` uses, and a poll of `.multiverse/passdown.state` until it reads `wrapped` behind a non-empty `.multiverse/PASSDOWN.md`. Closes a wrapped workspace only once every live agent in it — not only the Nexus — is idle or done. Never runs `docker` or `compose`; never commits or merges, never passes `--force` to a close; a project with no open Nexus is skipped with a warning, never started as a side effect. `--for-upgrade` delegates to `upgrade-prep` (see `commands::lifecycle`'s own module doc) |
| `upgrade-prep` | Halt dispatch, wrap each open Nexus hub-last, and write the upgrade-resume manifest | Real, Rust-only: halts dispatch, wraps open Nexus sessions hub-last with a live progress view, rescues lane artifacts before closing (keeping conflicts/busy workspaces open), and writes `<state_dir>/lifecycle/upgrade-resume.json` (`--reason`, `--timeout`, `--dry-run`, repeatable `--project`, and positional `projects...`; `down --for-upgrade` is an alias; see `commands::lifecycle`'s own module doc) |
| `up` | Start project Nexus sessions and confirm bring-up | Real, Rust-only: bare `up` detects an active upgrade manifest, reopens only its previously open, autostart-enabled projects through `start` in-process, and requires the hub's `up` confirmation before opening other projects. Failed resume retains the manifest and halt for retry; success consumes the manifest and clears only the prep-owned halt with its original reason and timestamp. Explicit project names or no active manifest use ordinary startup, waiting on pending PASSDOWNs and clearing only a `fleet down: ` halt. See [upgrade lifecycle](install.md#upgrade-prep-multiverse-upgrade-prep--multiverse-down---for-upgrade) and `commands::lifecycle`. |
| `projects` | List configured projects, or `projects rename <old> <new> [--path <new-dir>] [--dry-run] [--wait <dur>]` to transactionally rename a project | Real (`commands::projects` + `mv-engine::fleet_start::project_rename`, `mv-config::edit::rename_project`; records `previous_names` alias so append-only `routing.log` history stays untouched, backs up under `<state_dir>/backups/`, rolls back on file failure, repairs git worktrees on `--path`, and renames the Herdr workspace label and live Nexus/lane agent names with warn-only failure handling) |
| `stop` | Stop project sessions | Real |
| `add` | Register an existing project | Real (comment-preserving `toml_edit` insert via `mv-config::edit::append_project` under the `<config>.lock` sidecar lock, validated with `load_config_str` before an atomic write; refuses an inline `projects = { ... }` table with exit 3; `--seat SEAT` writes only `seat = "SEAT"`, and an unknown seat exits 2 before anything is written) |
| `new` | Create, register, and start a project | Real for create/register; its final step runs `start` in-process from the same resolved config file, so a global `--config <path>` is honored for both the registration and the start. `--seat` behaves as on `add`, and an unknown seat exits 2 before any directory is created |
| `onboard` | Interactive first-run setup | Real, Rust-only: writes `config.toml` from `config.example.toml`, walks vendor seats, offers recommended chains and model tiers, and can register the first project (`commands::onboard`'s own module doc). `--non-interactive` applies those defaults; `--dry-run` prints the plan without writing; a config that already has accounts is left untouched unless `--yes` (or interactive confirmation). The first-project write takes `add`'s `<config>.lock`, previews the same `toml_edit` bytes it commits, and re-parses them through `mv_config::load` before replacing the file |
| `tasks` | Inspect or update project tasks | Real for listing/reconcile/`--close-stranded`/`--reclaimable`/`--supersede`/`--acknowledge` (each a dry run by default, `--yes` to write); `--acknowledged` only lists the outcomes behind the board's `N acknowledged outcomes` line; the listing also runs Python's `converge_stale` pass through `mv_state::tasks::sweep_project_with_tasks` — auto-supersede first, with no elapsed-time gate, then lease-expire the remaining AWAITING tasks (`commands::tasks`'s own module doc) |
| `board` | One-shot text board; `--watch` redraws it on an interval as the interactive view | Real |
| `council` | Ask Council; execution requires `--yes` | Real: a missing `--yes` seats the roster and prints it before refusing; `--yes` convenes every seated seat through `mv-engine::council::convene` against `ProcessHerdr` and prints a per-seat result line before the tally; seating reads one live `agent list` for capped seats' open counts — a failed reply, missing/non-array `result.agents`, non-object record, or record without a string `pane_id` fails closed so capped-seat capacity is unknown and counts as full, never as an empty fleet (an explicit empty array is trusted; Council counts do not require `cwd`) — and `accounts prefer` reorders the council chain (see `commands::council`'s own module doc for the remaining scope cut: no post-start grace-window credit on that open count) |
| `accounts` | List accounts, or `trip` / `reset` / `limit` / `usage` / `lend` / `prefer` / `statusline` | Real (`statusline` manages a Claude seat's `settings.json` usage `statusLine` via `--install ACCOUNT`, `--uninstall ACCOUNT`, `--dry-run`, and `--force`) |
| `seat show` | Inspect an account seat | Real |
| `worktrees` | Inspect, prune, rescue, restore, or merge task worktrees | Real (`.multiverse/worktrees.lock` writes the live holder PID while locked and clears it on clean release while still holding `flock`, keeping the lock inode intact) |
| `check` | Readiness (exit 0 ready, 3 needs configuration) | Real |
| `doctor` | Installation prerequisites (exit 0 pass, 1 fail) | Real |
| `import-python` | Copy a standalone Python install's config and fleet state into this install's config/state directories | Real: copies only, never moves or deletes the source; refuses to overwrite an existing destination file without `--force`; a new destination is published complete and never replaces a file that appeared after the preflight check (that copy fails), with a fallback on filesystems without no-replace rename |
| `presence` | Operator presence (exit 2 if unknown) | Real: reads macOS's HID idle timer (`ioreg -c IOHIDSystem`) and reports active/away/unknown with exit 0/1/2; any probe failure, including a non-macOS host, reports `unknown` (`commands::presence`'s own module doc) |
| `health` | Fleet health | Real |
| `status` | Read or atomically write the versioned fleet status feed (`--json`, `--write`) | Real, Rust-only: `--json` prints one line of schema v1 JSON without writing; `--write` atomically writes the identical bytes to `<state>/status/status.json` (mode `0600`, refusing a symlinked `status` directory); `--json --write` writes and prints the same bytes; plain `status` prints a short text view of each project's seat, queue, Critic review mode, and borrowed Critics from config and routing logs only, never asking Herdr or writing. Emits `fleet` (`halt`, lock-free `fleet.heavy_slots` from `heavy_store::snapshot` — per configured pool `capacity`, `held`, `orphaned`, `external` (an outside `host_lock` holder), `holders[]` and `waiting[]`, `null` only when the heavy store is unreadable — and lock-free `fleet.grants` from `grant_store::load_snapshot`), `seats` (stored `<state>/gauge-state.json` only; `source` is `builtin:<vendor>` or `provider:file`/`provider:command`/`provider:http-json`, and `last_error` is the provider's last fixed error kind or `null`), `projects`, and `blocked[]` (one visible pane read per Herdr-`blocked` agent, classified into `dialog_kind` and `rule`, pane text and quote discarded in memory). Never reconciles or stamps `orchestrator-pass`; `--json` alone never runs usage providers (only `--write` refreshes configured providers), and neither mode spawns `grok` or touches the Claude token cache; Herdr-derived fields including `blocked` are `null` (never `0` or `[]`) when Herdr is unreachable, and a project whose routing history is unreadable gets an `error` string with its history fields `null`, while `fleet.heavy_slots` and `fleet.grants` stay populated from disk. Shares writer-free fleet facts with `board` via `commands::fleet_facts`. Snapshots are also written by `multiverse plugin event` (`trigger: "event"`), `sweep --tick` (`trigger: "tick"`), and the optional timer status job (`trigger: "timer"`) (`commands::status`) |
| `review-policy` | Effective review policy | Real |
| `sweep` | Inspect and maintain fleet state | Real (every nudge and the `--tick` heartbeat go through `mv_engine::input_line` and are retried on the next pass when held back; `sweep` and `sweep --tick` expire due operator lane grants once per pass even during a halt; non-dry-run, non-read-only `sweep --tick` refreshes `<state>/status/status.json` with `trigger: "tick"`, including during a halt) |
| `timer` | `install` / `uninstall` / `status` for the opt-in host `sweep --tick` and optional `status --write` timers | Real, Rust-only: manages launchd or `systemd --user` periodic units, or tasks in Task Scheduler on Windows (through `multiverse-quiet.exe` if it is there, see [Host timer on Windows](configuration.md#host-timer-on-windows)), outside any Nexus (`install` takes `--interval-minutes N` from 1–1440, default 60, for `sweep --tick`, optional `--status-interval-seconds N` from 10–3600 adding a second unit `multiverse.status-write` / `multiverse-status-write.{service,timer}` with `AccuracySec=1s` and `UnsetEnvironment=MULTIVERSE_READ_ONLY` running `status --write --trigger timer --interval-seconds N`, and `--dry-run`; without `systemd --user`, prints crontab lines requiring a multiple of 60 for the status job; `uninstall` takes `--dry-run` and removes both units, refusing unmarked files; `status` reports both units and `<state>/status/status.json`'s last write before `backup tick: needed\|not needed`) |
| `notify` | Queue, flush or check operator notifications | Real; `--check` and the send log are Rust-only |
| `inspect` | Inspect project context | Real |
| `result` | Read a task result | Real |
| `activity` | `send` / `reply` / `close` / `show` / `broadcast` / `nudge` / `inbox` / `update` | Real for all eight: `nudge` types Python's exact `NUDGE_PROMPT` into each permitted recipient's live Nexus pane and confirms it landed through the same `FleetState::orchestrator_agent` / `deliver_prompt_to` pair `start --reseed` uses. Before typing, `nudge_one` `agent read`s and runs `dialog_or_menu_reason`; a parked dialog is never sent keystrokes, nor is an input line that already holds text, whether the agent is idle or working (`mv_engine::input_line`). An already-working agent is otherwise prompted once and reported unverifiable, and the summary is the reached/unconfirmed/unverifiable/unreached/skipped split (`commands::activity`'s own module doc) |
| `backlog` | `add` / `list` / `done` / `reopen` / `annotate` / `reprioritize` / `retitle` / `show` / `ask` / `mark-asked` / `answer` | Real |
| `directives set\|show` | Standing project directives | Real |
| `heavy run\|status` | Serialize heavy commands through FIFO job slots | Real, Rust-only: `run [--pool local\|remote\|auto] [--wait DURATION\|--no-wait] [--task ID] [--label TEXT] -- <command>...` queues on `mv_state::heavy_store` and holds the pool's slot until the command and every descendant that inherited it exit; busy or timed out exits 1, usage 2, configuration 3, otherwise the child's exit code (signal deaths as 128+n); `SIGINT`/`SIGTERM` are forwarded to the child. `--pool remote` (or `auto` with `[heavy] build_host`) admits against the remote pool and exports `MULTIVERSE_HEAVY_HOST`. The wrapper never opens an SSH session for the command; when `[heavy] remote_max_load` is set, a remote waiter whose turn it is reads the build host's 5-minute load over one short `ssh` command bounded by the remaining `--wait`, outside the queue lock, and keeps its FIFO position without a slot while the load is over the limit or unreadable. When `[heavy] remote_probe` is true it runs `ssh -G <alias>` locally (config dump, no connect), then TCP-connects to the resolved host:port with a 3s timeout before enqueueing. When `[heavy] remote_max_runtime` is set, an admitted remote run past the bound is sent TERM, then KILL after a 5s grace, and exits 1; `heavy status` shows each remote holder's age against the bound. `heavy suite` applies those three settings the same way: it probes before enqueue when `remote_probe` is true, holds admission under `remote_max_load` without taking a slot, and bounds an admitted suite with TERM, a 5s grace, KILL and exit 1 when `remote_max_runtime` is set. `run` still joins the FIFO queue under `MULTIVERSE_READ_ONLY=1`; `status [--json] [--pool local\|remote]` creates no state and still works there (`commands::heavy`; config in [`[heavy]`](configuration.md#heavy-heavy-job-slots)) |
| `workers` | List worker sessions | Real: auto-reconciles unrecorded outcomes through `mv_state::tasks::reconcile_project` unless `--read-only` (`commands::workers`'s own module doc) |
| `pickers` | List panes with an open picker, or (`--decisions`) every project's `asked` cards; `--focus N\|PANE` jumps to a pane; `--pass-on CARD` sends an answer to its project | Real, Rust-only: one `herdr agent list` plus one `pane read --source visible` per live agent; lists Herdr-`blocked` panes and panes whose visible tail matches `pane_has_open_menu` / `parse_orchestrator_picker` (the `done`+menu case). `--focus` runs `herdr agent focus` only — never `agent prompt`, never keystrokes into the target. `--decisions` only lists: an answer from the local page (`by=local-page`) is `waiting`, and `sent` only once the hub's verified, unrelayed mail to the project holds the exact `ANSWERED ON THE LOCAL PAGE` line for it; the form is in the [cheat sheet](cheat-sheet.md#passing-on-an-answer-from-the-local-page). An answer whose card changed after it is `void` and never sent. An answer the project wrote with `backlog answer` is `recorded`. `--pass-on` sends the line through the code of `activity send`, and only from the hub's own claimed session (`commands::pickers`) |
| `web` | Show every project's `asked` cards on a local web page and answer the ordinary ones (`--no-open` prints the link) | Real, Rust-only: a std `TcpListener` on 127.0.0.1 with four fixed routes (the page, the exchange of a one-time code for a session token, the cards as JSON, an answer), one request per connection. It shares `pickers`' card collection, hub check and agent check. The server decides which cards get buttons and gives each a random single-use ticket for exactly that card; an answer holds only the ticket and the option's number. It writes through `mv_state::backlog::answer`, which checks under the project lock that the card is still `asked`, ordinary, unanswered and unchanged in every field, and records `by=local-page`, which no other command can write, with the option's number and text and a digest of the question. Everything that shows or sends the answer later uses that record. Then it leaves an unverified pointer in the hub's inbox and never mails the project: the hub's claimed session is the only signer. Started by an agent or under `MULTIVERSE_READ_ONLY=1`, it only shows the cards (`commands::web`) |
| `queue` | List or cancel fleet dispatch-queue tickets (`list`, `cancel <task>`, `--json`) | Real, Rust-only: lock-free snapshot of `<state>/dispatch-queue/`; wait/ETA/JSON roll-up in `mv_engine::queue`; cancel takes `dispatch.lock` then `queue.lock`. Empty and missing queues exit 0 and create nothing. Unknown id exits 3; already-started exits 1; `MULTIVERSE_READ_ONLY=1` refuses cancel with exit 1 (`commands::queue`) |
| `grant` | Reserve fleet lanes for a project and notify its Nexus (`--list`, `--revoke`, `--notify`) | Real, Rust-only: persists time-limited reservations in `<state>/grant-state.json` under `dispatch.lock` (`--lanes`, `--seat`, `--for`, `--role`, `--reason`, `--card`, `--brief`) and delivers hub mail + a safe Nexus nudge whose text follows `--card` (+ optional `--brief`), `--brief` alone, custom `--reason`, or the project's top READY card fallback; a nudge held back by the input line check spends no attempt; enforced in `dispatch` admission and displayed in `workers`, `accounts`, `board`, and `status --json` (`commands::grant`) |
| `config migrate` | One-shot role-key rewrite, dry-run or in place with backup | Real |

`activity inbox` takes `--as-nexus` (help text: authorize acknowledging as
the Nexus); `--as-orchestrator` is rejected outright, not accepted as an
alias — release policy. The handler honors it: a process carrying a
dispatched task id (`MULTIVERSE_TASK_ID`) never advances the read cursor
on a plain read, matching Python's "a specialist must never advance the
Nexus's own mail read" rule, unless `--as-nexus` is passed.
`--replay-since SEQ` / `--replay-last N` re-show past mail through
`mv_state::activity::replay_inbox` without ever touching the cursor; both
are refused together with each other, with `--peek`, or with `--as-nexus`.

Plugin actions in `herdr-plugin.toml` invoke the same binary:
`multiverse-doctor`, `multiverse-check`, `multiverse-accounts`,
`multiverse-tasks`, `multiverse-board`, `multiverse-start`,
`multiverse-workers`, `multiverse-import-python`, `multiverse-dashboard`
(opens or focuses the `dashboard` pane), `multiverse-pickers` (opens or
focuses the `pickers` pane), `multiverse-inspect-task` (runs
`tasks --read-only --for-pane` for the focused pane),
`multiverse-reclaim-preview` (runs `tasks --read-only --reclaimable`),
the `dashboard` pane (`board --all --read-only` once, followed by an
interactive shell prompt), and the `pickers` pane (`pickers` once, then on
a tty `pickers --decisions` and a prompt to focus a picker, then an
interactive shell).
`multiverse-start` runs the same `start` handler as the CLI.
`dispatch` and `council` are deliberately absent from the action list.
See [`docs/install.md`](install.md) for the install path.

Every runtime manifest command uses the hidden `multiverse plugin` group.
The old shell scripts stay for one more release for older loaded manifests.
`plugin action <words...>`,
`plugin inspect-task` and `plugin reclaim-preview` behave as
`scripts/plugin-action.sh`, `scripts/inspect-task.sh` and
`scripts/reclaim-preview.sh` do; `mv_engine::plugin` holds their rules and
`scripts/tests/test_plugin_parity.py` compares the two sides. The build hook
still runs `scripts/bootstrap-plugin.sh`; a linked checkout must build and
copy `bin/multiverse` before linking (see [local development](install.md#local-development)).
On Windows these refuse, until the form of `MULTIVERSE_INVOCATION` there is decided.

`plugin open dashboard|pickers` behaves as `scripts/open-dashboard.sh` and
`scripts/open-pickers.sh` do: it focuses the pane if it is open, first in the
workspace `HERDR_WORKSPACE_ID` names and then in any other, and opens it
otherwise. It needs no configuration, Herdr sees every `HERDR_*` variable, and
the output and the exit code are Herdr's own. Unlike the scripts it gives
`herdr pane list` 30 seconds, so that a Herdr that hangs ends the action with
exit 1 and does not block it for ever. A list that is not JSON counts as "not
open", and a bad record in it is skipped.

`plugin pane dashboard|pickers` behaves as `scripts/dashboard-pane.sh` and
`scripts/pickers-pane.sh` do. Each report runs in a child process, which alone
gets the managed environment. Then the program replaces itself with `$SHELL`,
or `/bin/sh` when that is unset or cannot be run, also after a failed report.
At a terminal the pickers pane asks for a number and looks it up in the rows it
printed, never in a new scan. On Windows it stops with an error instead of the
shell: that needs a Ctrl+C handler first.

`plugin event` behaves as `scripts/reconcile-event.sh` does. It finds the task
of the pane an event names. When the status file of that task holds an outcome
that is not recorded yet, it runs `tasks --reconcile` for that project and then
`status --write --trigger event`, each in a child process; otherwise it exits 0
without a word. `mv_state::event_debounce` lets one event per task through in
5 seconds (`MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS`). It shares the script's
stamps in `reconcile-event/` below the plugin state, and has a lock of its own
there, `debounce.lock`.

## Runtime model

Herdr Multiverse is **synchronous**. It maps `subprocess`-style execution to
`std::process::Command`, maps file locking to a blocking `flock`, and uses a
small, bounded thread pool only where the reference implementation already
used threads (starting a handful of agent seats in parallel). There is no
`tokio` dependency in the workspace.

The reason is structural, not a style preference: the fleet lock is held
*across* a Herdr subprocess call in several code paths. An async runtime
that awaits while holding that lock either blocks its own executor or needs
`spawn_blocking` around every call that matters. If Herdr's CLI ever becomes
too slow for interactive use, the fix is a bounded thread pool inside the
Herdr client, not an async workspace.

## Exit codes

Four exit codes are preserved from the reference implementation and are
part of the stable contract scripts can depend on:

| Code | Meaning |
|---|---|
| `0` | Success, including an honest no-op |
| `1` | Operation failed |
| `2` | Usage error, or an inconclusive presence check |
| `3` | Configuration problem that needs a human decision, not a crash |

`mv-cli` maps clap usage to 2, unknown `--role` to 3, and missing `--yes`
on `dispatch`/`council` to 1. Library
crates return typed errors (`thiserror`); only `mv-cli` converts an error
into a process exit code and a printed message. Herdr's own exit codes
and JSON error envelopes are never reinterpreted as Multiverse's own exit
status.

Doctor stays 0/1. Check stays 0/3 for configuration findings; unreadable admission state exits 1.

### Damaged-state reader policy

The table separates missing files, damaged bytes, and filesystem failures.
`<path>` and `<reason>` stand for values inserted by the code.
Recovery text in backticks quotes the refusal; “none” means the code gives
no recovery step. Gauge and telemetry display damage does not by itself
fail a command. The linked readers and callers define each row.

Same-format readers ignore unknown fields when interpreting known fields;
this does not promise every writer preserves them. Breaker, gauge, notify
outbox, quota-park, and seat-state entries retain extras on rewrite.
Unknown enum values in decision records fail closed: heavy rejects the
record; lifecycle loads unknown strings for diagnostics but refuses prep
and resume. Telemetry instead skips unknown event kinds, mail keeps unknown
event names, and routing skips newer-version lines. Breaker `kind` and
`rule` are free-form strings, not validated enums. For future writers, a
breaking interpretation change must bump the manifest/record
`schema_version`, or use a new file name for an unversioned store. Dispatch tickets remain stricter and reject
unknown fields. Sources: [heavy format (`parse_ticket`, `read_holder`)][heavy-format], [manifest format (`LifecycleManifest`)][manifest-format],
[breaker entries (`BreakerEntry`)][breaker-entry], [gauge entries (`GaugeEntry`)][gauge-read],
[outbox records (`QueuedNotification`)][outbox-read], [quota records (`QuotaPark`)][quota-read],
[seat entries (`SeatEntry`)][seat-read], [telemetry (`read_telemetry_checked`)][telemetry-read], [mail events (`read_events_checked`)][mail-read],
and [dispatch tickets (`Ticket`)][ticket-format].

`notify --flush` replays the notify outbox, including claims a killed flush
left behind, within two bounds. Every replayed delivery counts against the
fleet cap of 20 sends an hour, urgent or not. A record over the cap stays
queued, in order, for a later flush and prints `queued`. A record whose
original send attempt is still inside the hour is already counted and is not
counted again.

Records queued more than 24 hours ago expire instead of being sent. A
`queued_at` in the future or unreadable does not count as old. A flush settles
all expired records together, before it sends the younger ones:

1. It mails the hub's own inbox once: the count, the oldest and newest time
   and the sending projects (ten named, the rest counted), redacted, without
   titles or text. The mail's id is made from the records, so trying the same
   set again does not mail again.
2. It appends the full records to `<state_dir>/notify-digested.jsonl` (`0600`,
   outbox line format, never trimmed), and one line each to
   `<state_dir>/notify-sent.jsonl`: `id` (a hash of the queued record),
   `project`, `title`, `queued_at`, `time` (when it expired) and
   `"status": "expired"`.
3. It drops them from the queue. They print `expired, not sent`.

If the mail or a log cannot be written, or no hub project is configured, they
stay queued with a warning on stderr that names what failed, and the younger
records are sent all the same. A crash between the steps can repeat the mail
or a log line, but no record leaves the queue without its line. A flush stops at
the first failure the next alert would meet too: 429, 401/403, a server error,
a timeout, no network, or no `curl`. The records it did not try stay queued.

`sweep --tick` runs the same flush by itself, at most five pushes per tick, and
prints `notify queue:` lines. Expired records do not count as pushes. It runs during a
halt, but not under `--dry-run` or `MULTIVERSE_READ_ONLY=1`, and does nothing
when the queue is empty. Without a topic it pushes nothing, but old records
expire in the same way (`replay_on_tick`); while none is old enough
(`expiry_pending`) it leaves the queue alone and prints nothing.

The queue holds 200 records. When `enqueue` adds one past that, the oldest
leave the queue, each with a line in `<state_dir>/notify-sent.jsonl` that has
the fields of an expired one and `"status": "dropped"`. Their text is not kept
and the hub is not mailed. The line is written first: if it cannot be, nothing
is dropped, the queue grows past 200 and stderr says so. Records a flush or a
crash recovery puts back are not cut.

`notify` prints `sent id=<id> time=<time> status=<status>` only when the server
answered 2xx with a message id. A 2xx without a readable id prints
`accepted, no id` and is not queued, because it would arrive twice. "Sent" is
proof that the ntfy server took the alert, not that a phone showed it. Each
accepted send adds a line with `project`, `title`, `id`, `time` and `status` to
`<state_dir>/notify-sent.jsonl` (`0600`, newest 200 lines; a larger batch of
expired or dropped records is kept whole until the next line), never the topic,
token or body. The direct push of `activity send --ask` is not in that log. A
failed push is queued and stderr names the reason. `notify --check` sends and
writes nothing: it lists the messages the server holds for the topic and the
number left today. All of these exit 0 when the server cannot be reached.

| File | Missing | Damaged or unreadable | Non-regular (symlink or directory) | Decision readers | Display | Exit code | Recovery text |
|---|---|---|---|---|---|---|---|
| [`routing.log` (`read_history`)][routing-read] (including hub `mail/routing.log`) | No history | Skip damaged and newer-schema lines; failed file read is unknown history | Refuse symlink without following it, directory, or other non-regular file | Dispatch and council admission, queue cancel (ticket's configured project only, damaged lines skipped; unconfigured project tickets are removed with a note that history was not checked and exit 0), grant, reset, scratch, task correction, and review lookups refuse required unknown history; pinned own-queue exception described above | [Board (`degraded_lines`)][routing-board] skips reconcile and names history failures; [status (`history_error`)][routing-status] gives a project error and null history fields | Refusing commands and `tasks --reconcile`: 1; fleet reconcile continues healthy projects first. [Sweep (`unreadable_history_line`)][sweep-routing] skips that project and leaves tickets waiting, 0 for routing damage alone; board/status still render | `inspect <path>; damaged lines are skipped, so an unreadable FILE needs its permissions or file type fixed (do not delete history)` |
| [`gauge-state.json` (`gauge::read`, `read_or_quarantine`)][gauge-read] | Empty gauges, silent | Fail open to unknown gauges; reads leave bytes alone. Locked writer quarantines unparseable bytes to `.corrupt-<stamp>`; an unreadable writer input errors | Display reader refuses symlinks without following; directory is unreadable | Gauge consumers receive an empty map; quota readings are unknown | [Board header (`load_gauges`)][display-state] and [plain status (`fleet_degraded_text_lines`)][fleet-status] show `degraded: gauge store ...`; JSON `fleet.degraded.gauge_store` is `"unparseable"` or `"unreadable"`. Other `gauge::load` callers warn once per process on stderr. A failed advisory gauge update (lock or write) prints `warning: could not update gauge store <path>: <error>` on stderr and the command continues | No failure solely from display damage | No refusal step; locked writer reports `moved it to <path> and started an empty gauge store` |
| [`dispatch-queue/telemetry.jsonl` (`read_telemetry_checked`)][telemetry-read] and `telemetry.jsonl.1` | No events, silent | Skip bad/non-UTF-8 lines and unknown event kinds, recording line numbers; whole-file read error is degraded | Refuse symlink without following; directory is unreadable | Display and unchanged-skip deduplication; ticket operations survive telemetry failures. Current file by default; queue list and drain use `.1` Skip events only for waiting tickets with no current event | [Status (`fleet_degraded_text_lines`)][fleet-status] reads current only and prints a `degraded:` line naming the file and skipped lines; JSON `fleet.degraded.damaged_telemetry_lines` is the skipped count or null if unreadable. [Queue list (`list_telemetry`)][queue-display] and drain warn about damage in either generation they read and continue; board does not read telemetry | No failure solely from telemetry damage | None; warning ends `wait and ETA figures may be incomplete` (queue's unreadable-file warning says `wait and ETA figures show as unknown`) |
| [`notify-outbox.jsonl` (`load_outbox_checked`)][outbox-read] and claims | No notifications | Skip bad lines; preserve bytes at `<file>.corrupt-<stamp>` before rewrite/removal, or refuse that rewrite; unreadable stale claims stay in place | Readable symlinks are followed; directory/read failure errors with the path | Notification replay uses surviving records; unknown fields survive rewrites | Warnings name skipped lines and preserved copy; [stale-claim warning (`reclaim_stale_claims`)][outbox-claims] names unreadable claims | [Notify CLI (`notify::run`)][notify-cli] keeps send/flush I/O failures advisory, exit 0 | None; preserved-copy warning says `kept its bytes at <path>`; stale-claim warning says `left the stale claim in place` |
| [Heavy queue (`heavy_store::snapshot`)][heavy-read] (`heavy/tickets/<pool>/*`, `heavy/*.holder*.json`) | Missing queue is empty; a missing holder for a locked slot is an orphan, not free capacity | Empty/truncated/corrupt records or unsupported schemas refuse the snapshot; corrupt records name the full path, while I/O errors name `heavy/...` | Refuse symlinked queue directories and symlinked, hard-linked, or non-regular files | [Admission (`parse_ticket`, `read_holder`)][heavy-format] validates tickets and holders; a display snapshot never authorizes admission | [Heavy status (`heavy::status`)][heavy-display] fails; [status JSON (`heavy_slots`)][heavy-status] uses `fleet.heavy_slots: null`; board does not read heavy state | `heavy` store failure: 1; board/status still render | Corrupt-record refusal names the full path: `corrupt heavy-slot record <path>: <reason>; inspect <path>; restore a valid record before retrying (do not remove active tickets or holders)` |
| [`breaker-state.json` (`breaker_store::load`)][breaker-read] | Empty breaker map | Admission reads fail closed; locked read-modify-writes preserve damaged bytes; no automatic quarantine | Readable symlinks are followed; dangling links and directories error | Dispatch, council, [check (`check::run`)][check-stores], [upgrade-prep (`run_upgrade_prep_with`)][prep-stores], and breaker mutators refuse | [Board (`admission_degraded_lines`)][display-state]/[accounts (`LiveConfig::list`)][accounts-state] and [status (`status::seats`)][seat-status] show degraded notes; status breaker is `unknown` | Refusals: 1, including check. [Sweep (`sweep::run_with`)][sweep-stores] keeps Nexus holds/park state, finishes other work, then exits 1, including dry-run/read-only checks | [`admission state unreadable: <path>: <reason>; move <path> aside to reset` (`StoreError::Unreadable`)][store-refusal] |
| [`seat-state.json` (`seatstate_store::load`)][seat-read] | Default cap/lend/prefer for missing store or absent seat | Admission reads fail closed; locked read-modify-writes preserve damaged bytes; unknown per-entry fields survive rewrites | Readable symlinks are followed; dangling links and directories error | Dispatch, council, [check (`check::run`)][check-stores], [lifecycle seat snapshots (`snapshot_seat_caps`)][prep-stores], and cap/lend/prefer writers refuse | [Board (`admission_degraded_lines`)][display-state]/[accounts (`LiveConfig::list`)][accounts-state] show degraded notes; [status JSON (`status::seats`)][seat-status] includes per-seat `degraded`, `cap_unknown: true`, `cap: null`, and `available: false` | Refusals: 1; displays still render | [`admission state unreadable: <path>: <reason>; move <path> aside to reset` (`StoreError::Unreadable`)][store-refusal] |
| [`.multiverse/passdown.state` (`read_passdown_state`)][passdown-read] | No recorded wrap in dispatch/seeds; upgrade resume still requires explicit `up` | Dispatch refuses unknown/empty/non-UTF-8/unreadable values. Seeds treat errors as pending when PASSDOWN exists. [Lifecycle (`snapshot_passdown_state`)][passdown-lifecycle] refuses unreadable sidecars and unknown prep/resume states (its snapshot also accepts `none` as no wrap); explicit `down` may replace an unknown value with `pending` and reports the old value; quota tick holds on read errors and unknown/empty values without changing bytes | Checked decision readers refuse symlink or directory without reading its contents | Dispatch quota-park check, seed resume, lifecycle wrap/bring-up confirmation, quota tick | [Status (`passdown_state`)][passdown-status] uses `unreadable` for read failures, unknown values, or symlinks; prep reports `FAILED (sidecar)` for read errors | Dispatch and lifecycle failures: 1; quota sidecar read/unknown-value holds finish other projects and the tick snapshot, then exit 1 (also 1 in dry-run) | Dispatch, lifecycle read errors, and quota holds: `passdown.state unreadable at <path>: <reason>; inspect it, then remove it or restore a known value` |
| [`.multiverse/quota-park.state` (`QuotaPark::read`)][quota-read] | Absent record; `quota-wrapped` uses a legacy park | Tick holds on damaged/non-UTF-8/unreadable data, including empty content, malformed lines, missing/empty `pool`, or invalid `fallback_low_notified`; preserves bytes and sidecar | Tick refuses symlink or directory without reading its contents | [Quota tick (`quota_pass`)][quota-decisions] refuses park/resume decisions for that project; dispatch's reset-clock lookup is only a best-effort hint | Tick prints `quota held: quota-park.state unreadable at <path>: <reason>; ...`; no dedicated board/status park-store degradation field | Tick finishes other projects and snapshot, then 1 | `inspect <path>; to release the hold, fix it or move it aside (a missing record uses a legacy park if passdown.state is quota-wrapped, otherwise no recorded park)` |
| [`lifecycle/upgrade-resume.json` (`lifecycle::load`)][manifest-read] | No active upgrade plan; bare `up` uses ordinary startup | Corrupt/truncated/unreadable or unsupported schema refuses; same-version additive fields load; unknown state strings load for diagnostics but refuse decisions | Refuse symlink or directory | [Upgrade prep and bare up (`refuse_unknown_states`)][manifest-decisions] preserve the file and keep projects untouched on incompatible/unknown state; newer schema adds `written by a newer multiverse; upgrade, or move it aside` | Command refusal names full manifest path; no dedicated board/status manifest field | Prep and bare `up`: 1 | ``inspect <path>; to abandon the pending resume and start fresh, move it aside (projects already wrapped stay wrapped; re-run `multiverse up <project>` to bring each back). This abandons the recorded fleet resume selection, order, progress, and halt ownership. Bare `multiverse up` then uses ordinary autostart selection and does not clear an upgrade-prep halt. Project PASSDOWN and local upgrade recovery files remain`` |
| [Dispatch tickets (`read_ticket_bytes`)][ticket-read] (`dispatch-queue/tickets/*`) | Empty queue | Corrupt ticket or unreadable tickets directory fails closed | Ticket symlink (never followed) or directory errors | Queue readers never silently drop a bad ticket | [Board/status (`queued_task_snapshots`)][queue-board] show `queue: unreadable`; JSON `dispatch_queue: null` | Queue errors: 1; displays still render | None; `corrupt dispatch-queue ticket <path>: <reason>` or `cannot read dispatch-queue path <path>: <reason>` |
| [Mail events (`read_events_checked`)][mail-read] (`mail/<id>/events`) | No events | Skip each corrupt line and warn; keep unknown event names | Refuse symlink (never followed), directory, or unreadable file | No CLI reader today | Library warning names file and line | No CLI exit mapping | None |

[routing-read]: ../crates/mv-state/src/log.rs
[fleet-history]: ../crates/mv-cli/src/commands/dispatch.rs
[queue-history]: ../crates/mv-cli/src/commands/queue.rs
[store-refusal]: ../crates/mv-state/src/breaker_store.rs
[routing-decisions]: ../crates/mv-engine/src/dispatch.rs
[council-history]: ../crates/mv-cli/src/commands/council.rs
[grant-history]: ../crates/mv-cli/src/commands/grant.rs
[reset-history]: ../crates/mv-cli/src/commands/accounts.rs
[scratch-history]: ../crates/mv-state/src/scratch.rs
[correction-history]: ../crates/mv-cli/src/commands/tasks.rs
[routing-board]: ../crates/mv-cli/src/commands/board_data.rs
[routing-status]: ../crates/mv-cli/src/commands/status.rs
[sweep-routing]: ../crates/mv-cli/src/commands/sweep.rs
[gauge-read]: ../crates/mv-state/src/gauge.rs
[display-state]: ../crates/mv-cli/src/commands/board_data.rs
[accounts-state]: ../crates/mv-cli/src/commands/accounts.rs
[fleet-status]: ../crates/mv-cli/src/commands/status.rs
[telemetry-read]: ../crates/mv-state/src/queue_store.rs
[queue-display]: ../crates/mv-cli/src/commands/queue.rs
[outbox-read]: ../crates/mv-state/src/notify.rs
[outbox-claims]: ../crates/mv-state/src/notify.rs
[notify-cli]: ../crates/mv-cli/src/commands/notify.rs
[heavy-read]: ../crates/mv-state/src/heavy_store.rs
[heavy-format]: ../crates/mv-state/src/heavy_store.rs
[heavy-display]: ../crates/mv-cli/src/commands/heavy.rs
[heavy-status]: ../crates/mv-cli/src/commands/status.rs
[manifest-format]: ../crates/mv-state/src/lifecycle.rs
[manifest-read]: ../crates/mv-state/src/lifecycle.rs
[manifest-decisions]: ../crates/mv-cli/src/commands/lifecycle.rs
[breaker-entry]: ../crates/mv-state/src/breaker_store.rs
[breaker-read]: ../crates/mv-state/src/breaker_store.rs
[seat-read]: ../crates/mv-state/src/seatstate_store.rs
[check-stores]: ../crates/mv-cli/src/commands/check.rs
[prep-stores]: ../crates/mv-cli/src/commands/lifecycle.rs
[seat-status]: ../crates/mv-cli/src/commands/status.rs
[sweep-stores]: ../crates/mv-cli/src/commands/sweep.rs
[passdown-read]: ../crates/mv-engine/src/nexus_seed.rs
[passdown-lifecycle]: ../crates/mv-cli/src/commands/lifecycle.rs
[passdown-status]: ../crates/mv-cli/src/commands/status.rs
[quota-read]: ../crates/mv-cli/src/commands/sweep.rs
[quota-decisions]: ../crates/mv-cli/src/commands/sweep.rs
[ticket-format]: ../crates/mv-state/src/queue_store.rs
[ticket-read]: ../crates/mv-state/src/queue_store.rs
[queue-board]: ../crates/mv-cli/src/commands/board_data.rs
[mail-read]: ../crates/mv-state/src/mail.rs

## Prompts, skills, and templates

`mv-engine`'s `build.rs` walks `prompts/` and `templates/` at compile time
and embeds each file with `include_str!`. A missing `prompts/` or
`templates/` directory fails the build. A missing role file is a runtime
`MissingPromptError` looked up as `role-{key}.md` (and `column-{column}.md`
for stages). Old on-disk role names are not aliases on this path: `--role
fixer` is unknown, and the shipped files live under the new keys.

At runtime, `MULTIVERSE_PROMPTS_DIR` / `MULTIVERSE_TEMPLATES_DIR`, a
`prompts/` or `templates/` directory next to the executable (or two levels
up, for a plugin `bin/` layout), or `HERDR_PLUGIN_ROOT` override the
embedded copy so a live edit does not need a rebuild. `Prompt::body`
splits on the first `\n---\n`. Skill grants keep the `*` / `!name` / `!*` /
`[]` algebra; denial wins.

Nexus seeds are written to `.multiverse/nexus.md`. A project still
carrying the legacy `.multiverse/orchestrator.md` keeps reading and
writing that file until its next seed write, which migrates it onto
`nexus.md` (backing up the legacy file first if a human had edited it).
Read-only commands accept either name. The renderer is
`mv-engine::nexus_seed`.

## Packaging and distribution

Herdr Multiverse ships as a Herdr plugin with a `[[build]]` hook that:

1. Reuses an already-installed, version-matching binary if one exists.
2. Downloads a checksummed release binary for the detected OS/architecture
   from a GitHub Release.
3. Falls back to `cargo build --release` if a release asset isn't available
   but `cargo` is.
4. Fails loudly, naming the missing toolchain or release, if neither works.

`herdr plugin link` (used for local development) skips the build hook
entirely, so contributors build with `cargo` directly. See
[`CONTRIBUTING.md`](../CONTRIBUTING.md) for the exact commands, and
[`docs/install.md`](install.md) for end-user install steps.

Releases push this repository's own `main` directly to GitHub after the
one-time squash cutover on 2026-12-19. Install the hook with
`sh scripts/github-direct/install.sh <repo> <root-sha> [gate]`, using the
cutover root (`git config multiverse.cutoverRoot`). The hook refuses
non-descendants, scans the pushed range with gitleaks, and runs the optional
`multiverse.prePushGate`. The Nexus's private-names gate checks the tree and
commit messages and is configured outside the repository. See the
[hook README](../scripts/github-direct/README.md) for installation details.

Collect the changelog, bump versions, commit `release: vX.Y.Z`, and run the
required checks. Push `main`, then create an annotated `vX.Y.Z` tag and push
it to start the Release workflow. See the
[publishing checklist](release/publishing-checklist.md) for release commands.

## Conformance testing

The Python reference implementation is the frozen specification until
cutover. A harness under `conformance/` runs identical scenarios through
both binaries against a fake Herdr executable (`HERDR_BIN_PATH`) and
compares exit code, stdout/stderr, and the resulting `.multiverse/` files
on disk (`python3 conformance/run_all.py`), including history-reader
scenarios for retired role names. See the install guide's
[verification reference](install.md#verification-and-troubleshooting)
for how to run the workspace and conformance suites, and the
[Python/Rust parity reference](parity.md) for the flag-by-flag comparison.
A deliberate behavioral drift in a wired-up command is expected to fail
this harness. Narrower unit tests live next to the parsers and stateful
logic they cover.

CI's Ubuntu `test` and `darwin` jobs list tests excluded by `target_os`
attributes in their GitHub step summaries, grouped by cfg expression with
counts and source locations. The source inventory needs no Cargo build:

```sh
python3 -B scripts/ci/platform_gated_tests.py --check --platform linux
python3 -B scripts/ci/platform_gated_tests.py --check --platform macos
python3 -B scripts/ci/test_platform_gated_tests.py
python3 -B scripts/ci/joined_paths.py
python3 -B scripts/ci/test_joined_paths.py
```

`tests/platform-gated.txt` pins each gated test by cfg expression, file, and
test path, without line numbers, so unrelated edits above a gated test do not
drift it; summaries still show `file:line`, computed live. After deliberately
adding, removing, renaming, or re-gating a gated test, or moving it to another
file, run `python3 -B scripts/ci/platform_gated_tests.py --update` and review
the inventory diff. CI fails on drift. The parser follows cfg attributes on
tests, enclosing inline and file modules, and file-level inner attributes;
it handles `all`, `any`, and `not` with `test` enabled. Other predicates are
unknown, so a summary lists a test only when its cfg is definitely false
on that OS. Macro-generated tests, `cfg_attr`, and gates without `target_os`
are outside this inventory. These counts describe source exclusions, not
runtime skips or proof that the remaining tests ran.

## State history scale budgets

The dedicated `release-scale-budgets` CI job runs the 250k/500k-record history,
prune, and append workloads in release mode with both `MV_STATE_SCALE=1` and
`MV_REQUIRE_SCALE_BUDGETS=1`. Required mode fails if the scale flag is missing;
ordinary local tests still skip the large workloads by default. Debug builds
reject enabled scale budgets.

The Nexus runs the same check locally through the heavy-job queue, with
`CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4`:

```sh
multiverse heavy run --pool local -- env MV_STATE_SCALE=1 MV_REQUIRE_SCALE_BUDGETS=1 cargo test --release -p mv-state --test scale_history release_scale_budgets -- --nocapture
```

`--nocapture` exposes each elapsed time and budget in the log. See the
[scale workload notes](../crates/mv-state/benches/README.md) for fixture sizes,
ceilings, and shared-host timing limitations.

## Lane safety

Dispatched lanes run vendor CLIs with permission prompts bypassed.
Service-manager wrappers provide accidental-call protection for mistakes such
as an empty cleanup variable. They do not enforce a security boundary against
an unsandboxed process running as the same user.

`mv-engine::runner` writes per-task POSIX `sh` wrappers (`launchctl`,
`systemctl`, `launchd`) below `<fleet-state>/lane-guard/<project-key>/tasks/<task>/guard-bin/`.
The project key encodes the absolute project root as hex, split into path
components. Fleet state comes from dispatch's bound `MULTIVERSE_STATE_DIR`
launch value, which resolves `HERDR_PLUGIN_STATE_DIR`; missing or relative
values refuse launch. The Codex lane can read and execute the wrappers but
cannot write this subtree through its fleet permission profile.
Creation and replacement use no-follow directory descriptors and validate each
directory's inode before and after publication, refusing symlinks or changed
components. Both launch routes put the guard first on the pane's `PATH`. The
shell startup hooks put it back directly in front of the first entry that holds
real programs, never ahead of what a caller put before that, such as a test's
fake `ssh`.
Calls reaching a wrapper pass its read-only allow list to the real binary;
other calls reaching it exit 126. Claude deny rules cover exact and
argument-taking state-changing pairs and deny the covered absolute binaries
outright, including queries, so queries must use names on `PATH`. The Grok
never list contains the same rules, and dispatch passes it to every Grok seat
as repeated `--deny` arguments. Codex has no extra exec-policy rule.

PATH reassignment, `env -i`, shell rc files, command wrappers and macOS login
shell `path_helper` can discard or reorder the prefix. An unsandboxed same-user
lane can edit the wrappers. Direct absolute calls bypass the wrappers for
vendors without active deny rules. Bare-name prefix rules also miss verbs
after options; the wrapper catches these only when reached through the guarded
PATH. Worktree prune/archive and unrecorded dispatch cleanup remove the
removed lane's fleet-state guard directory; unsafe cleanup paths are refused
and prune reports a warning without failing. See
[configuration](configuration.md#lane-service-manager-guard) for allow lists
and limits.

When `[heavy] build_host` is set, or any project lists `production_hosts`,
`write_ssh_guard` adds `ssh`, `scp` and `sftp` wrappers to the same directory.
They apply the project's `lane_remote` setting to connections to the build
host, and `commands::heavy::lane_remote_for` is the one lookup for them, for
the deny rules and for `heavy run`. `SshGuard::resolve` records the real
programs and the hosts' names and the build host's port when the lane starts.
The `ssh` wrapper compares them with the real `ssh -G` for the caller's
arguments, then execs the real `ssh`, warns first, or exits 2. It does not
connect to decide. With `refuse`, `trust::direct_ssh_deny_args` also denies the
absolute `/usr/bin` paths to Claude and Grok lanes.

The production hosts of every project come first, on every port, and neither
`lane_remote` nor `MULTIVERSE_HEAVY_HOST` lifts their refusal. Only
`dispatch --allow-production-host` leaves a host out of one lane's wrapper; the
brief, the preview and `routing.log` name it. If the wrappers cannot be
written, the lane does not start. See
[Lane production host guard](configuration.md#lane-production-host-guard).

This too stops accidents and is not a security boundary. Absolute paths where
no deny rule applies, a lost `PATH` prefix, `rsync -e` or `GIT_SSH` naming
another program, an address `ssh -G` prints differently, another SSH client,
`MULTIVERSE_HEAVY_HOST` set by hand, and an edited wrapper all get round it.
See [Lane build host guard](configuration.md#lane-build-host-guard).

## Lane trust records

`mv-engine::runner::lane_trust` records each folder-trust entry that dispatch
adds for a lane in a Codex, Grok or Antigravity store, below
`<fleet-state>/lane-trust/<project-key>/tasks/<lane>/`. The vendor's store
cannot say who added an entry, and only a recorded one is ever removed. The
record is written before the entry and removed after it, so a process killed
at any point leaves no entry without a record. Both changes happen under the
vendor store's own lock, which also guards the record, so there is no
separate lock to wait for under `dispatch.lock`.

`worktrees --prune --yes` removes the entries of lanes whose worktree is gone. It
holds the project lock while it looks at each lane, because lanes are created
under it, and it never waits for a vendor store's lock while holding it. See
[configuration](configuration.md#removal-with-the-lane) for what is kept.

## Design decisions we rejected

- **An async (`tokio`) runtime** — see [Runtime model](#runtime-model)
  above.
- **A crate per source module**, mirroring the Python file layout —
  parallelism in this project comes from file ownership within a crate, not
  from crate count, and a crate-per-module split would serialize the
  dependency graph.
- **A daemon-and-database architecture** — Multiverse is a CLI that shells
  out to vendor CLIs and `git`; it has no need for a persistent daemon or an
  embedded database.
- **`cargo build` as the only install path** — that would require every
  user to have a Rust toolchain; a prebuilt, checksummed release binary is
  the primary install path instead.
- **A TUI renderer for the one-shot `board` command** — one-shot output
  stays plain, parseable text so it keeps working as a plugin action
  output and in scripts; `ratatui` is reserved for the interactive
  `--watch` mode.

## See also

- [`docs/roles.md`](roles.md) — the role contracts this architecture
  dispatches work to.
- [`docs/configuration.md`](configuration.md) — how configuration and state
  are loaded and migrated.

## Registered heavy-suite broker

`mv-engine::codex_execpolicy` renders and validates the operator-installed Codex rule. Dispatch only reads matching rule bytes and adds the exact command or an owed-suite instruction to Codex briefs. The rule only spares the lane an approval prompt: a live check showed that an exec-policy `allow` does not take a command outside the Codex seatbelt, so queue writes, the operator's SSH key and config under HOME, and the rsync/ssh run all stay confined. No daemon or remote harness is added. Remote isolation belongs to the registered script; running lane code with host credentials defeats this boundary. See [configuration](configuration.md#registered-remote-suites-for-codex-lanes).

### Supervised exit: a lane request served from outside

The broker is split across the sandbox boundary, and neither half gains rights it did not already have:

- **Inside the lane** (`heavy suite`, `mv-cli::commands::heavy::run_suite`): the broker checks raw argv, refuses loader variables, validates its executable/config locations and identifies the caller. It walks the ancestors to the nearest `codex` process: `/proc` on Linux and the fixed `lsof -FpRuc` helper on macOS, because the seatbelt denies `/bin/ps` (exit 126) while `lsof` works there. It requires that process's cwd to be exactly its own `.multiverse/worktrees/<task>` root. It does not resolve the operator home (`dscl` fails in the sandbox), read the main checkout, touch the queue or open a network connection. It files `<lane>/.multiverse/heavy-suite/request`, whose only content is a random request id, and holds `broker.lock` while it waits. It streams `<id>.out`/`<id>.err` and exits with the code from `<id>.exit`.
- **Outside, run as the main process of a fixed host job** (`heavy suite-serve` with no options): a one-shot command, not a daemon, never an agent session. The operator installs the job once with `heavy suite-service install --yes` (`mv-cli::commands::heavy::SuiteService`); the service manager starts it every 60 seconds, and the operator or Nexus can start it at once. `sweep --tick` and `tasks --reconcile` print the start command for a request left unclaimed for 90 seconds (read-only). It refuses worker ancestry, a lane cwd or `MULTIVERSE_TASK_ID`, then requires the service manager to report its own PID as the job's main PID, running its own canonical executable and exact argv from the operator's definition file. It serves at most one pending request, then exits. It uses the same remote FIFO store, per-project caps, `remote_probe`, `remote_max_runtime` and `remote_max_load` as `heavy run --pool remote`.

`codex sandbox` probes on macOS chose this location. A sandboxed lane can write its own worktree (including `<lane>/.multiverse/`), `/tmp` and `$TMPDIR`. It cannot write `$HOME`. It can read files the outside writes and `flock` them. `/tmp` and `$TMPDIR` are shared by every lane, so only the lane's own worktree binds a request to one lane: the fleet permission profile denies writes to sibling worktrees, and a lane cannot create or rename entries in `.multiverse/worktrees`.

Threat notes for the outside side, which treats every byte in the exchange directory as hostile:

- **Supervisor identity.** The fixed job is `com.multiverse.heavy-suite-serve` in macOS `gui/<uid>` or Linux `multiverse-heavy-suite.service` in the user manager. `/bin/launchctl print` must report, among the job's own top-level fields only, a running job with one decimal PID, one program, one `arguments` block, one `path` and `type = LaunchAgent`; `/usr/bin/systemctl --user show -p MainPID -p ExecStart -p FragmentPath` must report exactly those properties once each, a nonzero PID and one ExecStart command. The PID must equal `getpid()`. Commands use absolute paths, a cleared environment with only locale and derived Linux user-bus values, a two-second deadline and a 64 KiB output cap. Every error refuses service before config/state reads. A PTY, init parent or caller-set marker confers no identity. The worker walk remains an additional refusal. A same-uid process outside a sandbox already has operator rights and can change the service definition; this guard confines sandboxed lanes, not unrestricted processes on that account.
- **Program pin.** PID equality alone would let anything that can *define* the fixed job become the supervisor, with its own argv, environment (`DYLD_INSERT_LIBRARIES`, `LD_PRELOAD`) and config. So `suite-serve` also requires the job's program to be its own canonical executable, the job's argv to be exactly `<that executable> --config <absolute canonical config> heavy suite-serve` and equal to its own raw argv, and the job's definition to be the operator's own file: launchd `path` equal to `<account home>/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist` with `type = LaunchAgent` (a `launchctl submit` job reports `type = Submitted` and no file; a plist bootstrapped from a lane reports the lane path), or systemd `FragmentPath` equal to `<account home>/.config/systemd/user/multiverse-heavy-suite.service` (a `systemd-run` transient unit lives under `/run/user/<uid>/systemd/transient`). The home comes from the account database, not `$HOME`. Repeated top-level fields fail closed, so argument bytes cannot forge a second `pid`, `path` or `program` line; nested launchd blocks are skipped rather than counted.
- **Host-job installation.** `heavy suite-service install --yes` writes that plist (with `StartInterval` 60) or the unit plus a 60-second user timer, naming the installed binary, absolute `--config` and `heavy suite-serve`, with the binary as the main process and cwd `/`. It sets `HOME`, `LC_ALL` and `PATH`; other manager environment may be inherited. Before exec, the plist overrides the supported dyld insertion/path/cache/closure inputs with empty values, while systemd 235+ removes the supported glibc/musl loader inputs and glibc tunables with `UnsetEnvironment=`. The program is pinned again at runtime. Replacement and removal require an exact versioned header, intact body checksum and fixed label/unit structure; unversioned or edited definitions require operator migration. This detects edits, not same-UID forgery. Every manager mutation passes an exact fixed-target argument allow-list before spawning. Test-feature binaries require the fixture's fake manager for installation and removal. See the [job definitions and loader-variable lists](configuration.md#installing-the-suite-serve-host-job).
- **Live seatbelt probe (macOS, Codex fleet profile).** Inside `codex sandbox` with `permissions.fleet.extends=":workspace"` and `default_permissions="fleet"`, with throwaway labels and `/usr/bin/true`: `launchctl submit` exited 1 with no job created, `launchctl bootstrap gui/<uid> <plist in the lane>` exited 5 (`Input/output error`) with no job created, and `launchctl print gui/<uid>/<label>` *worked* (it answered "could not find service", exit 113, for a missing job), so the sandbox can reach launchd for reads. The same submit and bootstrap succeeded outside the sandbox. The seatbelt therefore blocks the two job-definition routes probed; `bootout` of an existing user agent and Linux `systemd-run --user` were not probed. The program pin above does not depend on that result.
- **Identity.** The lane is derived from *where* the request sits (`<trusted main root>/.multiverse/worktrees/<task>`), never from its content. The broker's caller check stays as a fast refusal; the location is the binding. The server also requires that path to be a registered worktree of the main repository on `refs/heads/multiverse/<task>`, read with `git -C <main root> worktree list --porcelain -z` and system/global Git config disabled. A lane that moved to another branch, or a plain directory, gets exit 3 before any ticket.
- **No argv or environment from the request.** The request holds only an id matching `[0-9a-f-]{1,64}`, used only to name result files. Project, script, host, pool, wait, environment and `MULTIVERSE_HEAVY_JOB_ID` all come from trusted config and the heavy store. Malformed, oversized (over 128 bytes), non-regular or foreign-owned requests are ignored.
- **Filesystem races.** Every component from the main root down to the request is opened with `openat(O_NOFOLLOW)` relative to the previous descriptor, so a symlinked exchange directory is never followed. The server takes an exclusive `flock` on the request and then checks that the name still refers to the locked inode. Output files are created `O_CREAT|O_EXCL|O_NOFOLLOW` inside the held directory descriptor. The result is staged and `renameat`-ed in that same descriptor, so a lane that pre-creates names or swaps directories can only make its own request fail.
- **Abandoned and concurrent requests.** A request whose broker no longer holds `broker.lock` is not served. One broker per lane holds that lock; a second gets exit 1. A broker withdraws an unclaimed request only while holding the request lock, so withdrawal and claim cannot both succeed. While serving, the server holds the request lock and publishes `<id>.exit` before releasing it. A failed publication unlinks the final entry without following symlinks while holding the request lock; failed cleanup retains that lock until process exit. A broker that can take a shared lock with no result exits 1. A held claim also has a deadline of queue wait plus runtime bound plus 60 seconds; unset/off runtime uses a 24-hour broker allowance. This keeps a stopped supervisor from parking the broker forever.
- **Results.** Output passes through the same sanitizer as before: 1 MiB per stream, controls and format/bidi characters stripped, host and home redacted. Refusals are relayed as `{code, message}`, keeping exit codes 0/1/2/3 and script pass-through.
- **Cancellation.** A broker INT/TERM before claim withdraws the request. After claim, it writes `<id>.cancel`, and the server forwards that signal once to the suite's process group, as it does for its own INT/TERM.
- **Errors in one lane.** An unreadable or hostile exchange directory is skipped with a diagnostic and never stops the server from serving other lanes.

Remaining gaps: the operator must run `heavy suite-service install --yes` outside the sandbox before a project gets a `heavy.suites` entry. Without the job, a lane's request waits up to `[heavy] default_wait`, and then withdraws with exit 1. The feature stays off unless a project has a `heavy.suites` entry. Turning it on for a real seat still needs a live check of the installed job serving one request.

The workspace forbids `unsafe`, and `forbid` cannot be overridden inside a crate, so `mv-win` has its own `[lints]` table. It allows `unsafe_code`, keeps every other workspace lint, and denies `unsafe_op_in_unsafe_fn` and `clippy::undocumented_unsafe_blocks`. Every public function is safe, and every `unsafe` block has a `SAFETY` comment naming what guarantees it. `scripts/ci/test_platform_gated_tests.py` checks that no other crate opts out and that the tables stay in step. The Linux clippy job sees an empty crate, so the Windows compile job runs clippy on `mv-win` for its Windows target.

`mv-core` selects Unix and Windows implementations behind its `atomic`, `secure_open`, `proc`, and `test_support` modules; lock queueing, reentry, and hold timing stay shared while filesystem and lock operations are selected by platform. The Windows implementations are a staged port. `atomic::write_atomic`, `atomic::write_atomic_with_mode`, `atomic::write_atomic_new`, `atomic::write_atomic_files_nofollow`, `atomic::remove_dir_tree_nofollow`, `atomic::create_owner_read_write_only`, `atomic::open_owned_regular`, `secure_open::open_regular`, `proc::run_bounded`, `proc::GroupChild` and the lock operations described below work; the other staged operations remain placeholders. Unported operations return an explicit “not supported on Windows yet” error before opening files, creating directories, publishing data, deleting entries, or signalling processes. Operations that are infallible on Unix (`current_uid` and unreaped-group signals) are fallible on Windows; pure command builders and value helpers remain available. Unix callers retain their interfaces and security behaviour. These checks do not establish Windows application support.

#### Local time on Windows

`time::local_datetime` gives the same type on every system. On Windows tz-rs knows no system zone and answers UTC without an error, so it is used there only to read `TZ`.

- **`TZ` is set.** An empty value is UTC and a POSIX rule works, for example `EST5EDT,M3.2.0,M11.1.0` or `UTC0`. A name needs a zone database, which tz-rs does not have on Windows, so `Europe/Berlin`, `EST5EDT` and plain `UTC` cannot be used. The answer is then “no local time”, as for an unusable value on Unix, and never UTC. No file is opened for `TZ`, so a path to a zone file cannot be used either.
- **`TZ` is not set.** `mv_win::TimeZone` asks Windows for its zone and converts with [`SystemTimeToTzSpecificLocalTimeEx`](https://learn.microsoft.com/en-us/windows/win32/api/timezoneapi/nf-timezoneapi-systemtimetotzspecificlocaltimeex). This takes the offset valid at that instant, with the daylight rules of that year. That call always looks up the zone's rules by name, so if the user switched off the adjustment for daylight saving time, the older `SystemTimeToTzSpecificLocalTime` is used with the zone's own dates, and there is no daylight time. An error, or a date before 1601, gives no local time.
- **Changes while a program runs.** Unix reads the zone once per process. On Windows only `TZ` is read once; the system's zone is asked for on every call, so a running program follows a change.
- **Old dates.** Windows keeps yearly rules only for some years and zones, so an old date can differ from what Unix shows. Around New Year of a year in which a zone changed its offset, Microsoft documents a possible error for the older call and says nothing about this one.

#### Child processes on Windows

On every system, `proc::GroupChild::spawn` takes the streams its child gets as a `ChildStreams` value, each one a pipe or the null device, and replaces the stdio of the `Command`. A `Command` does not let anyone read back its stdio, so Windows could not honour what a caller set there. `proc::run_bounded` is built on it.

On Windows `GroupChild` starts its child with `mv_win::JobChild`, which makes it a member of a new job object from its first instruction, so there is no moment in which it could start something outside. Killing the job, or closing its only handle, ends the child and everything it started. The child inherits its three standard handles and nothing else. All waiting is on handles, never on a process number. The promises differ from Unix in these ways:

- **No `TERM`.** `Limits::term_grace` has no effect, and the job is killed at the deadline. A `git` stopped that way cannot clean up, so it may leave `*.lock` files behind in the repository.
- **Nothing outlives the run.** A background process that the child started and that holds no pipe survives on Unix. On Windows it is killed when the run ends.
- **Outside the job.** A process that a service starts on the child's behalf, for example through WMI, is not a member and is not stopped.
- **Batch files are refused.** A `.bat` or `.cmd` program is an error, because `cmd.exe` would read the arguments again by other rules. A bare program name is searched as std does, but never in the current folder, not even through a relative `PATH` entry.
- **Settings that cannot be read back.** `Command` does not reveal `env_clear`, `raw_arg` or `creation_flags`, so a caller must not use them with `GroupChild` or `run_bounded`.
- **One leak remains.** A child that std's `Command` starts at the same moment inherits every inheritable handle, so it can hold a bounded child's pipes open. The run then ends at its deadline and keeps the child's own exit status.

The functions that take a std `Child` still refuse on Windows, because std starts it outside any job. So do those that take a bare process number.

#### Private files on Windows

On Unix, a private file has mode `0600` and is owned by you; a private folder has mode `0700`. Windows has no mode bits, so there the promise is a **protected access list that names only the current user, SYSTEM and Administrators**, on an object owned by the current user. Protected means that nothing is inherited from the folder above.

- **Set at creation.** `mv_win::create_private_file` and `mv_win::create_private_dir` pass the list and the owner to the call that creates the object, and never change them afterwards. They then read both back, and return an error if Windows did not keep them. The owner is named so that elevated and normal runs of one user agree.
- **What is weaker than on Unix.** SYSTEM and Administrators can read the file. So can a process with the backup privilege.
- **Private folders hand down the same three grants.** Windows does not check the folders above when it opens a file, so a private folder does not shield a loose file in it. What another program creates inside with defaults therefore inherits the three grants. Such an inherited list is not protected, so it does not count as private.
- **Reading back.** `mv_win::access_facts` reports the owner, and whether the object is private. A missing list means everyone, and an entry of an unknown type means not private. An object owned by Administrators or SYSTEM is not reported as yours, as a file owned by root is not on Unix.
- **FAT and exFAT are refused.** They do not enforce access lists, so nothing on them can be private. The error names the filesystem.
- **`NamedTempFile` must not hold private data on Windows.** It ignores access lists, so its files inherit what the folder grants.

#### Secure reads on Windows

`secure_open::open_regular` walks absolute drive roots (`C:\...` and the `\\?\C:\...` form returned by `canonicalize`) and relative children through held directory handles. The drive mount point is resolved to a volume GUID before its root is opened; every remaining component, including the supplied root's folders, is opened with `NtCreateFile` relative to the handle above it. No path-based open is used after checking a folder. Network paths, device namespaces, drive-relative paths and drive aliases that are not volume mount points are refused.

The Windows promise is **no reparse points of any kind**, including symlinks, junctions, mounted folders and cloud placeholders. Each child open uses `FILE_OPEN_REPARSE_POINT` and `OBJ_DONT_REPARSE`, and every returned handle is checked for the reparse attribute. Windows can show a cloud placeholder to a program as an ordinary file, so `mv_win::reparse_tag` asks it not to for the moment of the question, with [RtlSetThreadPlaceholderCompatibilityMode](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/nf-ntifs-rtlsetthreadplaceholdercompatibilitymode). That call exists since Windows 10, version 1709, and a program that uses `mv-win` does not start on an older system. Intermediate objects must be disk directories. The last object must be a regular disk file with exactly one hard link. Opening that last object does not recall offline data and refuses an outstanding oplock break instead of waiting for it (Windows does not document either option for folders); this does not impose a deadline on ordinary disk I/O. Reads, writes and deletion are shared, so another process may replace the name while the reader keeps its original file.

`mv_win::Directory` accepts a single checked component for each child open; the one exception is a name that Windows itself listed (see [Guarded folders on Windows](#guarded-folders-on-windows)). Its one name validator refuses separators, streams (`:`), control characters, wildcards, reserved device names with or without extensions, trailing dots or spaces, empty names and dot components. Pure UTF-16 tests cover these rules on every system; the production crate remains empty off Windows.

`atomic::open_owned_regular` uses the same walk and inspects the final handle's owner and ACL on a volume that enforces access lists. Owners may be the current user, Administrators or SYSTEM. Only those three may have writing rights, including deletion or changing ownership or the ACL. Other principals may read or execute, as public reading is also allowed by the Unix function. Inherited ACLs are allowed here. A missing or unreadable ACL, unknown ACE, or unknown right granted to another principal is refused. This reader does not claim that the file is private, and does not change it.

#### Atomic replacement on Windows

`atomic::write_atomic`, `atomic::write_atomic_with_mode` and `atomic::write_atomic_new` create a private temporary file in the target's own folder, write and flush it, and give it the target's name in one rename. A reader sees the whole old or the whole new file. An error means that nothing was published: the old file is still in place and the temporary file is removed. The one exception is an error that Windows reports although the rename happened, for example because the disk failed to write it through. The code looks for that, keeps the new file, and says in the error that it is in place.

- **The rename.** `mv_win::NameHandle::rename` renames an open file by handle, with [`FILE_RENAME_POSIX_SEMANTICS`](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_file_rename_information). There is no fallback to a weaker rename, to `ReplaceFileW`, or to a copy. A file system without it gives `Unsupported`, and the error names that file system.
- **What is replaced.** As with a Unix rename, the entry under the target's name at that moment, a file or a link to a file. A link is never followed: what it points to stays as it is. Nobody inspects the file first, so there is no promise about which file is replaced. A read-only file is replaced too, because on Unix the mode of the old file does not matter either.
- **Folders are refused.** A folder, a junction and a link to a folder give `IsADirectory`. Microsoft documents that a rename does not replace a folder, but not whether that holds with POSIX semantics for an empty one or a junction. `mv-core` therefore asks `mv_win::Directory::entry_is_folder` just before each attempt. What remains is the moment between that question and the rename: an **empty** folder or a junction that appears just then may be replaced. What a junction points to is not touched even then.
- **The folder is held.** The target's folder is opened component by component through held handles, and the temporary file and the rename are relative to that handle. Replacing the folder, or one above it, with a junction redirects nothing. Every folder on the path must be a real one on a local drive. This is stricter than on Unix, which follows links there, and is the same rule as for [secure reads](#secure-reads-on-windows).
- **Publishing only if absent.** `write_atomic_new` uses the same rename without the replace flag. Any existing entry is `AlreadyExists`: a file, a folder, a junction, and a link, dangling or not. Where Windows says "access denied" instead, the entry is looked up before the error is called that.
- **A reader in the way.** A program that has the target open and shares deletion keeps the old file. One that does not share it blocks the rename. The rename is tried again for one second, and then the error says so. Unix has no such case.
- **The access list.** The new file has its own private list from the moment it is created. It never takes over the list of the file it replaces, nor what the folder grants. See [Private files on Windows](#private-files-on-windows).
- **Leftovers.** A process that is killed can leave its temporary file behind. The file is private and its name starts with `.tmp`, as on Unix.

The `mode` argument means the following on Windows. A refused mode is refused before anything is created.

| Mode | On Windows |
|---|---|
| No bit for group or others (`mode & 0o077 == 0`), such as `0600`, `0700` | Private |
| The same without owner write, such as `0400` | Private; the read-only attribute is not set |
| Any bit for group or others, such as `0644`, `0640`, `0755` | `Unsupported`; the error names the mode |

The owner's read, write and execute bits have no meaning on Windows, nor have the set-id and sticky bits.

**Durability.** The contents are flushed before the rename. The rename itself is written through on NTFS as far as Microsoft documents it: the handle that renames is opened with `FILE_FLAG_WRITE_THROUGH`, which by the [CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew) page makes NTFS flush metadata changes such as a rename. That page does not mention POSIX semantics. A separate guarantee for a folder does not exist on Windows, so `atomic::fsync_dir` still refuses there, and the atomic writers do not call it.

#### Guarded folders on Windows

`atomic::write_atomic_files_nofollow` and `atomic::remove_dir_tree_nofollow` keep the promise of their Unix versions: a link that is there, or that is put there meanwhile, never leads them out of the folders they were given. Both hold every folder from the root of the drive down by handle, each opened below the one above it, and refuse a reparse point of any kind, as for [secure reads](#secure-reads-on-windows). Before and after each step they compare the identity (volume and file ID) of what every name leads to with the folder that is held. If one differs, the operation ends with an error. Paths are absolute, on a local drive, with plain names only.

**Writing a batch**

- **Folders.** A missing folder is created below the held one above it, private from its creation. An existing final folder is made private through its handle, before any file is written. One that belongs to another user is refused. Existing folders above it are never changed.
- **Files.** Each file is written as in [Atomic replacement on Windows](#atomic-replacement-on-windows), with a temporary name that starts with `.lane-guard-`. The same modes are accepted. All names and modes are checked first, so one mode such as `0755` refuses the whole batch before anything is created.
- **When a folder is replaced.** Files may already be published in the original folder, but never in the replacement.
- **What else a new access list reaches.** When Windows changes the list of a folder, it works out again what the entries in it inherit ([SetSecurityInfo](https://learn.microsoft.com/en-us/windows/win32/api/aclapi/nf-aclapi-setsecurityinfo)). That is what keeps the files in it usable. A file in there that has a second hard link elsewhere is one file with one list, so the change shows there too. This happens only once, for a folder that is not private yet.

**Removing a tree**

- **By handle only.** The names in a folder are read through its handle, all of them before the first is removed. Each entry is opened below that handle without following it, looked at, and removed through the handle that was looked at. If another file takes the name in between, that one stays.
- **Links stop it.** A symlink, a junction, a mounted folder or a cloud placeholder, at any depth, is an error that names it. It stays, and so does what it points to. What was removed before that stays removed. A second hard link is not such a link: the name in the tree goes, and the file stays under its other name, as on Unix.
- **Names that programs normally cannot use**, such as one with a trailing dot or space, or `NUL`, are removed like any other. They come from the listing and go back to Windows unchanged, so `same.` never reaches its neighbour `same`. Only a listed name that is empty, a dot entry, or has a separator, a colon or a zero in it stops the operation.
- **Gone at once.** Removal uses [POSIX semantics](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntddk/ns-ntddk-_file_disposition_information_ex) and also takes read-only files. There is no fallback to ordinary deletion, which would keep the name until the last program closes the file: `Unsupported` names the file system.
- **An entry in use.** A file that a program has open without sharing deletion is tried again for one second, and is then an error that names it. An entry that vanishes by itself counts as removed; the Unix version reports an error there.
- **A current folder.** Windows does not let go of a folder while it is a process's [current folder](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setcurrentdirectory), so this is the same error after a second. If it is the tree's own folder, nothing is removed. If it is further down, what was removed before stays removed. If it is an empty parent, the error says that the tree is gone, but not the folders above it. Unix removes such folders.
- **Parents.** Empty ones go, up to but excluding the root. The path must spell the root's folders in the same case. If it does not, that is an error and nothing is removed.
- **Size.** Neither the length of a path nor the depth of a tree is limited by the code. The work is not recursive; each level costs some memory and one open handle.

**Durability.** File contents are flushed, and each file's rename is written through as described above. A new folder is created with the write-through option, but no Microsoft page promises that a folder's entry has reached the disk by then. A removal is not flushed, as on Unix, so after a loss of power some of the tree can be back. Neither function calls `atomic::fsync_dir`, which still refuses.

#### Stores on Windows

The stores of `mv-state` keep files open, append to them and lock them, which the whole-file writers above do not cover. `mv-core` has one function for each such promise, with the same name on both systems.

- **`private::open_file`** opens or creates a private file and refuses a link in the last component. On Unix it can append. A Windows handle that may only append cannot cut off a damaged end, so there it writes at its position. Every caller therefore holds a lock and seeks to the end before it writes. `private::create_dir`, `private::ensure_dir` and `private::restrict_dir` do the same for folders. On Windows the last two open or create every folder from the root of the drive down, each below the held one above it. They refuse a link at every step and set the access list through the last handle, so nothing is created or changed behind a link.
- **`atomic::flush_entries`** flushes the names in a folder and says what that achieved. On Unix it is `fsync_dir` and answers `Flushed`. On Windows it answers `MayBeLost`, because no such call is documented there. After a loss of power a file that was created, renamed or removed a moment ago may then be missing, or back under its old name. After a crash of the program alone nothing is lost.
- **`lock::try_lock_file` and `lock::is_file_locked`** take or probe the lock on a file that is open already. It is the same lock that `lock::acquire` takes. On Unix, `EACCES` counts as locked there. `lock::try_lock_file_strict` reports it as an error, for a caller that would otherwise name a holder who may not exist.
- **`secure_open::open_plain`** opens a file once and says whether the name was a file, a link, a folder or something else. `secure_open::file_stamp` gives the identity, length and times that a cache compares, and `secure_open::path_identity` the identity of what a path leads to.
- **`folder::Folder`** exists only on Windows and stands in for `openat` and its relatives. It holds a folder and opens, creates, lists, publishes and removes plain files below it by name, with the rules of [Guarded folders on Windows](#guarded-folders-on-windows). A file is removed through the handle that was looked at: a regular file with one link that still had the name. `Folder::open_or_create` creates what is missing on the way to a folder, private, and leaves existing folders as they are.
- **`host::random_bytes` and `host::free_space`** ask the system.
- **`private::belongs_to_another_user`** says whether somebody else owns an entry. On Windows, SYSTEM and Administrators are not somebody else: what an administrator creates can belong to that group.

#### `mv-state` on Windows

The files are the same on both systems, and either system reads what the other wrote; readers accept CR LF. What differs is what a file may be called, what a power loss can undo, and what is refused.

- **File names.** A task id that Windows would change or take for a device, such as `t1.` or `nul`, is refused, and so is queueing an id that differs only in case from a waiting one. A name that must not collide is encoded instead: halt files and grants of the heavy queue write a capital letter as `%XX`, so `Alpha` and `alpha` stay two projects. Names on Unix do not change, and the halt reader decodes both forms.
- **Paths.** Git prints `C:/a`, `canonicalize` gives `\\?\C:\a`, and stored records have whatever was current when they were written. The private module `names` brings them to one form before they are compared. The comparison still tells upper and lower case apart, and a path that Unix wrote never matches one on Windows.
- **Links.** Every folder on the way to a private file must be a real one on a local drive. Unix follows links above the state folder; here a state folder or project behind a junction is refused. The heavy queue and the lock files create nothing behind it. Some other stores still make a missing folder by path first, so an empty folder can be left there before the file itself is refused. The refusal covers every reparse point between the root of the drive and the folder: a profile or an `AppData` that was moved with a link, the old compatibility names such as `Documents and Settings`, a volume mounted as a folder, and a cloud placeholder. Drives made with `subst` and network paths are refused as well. An ordinary profile on a local drive works, because existing folders above the state folder are only passed through: they are neither changed nor asked for more than that.
- **Power loss.** The contents of a file are flushed, and a replacement is written through. A name that was just created or removed can be lost or come back, because `atomic::flush_entries` can only answer `MayBeLost`.
- **Lanes.** Creating, listing, merging, pruning and removing them work. Windows gives no list of the processes that work in a folder, and asking for one is an error, never "none". It does refuse to rename a folder that is some process's current folder or has an open file below it, so `mv_core::in_use::set_aside` renames the lane to `.mv-removing-<task>-<nonce>` as the first step of a removal, and a lane in use is kept. The state is then archived, `git worktree remove` drops the record of the missing folder, and the tree is deleted through handles, which removes a junction as an entry. `Worktrees::recover_set_aside` settles what an interrupted run left, at the start of the next `--prune --yes` or `--merge`: while Git still has its record the lane gets its name back, and afterwards its rest is deleted. A merge renames the lane to `.mv-checking-<task>-<nonce>` and back to find out whether it is in use. Adopting a lane, freeing the `target/` of a kept lane and freeing shared cargo build folders stay unavailable there.
- **The heavy queue.** Tickets are locked as on Unix. A slot is held as described in [Heavy slots on Windows](#heavy-slots-on-windows). A slot that was cut off counts as held, so it shows as orphaned and lowers the pool's capacity. A holder record never has a `pgid`.

#### Windows file locks

`mv_core::lock` keeps queue order, thread-local reentry, hold timing and bounded
50 ms polling in shared code. `lock::windows::open_lock_file` creates files with
`mv_win::create_private_file`, tightens existing loose DACLs through the open
handle, and refuses an untrusted owner or a volume without access lists. It
opens read/write with read, write and delete sharing. Unlike Unix append mode,
Windows needs write-data access for truncating diagnostic text; callers that
retain existing text must seek explicitly. `acquire_sidecar_preserving_parent`
leaves existing parents alone; ordinary `acquire` creates missing parents
privately and tightens the immediate existing parent. Both walk to the parent
through held folders and refuse a link on the way, as `private::ensure_dir`
does. The lock file itself is then opened by its path. A tightened
folder hands the same grants down, so files already in it stay usable. The
grants are for the owner, SYSTEM and Administrators, and for the current user
if that is not the owner: a folder that Administrators own would otherwise shut
out the same person in a process that is not elevated.

`mv_win::try_lock_exclusive` and `try_lock_shared` use nonblocking `LockFileEx`
on exactly one reserved byte at offset **2^62**. This offset is part of the
on-disk agreement and must remain the same across versions. File contents
stay accessible, because Windows mandatory byte locking applies to that far
range. `unlock` uses synchronous `UnlockFile` on the identical range.
Reentry uses file identity from live handles, including case aliases, hard
links and verbatim paths. A missing path has no key until its private file is
opened. The opened identity is compared with a fresh handle to the name
before entering the wait and again after the OS lock is acquired; a removed
or replaced name refuses acquisition.

Queue tickets are private files. Dead-owner checks take a shared lock, then
`lock::windows::remove_ticket` compares the probed handle with a delete handle
and uses POSIX disposition. That delete handle closes before return, so the
name can be reused while old readers still have the old file open. A system
or filesystem without POSIX disposition gets an explicit `Unsupported`
error from `mv_win::remove_file_posix`; it never falls back to delayed delete.
Queue cleanup is best effort, so the ticket can remain on disk, and the
shared queue can pass it once it is stopped. A busy probe is retried, not
cached as proof that the owner lives. Windows can release a crashed holder's
locks late; the acquisition deadline still bounds the wait.

Windows lock inheritance does not preserve a hold for a child.
`mv_win::refuse_lock_handover_to_child` names and refuses that operation.
A heavy slot therefore works in another way there: see
[Heavy slots on Windows](#heavy-slots-on-windows).
See Microsoft's [LockFileEx](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-lockfileex),
[UnlockFile](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-unlockfile),
and [POSIX disposition](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntddk/ns-ntddk-_file_disposition_information_ex)
documentation.

#### Heavy slots on Windows

`mv_core::proc::suite` exists only on Windows. There `heavy_store` takes and probes its slots with it, and `SlotGuard::into_slot` hands the slot to whoever starts the command. The `heavy` command does not do that yet; it still builds only on Unix. The promise differs between the systems:

| | Unix | Windows |
|---|---|---|
| The wrapper dies while the suite runs | The suite runs on and keeps the slot | The suite is killed, and then the slot is freed |
| The first program ends, but something it started runs on | That keeps the slot | It is killed when the wrapper ends the run |
| Who holds the slot | Every process that inherited the descriptor | The wrapper and its keeper, never a process of the suite |

On both, nobody gets the slot while a process of the old suite lives.

- **A slot is a name in a held folder**, not a path. `slot_state` and `Slot::try_take` take a `folder::Folder`, so a folder that is moved, or replaced by a junction, leads neither of them elsewhere. `heavy_store` then checks that the path of the queue still leads to that folder. If it does not, the answer is an error and never "free", and a slot file that the attempt created is removed again through its own handle (`Slot::abandon`).
- **The slot file** is opened without sharing, so Windows refuses every other opening for reading, writing or deleting until the last handle is closed ([CreateFileW](https://learn.microsoft.com/en-us/windows/win32/api/fileapi/nf-fileapi-createfilew)). It holds nothing for others to read. Its handle is not inheritable, so a child started at the same moment cannot keep the slot.
- **The job.** The suite is a member of a kill-on-close job from its first instruction, with the wrapper's own standard streams and no other handle. Everything it starts is a member too.
- **The keeper** is a small process that the wrapper starts first, without a console. It gets its handles to the slot file, the job and the wrapper by [DuplicateHandle](https://learn.microsoft.com/en-us/windows/win32/api/handleapi/nf-handleapi-duplicatehandle), not by inheritance. When the wrapper asks for it, or has ended, the keeper kills the job, waits until it is empty, and only then lets go of the slot. An order in which Windows closes the handles of a dying process is not assumed anywhere.
- **The mark.** Before the suite starts, the keeper writes its logon session into the slot file. The mark is removed only after the job was seen empty.
- **Wrapper and keeper killed together**, for example by `taskkill /T` or because an outer job ends. Windows then kills the suite, but nobody is left who sees it gone. The next taker finds the mark and gets `TakeSlot::CutOff`: **the slot is not given out, and waiting does not help**. It becomes free by itself once that logon session has ended, so after signing out or restarting. A person who has made sure that nothing of the suite is left can delete the slot file.
- **Killed alone.** If only the keeper is killed, the suite runs on and the wrapper does the same work at the end.
- **Not covered.** A process that a service starts for the suite, for example through WMI, a scheduled task or `runas`, is outside the job. It is neither killed nor waited for.
- **Looking.** `slot_state` creates nothing and takes nothing. It has the file open for a moment, in which a taker sees the slot as held, so one poll can be lost. A virus scanner can do the same.
- **Ctrl+C** is not handled here. Windows sends it to every process on the console, so to the wrapper and the suite. By default both end. The keeper has no console, ends what is left and frees the slot.

#### Programs and package on Windows

- **`multiverse-quiet.exe`** is a second program of `mv-cli` that uses only the standard library. Cargo cannot tie a program to a system, so it has `required-features = ["quiet-timer"]`: an ordinary build and `cargo install` never make it. With `--all-features` it compiles on every system, so the checks of the workspace cover it. It shares the words of the hidden command with `multiverse.exe` through `commands/timer/names.rs`.
- **`crates/mv-cli/build.rs`** gives both programs a version resource and a manifest with `longPathAware`. It writes the resource file itself and hands it to the linker of MSVC, so it needs no resource compiler and no other crate. For every other target it does nothing.
- **`scripts/build.sh x86_64-pc-windows-msvc`** builds both with the C runtime inside (`+crt-static`). `scripts/release/package.sh --windows-zip` packs them with the licence files. The job `build-windows` of `release.yml` runs both and tries the result; no other job of a release waits for it.
- **`curl` of the usage providers** is resolved in one place, `mv_engine::usage::curl_program`: the first one in `PATH`, which is what `check` and `doctor` report. For a bare name Windows would look into its own folder first, so the refresh starts that path there.
