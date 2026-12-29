# Proposal: a built-in fleet dispatch queue

Status: approved design (operator decisions recorded in section 6); not yet implemented. Card `20261208-b-b9ced6`; design pass by Seer task `20261208-seer-2ff0da`.

**Problem:** at fleet, project or own-queue cap, `dispatch` refuses, so projects race for the next free slot. The only FIFO today is `multiverse heavy`. A hand-run mail protocol (request, grant, done) stood in for a queue, and it failed in four ways: a stale seat breaker stalled the line, a critic quota floor blocked cross-vendor reviews, late "done" mail left slots idle, and nothing granted slots while the host slept or no coordinator agent was awake.

**Recommendation, in one line:** a durable FIFO in fleet plugin state (`<HERDR_PLUGIN_STATE_DIR>/dispatch-queue/`), filled by `dispatch` at cap and drained under the fleet lock by triggers that already run without an agent (`tasks --reconcile` from the plugin event hook, `sweep`, and the host timer's `sweep --tick`), with seat-aware skip, per-project fairness, and breaker auto-close as slice 0.

Paths and line numbers below were read at the time of the design pass and will drift; re-check them before building.

## 1. What exists today

The hand-run mail queue (SLOT REQUEST / SLOT GO / SLOT DONE) has no code in this repo. What exists instead:

- Fleet cap refuses at `check_fleet_capacity` (`crates/mv-engine/src/dispatch.rs:848-854`, `FleetCapExceeded` `:1607-1615`). Project ceiling `:857-862`. Own-queue ceiling is a separate `OwnQueueFull` path (`commands/dispatch.rs:5668-5676`, `own_queue_error`).
- `--wait-for-seat` polls in-process (`wait_for_fleet_capacity_with_grants` `dispatch.rs:1780-1813`; CLI retry on `admission_fleet_full` `commands/dispatch.rs:3736-3779`). Default timeout 1800s, poll 30s (`selector.rs:2010`). Dry-run never waits (`dispatch.rs:1928-1931`).
- `on_exhausted = "queue"` is a seat-swap policy, not a fleet queue. Critic/Seer default to it (`mv-config/src/load.rs:1253-1256`). `FallbackPolicy::Queue` stops on `AtCapacity` or `Unavailable` with `returns_soon` (`selector.rs:1110-1113`, message `:1455-1456` telling the caller to retry with `--wait-for-seat`). It does not persist anything.
- Existing FIFO: `heavy_store` under `<state>/heavy/` (`heavy_store.rs:11-33`). `heavy.lock` is never held with `dispatch.lock` or a project lock (`:32-33`). Tickets are seq-named JSON, pretty + trailing newline, `deny_unknown_fields`, schema 1. `snapshot` is lock-free (`:426-430`).
- Fleet lock: `<state>/dispatch.lock` (`grant_store.rs:418`, `runner.rs:2770-2784`). Order: fleet lock, then project lock (`runner.rs:2841-2856`). `LOCK_ACQUIRE_TIMEOUT` 30s (`mv-core/src/lock.rs:29`). Thread-local reentrant. Council holds one fleet lock across every seat start (`FleetLock::AlreadyHeld`, `council.rs:630-637`).
- Sweep lock: `<state>/sweep.lock`, non-blocking (`tasks.rs:2686-2721`). Dispatch never takes it; grant expiry takes `dispatch.lock` while sweep is held (`sweep.rs:2648-2653`). Sweep-then-dispatch is the only order those two are held in.
- Routing log lock: per-project `.multiverse/routing.log.lock` (`log.rs:41,382`). Held for appends, not for fleet admission.
- Breaker: `read_status` already computes CLOSED when an automatic trip's `reset_at` has passed, or when a fresh gauge with `percent_left > 0` would reopen (`breaker.rs:235-302`). `pool_status_persisting` writes that close (`:829-916`, `:910-916`). Dispatch selection uses `StoreBreakerQuery::status` which calls `read_status` and does **not** persist (`breaker.rs:1237-1242`; wired at `commands/dispatch.rs:1171-1187`). Sweep tick's `seat_unfit` uses `pool_status` (`sweep.rs:1932`). Only `accounts` listing persists (`accounts.rs:898`). `gauge_reading_from_entry` (`breaker.rs:156-165`) does not apply `gauge_is_stale` (`accounts.rs:2044-2057`, 6h cap).
- Critic quota floor: `review_policy.min_quota_percent` default 20, strict-below → `Cause::LowQuota` (`selector.rs:1071-1079`, `QuotaFloors` `:605-618`). Fleet floor `dispatch_min_quota_percent` default 5, at-or-below → `Cause::Draining` (`:1084-1091`). Queue policy does not stop on LowQuota, so a whole remaining non-author chain at LowQuota exhausts the critic chain.
- Finished worker detection: `reconcile_project` records unrecorded terminal status and may close the pane (`tasks.rs:1750-1766`). The plugin hook `scripts/reconcile-event.sh:114-152` wakes that only when a status file is terminal and unrecorded; it never infers completion from Herdr `done`/`idle`. `pane.exited` and `pane.agent_status_changed` are the only plugin events (`herdr-plugin.toml:126-135`). Herdr has no interval hook.
- Host clock without a Nexus: `multiverse timer install` runs `sweep --tick` (default 60 min) via launchd/systemd (`timer.rs:1-27`). Opt-in; nothing installs it automatically.
- Halt: sweep still reconciles/reclaims while halted and skips `--tick` maintenance (`sweep.rs:18-20`). `check_halt` refuses dispatch (`dispatch.rs:1916-1922`).
- Brief freeze point today: `write_brief` under the project lock inside `start_dispatch`, after admission (`runner.rs:2854-2859`; `brief.rs:1-6,39-80`). Critic `--reviewing` lands in `review_scope_section` (`brief.rs:77-80`). `--into` is on `Request` (`commands/dispatch.rs:153`). Task id is minted before pane (`task_id_for` `:959-977`). `event=dispatch` is the abandon gate (`abandoned_before_dispatch` requires it).
- Board shows live/dispatched tasks only (`DispatchedTaskSnapshot` `mv-board/src/card.rs:46-70`; `split_dispatched` `:243-268`). No queued state. `status --json` `Fleet` has `heavy_slots`, `grants`, `own_queues` (`status.rs:152-165`) and no dispatch queue.
- Lifecycle already snapshots `heavy_slot_queue` (`lifecycle.rs:382-429`, `queue_supported`). `projects rename` rewrites that list (`configuration.md:658`).
- Exit codes: 0 / 1 operation / 2 usage-or-unknown / 3 needs-config (`exit.rs:6-19`). Cap refusal is `RunnerError::Refused` → exit 1.
- Wave 0 module lists: `mv-state/src/lib.rs:6-26`, `mv-engine/src/lib.rs:13-30`, CLI routing table `commands/mod.rs:474-513`, clap schema `args.rs:105`. Expanding a crate's module list needs assigned ownership.
- Config top-level keys: `TOP_LEVEL_KEYS` `load.rs:2274-2295`. No `[queue]` table today. Project `queue = "own"|"fleet"` is a different key (`load.rs:1573-1580`).

## 2. Chosen design

### 1. State location and file format

Chosen: `<HERDR_PLUGIN_STATE_DIR>/dispatch-queue/` (the plugin state dir, same root as `dispatch.lock`, `heavy/`, `grant-state.json`). Not a project `.multiverse/` dir, so a dead Nexus and a closed card's project still leave a fleet-visible queue.

```
dispatch-queue/                  mode 0700
  queue.lock                     short mutex: enqueue, cancel, drain pick
  prepare.lock                   one drain at a time prepares a writer's lane
  tickets/<seq:012>-<task_id>.json
  briefs/<task_id>.md            frozen rendered brief (fsync)
  requests/<task_id>.json        frozen Request fields (see §5)
  telemetry.jsonl                append-only
```

Each ticket is pretty JSON + trailing newline, `schema_version: 1`, `deny_unknown_fields`, mode 0600. Seq is `1 + max live seq` under `queue.lock`, same as `heavy_store::enqueue` (`heavy_store.rs:169-180`). Tickets persist after the enqueuing process exits (the difference from heavy). Cancel and successful drain unlink ticket + brief + request. A missing directory is an empty queue (compat). Corrupt/unknown-schema tickets fail that entry closed (skip + warn), never as an empty queue, matching `heavy_store::snapshot` (`:426-430`) and `grant_store` missing-vs-corrupt (`grant_store.rs:12-16`).

Ticket fields: `schema_version`, `task_id`, `project`, `card` (backlog id or empty), `role` (current config key), `priority` (backlog P-level or 0), `enqueued_at` (RFC 3339), `seat_chain` (frozen names), `prefer` (dispatch `--prefer` list), `pin` (`unpinned` | `pinned:seat-a` | `borrowed_critic:seat-a`), `pool` (`fleet` | `own:<project>`), `reviewing[]`, `into`, `exclude_vendor[]`, `commits[]`, `scope[]`, `input[]`, `title`, `column`, `full`, `from_revise`. No argv, no pane text, no credentials.

Lock-free `snapshot()` for `queue`, `board`, `status --json`: read ticket files, create nothing, never wait on `queue.lock`. Stale immediately; never admit on it.

Rejected: a single `queue.json` rewritten under `dispatch.lock` (no lock-free snapshot; every list waits on dispatch). Rejected: mail as the log (requires a coordinator; failure d).

### 2. Lock ordering

```
sweep.lock  →  prepare.lock  →  dispatch.lock  →  queue.lock  →  project lock  →  routing.log.lock
```

`prepare.lock` (card `20261225-b-fcf91a`) is held from before a drain creates a writer ticket's lane until that lane is recorded or removed. A ticket's lane has the ticket's own id, so two drains preparing one at once would share it. Drains only try it and never wait for it, and nothing but a drain takes it.

Never reverse any arrow. `queue.lock` is never held with `heavy.lock` (same isolation `heavy_store.rs:32-33` already documents for `dispatch.lock`). `queue.lock` is always nested *inside* `dispatch.lock` on the write/drain path, because admitting a ticket *is* taking a fleet slot, and fleet slots are `dispatch.lock`'s job (`grant_store.rs:1-11`, `runner.rs:2841-2852`).

List/status/board take no lock (snapshot). Cancel takes `dispatch.lock` then `queue.lock` so it cannot unlink a ticket drain has already chosen. Drain takes `dispatch.lock` (30s timeout) then `queue.lock`.

`mv_core::lock::acquire` is reentrant on this thread, so a drain invoked from a dispatch that already holds the fleet lock must pass `FleetLock::AlreadyHeld` into `start_dispatch` (`runner.rs:2778-2784`) rather than acquire-and-drop the caller's lock. Council already has this seam.

### 3. Where auto-dispatch is triggered, and double-dispatch

Drain is `mv_engine::queue::drain`, not a new daemon and not a Nexus prompt.

Triggers, in this order of typical latency:

1. `scripts/reconcile-event.sh` after a successful `tasks --reconcile` (`:147-152`), on `pane.exited` / non-working `pane.agent_status_changed` once a status file is terminal and unrecorded (`:114-119`). This is the "worker finished" signal. It does not wait for mail.
2. `multiverse sweep` (bare and `--tick`), after reconcile/reclaim and grant expiry, still holding `sweep.lock`. Runs even when no Nexus is awake. Skipped while halted (halt means no new work; reconcile still happens, `sweep.rs:18-20`).
3. The host timer `multiverse timer install` (`timer.rs:7-27`) calling `sweep --tick`. This is the trigger that still fires after the host sleeps and with every coordinator pane gone (failure d). It is opt-in today; a missing timer is a `check` warning that prints the install command, never an auto-install (section 6, decision 4).

Not a trigger: every CLI invocation. `status --json` and `board --read-only` stay read-only. Not a trigger: Herdr interval events (they do not exist, `herdr-plugin.toml:126-128`). Not a trigger: SLOT DONE mail.

Double-dispatch: only `drain` starts queued work, and only while holding `dispatch.lock`. After acquire it re-counts live workers the same way admission does (`commands/dispatch.rs:3347-3352`, `recheck_admission` `runner.rs:2850-2852`). If at cap, return. Otherwise pick (see fairness), `start_dispatch(..., FleetLock::AlreadyHeld)`, which records `event=dispatch` / pane / started before dropping anything countable. Loop until no slot or no eligible entry, capped at `max_concurrent` iterations. A second trigger blocks on `dispatch.lock` (30s), then re-counts and sees the new worker. Two drains cannot both admit the same ticket: pick unlinks under `queue.lock` before start; a missing ticket is a no-op.

If Herdr is down, drain no-ops (fail open, same as sweep when `live=None`). `MULTIVERSE_READ_ONLY=1` no-ops drain.

### 4. Fairness and seat-aware skip

Walk tickets in seq order (FIFO). For each:

- Drop (cancel, do not start) if the backlog card is closed/done, or `queue cancel` already won, or the project was removed from config.
- Skip (leave queued, do not block later entries) if `plan_dispatch` would refuse for a seat-chain reason: every seat `AtCapacity`, `Unavailable`, FENCED, `LowQuota`, `Draining`, `VendorExcluded`, or a pin with no room. Record the skip reason in telemetry.
- Skip if the entry's `pool` is `fleet` and this project already has `max_per_project` running fleet workers (default 1, matching the hand-run queue's rule), *and* some other project has an eligible waiting entry. If no other project is eligible, the skip lifts so a single busy project can use leftover slots.
- Round-robin: after starting project-a, skip further project-a fleet entries in this drain pass until another project is started or none remain eligible.
- Own-queue entries (`pool = own:project-a`) compete only against that project's `max_lanes`, never against `max_concurrent`. Fleet fairness does not apply. Off-pin borrowed Critics of an own-queue project are `pool = fleet` (they already count as fleet workers, `own_queue_council_fleet.rs:410-484`).

