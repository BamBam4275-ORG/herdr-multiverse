# Proposal: a versioned, read-only fleet status feed

Status: approved; slice 1 (`multiverse status --json` v1 core) is implemented on `main` (`crates/mv-cli/src/commands/status.rs`, `crates/mv-cli/src/commands/fleet_facts.rs`, `crates/mv-cli/tests/status_feed.rs`); the snapshot writer (slice 3) is implemented in this checkout; the remaining status-feed work is tracked in §6. `fleet.grants` (§4a) is emitted by `status --json`. Grant slices have their own numbering: all six are built on `main` — the store (1), CLI and notifications (2), dispatch admission (3), sweep expiry (4), workers/accounts projections (5), and board grant display (6).

**Problem:** an external status widget scrapes text from `accounts usage`, `workers` and `herdr pane list`, plus an operator-local script, to show seat usage and fleet health. Every CLI wording change breaks it, and `workers` takes 5–8 s. Both projects are going open source, so the integration must be generic: no operator-specific rows, hosts, or providers.

**Recommendation, in one line:** `multiverse status --json` is the versioned contract and never writes. The snapshot file is that same output, written atomically on pane events, on `sweep --tick`, and by an opt-in 60-second status job. Remote hosts receive the file by push over an existing authenticated channel. Seat usage comes from pluggable providers that run on the write path only.

## 1. What multiverse exposes today

Paths are relative to the repo root.