`[queue] tie_order`: v1 is `"fifo"` only (seq). A later `"priority"` would sort by backlog P-level then seq; do not implement it until someone asks. Config:

```toml
[queue]
enabled = true          # default true once the code lands; false restores today's refuse
max_per_project = 1     # 0 disables the fairness skip
round_robin = true
tie_order = "fifo"      # only legal value in v1
```

Unknown `tie_order` is a config error (exit 3). Add `queue` to `TOP_LEVEL_KEYS` (`load.rs:2274`).

### 5. What an enqueued brief holds

Mint the task id at enqueue with the existing `task_id_for` (`commands/dispatch.rs:959-977`), including the `-2` collision rebind already used at launch. Render the brief through `mv_engine::brief` (same sections as a live dispatch, including Critic `review_scope_section` for `--reviewing` and the `--into` owner lane). Fsync the markdown under `dispatch-queue/briefs/<task_id>.md` and a structured clone of `Request` (`commands/dispatch.rs:148-187`) under `requests/<task_id>.json`. Drain starts from those bytes. It does not re-read the operator's argv, does not re-derive `--reviewing`, and does not re-plan `--into`.

Do **not** write `event=dispatch` at enqueue. Sweep's `abandoned_before_dispatch` keys on that event; a queued task with a brief but no dispatch line must not look abandoned. Do not add a new routing-log event in v1 (`TASK_EVENTS` `index.rs:17-26`). The board and `queue` CLI read the fleet store, not the log.

The project task dir may be created at enqueue so a human can open the frozen brief; if created, it has no status file (the worker writes that). Drain's `start_dispatch` then writes the brief again into the task dir (same bytes) and records dispatch as today.

### 6. Enqueuing Nexus gone; card closed before dispatch

Nexus gone: no effect. Tickets live in plugin state. Drain is sweep / reconcile / timer.

Card closed: drain's drop rule above. `multiverse queue cancel <task>` is the operator path. A cancelled ticket that drain already started is "already running" (exit 1), not a kill. Halt does not cancel queued work; it only prevents drain from starting. `halt off` plus the next sweep tick starts them.

### 7. own-queue, pinned seats, council, borrowed critics, `--wait-for-seat`

- **own-queue.** Enqueue against `max_lanes`, `pool = own:<project>`. Drain admits when that project's on-pin running count is below `max_lanes`. Does not consume a fleet slot (`configuration.md:784-788`).
- **Pinned seats.** Freeze `SeatPin` (`dispatch.rs:1147-1164`) on the ticket. Drain calls `resolve_seat_pin` only to confirm the pin still exists; it does not widen a pin to the role chain.
- **Borrowed critics.** `SeatPin::BorrowedCritic` → `pool = fleet`, fairness counts against the borrowing project. They already refuse when the fleet is full (`own_queue_council_fleet.rs:410`).
- **Council.** v1 does **not** enqueue. `convene` needs N seats under one fleet lock (`council.rs:630-637,434-441`). Splitting a council into N tickets would start a partial council. `--wait-for-seat` remains the wait path. Refuse at cap as today.
- **`--wait-for-seat`.** Coexist. If the flag (or `--wait-for-seat-seconds`) is set, keep today's in-process poll; do not enqueue on timeout. A caller who asked to wait asked to block, not to park. `--no-queue` restores today's immediate refuse. `--dry-run` never enqueues. `--force` still overrides halt/quota-park, not the cap.