| Fact | Where it lives today | Read via | Notes |
|---|---|---|---|
| Status feed (slice 1) | `crates/mv-cli/src/commands/status.rs` (`StatusDoc` `:59-67`, `run` `:178-202`, `build` `:204-240`) | `multiverse status --json` (plain `status` exits 1) | Read-only v1 core: `fleet`, `halt`, `seats` (stored gauge only), and `projects`; `heavy_slots` was `null` (now emitted, §4b); `blocked[]` (slice 2) is not emitted yet; Herdr failure emits `null`, never `0` |
| Shared writer-free fleet facts | `crates/mv-cli/src/commands/fleet_facts.rs` (`seat_open_count` `:83`, `worker_counts` `:107`, `cycling_and_parked` `:130`, `mail_state` `:176`, `cycle_stamps` `:209`, `owed_asks` `:256`) | shared by `board` and `status --json` | Lifted out of `LiveSource` in slice 1; never writes or calls Herdr directly |
| Fleet state dir | `MULTIVERSE_STATE_DIR`, else the parent of the canonical config (`crates/mv-config/src/load.rs:159-176`, `:292`); the plugin sets it from `HERDR_PLUGIN_STATE_DIR` (`scripts/plugin-action.sh`) | — | Per-project history lives in `<project>/.multiverse/` (`crates/mv-state/src/paths.rs:12`) |
| Seat gauges (all vendors) | `<state>/gauge-state.json`, keyed by pool (`crates/mv-state/src/gauge.rs:121`, struct `:54`, `load` `:130`) | `accounts usage --json` (`crates/mv-cli/src/commands/accounts.rs:578`), `status --json` (`status.rs:309-338`) | Primary and secondary window, `resets_at`, `observed_at`, `window_minutes`; staleness rule `gauge_is_stale` (`accounts.rs:1887-1904`, 6 h cap `GAUGE_MAX_AGE` at `:1876`) |
| Claude gauge feed | status-line sidecar `<state>/claude-usage/<pool>.json` (`crates/mv-engine/src/usage.rs:69`, `:149`, `:183`) | merged in `accounts.rs:272-290` | |
| Codex gauge feed | seat rollout under `config_dir` (`crates/mv-engine/src/limits.rs`, `read_codex_usage_with_observed`) | `accounts.rs:433-445` | |
| Grok gauge feed | `grok usage --json` subprocess on write paths (`sweep --tick`, plain `accounts usage` without `MULTIVERSE_READ_ONLY=1`); read paths (`board`, `accounts`, `accounts usage --json`, `MULTIVERSE_READ_ONLY=1`) read `<state>/gauge-state.json` and `<state>/home/.multiverse/seat-usage/grok.json` (or the account's `usage_file` / `MULTIVERSE_GROK_USAGE`); `status --json` reads `<state>/gauge-state.json` only (`usage.rs:748-760`, `accounts.rs:358-406`, `board_data.rs:1025-1049`, `status.rs:309-338`) | `accounts.rs:358-406`, `board_data.rs:1025-1049`, `status --json` | Read paths pass `probe_live = false` (or read `gauge-state.json` directly) and never spawn `grok` (risk R2 resolved) |
| Antigravity gauge feed | `<state>/home/.multiverse/seat-usage/antigravity.json` (`usage.rs:611-624`, `:655-660`; override via `MULTIVERSE_ANTIGRAVITY_USAGE`) | `accounts.rs:423-425`, `:707-708` | |
| Breakers | `<state>/breaker-state.json` (`crates/mv-state/src/breaker_store.rs:144`) | `BreakerStatus{open, half_open, kind, rule, reset_at, manual, evidence_path…}` (`crates/mv-engine/src/breaker.rs:109-123`), `status --json` (`status.rs:340-355`) | `evidence_path` must never be emitted |
| Seat cap / prefer / lend | `<state>/seat-state.json` (`crates/mv-state/src/seatstate_store.rs:41-55`, `:73`) | `accounts`, `seat show --json`, `status --json` | |
| Board data producer | `LiveSource` (`crates/mv-cli/src/commands/board_data.rs:672`); snapshot assembly `:1429-1555` | `board --read-only` (text only) | Reads existing `claude-token-scan-cache.tsv` without creating or updating it when `--read-only` (risk R1 resolved, `board_data.rs:1808-1810`, test `:6116-6170`); `probe_task_prompt` reads a lane's visible pane text once per snapshot to find an open prompt, never while Herdr calls the agent `working`: for a run without an outcome or status file, and for a finished run (an unrecorded status file or a `blocked` outcome) only while its own agent is still in the pane and Herdr does not already call it `blocked`. The plain `tasks` listing never reads the pane of a finished run |
| Live agents | `herdr agent list` via `fetch_live_agents` (`board_data.rs:477`) | `board`, `status --json` | One call per run; failure gives `None`, never zero |
| Workers / lanes | routing log and task dirs; `workers --json` (`commands/workers.rs:1167-1232`), `status --json` (`status.rs:406-440`) | `workers --json --read-only`, `status --json` | `workers` auto-reconciles unless `--read-only` (`workers.rs:1288-1296`); `status --json` never reconciles |
| Nexus up / parked | `cycling_and_parked` (`fleet_facts.rs:130-158`): one live `-nexu-`/`-orch-` pane on the interactive seat means up; its status `blocked` means parked | `board`, `status --json` | |
| Halt | `<state>/halt` JSON, legacy `halt.state` (`crates/mv-state/src/halt.rs:47-56`); `read_halt_state` fails closed (`:402`) | `halt status`, embedded in `workers --json` and `status --json` (`status.rs:263-292`) | |
| Heavy slots | `<state>/heavy/` FIFO queue and slot locks (`crates/mv-state/src/heavy_store.rs`, lock-free `snapshot`); written by `multiverse heavy run` (`crates/mv-cli/src/commands/heavy.rs`) | `heavy status [--json]`, `status --json` (`status.rs`: `heavy_slots`) | Emitted as `fleet.heavy_slots` (§4b); `null` only when the heavy store is unreadable |
| Activity asks / owed replies | per-project routing log; `owed_asks` (`fleet_facts.rs:256-302`), `owed_replies` (`board_data.rs:1321-1370`) | `board`, `status --json` | |
| Unread mail | cursor vs inbox (`fleet_facts.rs:176-191`, `board_data.rs:1219-1272`, `crates/mv-state/src/activity.rs:1564`) | `board`, `status --json` | |
| Last cycle | `.multiverse/orchestrator-pass` and the mail marker (`fleet_facts.rs:195-238`, `board_data.rs:1274-1319`, `activity.rs:1602`) | `board`, `status --json` | |
| Passdown state | `.multiverse/passdown.state` (`crates/mv-engine/src/nexus_seed.rs:231`, `resolve_passdown` `:243`) | `status --json` (`status.rs:445-458`) | Values: `absent`, `pending`, `wrapped`, `quota-pending`, `quota-wrapped`, `up`, `unreadable`; unreadable fails closed |
| P1 backlog | `crates/mv-state/src/backlog.rs` (`priority` `:205`, `is_open` `:240`) | `backlog`, `status --json` (`status.rs:533-538`) | |
| Blocked-dialog kind | `classify_prompt` (`crates/mv-engine/src/blocking_prompt.rs:460`; six rules `:291-429`); trust dialogs separately (`crates/mv-engine/src/runner.rs:1143`, `commands/sweep.rs:1265`) | — | No identity/login detector exists |
| Lifecycle manifest | `<state>/lifecycle/upgrade-resume.json` (`lifecycle.rs:37-51`, `:307-339`) | — | Precedent for a schema-versioned JSON with `deny_unknown_fields` |
| Event hook | `[[events]]` on `pane.agent_status_changed` and `pane.exited` → `scripts/reconcile-event.sh` (5 s debounce) | — | Fires on transitions only |
| Status feed | `multiverse status --json` / `--write` (`crates/mv-cli/src/commands/status.rs`; parser `crates/mv-cli/src/args.rs`) | command, event reconciliation, sweep tick | `--json` reads only; `--write` atomically replaces `<state>/status/status.json` at mode `0600`. `--json --write` also prints those exact bytes. Trigger is `command`, `event`, or `tick`; `interval_s` is `null`. Plain `status` exits 1 |
| Operator lane grants | `<state>/grant-state.json` (`crates/mv-state/src/grant_store.rs`: `store_path`, `load`, `GrantState::active_at`) | `grant` create/list/revoke/notify; `dispatch` admission; `sweep` expiry; `workers`, `accounts`, `board`, and `status --json` (`fleet.grants`, §4a) | Reads and writes hold fleet `dispatch.lock`. Missing state means no grants; corrupt/unsupported state errors on `grant`/`workers`/`accounts`, warns and falls back to ordinary caps on `dispatch`, renders `?` on `board`, and emits `fleet.grants: null` in `status --json` |
| Periodic clock | `multiverse timer install` (launchd/systemd), default 60 min, runs `sweep --tick` (`commands/timer.rs:1-47`) | `timer status` | Opt-in; `sweep --tick` sends a Nexus heartbeat prompt (`sweep.rs:175`) |

## 2. Options

### Option A: command only (`multiverse status --json`)

The widget execs the command every 30–60 s. A remote host gets the JSON by a widget-side push.

- **Gains:** the fewest parts. No file schema on disk, no hook change, no new timer job, and freshness is bounded by the widget's own poll. That is within the 2-minute budget.
- **Costs:**
  - Every consumer pays an exec plus a Herdr call. A second consumer doubles the load.
  - Seat providers must then run on a read (network calls triggered by a read-only consumer), or seats go stale in quiet periods.
  - Without the local widget running, nothing exists for a remote host or any other reader.
  - It ignores the consumer's stated file-first preference.

### Option B (recommended): one producer, two outlets

`status --json` is the contract. `status --write` writes the identical bytes to `<state>/status/status.json`. Writers:

- the pane-event hook, after its reconcile, under the same debounce, so a newly blocked pane appears within seconds;
- `sweep --tick`;
- a new opt-in 60-second status job installed by `multiverse timer install --status-interval-seconds 60`. This is a second launchd/systemd unit reusing `timer.rs`'s runner, marker and uninstall machinery. It is not `sweep --tick`, because `sweep --tick` nudges the Nexus on every run.

Seat providers refresh inside `status --write` (and before quota-aware dispatch), throttled per provider by `min_interval_s`. The widget reads the file and falls back to exec when it is stale.

- **Gains:**
  - Near-zero cost per read.
  - Event latency for the "needs you" row.
  - One serialized place that makes provider network calls (rate limits respected).
  - A generic integration surface: any tool, static server or sync mechanism can use a file.
  - The remote host has something to receive.
- **Costs:**
  - A second timer unit (opt-in).
  - The event hook gains a write, which needs `scripts/test_plugin.py` coverage.
  - The on-disk JSON becomes a compatibility surface.
  - Two outlets must be shown to be byte-identical, which needs a test.

### Option C: B plus a read-only HTTP server on the overlay network

The remote host pulls over HTTPS.

- **Gains:** pull semantics, and no credentials needed on the fleet host for the remote.
- **Costs:**
  - A long-running listener in an open-source plugin.
  - TLS certificates and authentication.
  - Binding to the overlay interface only, and proving it in a test.
  - A new attack surface, and a public misconfiguration is one flag away. The consumer forbids public exposure outright.

**Rejected** for now. Anyone who wants pull can point their own static server at the file. The plugin does not ship one.

Transport options considered for phase 2:

- **Push over the existing ssh channel to the remote host.** Recommended. It reuses an authenticated, overlay-only channel that already runs every widget cycle, adds no new listener, and needs no inbound login on the fleet host.
- **HTTPS pull.** See Option C.
- **Synced directory.** Rejected: new sync infrastructure, unbounded latency, and conflict files.

## 3. Recommendation and reasons

Adopt **Option B, delivered so Option A is its first slice.**

1. **It is the smallest system that meets every budget in quiet periods.** The event hook only fires on transitions, and the existing clock is hourly. Without a 60-second writer, a file-first consumer would mark healthy rows stale.
2. **Reads stay pure.** Usage providers make network or subprocess calls. They belong on one throttled write path, not on every read (risk R2 for `grok usage` on reads has already been resolved in `accounts.rs`/`board_data.rs`; keeping new providers off the read path preserves that invariant).
3. **It matches the consumer's committed design.** The generic `multiverse` source reads a file or the command, and freshness is judged from `generated_at`.
4. **The plugin stays transport-agnostic.** Publishing to another host is the consumer's job, over a channel it already authenticates.

**Trade-off accepted:** a second opt-in host timer unit, and an on-disk schema to keep stable.

**Strongest rejected option:** Option A alone. It is genuinely sufficient for a single local consumer. It loses because a remote host needs a file, and because seat refresh would have to run on reads.

**Falsifier:** if slice 1 measures `status --json` p95 under 1 s and no remote consumer materializes, stop after slices 1–2 and skip the status job.

**Decision points** (what I chose at each):

| Decision | Choice |
|---|---|
| D1 Contract surface | Both outlets, one serializer; the command is the source of truth |
| D2 Periodic writer | Opt-in 60-second status job, separate from sweep-tick |
| D3 Remote transport | Consumer-side push over existing ssh, overlay only |
| D4 Heavy slots | Reserved as `null` in the first v1 slices; now filled from the plugin's own heavy-job admission (`multiverse heavy run`), and `null` only when that state is unknown (§4b) |
| D5 `http-json` implementation | `curl` subprocess with the auth header on stdin, so no new TLS crate (the workspace has none; sync subprocesses are the house rule) |
| D6 Provider secrets | `auth_env` **and** `auth_file` (owner-only; recheck the opened file's permissions before reading); timer jobs do not inherit the shell environment |
| D7 Project names | Emit the configured project `name`/`short` only; never paths |
| D8 Dialog kinds | Map existing rules; `identity` stays unreachable until a detector exists; unclassified gives `other` |

## 4. Schema v1

Slice 1 (`multiverse status --json`, `crates/mv-cli/src/commands/status.rs`) implements the core fields below (`schema_version`, `kind`, `generated_at`, `producer` with `trigger: "command"` and `interval_s: null`, `fleet`, `seats`, and `projects`). `blocked[]` is slice 2 and is not emitted yet; `usage.source` currently emits `builtin:<vendor>` and `usage.last_error` stays `null` until slice 5's providers land; `halt.kind` currently emits `fleet_down` (for `down` / `upgrade-prep`), `manual`, or `unreadable` (`quota_park` is reserved). The example below shows the full target v1 shape across slices 1–5:

```json
{
  "schema_version": 1,
  "kind": "multiverse.status",
  "generated_at": "2026-12-04T18:00:05Z",
  "producer": {
    "version": "0.1.25",
    "trigger": "timer",
    "interval_s": 60,
    "herdr_ok": true
  },
  "fleet": {
    "max_concurrent": 6,
    "workers": 3,
    "working": 2,
    "unrecognized": 0,
    "halt": { "halted": false, "kind": null, "reason": null, "since": null },
    "heavy_slots": {
      "pools": [
        { "pool": "local", "capacity": 1, "held": 0, "orphaned": false, "external": false,
          "holders": [], "waiting": [], "orphans": [] }
      ]
    }
  },
  "seats": [
    {
      "name": "seat-a",
      "vendor": "claude",
      "pool": "pool-a",
      "usage": {
        "source": "provider:http-json",
        "pct_left": 62,
        "window": "5h",
        "window_minutes": 300,
        "resets_at": "2026-12-04T21:00:00Z",
        "observed_at": "2026-12-04T17:58:40Z",
        "stale": false,
        "last_error": null,
        "secondary": { "pct_left": 80, "window": "weekly", "resets_at": "2026-12-08T00:00:00Z" }
      },
      "open": 2,
      "cap": 3,
      "preferred": false,
      "available": true,
      "breaker": { "state": "closed", "kind": null, "rule": null, "reset_at": null, "manual": false }
    }
  ],
  "projects": [
    {
      "name": "project-a",
      "short": "pa",
      "nexus": { "alive": true, "parked": false },
      "passdown_state": "up",
      "lanes": { "running": 2, "blocked": 1, "awaiting": 0, "needs_nexus": 0, "acknowledged": 0 },
      "owed_replies": 1,
      "unread_mail": 0,
      "p1_open": 2,
      "last_cycle_at": "2026-12-04T17:55:00Z"
    }
  ],
  "blocked": [
    {
      "project": "project-a",
      "task": "20261204-builder-abc123",
      "role": "builder",
      "seat": "seat-a",
      "dialog_kind": "permission",
      "rule": "codex_sandbox_permission_request",
      "since": "2026-12-04T17:54:25Z",
      "age_s": 340
    }
  ]
}
```

**Enumerations:**

| Field | Values |
|---|---|
| `producer.trigger` | `command` \| `event` \| `tick` \| `timer` |
| `usage.source` | `builtin:<vendor>` \| `provider:file` \| `provider:command` \| `provider:http-json` |
| `usage.last_error` | `null` \| `timeout` \| `http_status` \| `parse` \| `auth_missing` \| `spawn` (a kind only, never a message) |
| `breaker.state` | `closed` \| `open` \| `half_open` |
| `halt.kind` | `fleet_down` \| `quota_park` \| `manual` \| `unreadable` (`quota_park` is reserved; slice 1 never emits it) |
| `fleet.grants.entries[].state` (§4a) | `active` \| `expired` |
| `passdown_state` | `absent` \| `up` \| `pending` \| `wrapped` \| `quota-pending` \| `quota-wrapped` \| `unreadable` |
| `dialog_kind` | `money` \| `permission` \| `update` \| `trust` \| `identity` \| `other` |

**Dialog-kind mapping:**

| Rule | `dialog_kind` |
|---|---|
| `*_usage_limit_reached`, `*_weekly_limit_reached`, `codex_model_switch_offer` | `money` |
| `*_sandbox_permission_request` | `permission` |
| `codex_cli_update_prompt` | `update` |
| Trust-dialog detection | `trust` |
| Blocked with no matching rule | `other` |

A blocked Nexus pane appears in `blocked[]` with `task: null`. `identity` stays unreachable until a detector exists; the status widget hides null fields.

The seat limit is `cap`, the existing `accounts limit` cap; there is no separate limit field. The `nudge` rule uses only `usage.pct_left` and `usage.resets_at`, with thresholds in status widget config (defaults: `pct_left >= 50` and time until `resets_at < 2 days`). `fleet.heavy_slots` is filled by the multiverse plugin, which owns fleet-wide heavy-job admission (§4b). Project `short` labels are acceptable on remote surfaces; public docs and screenshots use generic examples only.

**Versioning:**
- An additive field does not bump `schema_version`.
- A removal, rename, or change of meaning bumps it.
- Consumers ignore unknown fields and refuse a `schema_version` they do not know.
- The producer builds the document from typed `serde` structs, so only declared fields can ever appear. The precedent is `LifecycleManifest`.

**Unknown vs zero:** when `producer.herdr_ok` is false, every Herdr-derived field is `null`, never `0`. Those fields are `fleet.workers`, `fleet.working`, `fleet.unrecognized`, `nexus.alive`, `nexus.parked`, `lanes.*`, `seats[].open` and (once slice 2 lands) `blocked`. This matches `workers.rs:2609`, `board_data.rs:1163-1173`, and `status.rs:204-240,498-507`.

Each configured project's routing history is read once through the checked
reader for a status collection. An unreadable history adds `projects[].error`
with `routing history unreadable: <project-relative file>: <fixed reason>`.
The file is `.multiverse/routing.log` (or `.multiverse/mail/routing.log` for
the hub); the reason is `is a directory`, `is a symlink`, `is not a regular
file`, `permission denied`, or `could not be read`. No absolute path or OS
error text is exposed. Readable projects omit `error`; a missing log is
readable empty history.

For that unreadable project, every history-derived project field is `null`:
every `lanes.*` count, `owed_replies`, `unread_mail`, `p1_open`,
`seat_lanes`, and `borrowed_critics`. Its `fleet.own_queues[].used` is also `null`. `degraded` is present even without
a routing retry marker, with `damaged_routing_lines: null`,
`unrecorded_outcomes: 0`, and `retry_since: null` when no marker exists.
Config placement, Nexus liveness, cycle sidecars, and healthy siblings
remain available. A valid cursor ahead of readable history or an unreadable
cursor also makes `unread_mail` null, as does a readable `routing.log` that
is not UTF-8 (no mail `seq` can be read from it, so a missing cursor must
not count as an empty inbox); a placeholder project path keeps its
history counts and `seat_lanes` null.

Damaged fleet state files are reported the same way at fleet level (card
`20261221-b-35c372`). `<state>/gauge-state.json` and the dispatch queue's
`telemetry.jsonl` are each read once per collection through their checked
readers, which never print on stderr. When either is damaged, `fleet.degraded`
says so with fixed enums and counts: `gauge_store` is `"unparseable"` or
`"unreadable"` (and every `seats[].usage` is `null`), and
`damaged_telemetry_lines` is the number of skipped lines (`null` when the
file cannot be read; the wait roll-up uses the lines that parsed). The key is
absent when both are healthy or missing. Plain `status` prints one
`degraded:` line per damaged file, naming it and the skipped-line count, and
the board prints the gauge-store line in its header.


### Freshness and staleness rules

| Section | Clock | Budget | Rule |
|---|---|---|---|
| Whole file (local) | `generated_at` | min(2 × `producer.interval_s`, 120 s) | If older, the status widget execs `status --json` locally |
| Whole file (remote) | `generated_at` | 2 × expected interval | File staleness is authoritative: all rows go stale past this budget; past 10 minutes, emit one WARN, "fleet feed stale". No command fallback |
| `fleet`, `projects`, `blocked`, Nexus | `generated_at` | 120 s | Stale if `herdr_ok` is false, or by the whole-file rule |
| `seats[].usage` | `usage.observed_at` | 600 s for display | Also stale if `usage.stale` is true (the plugin's own rule: 6 h, or the window length, or `resets_at` already passed; `accounts.rs:1887`) |
| `fleet.halt` | none (state file) | — | Never stale locally. An unreadable state fails closed: `halted: true`, `kind: "unreadable"`. Remote whole-file staleness still applies |
| `blocked[].age_s` | `since` | — | Computed at `generated_at`; consumers recompute from `since` |

All timestamps are UTC RFC 3339 with `Z`. Remote consumers allow 30 s of clock skew.

## 4a. `fleet.grants`

**Emitted.** `status --json` carries `fleet.grants` as the last `fleet` key, after `heavy_slots` (`crates/mv-cli/src/commands/status.rs`: `Fleet`, `grants`; unit tests in the same file, CLI tests in `crates/mv-cli/tests/status_feed.rs`). This is an additional status-feed producer slice. The operator lane-grant slices have separate numbering from §6:

| Grant slice | State | Source |
|---|---|---|
| 1: store | Built | `crates/mv-state/src/grant_store.rs` |
| 2: CLI and notifications | Built | `crates/mv-cli/src/args.rs` (`grant`), `crates/mv-cli/src/commands/grant.rs` |
| 3: dispatch admission | Built | `crates/mv-engine/src/dispatch.rs` (`grant_capacity_view`, `check_fleet_capacity_with_grants`, `evaluate_final_admission_with_grants`), `crates/mv-engine/src/selector.rs` (`GrantSelectorRules`, `check_seat_with_quota_and_grants`), `crates/mv-cli/src/commands/dispatch.rs` (`recheck_admission`, `record_dispatch`) |
| 4: sweep expiry | Built | `crates/mv-cli/src/commands/sweep.rs` (`grant_expiry_lines`) |
| 5: workers/accounts projections | Built | `crates/mv-cli/src/commands/workers.rs` (`GrantReservations`), `crates/mv-cli/src/commands/accounts.rs` |
| 6: board grant display | Built | `crates/mv-cli/src/commands/board_data.rs` (`grants_snapshot`), `crates/mv-board/src/status_cards.rs` (`GrantsSnapshot`, `grants_card_lines`), `crates/mv-board/src/accounts.rs` (`account_grant_lines`), `crates/mv-board/src/render.rs` |

The built command is:

```text
multiverse grant <project> [--lanes N] [--seat S] [--for 2h] [--role R] [--reason TEXT]
multiverse grant --list [<project>]
multiverse grant --revoke <grant-id>
multiverse grant --notify <grant-id>
```

It defaults to one lane for two hours, validates the configured project and optional seat/current worker role before locking, and redacts the reason before storage. See [onboarding](../ONBOARDING.md#operator-lane-grants) for constraints and notice retries.

**Current workers/accounts projections:** `workers --json` already emits a top-level `grants` object with `active_count`, `reserved_lanes`, and `reservations`. Each reservation carries `id`, `project`, optional `seat`/`role`, `total_lanes`, `consumed_lanes`, `remaining_lanes`, Unix-seconds `expires_at`, and `status: "active"`. Text `workers` appends equivalent detail without changing live occupancy or configured caps. `accounts` lists targeted grants beneath their seat and untargeted grants separately; `accounts usage` shows only seat-targeted grants, with the same `grants` object per row in JSON. These projections use `GrantState::active_at`, omit due and terminal grants, and never expire or rewrite the grant JSON. Corrupt state returns an operation error rather than empty reservations.

The producer builds on the store's existing `load`/`GrantState::active_at` API without changing it: `reserved` reuses the workers/accounts projection (`workers.rs`: `GrantReservations::from_state`, `reserved_lanes`), and expired entries awaiting sweep come from `GrantState::active`.

**Shape** (additive, so `schema_version` stays `1`):

```json
"fleet": {
  "max_concurrent": 6,
  "workers": 3,
  "grants": {
    "reserved": 2,
    "entries": [
      {
        "id": "grant-0001",
        "project": "project-a",
        "seat": null,
        "role": "builder",
        "lanes": 3,
        "used": 1,
        "remaining": 2,
        "created_at": "2026-12-04T17:00:00Z",
        "expires_at": "2026-12-04T19:00:00Z",
        "state": "active"
      }
    ]
  }
}
```

| Field | Source in `grant_store::Grant` | Meaning |
|---|---|---|
| `id`, `project`, `seat`, `role` | same names | `seat`/`role` are `null` when the grant does not require one. `role` uses current config names |
| `lanes`, `used`, `remaining` | `total_lanes`, `consumed_lanes`, `remaining_lanes` | `used` lanes are workers already started under the grant |
| `created_at`, `expires_at` | Unix seconds, re-emitted as RFC 3339 `Z` | Expiry is exclusive: at `expires_at` the grant reserves nothing (`Grant::is_active`) |
| `state` | judged at `generated_at` | `active` if `Grant::is_active(generated_at)`; `expired` if the entry is still in the store's `active` map but past `expires_at`, waiting for sweep. An `expired` entry reserves nothing |
| `reserved` | sum of `remaining` over `state: "active"` entries | Lanes held back from other projects right now |

Entries come from the store's `active` map in ID order. Terminal history (`exhausted`, `revoked`, `expired` after sweep) is not emitted; the feed is a now-snapshot.

**Unknown vs empty:**

- Key absent: the producer predates grants.
- `"grants": null`: the grant state is unknown. That covers corrupt JSON, an unknown store `schema_version`, an I/O error, or a fleet-lock timeout. An unreadable store is never shown as `{"reserved": 0, "entries": []}`, matching the store's own rule that corrupt state is an error, never zero reservations.
- An object with empty `entries`: the store is readable and holds no reservation. A missing `grant-state.json` reads this way.
- Grants are state-file facts, not Herdr facts. `producer.herdr_ok: false` does not null them.

**Staleness:** the clock is `generated_at`, and the whole-file rules in the table above apply. Consumers recompute `state` from `expires_at`: a grant that expired after `generated_at` reserves nothing, even in a file that is still fresh.

**Read cost:** `grant_store::load` takes the fleet `dispatch.lock` even to read. Dispatch holds that lock through final admission, and the store's default lock timeout is 30 s (`crates/mv-core/src/lock.rs:29`), well past slice 1's 1.5 s p95 falsifier. Taking the lock also creates `dispatch.lock` if it is missing, which would break slice 1's "state dir unchanged" falsifier on a fleet that has never dispatched. The producer handles both. A missing `grant-state.json` reads as empty without taking the lock. Otherwise the producer takes `dispatch.lock` itself with a 500 ms timeout (`status.rs`: `GRANT_LOCK_TIMEOUT`), and `load` re-enters that lock on the same thread. A lock still busy after 500 ms reports `null`.

**Dispatch reservation math (built, grant slice 3):**

- Ordinary dispatch counts other projects' active `remaining` lanes as occupied: `effective_open = live_open + other_project_remaining` (`mv-engine::dispatch::GrantCapacityView::adjust_capacity_for_ordinary`).
- During final admission under the fleet `dispatch.lock` (`recheck_admission`), a matching active grant lets its project start past the fleet `max_concurrent` check, the target project's ceiling (`max_slots`), and floor-borrowing refusals (`evaluate_final_admission_with_grants`), selecting the most specific matching grant first (seat+role, seat-only, role-only, then untargeted; ties broken by earliest `expires_at`, then `id`). Once preparation, validation, and a second halt check succeed, `record_dispatch` atomically consumes one lane and appends the dispatch line to `routing.log` inside a single `grant_store::with_locked` transaction. The new worker counts in `fleet.workers`, and `remaining` drops by one, so what is left for other projects does not change until the grant is released or expires.
- A grant can exceed `max_concurrent` on purpose. `fleet.workers + fleet.grants.reserved > fleet.max_concurrent` is a legitimate operator overage, not an error. `used` lanes are already inside `workers` and are not counted twice.
- Other projects keep their configured floors: each granted project's own reservation is subtracted from its floor gap so granted projects are not double-counted while every other project's floor gap remains protected.
- Failed safety checks, failed preparation or validation, an intervening halt, or an error inside the `grant_store::with_locked` transaction (including appending `routing.log`) consume nothing: the transaction rolls the consume back without writing `grant-state.json`.

**Admission contract (built, grant slice 3): a capacity override only.** A matching active grant overrides the fleet `max_concurrent` check, the target project's ceiling (`max_slots`), and floor-borrowing refusals. It overrides a seat's `roles_allowed` restriction only when the grant explicitly names that role (and that seat, if the grant specifies `--seat`); a grant without `--role` never bypasses `roles_allowed`. When ordinary capacity is unavailable and every matching grant specifies `--seat`, seat selection restricts candidates to those targeted seats. A grant **never** overrides:

- per-seat caps (`AT CAP`), the quota floor (`DRAINING`) or passive quota limits, seat availability/lending/local health, or an open or half-open breaker (`FENCED`, `HALF-OPEN`);
- fleet halt or project quota park;
- dialogs or prompts (a grant never answers or dismisses a blocking or trust prompt);
- model, command, brief-length, or config validity, or Herdr connectivity failures (if Herdr cannot confirm live fleet/seat state, dispatch refuses before consuming a grant);
- a grant's targeted `--seat` when that seat fails any of the checks above (dispatch does not fall back to an untargeted seat when capacity requires the grant, and no lane is consumed).

On unreadable grant state (corrupt JSON, unsupported schema version, or I/O error), dispatch emits one stderr warning per invocation (`warning: grant state unreadable (<err>); grants ignored, ordinary caps enforced`), ignores grants for that attempt (no reservation, no capacity or `roles_allowed` bypass, no grant consumed, and `grant-state.json` left untouched), and enforces ordinary fleet, project, and seat caps. The atomic consume path in `record_dispatch` still fails closed on unreadable state so a lane is never burned or overwritten. This admission fallback differs from `workers`/`accounts` (which return an error), `board` (which renders `?`), and the feed's `null`. `--force` is not a grant.

**Built notification behavior:** creation commits the grant, then attempts hub activity mail and a safe Nexus nudge. Both use `You have a granted lane: dispatch <card-id> (<card-title>) now`, naming the top READY card (open, not linked to a task, priority then creation time). A halt or no READY card withholds both without claiming an attempt. A blocked Nexus, unreadable pane, or idle pane classified as a dialog/menu/trust prompt receives no typing; a working Nexus receives one unverifiable prompt. A grant never answers or dismisses any prompt. `grant --notify ID` sends pending notices or spends at most one explicit retry after a known failure per channel, only while the grant is active. Delivered or possibly delivered notices are never resent. Notification failure does not roll back the reservation (`grant.rs`: `create`, `deliver_notices`, `nudge_nexus`; `grant_store.rs`: `claim_notice`).

**Built expiry and revoke:** `grant --revoke ID`, bare `sweep`, and `sweep --tick` release unused lanes only; running workers are never preempted and consumed lanes stay in retained history. Sweep expires due grants once per pass even during a halt. `--dry-run` reports without rewriting the grant JSON. A missing grant file makes the expiry leg a no-op; corrupt state or a lock error produces a warning line and does not fail the whole sweep. Before sweep, a due entry is already excluded by `Grant::is_active` and by the workers/accounts projections; `grant --list` labels it expired awaiting sweep. The feed shows such an entry as `state: "expired"`, reserving nothing (`sweep.rs`: `grant_expiry_lines`; `grant.rs`: `list_lines`, `revoke`).

**Built board display (grant slice 6):** `board` builds a `GrantsSnapshot` from the shared `GrantReservations` projection (`board_data.rs`: `grants_snapshot`) without creating `dispatch.lock` when `grant-state.json` is absent. When grants are active, the STATUS row adds a `GRANTS (N)` card listing each grant's project, remaining/used lanes, expiry, and seat/role, and matching seat cards list seat-targeted grants. Unreadable grant state never fails the board; it renders `GRANTS (?)` and `grants ? (state unreadable)` rather than zero reservations (`status_cards.rs`: `grants_card_lines`; `accounts.rs`: `account_grant_lines`).

**No-secrets contract for the feed:** omit grant `reason` (free text), `operator` (identity), and notice state. Current workers/accounts reservation objects already omit all three; the human-facing grant create/list command does print the redacted reason. IDs minted by `grant.rs::mint_grant_id` contain only a date, `grant`, and a six-hex suffix, not a reason, path or host.

## 4b. `fleet.heavy_slots`

**Emitted.** `status --json` carries `fleet.heavy_slots` (`crates/mv-cli/src/commands/status.rs`: `heavy_slots`, `HeavySlots`; CLI tests in `crates/mv-cli/tests/status_feed.rs`). The source is the heavy-job queue that `multiverse heavy run` maintains under `<state>/heavy/` (`crates/mv-state/src/heavy_store.rs`), read through the store's lock-free `snapshot`: it never takes `heavy.lock`, never waits on a held slot, and creates nothing. The pool objects use the same field names as `heavy status --json`, plus `external`.

**Shape** (additive, so `schema_version` stays `1`; nothing ever emitted a number here):

```json
"heavy_slots": {
  "pools": [
    { "pool": "local", "capacity": 1, "held": 1, "orphaned": false, "external": false,
      "holders": [ { "request_id": "h-7f3a00000000", "project": "project-a",
                     "task": "20261206-builder-aaaaaa", "role": "builder", "label": "cargo test",
                     "since": "2026-12-06T18:00:05Z", "age_s": 312 } ],
      "waiting": [ { "request_id": "h-80c100000000", "project": "project-b", "task": null,
                     "role": null, "label": "cargo doc",
                     "queued_at": "2026-12-06T18:03:00Z", "position": 1 } ],
      "orphans": [] },
    { "pool": "remote", "capacity": 1, "held": 1, "orphaned": true, "external": false,
      "holders": [], "waiting": [],
      "orphans": [ { "slot": 0, "request_id": "h-91d200000000", "project": "project-c",
                     "task": "20261206-builder-cccccc", "role": "builder", "label": "cargo test",
                     "since": "2026-12-06T17:40:00Z", "age_s": 1517,
                     "pgid": 48213, "pgid_alive": true } ] }
  ]
}
```

| Field | Meaning |
|---|---|
| `pool` | `local` always; `remote` only when `[heavy] build_host` is set. The build-host alias itself is never emitted |
| `capacity` | `[heavy] local_slots` / `remote_slots` (`0`..=`8`; `0` means that pool admits nothing) |
| `held` | Count of locked slots, or `1` when (local only) the configured `host_lock` is held while every slot is free; otherwise `0` |
| `orphaned` | At least one slot is held with no live admitted ticket: a descendant that outlived its `heavy run` wrapper. The operator stops it by hand; the plugin never signals it |
| `external` | Local only: the configured `[heavy] host_lock` is held by something outside this fleet's queue (a manual `flock` user or another state dir) while every slot is free. Such a holder is reported here, never as `orphaned` |
| `holders[]` | One admitted ticket per held slot: `request_id`, `project`, `task`, `role` (current config name), `label` (redacted, cut to 120 characters), `since` (admission, RFC 3339 `Z`), and `age_s` at `generated_at` |
| `waiting[]` | Live queued tickets in FIFO order: the same identity fields, `queued_at`, and 1-based `position` |
| `orphans[]` | One entry per slot counted in `orphaned`, in slot order, attributed by that slot's last holder record (the ticket is gone once its wrapper exits): `slot` index, the last admission's `request_id`, `project`, `task`, `role`, `label` (redacted, cut to 120 characters), `since`, `age_s`, the wrapped command's recorded `pgid`, and `pgid_alive` (`kill(-pgid, 0)`, which delivers nothing: `true` while any process remains in that group, `false` once it is empty, `null` when no `pgid` was recorded). Every field but `slot` is `null` when the slot has no holder record; a record written before attribution existed carries only `request_id` and `since`. Empty unless `orphaned`. How an operator finds and stops the holder: `docs/configuration.md`, "Slot lifetime" |

**Unknown vs idle:**

- Key absent: the producer predates heavy slots.
- `"heavy_slots": null`: the heavy store is unreadable. That covers a corrupt or unknown-schema ticket or holder record, an unrecognized entry in a ticket directory, an I/O error, or a failed probe of the configured `host_lock`. A broken store is never shown as an idle pool with `held: 0`.
- No `<state>/heavy/` directory reads as idle pools (`held: 0`, no holders or waiters); so does a missing `host_lock` file.
- Heavy slots are state-file facts, not Herdr facts. `producer.herdr_ok: false` does not null them.

**No-secrets contract:** no path, host, or build-host alias is emitted, and no pid except an orphaned slot's recorded `pgid` (`heavy status --json` adds the wrapper `pid`, `cwd`, and slot lock path; the feed does not). A label is the short label `heavy run` stored (by default the program name and its first non-flag argument, never the full argv), redacted again and cut to 120 characters. A probe briefly takes a shared lock on each ticket, the slot, and the host lock and releases it at once; that can delay a waiter's nonblocking attempt by one poll interval and never reorders the queue.

## 4c. Seat placement fields

**Emitted.** `status --json` reports the single-seat project keys (`docs/configuration.md`, "Single-seat projects"; card `20261207-b-540d0a`) in `crates/mv-cli/src/commands/status.rs` (`fill_placement`, `own_queues`, `ProjectSeatLanes`, `OwnQueue`). Every field is additive, so `schema_version` stays `1`. Consumers must ignore any of them they do not use.

```json
"fleet": { "...": "...",
  "own_queues": [ { "project": "project-a", "used": 1, "max_lanes": 2, "seat": "seat-a" } ],
  "dispatch_queue": { "waiting": 2, "by_project": [ { "project": "project-a", "waiting": 2, "wait_seconds_p50": 30, "wait_seconds_max": 120 } ] } },
"seats": [ { "name": "seat-a", "...": "...", "cap": null, "max_lanes": 4, "effective_cap": 4 } ],
"projects": [ { "name": "project-a", "...": "...",
  "seat": "seat-a", "queue": "own", "max_lanes": 2, "seat_caps": { "seat-a": 1 },
  "single_vendor_review": true, "borrowed_critics": [],
  "seat_lanes": [ { "seat": "seat-a", "used": 1, "cap": 1 } ] } ]
```

| Field | Meaning |
|---|---|
| `fleet.own_queues[]` | One entry per `queue = "own"` project, in declaration order: its open worker lanes (`used`, or `null` for unreadable history) against its `max_lanes`, and its pinned `seat` or `null`. These lanes never count toward `fleet.max_concurrent`. `[]` when no project has its own queue |
| `fleet.dispatch_queue` | Live fleet dispatch-queue tickets: `waiting` is the live ticket count; `by_project` is one entry per project that currently has tickets (name order), with that project's live `waiting` and `wait_seconds_p50` / `wait_seconds_max` from live waits plus telemetry start events (nearest-rank median, same roll-up as `multiverse queue --json`). `null` only when the store is unreadable (same unknown-store convention as `fleet.grants` / `fleet.heavy_slots`); an empty queue is `{ "waiting": 0, "by_project": [] }`. The readable object shape is unchanged. Additive; `schema_version` stays 1. A state-file fact, so `producer.herdr_ok: false` does not null it. Plain `status` (not `--json`) prints `queue: unreadable (corrupt ticket <file>); multiverse queue cancel <id>` when the store is unreadable, so that case does not look like an empty queue |
| `fleet.degraded` | Present only when a fleet state file is damaged; absent otherwise, so existing documents are unchanged. `gauge_store`: `"unparseable"` (empty, corrupt or wrongly typed) or `"unreadable"` (a symlink, a directory, or a failed read) when `gauge-state.json` exists but was ignored, `null` for a healthy or missing store. `damaged_telemetry_lines`: dispatch-queue `telemetry.jsonl` lines skipped as unparseable (`0` when none, `null` when the file cannot be read). No path or error text. Additive; `schema_version` stays 1 |
| `seats[].max_lanes` | `[seats.<seat>] max_lanes`, the operator ceiling; `null` when unset |
| `seats[].effective_cap` | The cap dispatch enforces across every project: the lower of `cap` (the `accounts limit` state cap) and `max_lanes`; `null` when neither is set. Compare it with `seats[].open` for used/cap |
| `projects[].seat` | The project's seat pin, or `null` |
| `projects[].queue` | `"own"` or `"fleet"` |
| `projects[].max_lanes` | The own-queue ceiling; `null` on the fleet queue |
| `projects[].seat_caps` | The project's own ceiling per seat; `{}` when none |
| `projects[].single_vendor_review` | `true` when the project is pinned and `borrow_critic` is off, so its Critic reviews on the pinned seat's own vendor |
| `projects[].error` | Omitted for readable history; otherwise the fixed, project-relative refusal described under Unknown vs zero. History-derived project fields and `fleet.own_queues[].used` become `null` |
| `projects[].degraded` | Present for unreadable history, damaged lines, or a pending retry marker. `damaged_routing_lines` is the skipped-line count (`0` when none), or `null` for unreadable history. `unrecorded_outcomes` is the marker's outstanding task count (`0` without a marker); `retry_since` is its UTC timestamp or `null`. Unreadable history emits this object even without a marker |
| `projects[].borrowed_critics` | Dispatch records that used the explicit cross-vendor Critic exception (`borrow_critic = true`), each `{ "task": "<id>", "borrowed_critic": true }`; `[]` when none, `null` for unreadable history |
| `projects[].seat_lanes` | The project's open worker lanes on each capped or pinned seat (`used`) against its own cap (`cap`, `null` when only pinned); `[]` when it has neither; `null` when the project's path is a placeholder or its history is unreadable |

Project lane counts come from the project's routing log, the same count dispatch enforces: unrecorded worker tasks with no status file, plus those with one that Herdr still shows working or whose `done` worktree is not known clean. When Herdr cannot be asked (`producer.herdr_ok: false`), they count only tasks with no status file and are not nulled.

## 4d. GitHub freshness

This repository pushes its own `main` directly to GitHub after the
2026-12-19 squash cutover. Use `mirror` for this shared history. The `export`
fields below describe an opt-in compatibility mode for projects that
intentionally keep a separate source checkout/history whose GitHub remote
does not share local `main`'s history. Set `[projects.<name>.github].source_tag`
to a glob such as `v*-source` for those projects; the highest matching local
tag marks the source commit represented by the export. `source_tag`,
`kind: export`, and `last_export_at` belong to this compatibility mode.
It is not this repository's release mechanism. See the
[publishing checklist](../release/publishing-checklist.md) for its release flow.

**Emitted.** `projects[].github` is the cached freshness object (`crates/mv-state/src/github_freshness.rs`) or `null` when that project has no cache file. Additive; `schema_version` stays `1`. `status --json` never probes git; `status --write` (and `write_tick`) re-probe entries older than 15 minutes before collecting. The probe is read-only: `git ls-remote`, and `git fetch --no-write-fetch-head` only when the remote sha is not yet local. It never pushes and never writes the working tree or index.

```json
"projects": [ { "name": "project-a", "...": "...",
  "github": {
    "kind": "mirror",
    "target": "origin/main",
    "local_sha": "abc123",
    "remote_sha": "def456",
    "behind": 3,
    "ahead": 0,
    "last_push_at": "2026-01-01T00:00:00+00:00",
    "last_export_at": null,
    "checked_at": "2026-01-02T00:00:00+00:00",
    "error": null
  } } ]
```

| Field | Meaning |
|---|---|
| `projects[].github` | Cached freshness, or `null` when `<state>/github-freshness/<project>.json` is missing |
| `kind` | `"mirror"` (compare local main to the remote branch), `"export"` (opt-in separate source history mode; count source commits after the highest `source_tag` match), or `"none"` (no GitHub target) |
| `target` | Remote plus branch, with URL userinfo stripped |
| `local_sha` / `remote_sha` | Tip shas when known; `null` otherwise. Export records the remote head for display only |
| `behind` / `ahead` | How far GitHub lags local main, and the reverse. Export sets `behind` only |
| `last_push_at` / `last_export_at` | Committer time of the remote sha (mirror) or the source commit marked by the last export tag (opt-in compatibility mode); the unused field is `null` |
| `checked_at` | When this cache file was last written |
| `error` | Last probe error; a failed probe keeps previous counts, sets this, and updates `checked_at` |

Plain `status` prints one short line per project when a cache file exists: `github: GitHub 3 commits behind local (unpushed; origin/main, pushed 2h ago)`, `github: GitHub export 5 source commits behind local (exported 1d ago)`, `github: up to date`, `github: no GitHub target`, or `github: unknown (<error>)`. `workers` uses the same short label (JSON key `github`). The `GitHub export ... source commits` label appears for projects using the separate source history compatibility mode. The board header shows `gh 3↓`, `gh ok`, `gh –`, or `gh ?`, and omits the label when there is no cache file.

No-secrets: URL userinfo is stripped from `target` and from error strings. A halt reason is still redacted as in §5.

## 5. The no-secrets rule

The feed carries **names, counts, percentages, enums and UTC timestamps only.** The following must never be emitted, to the file, the command output, or any log written by the producer:

- **Credentials:** any token, API key or bearer value, including provider `auth_env` or `auth_file` contents and seat auth tokens. The provider's env-var name and file path are also omitted, because they are not needed.
- **Identity:** account emails, login names, or organization identifiers read from vendor CLIs.
- **Paths:** any absolute path. That includes `config_dir`, `usage_file`, the state dir, the config path, project and worktree paths, and breaker `evidence_path`.
- **Hosts:** URLs and hostnames, including `health_url`, provider `url`, and Codex provider `base_url`.
- **Content:** pane text, dialog text, `BlockingPrompt.quote`, brief and result text, mail bodies, and backlog titles or reasons.
- **Free-text config fields:** for example `unavailable_reason`.
- **Grant free text and identity:** a grant's `reason` and `operator` (§4a).
- **Halt reason:** emitted only after `mv_core::redact::redact` and truncation to 120 characters. Prefer `halt.kind`.

**Distribution rules:**
- The snapshot is created owner-only (`0600`, via `mv_core::atomic`).
- A remote copy travels only over the overlay network and never through a public endpoint.
- Project names are the operator's configured keys, and the operator decides whether to forward them.

**Enforcement:** a canary test populates a temp fleet with a known fake token in env and in an `auth_file`, an email in a fake vendor login file, distinctive absolute paths, a URL in `health_url`, and canary pane and brief text. It runs `status --json` and `status --write`, and asserts that no canary string appears in either output.

## 6. Who builds what

Each slice is independently mergeable and carries its own test and falsifier. Slices 1 and 2 are the Option A prefix. Slice 1 is **shipped** on `main`; slices 3 and 4 are implemented in this checkout.

| # | Side | Slice | Tests / evidence | Falsifier | Effort |
|---|---|---|---|---|---|
| 1 | multiverse | **Shipped** (`172d5cf`, card `20261204-b-b04f14`) — **`status --json` v1 core:** `fleet`, `halt`, `seats` from the stored gauge only, and `projects` (`crates/mv-cli/src/commands/status.rs`, `docs/cheat-sheet.md`). Reads state only: no reconcile, no provider, no `grok` spawn, no token cache, no pane read. Owed/mail/last-cycle/Nexus/seat-count helpers were lifted out of `LiveSource` into `crates/mv-cli/src/commands/fleet_facts.rs` | `crates/mv-cli/tests/status_feed.rs` with fake Herdr: golden shape; `herdr_ok:false` gives `null`, not `0`; byte/mtime read-only check; `MULTIVERSE_GROK_BIN` sentinel; canary no-secrets test; p95 timing test over 32 fixture projects under 1.5 s | The state dir (tree, bytes, mtimes) differs after a run; `MULTIVERSE_GROK_BIN` pointing at a sentinel-writing script leaves the sentinel; a canary appears; p95 > 1.5 s | M (2–3 d) |
| 2 | multiverse | **`blocked[]`:** one pane read per Herdr-`blocked` agent, classified to `dialog_kind`; pane text discarded in memory | Unit test of the rule→kind table over the existing `tests/fixtures/sandbox-dialog/` and `stall-cause/` captures; canary test that dialog text is never emitted | A fixture dialog maps to `other` when a rule exists; dialog text found in the output | S (1 d) |
| 3 | multiverse + packaging | **Implemented — snapshot writer:** `status --write` atomically writes `<state>/status/status.json` (`0600`). It is called from `scripts/reconcile-event.sh` after its reconcile (same debounce, trigger `event`) and from `sweep --tick` (trigger `tick`, including while halted; dry-run and read-only ticks do not write). `--write` first refreshes configured usage providers (slice 5c); `--json` alone never runs them. `--json --write` prints the exact snapshot bytes; standalone `--write` is silent. The hook preserves reconcile failures and still attempts the snapshot refresh | Byte-equality test between the `--json` stdout and the file, apart from `producer.trigger`; `scripts/test_plugin.py` case that an event produces or refreshes the file under an isolated `HERDR_PLUGIN_STATE_DIR` | The file differs from the command beyond `trigger`; a reader observes a partial file; the hook writes outside the plugin state dir | S (1 d) |
| 4 | multiverse | **Implemented — opt-in status job:** `timer install --status-interval-seconds N` (10–3600) adds a second launchd/systemd unit (`multiverse.status-write`, `multiverse-status-write.{service,timer}`, log `<state>/status-write.log`) running `status --write --trigger timer`, reusing `timer.rs`'s runner, `MARKER` and uninstall guarantees; `timer status` reports both units (`crates/mv-cli/src/commands/timer.rs`). Without the flag `install` is unchanged. The systemd service also sets `UnsetEnvironment=MULTIVERSE_READ_ONLY`; the cron fallback needs a multiple of 60 | Existing timer test harness (Runner fake): dry-run prints both units; uninstall removes exactly what install wrote; a foreign same-named file refuses install and uninstall; the job environment carries no `MULTIVERSE_READ_ONLY` | Uninstall leaves a unit behind or deletes an unmarked file; the job inherits `MULTIVERSE_READ_ONLY` | S–M (1–2 d) |
| 5 | multiverse | **Pluggable seat-usage providers.** See the sub-slices below | See the sub-slices below | See the sub-slices below | L (4–6 d) |
| 6 | widget | **Generic `multiverse` source:** file-first, local exec fallback only, per-section budgets from §4. Generic `http-json`/`command`/`file` row types with field mapping and `dependsOn` (row names, `group:`, `host:`). Phase 2: after a local read, push the snapshot to `<widget data dir>/feed/status.json` on remote hosts over the existing ssh channel (write to `.tmp`, then rename, `umask 077` / owner-only ACL); the remote config points `source` at that file. Remote file staleness is authoritative: rows go stale past 2× the expected interval, with one WARN "fleet feed stale" past 10 minutes and no command fallback. Retire the operator-local usage script and the awk/grep rows only after slice 5 covers every vendor the script reads and the new rows have run side by side with the old ones for 24 hours with matching numbers | Widget-side fixtures for every `schema_version:1` example in §4, including the `herdr_ok:false` case and both a populated and a `null` `heavy_slots` | A Herdr-derived `null` renders as OK or zero; an unknown `schema_version` renders instead of erroring; a 3-minute-old file shows `blocked` as fresh | M (2–3 d) |

Status-feed build status: slice 1 is on main (`crates/mv-cli/src/commands/status.rs`, tests in `crates/mv-cli/tests/status_feed.rs`). The snapshot writer (slice 3) and the opt-in status job (slice 4) are implemented in this checkout; providers and widget work remain separate slices. `fleet.grants` (§4a), an additional producer slice, is on main. All six operator lane-grant slices (store, CLI/notifications, dispatch admission, sweep expiry, workers/accounts projections, and board grant display) are on main.

**Slice 5 sub-slices** (each separately mergeable):

- **5a: config and normalized gauge.**
  - Add an `[accounts.<name>.usage]` table: `kind = "file"|"command"|"http-json"`, plus `path`, `argv` (array, no shell), `url`, `auth_env` or `auth_file`, `timeout_ms`, `min_interval_s` (default 300), and a `map` of RFC 6901 JSON Pointers (`serde_json::Value::pointer`, so no jq dependency).
  - The `map` covers `pct_used` or `pct_left`, `scale` (`unit` or `percent`), `resets_at`, `window`, optional `rows` (pointer to an array of per-account objects) and `aggregate` (`max` or `min`, default `max`).
  - Output is a `GaugeEntry` written to `gauge-state.json`.
  - Existing vendor readers become `builtin:` providers with no config change. `usage_file` keeps working.
- **5b: `http-json` via `curl`.** Implemented in `crates/mv-engine/src/usage.rs` through the explicit refresh API; slice 5c owns refresh call sites.
  - `auth_env` or `auth_file` supplies a bearer token. Leading/trailing whitespace is trimmed; empty values, embedded whitespace/control characters, and credentials larger than 16 KiB are refused as `auth_missing`. Files must be regular and have no group/world permissions; those checks are repeated against the opened file before reading.
  - The `Authorization: Bearer` header is passed on curl's stdin (`--header @-`), never on argv. Curl does not inherit the configured auth environment variable. Its stderr and raw response never reach logs, errors, or state.
  - Curl uses the configured timeout plus a parent-enforced deadline, a 1 MiB output cap, HTTP(S) only, no redirects, and no `.curlrc`. Non-2xx responses become `http_status`; transport/JSON/auth failures expose only fixed error kinds.
  - HTTP refreshes use the same `min_interval_s` attempt throttle and keep-old-observation-on-failure rules as file/command providers. Reads and builtin readers are unchanged.
- **5c: converge readers.** Implemented (`crates/mv-cli/src/commands/{accounts.rs,board_data.rs,dispatch.rs,status.rs,sweep.rs}`, `crates/mv-engine/src/usage.rs`, tests in `crates/mv-cli/tests/status_feed.rs`): `accounts`, `accounts usage`, `board`, `board --watch`, and `dispatch` all read one shared read-only normalized gauge view (`accounts::read_seat_gauge`); read paths (`accounts`, `board`, `board --watch`, `status --json`, `workers`, `dispatch --dry-run`) never spawn a provider, `curl`, or `grok`, and never write `gauge-state.json`. Configured `[accounts.<name>.usage]` providers refresh only in `status --write`, `sweep --tick`, and non-dry-run `dispatch` seat selection via `mv_engine::usage::refresh_configured_usage_providers` (throttled per pool by `min_interval_s`, preserving prior gauge values and `observed_at` on failure), and `status` emits `usage.source` and `usage.last_error` from the normalized store.
- **Prior prerequisites (already fixed on `main`):**
  - R2: no `grok` spawn on reads (card `20261204-b-a2324e`).
  - R1: no token-cache write under read-only (card `20261204-b-9f89d4`).

**Slice 5 tests and falsifiers:**
- **Tests:**
  - Unit tests over a fixture shaped like a generic capacity API: `summary` plus `accounts[]` with `five_hour.used` in 0–1 and `weekly`.
  - A provider over its time budget yields `last_error:"timeout"`, and the old value is kept with its old `observed_at`.
  - `ps`-visible argv contains no bearer value. Assert on the constructed `Command`.
  - An `auth_file` with group or world permissions is refused.
  - Config round-trip preserves comments.
- **Falsifiers:**
  - A bearer value appears in argv, the gauge store, the snapshot, or the logs.
  - `board` or `accounts` triggers a provider call.
  - A provider failure resets `observed_at`.
  - An unconfigured seat changes behavior.

**Multiverse prerequisites:** R1 (`board --read-only` writing a token cache, card `20261204-b-9f89d4`) and R2 (Grok subprocess per seat per read, card `20261204-b-a2324e`) have both been resolved on `main`.

## 7. Consumer answers

The status widget accepts Option B and confirms:

- **Seat cap:** `cap` is the existing `accounts limit` cap. No other source or field is needed.
- **Nudge:** the only inputs are `usage.pct_left` and `usage.resets_at`. Thresholds live in status widget config; defaults are `pct_left >= 50` and time until `resets_at < 2 days`. No new field is needed.
- **Heavy slots:** `fleet.heavy_slots: null` is acceptable. The multiverse plugin owns fleet-wide heavy-job admission (`multiverse heavy run`, §4b); a build script's nonblocking host lock is only a local backstop.
- **Identity:** `identity` stays unreachable until a detector exists. The status widget hides null fields.
- **Remote push:** the destination is `<widget data dir>/feed/status.json`. Write atomically as tmp + rename, with `umask 077` / an owner-only ACL. On the remote, file staleness is authoritative: past 2× the expected interval, rows go stale; past 10 minutes, emit one WARN, "fleet feed stale". There is no command fallback.
- **Display names:** project `short` labels are fine on remote surfaces. Public docs and screenshots use generic examples only, never real project names.
- **Retirement:** retire the operator-local usage script once slice 5 covers every vendor it reads and the new rows have run side by side with the old ones for 24 hours with matching numbers.

---
Original proposal: 2026-12-04 · task 20261204-seer-53bff1-2 · card 20261204-b-d8c36f (read at `820ff14`). Status and §1/§4/§6 refreshed after slice 1 (`172d5cf`) landed on `main`.