Default when neither `--wait-for-seat` nor `--no-queue` is set and `[queue].enabled` is true: enqueue at fleet/project/own-queue cap and return 0 with `queued <task_id> position N wait Xs`. Seat-chain exhaustion (`on_exhausted = "queue"`) is unchanged: it is not a fleet-cap enqueue.

### 8. Breaker auto-close (required by the queue, slice 0)

Before drain (and on `sweep --tick`, even with an empty queue), call `pool_status_persisting` for every known pool so an automatic fence whose gauge has recovered is written closed (`breaker.rs:910-916`). Dispatch's `StoreBreakerQuery` should persist the same way, or drain will be the only writer and a direct `dispatch --yes` can still skip a recovered seat until the next tick.

Ignore stale gauges in that path with the same `gauge_is_stale` rule the board already uses (`accounts.rs:2057`, `board_data.rs:430`). A `percent_left = 0` reading whose `resets_at` has passed, or whose `observed_at` is older than 6h, must not keep a fence open and must not re-trip via `trip_from_gauge` (`breaker.rs:204-216`).

Manual fences stay manual (`gauge_would_reopen` only, `:290-296`).

### 9. Upgrade and compat

Missing `dispatch-queue/` = empty. Old binaries ignore the directory. New binaries must not write tickets a v1 reader cannot parse (`deny_unknown_fields` on tickets; additive optional fields with `serde(default)` only, same rule as `grant_store.rs:21-27`).

Lifecycle: add `dispatch_queue: Vec<DispatchQueueEntry>` next to `heavy_slot_queue` (`lifecycle.rs:425-429`). Snapshot tickets (not brief bodies) during upgrade-prep; restore on resume. `queue_supported` already gates heavy; extend it or add `dispatch_queue_supported` rather than smuggling tickets into `heavy_slot_queue`. `projects rename` rewrites `project` on tickets and on the manifest entries, same as heavy (`configuration.md:658`). Leave `heavy/` lock isolation unchanged.

`on_exhausted = "queue"` keeps its current meaning. Do not alias it to the fleet queue.

### 10. CLI surface and exit codes

New command, business rules in `mv-engine`/`mv-state`, clap in `args.rs` only:

```
multiverse queue                 # list (default)
multiverse queue list
multiverse queue cancel <task>
multiverse queue --json
```

List columns: position, task, project, role, wait, eta, skip-reason-if-any. `--json` is one object: `schema_version`, `waiting[]`, `wait_seconds_by_project`. Creates nothing.

Exit codes, preserved 0/1/2/3:

| Case | Code | Family |
|---|---|---|
| list ok, including empty | 0 | OK |
| cancel ok | 0 | OK |
| dispatch enqueued | 0 | OK (success, not a refuse) |
| cancel of an already-started task | 1 | Operation |
| unknown task id | 3 | ItemLookup |
| bad argv | 2 | clap usage |
| bad `tie_order` / missing config | 3 | Config |
| unknown key in `[queue]` | 0 (warning) | Same as every other table: a did-you-mean warning, not an error |
| `--no-queue` at cap, or the queue disabled | unchanged: 3 at plan time, 1 at admission | today's refusal, byte for byte |
| `--wait-for-seat` timeout | 1 | today's CapacityWaitTimedOut |

`dispatch --yes` at cap with queue enabled prints the queued line on stdout (so a Nexus can parse it) and does not print the `workers N/CAP; nothing was started` refusal.

### 11. Visibility and telemetry

- Board: CLI assembles queued tickets into `DispatchedTaskSnapshot` with `state_note = "queued, position N"` and `elapsed_seconds` from `enqueued_at`. `split_dispatched` (`card.rs:243`) treats them as in-progress (not blocked, not done). A corrupt ticket is one synthetic in-progress card whose `state_note` is `queue: unreadable (corrupt ticket <file>); multiverse queue cancel <id>`, never an empty column. Board itself still writes nothing.
- `status --json`: additive `fleet.dispatch_queue` `{ waiting, by_project: [{project, waiting, wait_seconds_p50, wait_seconds_max}] }`, `null` only when the store is unreadable (distinct from an empty `{ waiting: 0, by_project: [] }`). `schema_version` stays 1 (additive, same as `own_queues` in `docs/proposals/status-feed.md`). Plain `status` prints `queue: unreadable (corrupt ticket <file>); multiverse queue cancel <id>` for that unreadable case.
- `telemetry.jsonl`: one line per enqueue / skip / start / cancel / drop, fields `at`, `task_id`, `project`, `event`, `wait_seconds`, `reason`. Append under `queue.lock`. Never contains brief text. `queue --json` rolls wait-time by project from this file plus live tickets.

ETA: if telemetry has ≥3 start events, `median(wait_seconds of starts) * ceil(position / free_slots)`, else `"?"`.

### 12. Implementation map (Builder slices)

Wave 0 ownership: this card owns `pub mod queue_store;` in `crates/mv-state/src/lib.rs` and `pub mod queue;` in `crates/mv-engine/src/lib.rs`. Do not expand any other crate's module list.

| Slice | Files | What |
|---|---|---|
| 0 | `breaker.rs`, `commands/dispatch.rs` `real_breaker`, `commands/sweep.rs` `seat_unfit` | Persist-close automatic fences; stale-gauge ignore. Unblocks the observed critic stall even with no queue. |
| 1 | `mv-state/src/queue_store.rs`, `lib.rs` | Enqueue/cancel/snapshot/lock. Unit tests for seq, persist-after-drop, corrupt ticket, lock-free snapshot. |
| 2 | `mv-engine/src/queue.rs`, `commands/dispatch.rs` admission | Enqueue at cap instead of `admission_fleet_full` refuse. Frozen brief. `--no-queue`. |
| 3 | `queue.rs` drain, `sweep.rs`, `tasks.rs` after reconcile, `reconcile-event.sh` | Auto-start. Seat skip. Fairness. Halt/read-only/Herdr-down. |
| 4 | `args.rs`, `commands/queue.rs`, `commands/mod.rs` | `multiverse queue`. |
| 5 | `board_data.rs`, `mv-board` snapshot, `status.rs`, `docs/proposals/status-feed.md` additive row | Board + status feed + telemetry. |
| 6 | `lifecycle.rs`, `fleet_start/project_rename.rs`, `configuration.md` | Upgrade snapshot + rename. |
| 7 | `load.rs` `[queue]`, `config.example.toml`, `docs/configuration.md` | Config. |
| 8 | crate tests + `conformance/` | See test plan. |

Mac: no cargo in this Seer pass. Builders run targeted `-p` checks per Agents.md.

## 3. Failure modes this design addresses

**(a) Stale seat breaker stayed open after its quota window reset.** Verified: `read_status` will compute CLOSED when `now >= reset_at` or when a fresh gauge has `percent_left > 0` (`breaker.rs:268-299`), but dispatch and sweep never persist that close (`StoreBreakerQuery` `:1237-1242`, `seat_unfit` `sweep.rs:1932`). `accounts` listing is the only persist writer (`accounts.rs:898`). `gauge_reading_from_entry` does not apply `gauge_is_stale`, so a `percent_left = 0` reading whose vendor window has already reset still feeds `trip_from_gauge` (`breaker.rs:204-216`) and can re-open an automatic fence. Tonight a critic chain then saw FENCED and stopped. Slice 0: `pool_status_persisting` on sweep tick and on drain (and in `real_breaker`), ignoring stale gauges with the board's rule. Manual fences stay open. Falsifier: after a window reset and a fresh gauge with `percent_left > 0`, `breaker-state.json` still has `open: true` for an automatic trip.

**(b) Critic quota floor blocked cross-vendor reviews.** Verified: a Critic drops the author vendor (`author_exclusions` / `pinned_vendor` `dispatch.rs:1147-1214`), then skips remaining seats strictly below `review_min_quota_percent` (default 20) as `Cause::LowQuota` (`selector.rs:1071-1079`). `FallbackPolicy::Queue` does not stop on LowQuota (`:1110-1113`), so the walk continues until the chain is empty. The queue must not stall the fleet on that empty chain: skip the critic ticket, dispatch eligible Scout/Builder work from other projects, leave the critic queued, and surface `reason=critic-quota-floor` on `queue` and the board. Do not auto-lower `review_min_quota_percent` on drain (that would silently weaken same-vendor isolation). Recovered quota plus slice 0's breaker close is what unblocks the critic. Falsifier: a queued critic starts on a seat whose stored gauge is still strictly below the review floor.

**(c) Late "done" mail left slots idle.** The hand-run grantor waited for a mail line. The code already knows a worker is finished without mail: a terminal status file plus a missing pane, recorded by `reconcile_project` (`tasks.rs:1750-1766`), woken by `pane.exited` (`reconcile-event.sh:134-152`). Drain runs after that reconcile and re-counts live Herdr agents, the same occupancy admission uses. A missing "done" mail cannot strand a slot. Falsifier: a recorded `event=result` with no live pane, fleet below cap, an eligible queued ticket, and drain not starting it before the next `sweep --tick`.

**(d) Host slept / no coordinator awake to grant.** Herdr has no interval hook (`herdr-plugin.toml:126-128`). The trigger that still fires is `multiverse timer install`'s launchd/systemd unit running `sweep --tick` (`timer.rs:7-27`), which reconciles then drains without sending `SWEEP_TICK_PROMPT` to a Nexus (halted ticks skip the prompt but a running timer on an unhalted fleet drains). A sleeping host delays the job; on wake, launchd/systemd runs the overdue tick. Any later `pane.exited` also drains. No agent is in the loop. Doctor should warn when the timer is missing (open question 5). Falsifier: with the timer installed, halt off, a queued ticket, a free slot, and no Nexus pane, the next tick does not start it.

## 4. Rejected alternatives

- **Reuse `heavy_store`.** Tickets die with the waiter process (`heavy_store.rs:155-157,293-300`); the Nexus is not a process that can hold a flock for hours.
- **Keep the mail SLOT REQUEST/GO/DONE protocol.** Requires a coordinator pane; fails (c) and (d) by construction.
- **Make `--wait-for-seat` the queue.** In-process, lost when the Nexus dies, blocks the dispatcher, no fairness across projects.
- **Enqueue on every CLI call's reconcile.** `status --json` / `board --read-only` must stay write-free (`status.rs:14-16`, `architecture.md` board writes).
- **Single `queue.json` under `dispatch.lock`.** List and status would wait on dispatch; heavy already showed the lock-free snapshot pattern.
- **Replace `on_exhausted = "queue"`.** That flag is seat-swap policy (`selector.rs:638-641`); overloading it hides the fleet queue from operators who set `degrade`.
- **Enqueue council as N tickets.** Partial councils under `max_concurrent`; convene already serializes N starts under one lock (`council.rs:630-637`).
- **Auto-lower critic review floor when the chain is empty.** Quietly breaks the same-vendor isolation `review_min_quota_percent` exists for (`selector.rs:1071-1079`).
- **New Herdr interval event.** The plugin schema has none (`herdr-plugin.toml:126-128`); the timer already covers the clock.

## 5. Test plan

Evidence is named so a revert of the production branch fails the test. No live fleet. `HERDR_BIN_PATH` points at the isolated fake; temp config/state/HOME/project.

| Test | Evidence | Command | Revert that fails it | Gap |
|---|---|---|---|---|
| Seq FIFO | Two enqueues, snapshot `waiting[0].task_id` is the first | `cargo test -p mv-state queue_store` | Assign seq from wall clock | Concurrent enqueue order on one thread is not the multi-process case |
| Persist after drop | Enqueue, drop the process (drop the Ticket-equivalent without unlink), snapshot still has it | unit | `unlink_on_drop = true` copied from heavy | |
| Lock-free snapshot | Hold `queue.lock` in a thread, `snapshot` returns without waiting | unit | Snapshot takes `queue.lock` | |
| Corrupt ticket | One bad JSON, snapshot errors, status `--json` emits `dispatch_queue: null` | unit + `status_feed` | Treat corrupt as empty | |
| Enqueue at cap | Fake 3 live workers, `max_concurrent=3`, `dispatch --yes` exit 0, ticket on disk, no pane | `cargo test -p mv-cli` | Admission still `Refused` | Conformance replay of old cap-refuse scenarios must opt into `--no-queue` |
| `--no-queue` | Same fixture, exit 1, `workers 3/3` | cli test | Default still refuses | |
| `--wait-for-seat` does not enqueue | Full fleet, flag set, times out, no ticket | cli test | Timeout path calls enqueue | |
| Dry-run | Full fleet, `--dry-run`, no ticket | cli test | | |
| Drain starts oldest eligible | Two tickets, one slot, only seq 1 starts, `event=started` | engine test with fake Herdr | Start seq 2 | |
| Seat skip | Head ticket's only seat at cap, tail ticket's seat free → start tail, head remains | engine | FIFO without skip | |
| Fairness | project-a running 1, max_per_project=1, project-b waiting → start b | engine | Ignore max_per_project | |
| Own-queue | own-queue project at max_lanes enqueues on its pool; fleet drain does not start it; own drain does when a lane frees | cli `own_queue_*` | Count own-queue in fleet drain | |
| Borrowed critic | borrowed critic ticket is `pool=fleet` and refuses/enqueues on fleet cap | cli | Treat as own-queue | |
| Council | convene at cap still refuses, no ticket | cli `council_seat_caps` | Accidental enqueue | |
| Double drain | Two threads call drain with one slot; exactly one `event=started` | engine | Drain without `dispatch.lock` | |
| Breaker persist (a) | Automatic open breaker, fresh gauge `percent_left=80`, drain/tick writes `open: false` | `cargo test -p mv-engine breaker` | Keep `pool_status` on tick | |
| Stale gauge (a) | `percent_left=0`, `resets_at` in the past, breaker does not re-trip | breaker unit | `gauge_reading_from_entry` ignores stale | |
| Critic floor skip (b) | Queued critic, only non-author seat at 10% with floor 20, builder behind it starts | engine | Drain blocks on head | |
| Finished worker (c) | Status file `done`, pane gone, no mail, drain starts next | cli with fake Herdr | Drain waits for a mail event | |
| No Nexus (d) | No `-nexu-` pane, timer/sweep `--tick`, halt off, ticket starts | cli | Drain gated on a live Nexus | |
| Halt | Halted fleet, drain no-ops, tickets remain | cli | | |
| Card closed | Backlog item terminal, drain drops ticket, no start | engine | | |
| Cancel | `queue cancel` unlinks; cancel of started task exit 1 | cli | | |
| Frozen `--reviewing` | Enqueue critic with `--reviewing`/`--into`; drain's brief still names that lane | engine | Drain re-plans without the frozen request | |
| Rename | `projects rename` rewrites ticket `project` | cli `projects_rename` | Leave tickets on the old name | |
| Conformance | New scenarios `dispatch-queue-*`; existing `dispatch-capacity-*` pass with implicit `--no-queue` or recorded new queued text | `python3 conformance/run_all.py` | Replay expects the old refusal | Role-rename translator must not touch the new queued line |

Gap the suite still misses: a real launchd overdue-tick after host sleep (cannot run in CI). Doctor's missing-timer warning is the stand-in.

## 6. Operator decisions

1. **Default at cap:** enqueue. `dispatch --yes` at cap parks a frozen ticket and exits 0 with `queued <task> position N`. `--no-queue` restores today's refusal (exit 1).
2. **Council:** refuses at cap in v1, as today (or waits with `--wait-for-seat`). No batch tickets.
3. **Critic quota floor:** a queued Critic whose remaining non-author seats are all below `review_min_quota_percent` is skipped and waits; work behind it may start. No floor bypass. Operators lower the floor in config if it is too strict.
4. **Missing host timer:** when `[queue].enabled` and the sweep timer is not installed, `multiverse check` warns (it does not fail) that queued work drains only while a Nexus or a sweep runs, and prints the install command (`multiverse timer install`). Nothing is installed automatically.
5. **`tie_order`:** `"fifo"` only in v1. Tickets already store `priority`, so a later `"priority"` order needs no schema change.
