# Configuration

Herdr Multiverse is pre-1.0. This page describes the configuration model
the example file and plugin command already encode. Field names may still
shift before `1.0.0` — the invariants below (file locations, placeholder
handling, redaction) are the part that is expected to stay stable.

`mv-config` has a real loader, migrator, and placeholder walker, all
wired to the CLI. `config.example.toml` is the schema reference.

## Where configuration lives

Configuration and runtime state are **never** stored inside the managed
plugin checkout. Herdr provides two directories to every plugin action:

- `HERDR_PLUGIN_CONFIG_DIR` — editable configuration: `config.toml`,
  which holds accounts, roles, and projects. There is no fleet-wide
  `roster.toml`; see [Roster files](#roster-files) below for the one
  roster surface that does exist.
- `HERDR_PLUGIN_STATE_DIR` — runtime state: locks, caches, directives, and
  anything the binary needs to persist between invocations that isn't meant
  to be hand-edited. The fleet sweep lock, `sweep.lock`, is opened without
  following symlinks and its descriptor set to mode `0600`; a symlinked
  `sweep.lock` is refused rather than truncating or overwriting its target.
  One cache is `release-check`, written by
  `multiverse check`: one `<unix seconds>\t<tag>` line for its
  newer-release lookup (`-` when there is no release tag, `?` after a
  failed lookup). `check` reuses it for 24 hours, or 1 hour after a failed
  lookup; delete it to force a fresh lookup. See
  [Upgrade to the latest release](install.md#upgrade-to-the-latest-release).

The plugin command (`bin/multiverse plugin action`) requires those two
directories to be absolute, points `MULTIVERSE_CONFIG` at
`$HERDR_PLUGIN_CONFIG_DIR/config.toml`, points `MULTIVERSE_STATE_DIR` at
`$HERDR_PLUGIN_STATE_DIR`, and refuses to start if the config file is
missing (exit 3). It does not silently select a standalone global fleet
config.

Runtime actions, panes, and events call `bin/multiverse plugin ...` directly.
For a linked checkout, [build and copy the binary before linking](install.md#local-development),
and repeat that after source updates. A missing executable produces a launch
failure; there is no first-action build. Managed installs still use the build hook.

`dispatch` and `council` export `MULTIVERSE_CONFIG`, `MULTIVERSE_STATE_DIR`,
`HERDR_PLUGIN_CONFIG_DIR`, and `HERDR_PLUGIN_STATE_DIR` into every worker
or council pane they launch, on both the native and command launch routes
(`RealDispatchStore::prepare`; council
builds that store with `RealDispatchStore::for_seat`, and the same
values appear on the `--dry-run` card via `render_card`). The values
are the dispatching process's already-resolved absolute paths:
`Config::source_path` from `load_config` /
`mv_config::load::resolve_config_path_from_env`, and the state
directory from `mv_config::load::config_state_dir_from_env`. A worker's
own `multiverse` therefore uses the dispatcher's config and state,
including when the dispatcher resolved those paths via `--config` or
the environment. `HERDR_PLUGIN_CONFIG_DIR` is the parent of that resolved
config file, and `HERDR_PLUGIN_STATE_DIR` is the same resolved fleet state
directory. Stale inherited plugin directory values are replaced.

When you invoke `bin/multiverse` directly (local development and the
conformance test harness), `MULTIVERSE_CONFIG` and
`MULTIVERSE_STATE_DIR` override the default locations the same way.
In a Herdr-managed install the plugin command and dispatch already
export them.

Without `--config` or `MULTIVERSE_CONFIG`, a standalone invocation refuses
to fall back to `~/.config/multiverse/config.toml` when that file and the
default Herdr plugin config directory, `~/.config/herdr/plugins/config/multiverse`,
both exist. It exits 3 with an error naming both paths and asks for an
explicit `--config` or `MULTIVERSE_CONFIG`. The plugin directory need not
contain a config file for this refusal. A standalone legacy config still
works when that plugin directory is absent; explicit overrides keep their
existing precedence.

Phone alerts never refuse, because a refused alert is a lost one. Without
`--config` or `MULTIVERSE_CONFIG`, `notify` (send, `--flush` and `--check`)
picks one place and takes everything from it:

| Old `config.toml` | Plugin config directory | Alerts use |
|---|---|---|
| any | absent | the old folder, `~/.config/multiverse` |
| missing | exists | the plugin's folders |
| exists | exists, with a `config.toml` | the plugin's folders |
| exists | exists, without a `config.toml` | the old folder |

The plugin's folders win because Herdr runs the fleet from them, so that
fleet's `sweep --tick` is what empties the queue there. Without a
`config.toml` there the plugin cannot run a fleet yet. "The plugin's folders"
are the topic and token in the plugin config directory, and the caps, queue
and send log in `~/.local/state/herdr/plugins/multiverse`; for the old folder
all of them are in that one folder. `MULTIVERSE_STATE_DIR` still wins for the
state files. When the plugin directory exists, stderr names the config and
state folder in use. The topic is never looked up in the other place: if there
is no usable `ntfy-topic` in the chosen one, stderr names the file and the
reason, and the alert waits in that place's queue.

A queued alert that is more than 24 hours old never reaches the phone. The
next flush takes all such alerts out of the queue together, adds a line with
`"status": "expired"` for each to `notify-sent.jsonl`, and sends the hub one
mail with their number, the oldest and newest time and the sending projects.
A fleet without a topic sends nothing, but its `sweep --tick` lets old alerts
expire in the same way. The queue holds 200 alerts; one that is dropped to make
room gets a line with `"status": "dropped"` in `notify-sent.jsonl`.
See [the queue](architecture.md#damaged-state-reader-policy) for the details.

Each project's own task history — briefs, results, status files, the
routing log, worktrees, backlog, and the Nexus seed
(`.multiverse/nexus.md`; a project still carrying the legacy
`.multiverse/orchestrator.md` keeps reading and writing that file until
its next seed write, which migrates it onto `nexus.md`) — lives under
that project's `.multiverse/` directory, not in the plugin's config or
state directories. That history is read as-is across upgrades; Multiverse
does not rewrite it except through an explicit, versioned migration (see
[Migrations](#migrations) below).

## `config.toml`

The example file, [`config.example.toml`](../config.example.toml), is the
intended fleet-wide schema:

- Top-level knobs: `max_concurrent` (integer >= 1, default `3`),
  `awaiting_lease_minutes` (integer >= 1, default `60`),
  `start_screen_wait_seconds` (integer >= 0, default `120`; see
  [Start screens](#start-screens)),
  `liveness_check_after_minutes` (integer >= 1, default `5`; see
  [Lane screen check](#lane-screen-check) and
  [Parked Nexus](#parked-nexus)),
  `dispatch_min_quota_percent` (integer 0–100, default `5`),
  `lend_interactive_to_workers` (boolean, default `false`),
  `quota_wrap_percent_used` (integer 1–100, default `90`),
  `quota_backup_accounts` (optional list of account names),
  `host_disk_warn_gb` (integer >= 1, default `30`) and
  `host_disk_critical_gb` (integer >= 1, default `15`; must be strictly less
  than `host_disk_warn_gb`, otherwise a load-time config error, exit code 3
  — host-wide free-disk thresholds checked by `multiverse sweep` and
  `multiverse check --verbose`), `[dispatch_quota]`, and `[board]` settings
  (`refresh_seconds`, `dashboard_tab`, `color`). On the `multiverse` hub,
  `multiverse start` opens an unfocused `board` tab and pane running
  `board --all --read-only` once by default (no `--watch`); set
  `[board].dashboard_tab = true` or `dashboard_tab = ["multiverse"]` (or pass
  `multiverse start --dashboard`) to opt into `--watch`. Board colour is off
  by default until the terminal is confirmed — see
  [Board colour](#board-colour).
- `[heavy]` — slot capacity, default wait, remote build host, host lock,
  optional remote runtime bound, and optional reachability probe
  for `multiverse heavy run`; see [`[heavy]`: heavy-job slots](#heavy-heavy-job-slots).
- `[docker]` — Docker context for read-only sweep and host-disk probes; see
  [`[docker]`: read-only Docker probes](#docker-read-only-docker-probes).
- `[accounts.<name>]` — one seat per vendor login (`kind`,
  `config_dir_var`, `config_dir`, `pool`, `available`, optional `vendor`,
  `short`, `interactive`, `command`, `model`, `health_url`,
  `startup_grace_seconds`, `unavailable_reason`, `unavailable_until`,
  `usage_warn_sessions_per_day`, `max_brief_chars`, `roles_allowed`,
  `max_runtime_minutes`, `awaiting_lease_minutes_override`, `nexus_slots`,
  `usage_file`, `usage`). `kind` must be one of `claude`, `codex`, `grok`,
  `antigravity`, `local` — anything else, including a mis-cased spelling, is
  a load-time config error (exit code 3) that names the bad value and
  suggests the closest accepted one. At load time, `command` is required only
  when `interactive = true` and `kind = "claude"` (an empty `command` there
  is a load-time config error, exit code 3). A non-interactive
  `kind = "claude"` account without `command` loads without error, but
  dispatch requires a launch wrapper for every `claude` seat and refuses if a
  chain selects one ("no command wrapper configured"). Codex, Grok, and
  Antigravity don't use `command`. Optional per-seat pacing and lifecycle
  knobs: `startup_grace_seconds` (integer >= 0, unset by default; overrides
  the launch readiness wait and missing-pane grace used by `dispatch`,
  `tasks`, `board`, `accounts`, and `sweep`, with `0` disabling the extra
  wait/grace), `usage_warn_sessions_per_day` (integer >= 1, default `60`;
  trailing-24h session threshold for WARN lines in `accounts usage` and
  `check`), `max_runtime_minutes` (integer >= 1, unset = uncapped; cap after
  which `sweep` sends a running/stalled lane a wrap-up prompt), and
  `awaiting_lease_minutes_override` (integer >= 1, unset = inherit top-level
  `awaiting_lease_minutes`; per-seat lease before `sweep` expires an
  `AWAITING` task as `failed`). `nexus_slots` (default `0`) is how many Nexus panes
  that seat hosts, one per started project whose `nexus` chain routes
  there; a seat's open-agent cap (set by `multiverse accounts limit`) now
  counts worker panes only, so a Nexus pane never eats a shared seat's
  worker capacity, and the fleet-wide `max_concurrent` check excludes
  Nexus panes entirely. `multiverse accounts` reports both counts on a
  capped seat: `workers N/cap, nexus M/nexus_slots`. If Herdr cannot supply
  the count, it shows `open: unknown`; dispatch warns and allows the seat
  while still enforcing fleet-wide `max_concurrent`. An explicitly written
  `vendor` must be one of `claude`, `codex`, `grok`, `chatgpt`, `antigravity`, `local` —
  anything else, including a mis-cased spelling, is a load-time config
  error (exit code 3) that names the bad value and suggests the closest
  accepted one, the same check `kind` gets above. `vendor` defaults to the
  part of `pool` before its first `:` when left unset; that derived
  default is not checked against the list, since `pool` is free-form
  grouping and need not resemble a vendor name. An Antigravity seat
  (`kind = "antigravity"`) starts as Herdr `--kind agy` with
  `--mode auto --dangerously-skip-permissions`, plus `--model` when the
  role or account sets one and `--effort` from the role. `agy` has no
  config-dir environment variable; login state lives in `~/.gemini` and
  is shared by every antigravity seat. The schema still requires
  `config_dir_var` / `config_dir` (a dummy `ANTIGRAVITY_HOME` pointing at
  `~/.gemini` is the documented shape); they are injected into the pane
  environment but do not select the login. Usage is written by Home every
  few minutes to `<fleet state dir>/home/.multiverse/seat-usage/antigravity.json`;
  `accounts usage` and the board read the lowest model `left_pct` as
  window label `"model quota"`. Override the path with
  `MULTIVERSE_ANTIGRAVITY_USAGE`. A missing or stale file is no gauge,
  never an error.

  An optional `[accounts.<name>.usage]` table configures a usage provider
  for that seat in place of its builtin vendor reader: `kind = "file"`
  (`path`), `"command"` (`argv`), or `"http-json"` (`url`, optional
  `auth_env` or `auth_file`, which need an `https://` `url` unless the host
  is a loopback address (`127.0.0.0/8`, `::1` or `localhost`); otherwise a
  load-time config error, exit code 3), plus `timeout_ms` (default `5000`,
  integer `1`–`20000`; above that is a load-time config error, exit code 3),
  `min_interval_s` (default `300`, minimum `0`), and an
  `[accounts.<name>.usage.map]` of JSON Pointers (`pct_used` or `pct_left`,
  `scale`, `resets_at`, `window`, `rows`, `aggregate`). See
  [Configured usage providers](ONBOARDING.md#configured-usage-providers)
  for the full schema and when providers refresh. An `"http-json"` provider
  runs the first `curl` on `PATH`; on Windows, the one in its system folder
  only counts if `PATH` reaches it first.

  A Grok seat (`kind = "grok"`) without a `usage` table refreshes live usage
  from `grok usage --json` first (with a short timeout) only from
  `sweep --tick` (when the fleet is not halted and `MULTIVERSE_READ_ONLY=1`
  is unset), falling back to Home's
  seat-usage JSON at `<fleet state dir>/home/.multiverse/seat-usage/grok.json`
  (or the per-account `usage_file` absolute path / `MULTIVERSE_GROK_USAGE`
  override) and recording fresh readings into `gauge-state.json` (not under
  `--dry-run`). Read paths (`accounts`, `accounts usage`,
  `accounts usage --json`, `board`, `board --watch`, `check`, `workers`,
  `status --json`, and `dispatch --dry-run`) never spawn `grok` and instead
  read from the stored gauge (`gauge-state.json`) and the seat-usage file
  (`status --json` reads `<state>/gauge-state.json` only). Local reset
  clocks (e.g. `"December 6, 15:03"` or `"Resets: Dec 6, 15:03"`) are
  converted to UTC. Readings whose reset has passed or whose observation is
  six hours old are treated as stale in `accounts`, on the board, and by
  `sweep`'s weekly quota park.

  A Claude seat (`kind = "claude"` or `vendor = "claude"`) opts into a
  gateway pool gauge only when its account sets `usage_file` to the absolute
  path of that pool's JSON file. For Home's pool file, set
  `usage_file = "/path/to/fleet-state/home/.multiverse/seat-usage/claude.json"`
  under the gateway's `[accounts.<name>]` table, substituting the actual
  fleet state directory. The file is never automatically attached to other
  Claude accounts. Leave `usage_file` unset for an independent subscription:
  it keeps its own pool's statusLine sidecar and persisted gauge. Give
  independent subscriptions distinct `pool` values and `config_dir` paths.
  An opted-in account falls back to its sidecar/store when the file is
  missing or unusable. The file follows provider
  schema v1 (optional `version` with major version `1`; any unknown major
  version is treated as `unknown`, never as a misparse or error). It reports
  `with_room`/`accounts` and `per_account` fractions (`weekly_used`,
  `threshold`, `weekly_resets`, plus `next_capacity_at`, `observed_at`, and
  `checked_utc`) along with optional v1 fields (`headroom` per window,
  `rate_per_hour`, `projected_threshold_at`, projection `warnings` /
  `projection_warnings`, `rate_limited_until`, and `in_flight`); missing or
  unknown optional fields keep the baseline behavior. Multiverse normalizes
  it into the existing weekly gauge with `100 * with_room / accounts`
  percent left (`0%` when `state = "exhausted"` or `with_room = 0`). This
  measures the fraction of pool accounts able to serve work, rather than
  letting one nearly full account fence the whole gateway. It is an
  availability fraction, not an estimate of tokens remaining. The selector
  uses its complement as percent used for pacing and quota ceilings. The
  worst single account is selected by `weekly_used / threshold` and shown
  separately, with used relative to that threshold capped at 100%:
  `"pool 60% left · 3/5 with room · worst 95% used (57%/60% weekly)"`.
  The weekly reset is the earliest upcoming account reset (falling back to
  `next_capacity_at`), and the observation time is `observed_at` when
  present (falling back to `checked_utc`).
  The `source` field is never printed or stored. A missing, malformed,
  unknown-major-version, or `"unavailable"` file stays `unknown` with no
  error; readings whose reset has passed or whose `observed_at` (or
  fallback `checked_utc`) is six hours old are omitted from human `accounts`,
  `accounts usage`, and the board ACCOUNTS card, and marked `stale: true` in
  `accounts usage --json`. Fresh readings persist into `gauge-state.json`
  (obeying the newer-evidence rule, carrying v1 projection/rate-limit signals
  and clearing them when a newer reading drops them) so quota-aware selector
  pacing sees them through existing gauge plumbing.

  `multiverse accounts usage --json` prints a single-line JSON array (one
  object per configured account, sorted by account name, alphabetical
  keys) for consumers such as StatusWidget:

  ```json
  [{"account": "grok", "gauge": {"label": "weekly limit", "observed_at": "2026-12-04T08:35:00+00:00", "percent_left": 86, "resets_at": "2026-12-06T22:03:00+00:00", "stale": false}, "grants": {"active_count": 0, "reservations": [], "reserved_lanes": 0}, "last_error": null, "pool": "grok", "source": "builtin:grok", "status": null, "usage": "86% left · resets 2026-12-06T22:03Z · weekly limit", "warn": null}]
  ```

  Each row carries `account`, `pool`, `usage` (formatted text or `null`),
  `status` (breaker suffix or `null`), `warn` (session-volume warning or
  `null`), `source` (`builtin:<vendor>`, or `provider:<kind>` for a
  configured `[accounts.<name>.usage]` table), `last_error` (the configured
  provider's last fixed error kind — `timeout`, `http_status`, `parse`,
  `auth_missing`, `spawn` — or `null`), `grants` (that seat's targeted
  operator lane grants), and `gauge` (`null` when no gauge exists, or an object with
  `percent_left` number, `label` string-or-`null`, `resets_at` RFC 3339
  UTC string-or-`null`, `observed_at` RFC 3339 UTC string-or-`null`, and
  `stale` boolean).

  Example:

  ```toml
  [accounts.agy]
  kind = "antigravity"
  config_dir_var = "ANTIGRAVITY_HOME"
  config_dir = "<<PLACEHOLDER: absolute path to ~/.gemini>>"
  pool = "antigravity"
  vendor = "antigravity"
  ```
- `[roles.<key>]` — write scope, effort, `on_exhausted`, skills, and a
  `[roles.<key>.models]` table keyed by agent kind. Every role whose
  chain names an antigravity account must set `antigravity = "<model
  id>"` in that table; a missing line fails the whole config at load
  (exit code 3), the same eligibility rule as any other kind:
  `roles.<key>: account "<name>" is kind "antigravity", which role
  <key> has no model for`. The ids `agy models` lists are
  `gemini-4-neon-{low,medium,high,xhigh}`,
  `gemini-4-carbon-{low,medium,high,xhigh}`, and
  `gemini-4-hydrogen-{low,medium,high,xhigh}`:

  ```toml
  [roles.scout.models]
  claude = "<<PLACEHOLDER: model id for the fast/cheap tier>>"
  antigravity = "gemini-4-neon-low"
  ```

  `write_scope` must be
  one of `none` or `declared` — anything else, including a mis-cased
  spelling, is a load-time config error (exit code 3) that names the bad
  value and suggests the closest accepted one. An explicitly written
  `effort` outside `minimal`, `low`, `medium`, `high`, `xhigh`, `max` — the
  values multiverse has seen accepted; the vendor CLI is the authority —
  is a load warning, not a load-time error: it names the bad value, the
  `models` kind(s) it would be forwarded to, and the known values, and the
  config still loads with the value passed through unchanged. An empty
  string is still a load-time config error. This one `effort` string
  applies to every `kind` the role's `models` table names, not per vendor,
  since Multiverse forwards it verbatim to whichever vendor CLI that seat
  runs, and the vendors accept different sets this repo cannot state as
  one closed list (Claude Code and codex accept `xhigh`; codex also
  accepts `minimal` but not `max`) — a hard error here would break a
  working config on a vendor-CLI upgrade. The stable keys are
  `scout`, `builder`, `archivist`, `critic`, `seer`, `artisan`, `watcher`,
  plus `nexus` / `council` chains. Seven worker roles dispatch with
  `--role`; Council is its own subcommand; Nexus is seeded by `start`.
- `[projects.<name>]` with `path`, `[projects.<name>.chains]` (ordered
  account lists per role), and optional `short` (2–4 char slug matching
  `^[a-z][a-z0-9_-]{1,3}$`, unique across projects), `lane_setup` (shell
  command run when preparing a worktree), `lane_env_file` (absolute path to
  a private worker environment file; details below), `min_slots`, `max_slots`,
  `autostart`, and `previous_names` (list of historical project names written
  by `multiverse projects rename` so append-only logs stay untouched and
  readers attach pre-rename activity/asks to `<name>` while old-name CLI
  lookups exit 3 with `renamed to <name>`). `path` is required for every project except the reserved
  `multiverse` hub project, whose `path` is optional and defaults to
  `<state dir>/home` when omitted — `multiverse start multiverse` creates
  that directory if it does not exist yet. If no chain is configured for a
  role, loading that dispatch is a configuration error (exit code 3) naming
  the role and project, not a silent default. `min_slots` (integer >= 0,
  default `0`) reserves a minimum number of concurrent worker slots for the
  project; the sum of `min_slots` across all projects must not exceed
  `max_concurrent` (load-time config error, exit code 3). `max_slots`
  (optional integer >= 1) caps the project's concurrent worker slots and must
  be `>= min_slots` when set. `autostart` (boolean, default `true`) is
  read-only — nothing writes it — and marks a project as dormant/manual-start
  when set to `false`: `multiverse start --all`, bare `multiverse up` (and
  its `--dry-run`, as well as upgrade-resume) skip it with
  `  <name> skipped — autostart = false`, excluding it from the start set,
  `would start:` preview, and PASSDOWN wait, while explicitly naming it
  (`multiverse start <name>` or `multiverse up <name>`) still starts it.
  `multiverse sweep --tick` never starts, restarts, reseeds, or quota-resumes
  (onto any seat, including `quota_backup_accounts`) the Nexus of an
  `autostart = false` project that has no live Nexus pane; a live, explicitly
  started Nexus keeps normal tick and quota-park handling (and once wrapped
  and closed stays closed until started manually). `board`, `workers`, and
  `check` render an `autostart = false` project with no live Nexus as
  `dormant (manual start)`. A non-boolean value is a configuration error
  (exit code 3).
  Projects also take the optional placement keys `seat`, `queue`,
  `max_lanes`, `seat_caps`, and `borrow_critic`, the optional `merge`
  key (`"no-ff"` (default) or `"ff"`; any other value is a load-time
  config error, exit code 3) that selects how `worktrees --merge` lands
  a lane — see [Merge commit, fast-forward, and the merged-tip ref](#merge-commit-fast-forward-and-the-merged-tip-ref) —
  the optional boolean `reader_sandbox` (default `false`; see
  [Reader sandbox](#reader-sandbox-macos)),
  the optional list `production_hosts` (default empty; hosts that no
  dispatched lane of any project may reach over SSH; see
  [Lane production host guard](#lane-production-host-guard)),
  and the top level takes `[seats.<seat>]` tables; see
  [Single-seat projects](#single-seat-projects).
  `lane_env_file = "/absolute/private/lane.env"` supplies extra environment
  variables to dispatched worker lanes, including `--into`, seat waits, and
  queued launches. The path must be absolute with no `..` components; config
  loading checks the path without opening it. Before dispatch creates a
  worktree, task files, or pane, it opens the file without following a final
  symlink and checks that it is regular, owned by the current uid, and has
  no group/world permissions (`chmod 600` or stricter). A failure exits 3,
  naming the path, line number, and reason without printing any value.
  The UTF-8 file may contain blank lines, comments starting with `#`, and up
  to 64 `KEY=VALUE` entries within 64 KiB. Keys must match
  `^[A-Z_][A-Z0-9_]*$`; values must match `^[A-Za-z0-9_./:@%+,=-]*$`, with
  empty values allowed. Spaces, quotes, `$`, backticks, backslashes, tilde,
  glob characters, and other shell punctuation are refused. `PATH`, `HOME`,
  `SHELL`, `USER`, `CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `GROK_HOME`,
  `ANTIGRAVITY_HOME`, `BASH_ENV`, `ENV`, `ZDOTDIR`, `NODE_OPTIONS`,
  `PYTHONPATH`, and keys beginning with `MULTIVERSE_`, `HERDR_`, `DYLD_`,
  `LD_`, or `GIT_` are reserved: a file that sets one is refused. At actual launch time, including `--into`
  and queued launches, dispatch validates the file again and copies exactly
  the bytes it validated, read once from the checked descriptor, into a fresh
  per-launch snapshot. The snapshot has mode 0600 and is created with
  `O_EXCL | O_NOFOLLOW` in `lane-env/`, a 0700 directory under the fleet
  state dir (`$MULTIVERSE_STATE_DIR`, which the plugin points at
  `$HERDR_PLUGIN_STATE_DIR`), never in the worktree or `.multiverse/`. The
  worker shell checks `[ -r '<snapshot>' ]` before sourcing that snapshot,
  never the live file, with `set -a && . '<snapshot>'`, after changing
  directory and clearing `MULTIVERSE_NEXUS_TOKEN`. It runs `set +a` and
  starts the agent only after sourcing succeeds. A missing, unreadable, or
  unsuccessfully sourced snapshot prevents the agent from starting and
  reports an error in the pane without printing values. Replacing the live
  file after validation therefore cannot change what the lane sources. If the
  snapshot cannot be made safely, for example because `lane-env/` is a
  symlink or has group or world permissions, dispatch refuses with exit 3. It
  never falls back to the live path. The snapshot is removed as soon as the
  agent has started (its shell has already sourced it) or the start attempt
  fails. A snapshot left by a dispatch process killed before then is swept
  by the next worker dispatch once it is more than an hour old. Previews,
  records, status, and task files name only the configured path. A task's
  `launch.sh` names only the already removed snapshot path. Values are never
  copied into dispatch logs or activity mail. `multiverse check` shows the
  path and validated key count, or the validation error. This setting applies only to worker dispatches;
  Nexus, Council, scratch, board, and heavy broker child environments keep
  their existing behavior.
- Optional `[review_policy]`, `[secrets_scan]`, `[activity.pairs]`, and
  `[mail.pairs]`. Like every other section, `[activity]` and `[mail]` warn
  on any key other than `pairs` and suggest the closest match (a typo'd
  `piars`, say) rather than silently ignoring it — this is a warning, not
  a load-time error, since an unknown key here does not block loading the
  way a bad `kind` or `vendor` value does above. `[review_policy]` accepts:
  - `require_cross_vendor_for` (list of non-empty strings, default
    `["security", "auth", "migration", "deletion", "secrets", "release"]`;
    unrecognized risk-area names emit a load warning)
  - `rereview` (`"diff"` or `"full"`, default `"diff"`)
  - `batch_low_risk` (boolean, default `true`)
  - `batch_max_lanes` (integer >= 1, default `6`)
  - `max_rereviews` (integer >= 0, default `2`)
  - `review_scope` (`"diff"` or `"repo"`, default `"diff"`)
  - `review_max_diff_lines` (integer >= 1, default `1500`)
  - `review_effort` (non-empty string, default `"medium"`; an explicitly
    written value outside the same known values as `roles.<key>.effort` emits
    the same load warning and still passes through unchanged, while an empty
    string is a load-time config error)
  - `review_output` (`"terse"` or `"full"`, default `"terse"`)
  - `review_timeout_minutes` (integer >= 1, default `30`)
  - `review_min_quota_percent` (integer 0–100, default `20`)
  - `review_run_tests` (boolean, default `false`)
  - `review_risk_paths` (table mapping risk-area names to lists of path-glob
    strings; when present, replaces the built-in default table for
    `migration`, `auth`, `mcp`, `deletion`, `secrets`, and `release` rather
    than merging)
  - `review_budget_per_window` (integer >= 0, default `3`; `0` = unlimited)

**Sweep stall wake.** A Claude lane can end its turn to wait on its own
background shell, and Herdr reports it idle exactly like a finished lane.
If the job's completion notification then fails to wake it, `multiverse
sweep` sends one stall wake (printing `woke stalled: <id>`, or `would wake
stalled: <id>` under `--dry-run` or a fleet halt), but only after that
lane's one-shot `finish: write result.md and status` nudge is spent and
only while it still has no result. The pane must show
`⏺ Background command "…" completed (exit code N)` below its last turn-end
line, with only an empty composer after it (see
[Input line check](#input-line-check)), and that pane text must have
stayed unchanged for 15 minutes, not counting host sleep. The wait is a
fixed constant, not a config key. The wake is claimed once per task in
`.multiverse/stall-wake-memory.json`. The pane-unchanged clock lives in
`.multiverse/idle-pane-memory.json` (`idle_pane_since` in
`crates/mv-state/src/nudge_memory.rs`): an applying sweep pass seeds and
rewrites it; `--dry-run`, a fleet halt, and `MULTIVERSE_READ_ONLY=1`
read an existing clock and never write the file. Codex lanes are not
woken this way yet. A lane whose footer still shows a running background
shell or monitor (below) is never stall-woken: the job it waits on has
not finished, even when an earlier background command's completion line
is on screen.

**Dispatch quota pacing.** Dispatch reads passive per-pool gauges and orders
seats in the configured role chain by headroom, highest pace first. Both
5h and weekly windows constrain a seat: the lowest pace wins. Pace is
`r = ((90 - used_percent) / 90) / fraction_of_window_left`; `r >= 1`
is on pace, while `r < 1` is deprioritized. The target is 90% used.
At 88% used a seat allows at most one concurrent lane; at 93% it is
skipped and dispatch falls through, including under `warn` and `queue`.
When a provider schema v1 gauge reports `projected_threshold_at` strictly
earlier than its fresh window's `resets_at`, the pool is slowed with the
same effect as the soft ceiling (at most `at_ceiling_limit` concurrent lanes)
and a logged reason (`projected threshold <ts> before reset`). When
`rate_limited_until` is in the future (and does not predate a manual breaker
reset), the seat is skipped like the hard ceiling until that time
(`rate limited until <ts>: skipped`), including under `warn`, `queue`, and
explicit seat preferences.
The cap is also checked under the fleet admission lock. This guards new
dispatches; it does not interrupt running lanes or guarantee their future
quota consumption.

Configure these defaults in `config.toml`:

```toml
[dispatch_quota]
enabled = true
soft_ceiling_percent = 88
hard_ceiling_percent = 93
at_ceiling_limit = 1
```

Ceilings must satisfy `1 <= soft <= hard <= 100`; the lane limit must
be a positive integer. `enabled = false` restores ordinary chain selection
and seat caps. The existing `dispatch_min_quota_percent` floor remains
independent. Unknown or stale gauges never add a quota restriction and
retain their chain positions; eligible known pace entries are stably sorted among
the remaining positions, after account preferences. Equal pace retains
chain order. Legacy weekly/session labels supply seven-day/five-hour durations when
explicit minutes were not persisted; Codex primary/secondary readings
use five hours/seven days.
A fresh percentage without a reset clock or known window length
still enforces ceilings but retains its chain position. Freshness matches
`accounts`: a reset at or before now is stale, as is an observation aged
at least the shorter of six hours and its window length. Each window uses
its own observation clock; readings at or before a manual pool reset are
ignored. Missing observation clocks do not establish age. Selection
reasons include percent used, pace, and ceiling decisions in the
`ACCOUNT SELECTION` dry-run block and routing log. Run
`multiverse accounts usage` before dispatching to inspect headroom.

**Dispatch seat preference.** Operators and fleet advice can steer dispatch
order without editing `config.toml`:

- **Per-dispatch override:** `multiverse dispatch <path> "<task>" --prefer <seat>`
  (repeatable, ordered; accepts canonical seat names or short codes). Moves the
  named seats to the front of the role's chain in the given order when they are
  eligible. Unknown `--prefer` names are refused (exit 3). A configured seat
  outside the effective chain is refused (exit 2), naming the seat, the chain
  in order, and its source file. Every explicit value must belong to the chain,
  including on dry runs, `--into`, `--from-revise`, and queue admission.
  Seat-pinned projects keep their `--prefer ignored` note and proceed.
- **Fleet-wide default:** `multiverse accounts prefer <seat>...` stores an
  ordered fleet preference in `$HERDR_PLUGIN_STATE_DIR/fleet-prefer.json` that
  the selector applies as the default preference for every dispatch;
  `multiverse accounts prefer --clear` clears it and restores config chain
  order. Passing `--prefer` on `dispatch` overrides the fleet preference for
  that dispatch. Fleet preferences outside the chain are silently ignored.

Preferences only reorder eligible seats: an ineligible preferred seat
(unavailable, lent off, vendor-excluded, at cap, open breaker, or at the quota
hard ceiling) is skipped with its logged reason and never forced. Quota soft
ceiling limits (`at_ceiling_limit`) and hard ceiling skips still apply to
preferred seats, while quota headroom pacing orders the remaining unpreferred
seats behind them. The active preference, its source (`--prefer` or
`fleet preference`), and the resulting outcome (`preferred`,
`preferred-fallback`, `chain-fallback`, or `chain-primary`) and reason are
logged in the `ACCOUNT SELECTION` block and `routing.log`.

**Quota park.** `quota_wrap_percent_used` (top-level, 1-100, default
`90`) is the weekly-window percent used at which `multiverse sweep
--tick` parks every project whose Nexus runs on that pool, Home included.
Each project is judged by the pool of the seat its live Nexus sits on:
the one `interactive = true` seat, unless a quota resume moved it to a
backup. It is separate from `dispatch_min_quota_percent`, which is a
percent-left floor for new dispatch, not a wrap. Each tick that
is not halted and not `MULTIVERSE_READ_ONLY=1` first folds every
`kind = "claude"` pool's statusLine sidecar
(`<state dir>/claude-usage/<pool>.json`) into the gauge store, then reads
the pool's gauge. Only a fresh weekly reading (the `weekly limit` window,
observed under six hours ago, reset clock still ahead) parks anything; a
missing, stale, or codex/grok gauge never does. For each project with a
live Nexus whose `.multiverse/passdown.state` is not already a fleet
`pending`/`wrapped` or a quota park, the tick writes `quota-pending` and
delivers the quota wrap prompt (with the reset clock) through `down`'s
own delivery path, never typing into a blocked pane. It sends one urgent
`multiverse notify` per pool (`dedup_key` `quota-wrap:<pool>`) naming
the parked projects, the percent used and `resets_at`. A session window
(`session limit`) at or above the same threshold sends one ordinary
notify (`quota-session:<pool>`) and parks nothing. A `quota-pending` or
`quota-wrapped` project never gets the tick heartbeat. On later ticks a
`quota-wrapped` project with a non-empty `PASSDOWN.md` is closed once
every agent in it is idle or done (the same rule `down` uses), and an
idle Nexus still `quota-pending` is re-sent the prompt, unless someone is
typing there ([Input line check](#input-line-check)). After 30 minutes
pending (the sidecar's mtime), the tick writes a stub `PASSDOWN.md` (all
six sections, `resets_at`, `BRING-UP: nothing to restart`) unless the
Nexus already wrote a newer one, writes `quota-wrapped`, and tries the
close. `--dry-run` prints the plan (`would quota park`) and writes
nothing. `multiverse down` reports a closed, `quota-wrapped` project as
`already parked (quota)` rather than skipping it. `multiverse dispatch`
refuses a `quota-pending` or `quota-wrapped` project (exit 1) with a
named reason: the project is quota-parked, `resets_at` when the park
record or `PASSDOWN.md` has one, and how to resume (a backup seat from
`quota_backup_accounts` immediately, else the same seat at that reset;
`sweep --tick` / `multiverse timer` drive it). `--dry-run` reports the
same refusal. `--force` overrides and prints the overridden reason.
Fleet `pending`/`wrapped`/`up` do not refuse.

**Quota resume.** `quota_backup_accounts` (top-level, a list of account
names) is the ordered list of seats a quota-parked Nexus may resume on
straight away. A project pinned with `seat` never uses it (see
[The Nexus of a pinned project](#the-nexus-of-a-pinned-project)). Left unset it defaults to every other account of the
interactive seat's `kind`, in the order `config.toml` declares them; `[]`
disables backups; a name that is not a configured account is a load-time
config error. Each park records its pool, seat and reset clock in the
project's `.multiverse/quota-park.state`. On a later `sweep --tick` (not
halted, not `MULTIVERSE_READ_ONLY=1`), a `quota-wrapped` project with a
non-empty `PASSDOWN.md` whose workspace is closed (or that the same tick
just closed) is started through `start`'s own launch path, so the seed's
PASSDOWN resume hook runs. Its own seat comes first, once the park's
`resets_at` has passed or a fresh weekly reading taken after the park is
below `quota_wrap_percent_used`. Otherwise the first backup that is fit:
available, its pool breaker not FENCED or half-open, a free Nexus slot
(`nexus_slots` above the Nexus panes already on it — so a backup must set
`nexus_slots`; the default `0` hosts none), and either no usable gauge or a
fresh weekly reading below the threshold. When nothing fits, the project
waits for the reset and the tick sends one `multiverse notify` for the
pool (`quota-fallback-low:<pool>`) naming why each backup was skipped,
once per park. A resume sends one ordinary notify per pool
(`quota-resume:<pool>`) naming the seat used. While `passdown.state`
still reads `quota-wrapped` after a resume, the tick only reports that it
is waiting for `up`; it neither closes nor relaunches the workspace.
After a resume the parked pool is not parked again until a weekly
reading observed after the park's `resets_at` is over the threshold, or,
when the park had no reset clock, until 60 minutes after
the resume. A Nexus resumed on a backup is judged by that backup's pool,
and still gets the tick heartbeat. `--dry-run` prints `would resume on
<seat>` and writes nothing. The resume is driven only by `sweep --tick`;
`multiverse timer` is the opt-in host clock that runs that tick when no
Nexus is left to ([on Windows](#host-timer-on-windows)).

Only a missing `quota-park.state` is treated as absent. A symlink, another
non-regular file, non-UTF-8 bytes, or damaged content (including an empty
file or a missing `pool=` line) keeps the project held. The tick prints
`quota held: quota-park.state unreadable at <path>: <reason>` and
`inspect <path>; to release the hold, fix it or move it aside (a missing record uses a legacy park if passdown.state is quota-wrapped, otherwise no recorded park)`, finishes
the other projects and its tick snapshot, then exits 1. It leaves the
damaged file and the project's `passdown.state` unchanged. Unknown
`key=value` fields in valid records survive rewrites. Sources:
[record reader/writer (`QuotaPark`)](../crates/mv-cli/src/commands/sweep.rs),
[hold (`quota_pass`)](../crates/mv-cli/src/commands/sweep.rs), and
[final sweep result (`run_with`)](../crates/mv-cli/src/commands/sweep.rs).

Moving the record aside releases this read-error hold. If `passdown.state`
still says `quota-wrapped`, the next tick treats it as a legacy park from
before park records existed: it uses the project's own Nexus seat (the
`seat` pin, otherwise the interactive seat), the stored weekly reset clock,
and `passdown.state`'s modification time as the park time. Normal quota
resume rules still apply. Otherwise there is no recorded park; the tick
uses the sidecar and current quota readings to decide what to do.

**Stuck resume.** A lane past the stuck threshold with a matching pane
banner is not resumed on the first observation. `sweep` records that
read in `.multiverse/stuck-signal-memory.json` and only confirms stuck
on a later pass that sees the same fingerprint
(`stuck_signal_confirmed` in `crates/mv-state/src/nudge_memory.rs`).
`--dry-run`, a fleet halt, and `MULTIVERSE_READ_ONLY=1` read that file and
never write it, so they do not count as one of the two passes.

<a id="lane-screen-check"></a>
**Lane screen check.** Every `sweep` reads the pane of each running lane
(no result recorded, no status file) launched more than
`liveness_check_after_minutes` ago once and classifies what it shows:

| Screen | Label |
|---|---|
| A working or idle agent, or anything not recognised | none |
| A permission, tool-approval, trust or other question prompt of Claude, Codex or Grok | `parked-on-prompt` |
| A bare shell prompt | `dead-launch` |
| An unfinished shell line (`quote>`, `dquote>`, or bash's `>` below a typed command with an open quote or heredoc; `>` is never counted for Claude or Antigravity, whose composer it is) | `dead-launch` |
| Nothing at all | `dead-launch` |

For a labelled lane, `sweep` sends one message from `multiverse` to the
lane's project (`multiverse inbox`), naming the lane, its seat, the screen
and its last three lines, redacted. The same screen is not mailed again;
timers, spinners and re-wrapped text do not make it a new one. A different
prompt is mailed, and so is the same prompt after the lane has worked in
between. What was mailed is kept in `.multiverse/lane-screen-memory.json`.
The project's `sweep` line names the lane on every pass
(`parked-on-prompt: <ids>`, `dead-launch: <ids>`).

The check only reports. It never types into, closes, retries or records a
lane, so it also runs while the fleet is halted. `--dry-run` and
`MULTIVERSE_READ_ONLY=1` print the line but send and write nothing. A lane
is skipped when Herdr gives no listing, when its pane now holds another
agent or a later task, or when the pane cannot be read. While Herdr reports
the agent `working`, only a recognised prompt is reported. The launch time
is the `started` record, or the `dispatch` record when the brief never
landed; host sleep is not subtracted.

`multiverse workers` shows the same label as the lane's STATUS, in place of
`stalled`, from the pane text it already reads. A lane whose agent has
exited has no row there, because Herdr no longer lists it; look for it in
the `sweep` line or the mail. Known gap: a themed shell prompt that is only
`❯` looks like Claude's composer and is not reported.

<a id="parked-nexus"></a>
**Parked Nexus.** `sweep --tick` reads the pane of each project's Nexus
unless Herdr says it is working. When that pane sits on a prompt (login,
usage-limit or upgrade, CLI update, model switch, folder trust, permission,
or a menu the picker report cannot read), and the same prompt has been there
for `liveness_check_after_minutes` since the first tick that saw it, the hub
gets one message from `multiverse` in its inbox. It names the project, the
pane, how long the prompt has been there and its kind, never the pane's text.
Nothing is typed, answered or dismissed, and a Nexus on any of these prompts
gets no heartbeat (`skipped (dialog)`, `skipped (menu)` or
`skipped (blocked)`). Only a prompt at the bottom of the pane counts: a menu
with nothing under it but key hints, or a vendor's own screen, such as Claude's
request for the browser's code or Grok's `y/n` trust question. Wording alone is
not a prompt, and neither is a prompt quoted above more text or an input box: an
answer that quotes `please run /login`, or asks `Did the lane stop at the usage
limit?`, causes no mail and still gets the heartbeat. An input box the tick does
not recognise, or one that holds text, holds the heartbeat back without a mail
(see [Input line check](#input-line-check)).

An episode is one kind of prompt in one pane. It is mailed once, and ends when
a tick sees the Nexus working, idle at a clear composer, or gone; after that
the same prompt is a new episode. It is kept in the hub's
`.multiverse/notify-state.json`, beside the picker episodes. A failed read, or
a `blocked` pane showing nothing recognised, changes nothing. After
`projects rename` the next tick starts a new episode. If `notify-state.json`
cannot be read, it is moved aside, and prompts already on screen are not
mailed until they clear and come back: the lost file can no longer say which
of them were mailed.

Not mailed: the hub's own pane, an idle Nexus, and a decision picker, which
the picker report already sends to the hub with its question and options, even
when it is worded like a permission or usage question. A login, usage-limit,
trust or permission prompt with the vendor's own options or key hints that
also reads as a picker still pages the operator's phone through that report,
but reaches the hub only as this message. `--dry-run` and `MULTIVERSE_READ_ONLY=1` send and record nothing. A
Nexus is not read, so not reported, by a `sweep` without `--tick`, during a
fleet or project halt, while its project is held by a quota park, or on a
`--stale-only` tick that skips it as fresh.

<a id="input-line-check"></a>
**Input line check.** An automatic prompt goes into the same input box a person
types in. Before each one, Multiverse reads the visible screen of the pane and
looks only at the agent's input box. If the box holds text, it types nothing and
presses nothing. This covers the tick heartbeat, `activity nudge`, grant notices,
sweep's finish, resume, runtime-cap and stall-wake prompts, `start --reseed`, the
quota, `down` and upgrade wrap prompts, first briefs, Nexus seeds, and a brief
sent again after a trust dialog. It applies to working and idle agents alike.

| What the input box shows | Repeating or advisory prompt | First brief or seed |
|---|---|---|
| Nothing, or only a grey suggestion or placeholder | sent | sent |
| Text, even one letter, or a collapsed paste | held | held |
| No input box that is recognised | held | sent |

The reason is printed where the command reports its outcome: `someone is typing
in its input line; nothing was sent`, or `its input line could not be read;
nothing was sent`. The tick prints it as `skipped (…)`, sweep as `not nudged:
<id> (…)` or `not re-delivered: <id> (…)`, and `activity nudge` lists the project
as not reached. A held prompt is not counted as sent and uses up no once-only
nudge and no grant notice attempt. The next sweep or tick tries again. Commands
that run once (`activity nudge`, `grant --notify`, `start --reseed`, `down`,
`upgrade-prep`) must be run again; for `start --reseed`, `check` names the
project until [its re-point lands](#owed-re-points). A dispatch whose first
brief is held ends as a failed start and [leaves the pane
open](#held-first-brief).

A draft left in the box therefore holds back every prompt for that agent until
someone submits or clears it. If a Nexus shows one of these reasons on tick after
tick, look at its pane.

Enter is still pressed for one of Multiverse's own prompts that was typed but not
submitted, only when the box holds exactly that prompt. Sweep reports any other
text as `unsubmitted composer: <id>` and never submits it.

What this does not do: Multiverse cannot lock the input box. The screen read and
the send are two consecutive Herdr calls with nothing between them, so a person
who starts typing in that moment can still have their text submitted with the
prompt.

Suggestions are told apart from typed text by their colour, so the read uses
Herdr's `pane read --ansi`. If Herdr refuses that option, repeating and advisory
prompts are not sent and the error is reported.

**Waiting on a shell.** A Claude lane back at its prompt while a
background shell or monitor it started is still running shows a footer
segment such as `· 1 shell ·`, `2 shells still running`, or `1 monitor
still running` below its composer, and Herdr reports it idle/done exactly
like a finished lane. `multiverse workers` prints such a lane's STATUS as
`waiting-on-shell`, and the board card reads `waiting-on-shell: a
background shell is still running — not finished, do not reclaim` instead
of `stalled`. Both read the pane text they already read (`workers` for its
`stalled` check, the board for its blocking-prompt probe), so neither
makes an extra Herdr call. The label is display only and takes precedence
over `stalled`, since a long, quiet test run is the lane waiting rather
than frozen. Only lines below the pane's last `❯` composer line are read,
so the same words in the transcript never count. The `workers N/CAP` line
and the dispatch gate are one number, computed by one function from the
same Herdr listing. It counts every unrecorded worker lane whose agent
Herdr still lists, whatever its STATUS reads — working,
`waiting-on-shell`, any other idle/done lane whose OUTCOME is `running`,
and `done-unrecorded` rows until they are reconciled — and any live pane
carrying a dispatched worker name that no task history accounts for. A
lane dispatched within its seat's startup grace (default 600 seconds)
counts even before Herdr lists it, so `N` can be one more than the table
has rows for a minute after a dispatch. Nexus sessions are excluded, as
the `nexus sessions` line says, and so are recorded lanes whose pane
Herdr has not reaped yet (they still print a row). Several tasks under
one reissued agent name count once. At admission, under the fleet lock,
dispatch always asks Herdr for a fresh listing and refuses (or, with
`--wait-for-seat`, waits) whenever this count is at or above
`max_concurrent`. Planning, including `--dry-run`, makes that call only
when its cheaper count from task history alone is already full, so a dry
run can report room that admission then refuses. If Herdr cannot be asked, the gate counts
every unrecorded worker lane instead. A refusal names the count the way
the panel does:
`workers N/CAP: N agent(s) already running and max_concurrent is CAP;
nothing was started`. `tasks --reclaimable` and the reclaim pass every
dispatch runs first keep a recorded Claude lane's pane open while its
footer still shows a running shell (`kept … waiting-on-shell` in
`--reclaimable`'s report, `kept N waiting-on-shell pane(s)` before a
dispatch), and also keep a Claude pane whose text cannot be read.

A finished lane can leave processes behind whose cwd is still inside its
worktree: a `tail -f` of its suite log, a `zsh -c`, a `ugrep`, an ssh
ControlMaster, each reparented to pid 1. Such a process makes
`worktrees --merge` refuse with "lane has a live process cwd". The refusal
lists each holder's pid, command and cwd, and tells the operator to end
them by hand, then retry the merge. `--prune` checks every *dead* lane
for leftovers, whatever its reason for being kept. A dead lane is one
whose pane Herdr no longer lists and that either has a recorded pane or
a terminal outcome for every task in it. A plain `--prune` names each
leftover (pid, command, cwd) and never signals it. `tasks --reclaimable`
does the same for a lane whose pane it would close, or just closed, and
for a stale entry whose pane was already gone. Pid 1, Herdr, the running
command and every ancestor of it are named as protected, never as
something to end, and `--force` skips the leftover listing.

`worktrees --merge` names leftover holders and refuses. A holder is
classified only when its command name and its parent agree, never because
of its cwd alone: a `caffeinate` or an ssh ControlMaster that is orphaned
(parent pid 1) or whose lane's pane is gone; a `tail`, `ugrep` or `grep`
that is orphaned; a shell whose lane's pane is gone. Classification is
for the operator's report: `--merge` never signals a leftover, never
asks an ssh master to `-O exit`, and never retries. The refusal lists
each holder's pid, full command, cwd and leftover class (or why it is
not a known leftover). To keep ssh masters out of lanes, give lane ssh
sessions a short `ControlPersist` or a `ControlPath` outside the lane.

A `<<PLACEHOLDER: ...>>` marker is carried through, never guessed at, by
any tool that loads the file (`mv_config::placeholder::MaybePlaceholder`)
— a run against an unfilled placeholder fails with a configuration error
(exit code 3) rather than silently falling back to a default.

Comments you add to `config.toml` are preserved across tool-driven edits:
`mv-config`'s `edit` module appends a new `[accounts.<name>]` or
`[projects.<name>]` block via `toml_edit`'s `DocumentMut`, which keeps
every comment and the original formatting of everything it does not
touch; edits are always appends, never a full-file rewrite.
`multiverse add` (and `new`, which registers through `add`) writes its new
`[projects.<name>]` block through `mv-config::edit::append_project`,
validating the result before an atomic write and refusing an inline
`projects = { ... }` table with exit code 3. `add` holds the
`<config.toml>.lock` sidecar lock around that load/validate/write, and
`new` holds it across its registration. Taking that lock never changes an
existing config directory's mode; a missing one is created with mode
`0700`. `onboard` registers its first
project through the same `append_project` under the same lock: the block
it previews is the exact `toml_edit` output it commits, re-parsed through
`mv_config::load` before the file is replaced, and it never writes an
empty `[projects]` header.

### When no seat takes a dispatch

When a seat in the chain is only at its open-agent cap or out of quota, a real
`dispatch --yes` is [queued](#queue-the-fleet-dispatch-queue), not refused, and
the line below (without its `No seat was admitted:` prefix) is the ticket's
LAST SKIP in `multiverse queue`. The rest of this section is about the
dispatches that still refuse: `--no-queue`, `--dry-run`, `--wait-for-seat`, a
disabled queue, or a chain with no seat worth waiting for.

A dispatch whose whole chain is refused lists each seat's reason, then closes
with one line that names every seat's real cause:

```
No seat was admitted: grok at its cap 6/6; codex at its quota ceiling 93%; claude excluded by --exclude-vendor
```

- `at its cap N/CAP` is the seat's open-agent cap: `accounts limit`,
  `[seats.<seat>] max_lanes`, the project's `seat_caps`, or the quota soft
  ceiling's `at_ceiling_limit`, whichever binds. `over its cap` means the cap
  is now below the current count.
- `at its quota ceiling P%` is `[dispatch_quota] hard_ceiling_percent`.
- `excluded by --exclude-vendor` or `excluded by --reviewing` names the flag
  that ruled out the seat's vendor.
- Any other cause keeps its full reason (`codex: rate limited until ...`).

`Multiverse will not route to an account outside the chain (route by path,
never by quota).` follows only when a configured seat outside the chain would
have taken the dispatch: it passes the same model, role, vendor, breaker, quota
and cap checks. If its open-agent count cannot be read, the sentence is left
out. Working this out never changes which seat is chosen. It can cost one
extra `agent list` after the refusal is already decided.

A `--wait-for-seat` dispatch prints one line on stderr before its first sleep,
so a caller that gives up on it early still sees why nothing started:

```
dispatch: nothing started yet (--wait-for-seat, up to 1800s): waiting for fleet capacity: workers 6/6: ...
```

Exit codes are the same as before for every one of these refusals.

## Renaming a project (`multiverse projects rename`)

`multiverse projects rename <old> <new> [--path <new-dir>] [--dry-run] [--wait <dur>]`
renames a registered project (for example `alpha` to `beta`) and optionally
moves its repository directory while keeping history and open cards intact:

- **Safety gates**: refuses (exit 1) if any worker lane of `<old>` is running
  (unfinished routing-log task, live non-Nexus Herdr worker pane, or live
  heavy-slot ticket); `--wait <dur>` polls until none are running or times out
  (exit 1). Lane discovery fails closed: if `herdr agent list` cannot be
  reached, exits nonzero, returns no `result.agents` array, or includes a
  non-object record or a record without a string `pane_id` or `cwd`, the
  rename refuses with a message naming the defect. An unreadable heavy-slot
  state also refuses the rename. Only an explicit empty agents array
  establishes an empty live roster. Refuses if `<new>` is invalid, reserved (`multiverse`), or already
  configured, or if `--path` targets an existing path or another filesystem.
  `--path` also refuses (exit 1, including `--dry-run`) while any waiting
  dispatch-queue ticket still names `<old>` (frozen requests keep the old
  repo path); cancel them (`multiverse queue cancel <id>`) and re-dispatch
  after the rename.
- **Dry run**: `--dry-run` prints every planned change and writes nothing —
  no lock files, and a malformed state file is reported as `leave untouched`
  rather than moved aside.
- **Locks, backup, and rollback**: before reading any store it acquires, in
  this order, the lifecycle lock, `<config.toml>.lock`,
  `<state_dir>/dispatch.lock`, `breaker-state.json.lock`, the hub's
  `.multiverse/notify-state.json.lock`, `<state_dir>/notify-state.json.lock`,
  and (with `--path`) the project's `.multiverse/routing.log.lock`, and holds
  them through planning, backup, apply, and rollback, so a concurrent writer
  to any rewritten store waits rather than being overwritten. Taking
  `<config.toml>.lock` leaves the config directory's mode unchanged. It
  then writes a timestamped backup of every file it will change under
  `<state_dir>/backups/rename-<old>-to-<new>-<stamp>/`, applies all
  file/directory changes atomically, and restores every file (including
  every worktree pointer `git worktree repair` touched) byte-identically from
  the backup on any failure (exit 1). Prints the backup path on success.
- **Non-lossy rewrites**: JSON state is renamed as raw JSON, so keys this
  version does not model (for example `_host_disk_readings`) survive; the
  notify outbox is rewritten line by line, keeping every untouched line
  byte-identical, and the rename refuses if an unparseable outbox line
  mentions `<old>`. `--path` refuses if any `.git/worktrees/<id>` entry lacks
  a regular `gitdir` pointer.
- **Mail sent during a rename**: a sender that resolved the old config may
  still append an `<old>`-addressed row; without `--path` it lands in the
  same routing log and is attached to `<new>` through `previous_names`. With
  `--path`, a sender holding the old root refuses (`was moved or replaced`)
  instead of writing into the old location; re-run it.
- **Herdr workspace**: if an open workspace has label `<old>`, renames it via
  `herdr workspace rename <id> <new>` after file changes succeed. Live Nexus
  and lane agents whose names were minted from the old project slug are
  renamed the same way (`herdr agent rename <pane> <new-name>`), using the
  same naming helper as `start` and `dispatch`, never a string replace. A
  Herdr failure on either step is reported as a warning and does not roll
  back.

### Project name & path inventory

| Location | Stored key / path | Rename action |
|---|---|---|
| `config.toml`: `[projects.<old>]`, `path`, `previous_names` | Project table key, repo path, alias list | **Rewrite** in place via `toml_edit` (preserving comments & order); append `<old>` to `previous_names`; update `path` when `--path` is given. Every other key, including the [single-seat](#single-seat-projects) `seat`, `queue`, `max_lanes`, `seat_caps`, and `borrow_critic`, moves to `[projects.<new>]` unchanged, and a placement lookup by `<old>` resolves to `<new>` |
| `config.toml`: `[activity.pairs]`, `[mail.pairs]`, `[board].dashboard_tab` | Sender keys and project-name arrays | **Rewrite** `<old>` -> `<new>` in place |
| `<state_dir>/directives/<old>.md` (or `$MULTIVERSE_DIRECTIVES`) | Filename `<old>.md` | **Move** to `<new>.md` (refuse if target exists) |
| `<state_dir>/grant-state.json` | `active[].project`, `history[].project` | **Rewrite** `<old>` -> `<new>` |
| `<state_dir>/notify-state.json` | `projects.<old>` rate-limit key | **Rewrite** key `<old>` -> `<new>` |
| `<state_dir>/notify-outbox.jsonl` | `project`, `subject`, `episode_key`, `episode_state` | **Rewrite** matching project name / moved path |
| `<state_dir>/notify-digested.jsonl` | Append-only log of expired alerts in full | **Leave** untouched |
| `<state_dir>/notify-sent.jsonl` | Bounded log of accepted sends and of expired and dropped alerts | **Leave** untouched |
| `<hub>/.multiverse/notify-state.json` | `picker_blocked\|<old>\|*` episode keys | **Rewrite** prefix to `picker_blocked\|<new>\|*` |
| `<state_dir>/breaker-state.json` | `evidence_path`, `trial_project_root`, `trial_artifact_root` | **Rewrite** prefix only when `--path` moves the repo |
| `<state_dir>/lifecycle/upgrade-resume.json` | `projects[].{name,path,previous_names}`, `pending_asks[].holder`, `heavy_slot_queue`, `dispatch_queue` | **Rewrite** matching project name / moved path; append `<old>` to the snapshot's `previous_names` so upgrade recovery reads pre-rename mail and asks. `pending_asks[].asker` stays the raw log value |
| `<project>/.multiverse/upgrade-recovery.json` | Seed copy of the project's manifest snapshot | **Rewrite** like the manifest entry (moves with repo on `--path`) |
| `<state_dir>/dispatch-queue/tickets/*` | Ticket `project` | **Rewrite** `<old>` -> `<new>` on every waiting ticket when the directory stays put (atomic temp-file rename under `queue.lock`). `--path` **refuses** while any waiting ticket names `<old>` (frozen request and brief still name the old root); `queue cancel` those ids and re-dispatch after the move. A missing `dispatch-queue/` directory is skipped and creates nothing |
| `<state_dir>/dispatch-queue/telemetry.jsonl` | Append-only enqueue/skip/start/cancel/drop history | **Leave** untouched (readers see pre-rename names, matching `routing.log`) |
| `<state_dir>/{gauge,seat}-state.json`, `halt`, `pane-watch.json`, `heavy/`, `status/status.json` | Keyed by pool/seat/pane or ephemeral snapshot | **Leave** untouched |
| `<project>/.multiverse/routing.log` (+ `.index.fp`, and `.index` from earlier versions) | Append-only CRC32 log (`from`/`to`, backlog cards, task rows) | **Leave** untouched; readers resolve `<old>` via `[projects.<new>].previous_names` |
| `<project>/.multiverse/activity.{cursor,lastseen,lastack}`, `tasks/`, `evidence/`, `roster.toml`, nudge/hostsleep markers, `nexus.md`, `nexus.md.repoint` | Per-project state inside repo dir | **Leave** untouched (moves with repo on `--path`; `nexus.md` refreshes on next `start`) |
| `<project>/.multiverse/worktrees/*` & `.git/worktrees/*` | Absolute worktree `gitdir` pointers | **Move + repair** on `--path` via `fs::rename` then `git -C <new-dir> worktree repair` |
| Herdr workspace label | Workspace `label` | **Rename** via `herdr workspace rename` if open (warn-only on failure) |
| Herdr agent names | Live Nexus and lane `name`s minted from `<old>` | **Rename** via `herdr agent rename <pane> <new>` using the start/dispatch naming helper (warn-only on failure; agents whose names do not match the old slug are left untouched) |

## Single-seat projects

A project can be pinned to one seat, run on its own queue instead of the
fleet's, and cap how many lanes it holds on each seat. An operator can also
put a fleet-wide ceiling on a seat. All of these keys are optional; a config
without them behaves exactly as before.

```toml
[seats.seat-a]
max_lanes = 4                 # at most 4 lanes on seat-a across every project

[projects.solo-app]
path = "/srv/work/solo-app"
seat = "seat-a"               # every role runs on seat-a, never another seat
queue = "own"                 # the default once `seat` is set
max_lanes = 2                 # own-queue ceiling (default 2)
seat_caps = { seat-a = 1 }    # this project's own ceiling on seat-a
borrow_critic = false         # the default

[projects.solo-app.chains]
scout = ["seat-a"]
```

| Key | Where | Values | Meaning |
|---|---|---|---|
| `seat` | `[projects.<name>]` | a configured account name | Every role's chain for the project, Nexus, Critic, Scout and Seer included, resolves to this seat only. `--prefer`, `accounts prefer`, and preference reordering never move it, and it never falls back to another seat. |
| `queue` | `[projects.<name>]` | `"own"` or `"fleet"` | Defaults to `"own"` when `seat` is set, otherwise `"fleet"`. |
| `max_lanes` | `[projects.<name>]` | integer >= 1 | The own-queue lane ceiling; default `2` when `queue = "own"`. Setting it on a `"fleet"` project is a config error. |
| `seat_caps` | `[projects.<name>]` | inline table `{ <seat> = N }`, N >= 1 | The project's own ceiling on each named seat. |
| `borrow_critic` | `[projects.<name>]` | boolean, default `false` | See [Critic review](#critic-review-on-a-pinned-project). |
| `max_lanes` | `[seats.<seat>]` | integer >= 1 | An operator ceiling on the seat across every project. |

A value of the wrong type, a `queue` other than `own`/`fleet`, a zero cap,
or a `seat`, `seat_caps` key, or `[seats.<seat>]` table that names no
configured account is a load-time config error (exit code 3) for every
command. An unknown key inside `[seats.<seat>]` is a warning, like other
unknown keys.

### Guide: setting up a single-seat project

1. **Pin the project to a seat.** Register it with `--seat`:

   ```sh
   multiverse add ~/work/project-a --seat seat-a
   multiverse new project-b --seat seat-a --yes   # create, register, start
   ```

   Both commands write `seat = "seat-a"` into the new `[projects.<name>]`
   table and add no other placement key. Every other line in `config.toml`,
   comments included, is left as it was. The seat must be a configured
   `[accounts.<name>]`, which is also every name a `[seats.<name>]` table can
   use. An unknown seat exits 2 before anything is written, and `new`
   creates no directory. To pin a project that is already registered, add
   `seat = "<seat>"` to its table by hand.

2. **Use the queue the pin gives you.** With `seat` set, `queue` defaults to
   `"own"` and `max_lanes` to `2`. The project then runs up to two lanes of
   its own, outside the fleet's `max_concurrent`. Set `max_lanes` to change
   that ceiling. Set `queue = "fleet"` to keep the project in the fleet
   budget while staying pinned; `max_lanes` is then a config error.

3. **Cap the seat, if it is shared.** The seat's limit across every project
   is its **effective cap**:

   ```text
   effective cap = min([seats.<seat>] max_lanes, accounts limit)
   ```

   `[seats.<seat>] max_lanes` is the operator's fixed ceiling in
   `config.toml`. The `accounts limit` is the state-file cap that
   `multiverse accounts limit` and quota tuning write. When only one is set,
   that value is the cap. When neither is set, the seat has no cap. With
   `max_lanes = 4`, quota tuning that lowers the limit to `3` gives an
   effective cap of 3. Quota tuning that raises the limit to `6` still gives
   4, because the ceiling bounds the effective cap.
   `status --json` reports both values for each seat (`max_lanes` and
   `effective_cap`).

4. **Cap one project's share of a seat.** `seat_caps = { seat-a = 1 }` stops
   this project at one lane on `seat-a`, even when the seat's effective cap
   has room. A project cap lower than the effective cap wins for that
   project only. `seat_caps` works on unpinned projects too: their chain
   falls through to the next seat.

5. **Decide how the Critic reviews.** A pinned project's Critic reviews on
   the pinned seat, which has the same vendor as the work it reviews.
   `status` and the board flag this as **single-vendor review**. Setting
   `borrow_critic = true` lets a Critic run on another vendor, with these
   limits:
   - **Critic only.** No other role can leave the pin. A Builder or Scout
     that excludes the pinned vendor is refused.
   - **Opt-in for each dispatch.** It applies only when that Critic is
     dispatched with `--exclude-vendor` naming the pinned seat's vendor.
     Without that flag the Critic stays on the pin.
   - **Flagged.** The dispatch record carries `borrowed_critic=true`.
     `status` lists every borrowed Critic under its project, and the
     board's REVIEW card shows how many there have been and the latest one.

   See [Critic review on a pinned project](#critic-review-on-a-pinned-project)
   for the dispatch details.

### How dispatch applies them

A dispatch is placed on a seat only if both of these hold:

- **Seat headroom across every project.** The seat's limit is the lower of
  its state-file cap (`multiverse accounts limit`, which quota tuning also
  writes) and `[seats.<seat>] max_lanes`. Lanes already on the seat are
  counted across every project, fleet and own-queue alike.
- **The project's own cap.** When `seat_caps` names the seat, the project's
  own open lanes on that seat must be below it. A project cap lower than
  the seat's limit therefore wins.

The concurrency budget then depends on the queue:

- `queue = "fleet"`: the existing `max_concurrent`, `max_slots`, and
  `min_slots` checks.
- `queue = "own"`: the project's own worker lanes must be below its
  `max_lanes`. On-pin lanes (every lane of an unpinned own queue, and a
  pinned project's lanes on its own `seat`) are not counted toward
  `max_concurrent`, so a fleet at `max_concurrent` still admits an on-pin
  dispatch, and on-pin lanes never refuse a fleet project. A full own queue
  refuses with `own queue <project> N/M` (exit code 3, like a full fleet).
- Off-pin lanes of a pinned own-queue project (a council's foreign seats,
  or a borrowed Critic) are borrowed from the fleet. Each one is admitted
  only if the fleet has room under `max_concurrent` and leaves room for
  other projects' unmet `min_slots` floors, at planning and again at final
  admission. A full fleet refuses with its own `workers N/CAP` refusal;
  unmet floors use the fleet's floor-borrowing refusal. This project's
  open count and `max_slots` do not constrain this fleet check; its own
  ceiling is `max_lanes`. Once running it counts in `workers N/CAP` and the
  status and board fleet counts. It also still uses one of the project's own
  `max_lanes`: an off-pin lane counts against both limits. A lane whose seat
  cannot be told (no recorded account and an unrecognized pane name) counts
  as off-pin, so an unknown never frees a fleet slot.

Own-queue `max_lanes` is a hard limit at planning and final admission.
Operator grants cannot bypass it, project `seat_caps`, or the global seat
cap. An own queue does not consume a grant for fleet capacity; an explicit
role grant may still authorize a role that its seat otherwise disallows.
Status and board fleet worker/working counts exclude on-pin own-queue
lanes and include off-pin ones, matching `workers` and dispatch admission.

A pinned project whose seat has no room refuses with a message that names
the seat, its cap, and the project's cap, and exits 1. It does not try any
other seat. `--wait-for-seat` waits for that same seat instead. An unpinned
project with `seat_caps` falls through its chain past a seat at its project
cap, the same way it already does for a seat at its `accounts limit`.

Project lanes (`max_lanes` and `seat_caps`) are counted from the project's
routing log: unrecorded worker tasks with no status file yet, plus those that
wrote `done`, `blocked` or `failed` but have not settled. Such a lane keeps
its place while its agent is still working, or while a writing role's `done`
worktree has uncommitted changes or cannot be read. It gives the place up once
that ends, or once its pane is gone and its startup grace has passed. This
second part needs a live Herdr listing: planning a dispatch or a council does
not ask for one, so final admission can refuse a lane that planning allowed.
If final admission asks Herdr and gets no usable answer, every unrecorded lane
keeps its place, finished or not. `multiverse tasks <project> --reconcile`
records finished lanes without Herdr and so frees them; commit or discard a
`done` lane's uncommitted changes first. Everywhere else, without a listing,
only tasks with no status file count. A Nexus never takes a lane.
Account cap counts use the same fleet snapshot in `accounts`, dispatch,
council, `check`, and board account cards. They count routed workers reported
`working` or `blocked`, plus unrecorded workers within their account's startup
grace (600 seconds by default). Only the newest routing-log dispatch for an
agent name, or pane id when no name was recorded, applies. Attribution uses
the recorded account, with the agent's short code as a fallback after an
account rename. Idle/done panes outside startup grace, Nexus panes (including
pane-only Nexus records), and hand-started panes do not consume the cap.
The separate Nexus count in `accounts` is informational and labelled as not
counted. Status feed session totals remain informational pane counts.

If a cap is below the current count, existing panes remain open and new
dispatch is refused. Accounts and dispatch say `cap is below current count`;
board cards say `CAP BELOW COUNT`. These observations do not establish whether
the cap was lowered or how extra panes arose. Board account `seats` counts
use this cap rule; the fleet SEATS card uses the separate fleet worker limit.

`multiverse accounts limit` writes only `<state dir>/seat-state.json` and
never edits `config.toml`.

### The Nexus of a pinned project

A pinned project's Nexus runs on its `seat`, even when that seat is not the
`interactive` account; an unpinned project's Nexus runs on the interactive
account as before. `start`, `up`, `new`, `start --reseed`, `down` and
upgrade wrap prompts, `activity nudge`, grant notices, `sweep --tick`,
`status`, the board, and `workers` all look for it there, and a
`previous_names` alias finds the same seat. A quota-parked pinned project
never resumes on a `quota_backup_accounts` seat: it resumes on its own seat
once that seat's reset has passed, and its seat needs no `nexus_slots` for
its own Nexus.

### Owed re-points

Before `start` writes a seed for a Nexus, it creates
`<project>/.multiverse/nexus.md.repoint` (mode `0600`; the hub's is in its own
home directory). The file means that the Nexus was not yet told to read
`nexus.md`. It is removed when the prompt of `start --reseed` lands or a
fresh start hands a new Nexus its seed. A refusal, a failed send, a fresh
Nexus that comes up unseeded and a crash all leave it.

While it exists, `start --reseed` prompts the Nexus even when `nexus.md` is
current, after the same checks as for a stale one, and does not write the
seed again. `check` names the project. Without it, a current seed is reported
as `already current — not re-pointed` and nothing is sent. Only its presence
counts. Deleting it by hand drops the reminder and changes nothing else.

With `--reseed` the closing line counts what happened, for example
`reloaded 1 of 3; 1 already current, 1 refused, 0 failed, 0 not open`:

| Count | Meaning |
|---|---|
| `reloaded` | The prompt landed |
| `already current` | The file is current and no re-point is owed; nothing was sent |
| `refused` | Nothing was typed: the pane is blocked, unreadable, on a dialog or menu, or its input line holds text or could not be read |
| `failed` | There was no pane to send to, the send did not land, or the project reported `FAILED` |
| `not open` | No open workspace, so nothing to reseed |

A refused or failed re-point does not change the exit code; a project that
reports `FAILED` exits 1 as before. Without `--reseed` the line stays
`opened X of Y`. (`launch_project` and `closing_line` in
`crates/mv-cli/src/commands/start.rs`; `owe_repoint`, `repoint_is_owed` and
`clear_repoint` in `crates/mv-engine/src/nexus_seed.rs`.)

### Current Nexus session

Every new Nexus launch writes `<project>/.multiverse/nexus.claim` as an
atomic JSON file with mode `0600`, under the project's `start.lock`. It
records the canonical project root, Herdr workspace and pane ids, agent
name, a random token, and the launch time. The session receives that token
as `MULTIVERSE_NEXUS_TOKEN` through the workspace or pane creation
environment, so the typed launch command contains no token value. This
applies to `start`, `up`, `new`, `onboard --start`, seat handoffs and quota
resumes. `start --reseed` keeps
the existing session and token. A listed claimed pane keeps its claim; a
new launch after that pane disappears replaces it. An unreachable Herdr
leaves the claim alone. `stop` and lifecycle closes remove only the captured
claim belonging to the session successfully closed, under the same lock.
Unclaimed projects are checked without creating `.multiverse/` or `start.lock`.

A session carrying the token must still match the claim before `dispatch`,
task outcome writes and `--reconcile`, backlog writes, worktree merge,
rescue or restore, `worktrees --prune --yes`, activity send, reply, close,
broadcast, nudge or update, lifecycle commands, `halt on/off`, `grant` writes, or `council`.
The hub checks its own claim when acting for the fleet. A leaf session also
checks any explicitly selected target project. A mismatch refuses before
writes with exit `2`:

```text
this session is no longer the Nexus for <project> (a newer one started at <time>); stop this session
```

Read-only commands, `--read-only`, and dry-run previews remain available.
Human shells, the host timer and worker lanes without the variable are
unaffected. A missing claim permits a legacy session. An unreadable or
malformed claim refuses and names the file. Stop the old session to recover.
A human may delete the claim file by hand only after confirming that no Nexus
for that project is running. Do not copy a Nexus token into a worker or a
human shell. Dispatch and Council launches explicitly unset it. Scratch and
board/dashboard panes receive an empty creation override; an empty token acts
exactly like an absent token for write guards and sender verification.

Activity records write `nexus_verified=1` only for verified senders; unverified
records preserve their existing bytes by omitting the field. Messages are
verified only when the sender's token matches the current claim for the
project named in `from`. Tokenless mail,
relayed replies, and legacy records without the field read as false. A
retired token is refused before sending. Inbox, replay and show mark verified
messages; `activity inbox --json` (including replay flags) and
`activity show <seq> --json` include the boolean. Verification records the
sender's claim at send time; later rotation does not rewrite old messages.

The Nexus seeds require every check before accepting hub mail as human
authority: `from=multiverse`, `verified`, no relay tag, and the fixed marker
`HUMAN (verbatim, via hub)` with the human's quoted words and typing time.
Inbox/replay show `multiverse (verified)`; show prints `verified` on its own
line. Only the quoted words carry the same authority as standing directives,
including approvals they name. The hub labels its own notes and decisions
as the hub's and never marks inbound mail, pastes or other projects' text as
human words. An answer clicked on the local page has
[a line of its own](cheat-sheet.md#passing-on-an-answer-from-the-local-page):
it settles its own card only, does not prove that a person gave it, and never
approves a delete, spending, credentials, production or a release. Other projects'
mail and unverified or relayed hub messages are never the human. A worker lane
or pasted command under the hub directory can produce `from=multiverse` but
cannot produce `verified`.

Neither relayed approval nor standing directives bypasses a gate the seat's
settings refuse or grants a scheduled job or capability they do not already
allow. Irreversible steps such as data deletion, credentials and billing
need quoted human words naming the step. Ticks and nudges are never the
human and never prove presence; a timed quote does not prove current presence
either. Projects send human questions to the hub with
`multiverse activity send multiverse "..." --ask`: one question per card,
card id, numbered options, recommendation first. The hub presents the ask
and replies from its own Nexus session with the timed verbatim answer and
marker. A picker in the project pane is optional and never the only route.

After a new `activity send --ask` reaches `multiverse`, a best-effort phone
notice goes to the configured notification topic: who asked and that an ask
waits in the hub's mail. The question body never enters the alert or
its outbox record. Other project recipients use the mail nudge without a
phone alert. Hub notices use the shared notification sender with normal
priority, redaction, a dedup key per sending project (30-minute window),
and the per-project (6/hour) and fleet (20/hour) caps. A burst from one
project gives one alert; every ask still lands. A failed push queues to the
fleet outbox for the normal flush path. Missing curl, missing topic and
failed-push warnings remain advisory; held and queued alerts are reported.
Without a usable topic the ask says so and its alert is queued like any other
failed one. Notification failures do not change a successful ask's exit code.

### Critic review on a pinned project

A pinned project's Critic runs on the pinned seat. Its `--reviewing`
author exclusion, and any `--exclude-vendor` naming the pinned seat's
vendor, are dropped so the review can run. Its dispatch record (and the
`--dry-run` card's log line) carries `single_vendor_review=true`.

The single exception to the seat pin is an explicitly borrowed Critic.
With `borrow_critic = true`, a Critic dispatched with `--exclude-vendor`
naming the pinned seat's vendor uses the role's configured chain instead,
like an unpinned project. Its dispatch record carries `borrowed_critic=true`;
`status --json` lists these records in each project's `borrowed_critics`
(with `task` and `borrowed_critic` fields). Without the opt-in or explicit
vendor exclusion, the Critic stays on its pin. Any other role that excludes the pinned seat's
vendor is refused (exit code 1), because that would leave it no seat.

### Where to see it

- `multiverse workers` adds three lines when any of these keys are set:
  `seat caps (all projects)` (open/cap per capped seat), `project seat caps`
  (each project's lanes against its own cap), and `own queues` (lanes
  against `max_lanes`). `workers N/CAP` excludes on-pin own-queue lanes
  and includes off-pin ones.
  `workers --json` adds the matching `seat_caps`, `project_seat_caps`, and
  `own_queues` keys.
- `multiverse status --json` reports each project's `seat`, `queue`,
  `max_lanes`, `seat_caps`, `single_vendor_review`, and `seat_lanes`, each
  seat's `max_lanes` and `effective_cap`, and `fleet.own_queues`
  ([status feed §4c](proposals/status-feed.md)).
- Plain `multiverse status` (no `--json` or `--write`) prints one line per
  project: its seat, its queue (with `max_lanes` for an own queue), and
  `single-vendor review` or `critic may borrow` for a pinned project. Each
  borrowed Critic follows on its own `borrowed critic: <task>` line. This
  view reads only config and routing logs. It never asks Herdr and never
  writes anything.
- `multiverse board` adds a REVIEW card to its STATUS row when a project in
  view is pinned or has borrowed a Critic. The card shows each pinned
  project's seat, `single-vendor review` or `critic may borrow`, and
  `N borrowed critics · latest <task>`. When no project needs it, the row
  stays the same as before.

## `[queue]`: the fleet dispatch queue

The queue is enabled by default. A real `dispatch --yes` that would be
refused at the fleet's `max_concurrent`, a project's slot ceiling or floor,
or an own queue's `max_lanes` is parked in the fleet state directory
(`<state dir>/dispatch-queue/`) instead, and started later once there is
room. `dispatch --no-queue`, or `enabled = false`, restores the refusal.
The design is in [the dispatch-queue proposal](proposals/dispatch-queue.md).

**Full seats queue too.** A dispatch that no seat in its chain can take is
parked the same way when at least one of those seats is only full: at its
open-agent cap, or out of quota (`[dispatch_quota] hard_ceiling_percent`, a
rate limit, or `dispatch_min_quota_percent`). The ticket records each seat's
cause at once, so `multiverse queue` shows it under LAST SKIP before any drain
has run:

```
grok at its cap 6/6; codex at its quota ceiling 93%; claude excluded by --exclude-vendor
```

The drain starts the ticket when one of its seats frees. It keeps the ticket's
own chain, `--exclude-vendor`, `--reviewing`, and seat pin, and re-checks every
cap and quota limit; a queued ticket never bypasses one.

The `[queue]` table is optional; a config without it gets the defaults below.

```toml
[queue]
enabled = true          # false restores the refusal at cap
max_per_project = 1     # 0 disables the per-project fairness skip
round_robin = true
tie_order = "fifo"      # the only accepted value
```

| Key | Values | Default | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` | Park a dispatch refused at fleet, project, own-queue, or seat cap, or at a quota ceiling, instead of refusing it. `false` restores the refusal. |
| `max_per_project` | integer >= 0 | `1` | Running fleet workers one project may hold before its later fleet tickets yield to another project's. `0` turns that skip off. |
| `round_robin` | boolean | `true` | After starting one project's ticket, prefer another project's next. |
| `tie_order` | `"fifo"` | `"fifo"` | Ticket order. Any other value is a load-time config error (exit code 3). |

**What starts a queued ticket.** Only the drain does, and only from
commands that already write: `multiverse sweep` (bare and `--tick`, after
its reconcile, reclaim, and breaker recovery) and
`multiverse tasks --reconcile` (which the plugin's event hook runs when a
worker's status file turns terminal). `status`, `board`, and other
read-only commands never start work. The drain holds the fleet
`dispatch.lock`, then the queue's own lock, re-counts live workers the way
admission does, and walks tickets oldest first:

- A ticket whose backlog card is closed, or whose project left the config,
  is dropped without starting.
- A ticket whose project's routing log already records it as
  `event=dispatch` or `event=started` is dropped as `already-started`, never
  started twice. That check skips damaged routing-log lines with a stderr
  warning. If `routing.log` cannot be read, the ticket stays queued and the
  drain prints `queue: still queued <task> for <project> (routing history unreadable: <path>: <reason>; inspect <path>; damaged lines are skipped, so an unreadable FILE needs its permissions or file type fixed (do not delete history))`;
  `multiverse queue` shows the same text as its last skip reason.
- A ticket with no room in its own frozen seat chain or pin (every seat at
  its cap, fenced, unavailable, below a quota floor, or vendor-excluded), or
  whose pool is full, is skipped and stays queued; later tickets may still
  start. So is a `-N` ticket whose original run is still alive (see **`-N`
  retries** below). A Critic whose non-author seats are all below
  `[review_policy] min_quota_percent` waits with reason
  `critic-quota-floor`; the floor is never lowered for it.
- A `fleet` ticket yields while another project has a ticket ready and its
  own project already holds `max_per_project` running fleet workers (or,
  with `round_robin`, was the last project started). When no other project
  is ready, the yield lifts. An `own:<project>` ticket competes only with
  that project's `max_lanes`, never with fleet room.

One drain round reserves a ticket for every free slot before it starts any
agent. The rules above are applied again for each pick, with the tickets
already reserved counted as running, and each pick takes the two locks only
for its own reservation. With neither held, the drain then starts and prompts
the reserved agents at the same time, never more of them than there were free
slots, so one slow start does not hold up the others. If an agent never
starts, only its own ticket is dropped, and the next round can use its slot.
The next round begins once every start of this one has finished or failed.
The `queue: started` lines are in the order the tickets were picked. A ticket
waits for the next round if it would open in a workspace that this round just
created for its project, because a failed start closes that workspace. A `-N`
sibling queued in the same drain does not close the original this drain just
reserved: that original is a sibling start, not a failover, and closing it
would open a second workspace.

A writer ticket without `--into` gets its worktree, brief and trust entry
before the drain takes the two locks, as a live dispatch's lane does, so a
slow checkout holds up no other dispatch. Only the ticket picked to start
next is prepared. Its seat is chosen then, and admission is counted again
under the locks. If the ticket is refused, was cancelled, or was started by
another drain, the worktree, its branch and the trust entry are removed once
the locks are free, and a ticket that is still queued waits for the next
drain. A drain that dies halfway leaves the lane, and the next drain removes
it, unless it holds commits or files the drain did not write. The trust entry
it left is taken over by the next start of that ticket, or removed by
`worktrees --prune --yes` once the lane is gone (see
[Removal with the lane](#removal-with-the-lane)).

One drain at a time prepares a lane, holding `dispatch-queue/prepare.lock` in
the state directory. A drain that finds it, or `dispatch.lock`, taken does
not wait. It ends with `queue: nothing started (<reason>)`, and the next
`sweep` or `tasks --reconcile` continues. The reasons are:

- `another drain is preparing a ticket's lane; the next reconcile continues`
- `dispatch.lock is held; the next reconcile continues`
- `the queue changed while a lane was being prepared; the next reconcile
  continues`, when the picked ticket was lost twice in a row

`dispatch --into`, live or queued, adopts its lane under `dispatch.lock`. The
`git worktree list` that finds the lane gets 30 seconds there. If it runs
out, the dispatch is refused, and a queued ticket stays queued.

`multiverse queue` (or `queue list`) prints the waiting tickets
lock-free: position, task, project, role, wait, eta, and the last skip
reason. `--json` emits `schema_version`, `waiting[]`, and
`wait_seconds_by_project` (p50/max/count from start events plus live
tickets) and never includes brief text. `multiverse queue cancel <task>`
removes one waiting ticket by exact id under the fleet lock. A ticket whose
project is no longer configured is removed without a routing-history check:
cancel prints
`project <project> is no longer configured; removed the ticket without checking its history (the drain would drop it too)`,
then `cancelled <task>`, and exits 0.

The started ticket runs from its frozen brief and request, under its
already-minted task id, and is recorded exactly as a live dispatch is. It
opens beside a live pane of its project (its Nexus pane first, otherwise
any pane whose directory is inside the project). A project with no live
pane gets a new Herdr workspace named after it. A fleet halt,
`MULTIVERSE_READ_ONLY=1`, or an unreachable Herdr means the drain starts
nothing and every ticket stays queued. Every enqueue, skip, start, and drop
appends one line to `dispatch-queue/telemetry.jsonl`.

**Without a running Nexus**, nothing runs `sweep` on a schedule unless the
host timer is installed (`multiverse timer install`). While the queue is
enabled and that timer is missing, `multiverse check` prints a warning
naming the install command; its exit status does not change.

**What a parked dispatch does.** It mints its task id as a live dispatch
does, renders the same brief (a Critic's `--reviewing` diff section and an
`--into` lane included), and freezes the brief and a copy of the request
under `dispatch-queue/briefs/` and `dispatch-queue/requests/`. It prints one
line on stdout, `queued <task_id> position <N>`, and exits 0. It does not
write a routing-log line or a task directory, and it creates no pane. A
ticket records its pool: `own:<project>` for an own-queue dispatch on its
project's pin, and `fleet` for everything else, including a borrowed Critic.
It also records the seat pin as `unpinned`, `pinned:<seat>`, or
`borrowed_critic:<seat>`.

**What still refuses.** `--no-queue` keeps today's refusal and exit code.
`--dry-run` never parks. `--wait-for-seat` and `--wait-for-seat-seconds`
keep their in-process wait, and a timed-out wait still refuses. A
`multiverse council` convene still refuses at cap. A dispatch none of whose
seats is merely full (each one disabled, lent off, fenced, excluded, or below
the Critic's `min_quota_percent` floor) is not parked either: its refusal
stands. Nor is one stopped at a full seat by `on_exhausted = "warn"`, which
rules out capacity waits. The role's `on_exhausted = "queue"` setting still
only decides which seats are tried.

## `[heavy]`: heavy-job slots

### Registered remote suites for Codex lanes

**Register only a script whose remote runner isolates lane code. Registering a
script that runs lane code with host credentials defeats the sandbox.** The
broker does not provide that remote isolation. Build scripts, tests, compiler
plugins and project tools in the synced tree are arbitrary hostile code.

This feature is off unless the project's name has a `heavy.suites` entry:

```toml
[heavy]
build_host = "build-alias"
remote_slots = 1
suite_state_dir = "/absolute/fleet/state"

[heavy.suites.example]
script = ".multiverse/remote-suite.sh"
```

`example` must already name a `[projects.example]` entry. The script is relative
to that project's canonical **main checkout**, never the lane checkout. It must
be a regular operator-owned script with an accepted shebang. Its root,
intermediate directories and file must not be group/world writable. Symlinks,
hard-linked files, absolute script paths and `..` components are refused before
enqueueing. The broker opens each component with no-follow descriptor-relative
operations and reads the first line from that descriptor without moving its
read offset. Accepted shebangs are `#!/bin/sh`, `#!/bin/bash` and
`#!/usr/bin/env bash`, optionally followed by one space and one plain option
such as `-eu` (a single `-` followed by ASCII letters). The env form maps to
`/bin/bash`; it never searches PATH. All other interpreters or argument forms
exit 3 before enqueueing. On both macOS and Linux the fixed interpreter reads
the same open file through `/dev/fd/N`; a pathname replacement while waiting
cannot select another script. `$0` is that descriptor path. Scripts must use
`MULTIVERSE_HEAVY_MAIN_ROOT`, rather than `dirname "$0"`, for trusted resources.

Outside a dispatched lane, the operator previews the rule and target file with:

```sh
multiverse --config /absolute/fleet/config.toml heavy suite-rule
multiverse --config /absolute/fleet/config.toml heavy suite-rule --install --yes
```

Select a seat with `--codex-home /absolute/seat` (otherwise active `CODEX_HOME`,
then `$HOME/.codex`). The seat directory must already exist. `--codex-bin PATH`
selects the executable used for `codex execpolicy check`; default `codex`.
Neither switch alone installs anything. Installation checks that Codex returns
`decision: allow` for the generated rule before publishing it; unsupported Codex
versions refuse with upgrade/non-Codex-seat guidance. The generated file is
`CODEX_HOME/rules/multiverse-heavy-suite.rules`, mode `0600`, with a versioned
header and an exact canonical executable/config pattern. Repeats validate and
leave matching bytes unchanged. An older generated file with the same header,
exactly one rule of this shape and only the two paths different is atomically
replaced after validation. Any other content, including added comments or rules,
is refused. Installation also uses an owner-only lock and temporary validation
file in that rules directory. The command refuses when invoked from a lane or
with `MULTIVERSE_TASK_ID` set.

The executable, config and every canonical parent directory must not be
group/world-writable, including sticky-bit parents. Both files must be outside
`temp_dir()`, `/tmp`, `/private/tmp`, `/var/tmp`, `<suite_state_dir>/heavy`, every
configured project's `.multiverse`, the hub mail directory, and Cargo's
shared-build directory (`$CARGO_HOME/shared-build`, or
`$HOME/.cargo/shared-build` without a nonempty `CARGO_HOME`). These roots are
canonicalized, including existing ancestors of missing paths. Preview, install,
dispatch and the broker share this check. The broker checks its executable and
config before using configured projects. Use the installed plugin executable rather than a lane's build output.
`suite-rule` also requires `[heavy] suite_state_dir` to equal the fleet state
directory ordinary commands resolve in the operator's current environment.
It refuses before printing or installing a rule if the locations disagree.
On Windows `suite-rule` is refused: who can write the program and the folders
above it is not checked there yet.

Dispatch only reads that file. Existing Codex folder-trust setup is unchanged;
dispatch never creates or changes anything under `CODEX_HOME/rules`. A registered
Codex project's brief gives the exact broker command if the rule matches. A
missing rule produces a warning naming `heavy suite-rule`, still launches, and
tells the lane to list the suite as owed. A generated rule with an old binding
instead warns that it is stale after an upgrade. Re-run `heavy suite-rule
--install --yes` after every plugin upgrade, since each installation changes the
executable path. Unregistered projects and other vendors
receive no new rule setup or brief instruction. Start a fresh Codex session after
installing, since Codex loads rules at startup.

The command in the brief has this exact shape, using canonical absolute paths:

```sh
/absolute/bin/multiverse --config /absolute/fleet/config.toml heavy suite
```

Codex's operator-owned rule pins those particular executable/config paths. Its
prefix match also permits suffixes, so the broker separately compares raw argv
before loading config or starting a subprocess. It rejects suffixes, `--`, a
second `--config`, relative/aliased paths and alternate ordering (exit 2,
`heavy: suite accepts no arguments`). Plain `--help` prints usage and starts nothing.
There is no project, host, command, pool,
wait, script or environment option. A different absolute config/executable is
outside that installed Codex rule and runs inside the sandbox with no extra
access. That pinned Codex rule is the authority for which config is allowed;
the broker checks argv shape and canonical paths, and does not bind itself to a
compiled-in config or reject a different canonical config on its own. Install
validates exactly the generated command with `codex execpolicy check`.
Before opening a suite script or touching queue state, the broker walks at most
64 ancestors to the nearest process whose comm basename is exactly `codex`.
The Codex executable must be named exactly `codex`. This check relies on one
Codex process per lane, as dispatch starts it with `--no-daemon`. It is not valid
for a Codex server process shared across sessions.
It requires the same uid and reads that process's canonical cwd, then rechecks
the broker's own record and every ancestor record for unchanged pid, parent,
uid and comm. On Linux it reads `/proc`; on macOS it uses the fixed `lsof`
helper (`-FpRuc` for each process, `-Fn` for the cwd) with an empty
environment and strictly parsed output, because the Codex seatbelt denies
`/bin/ps`. That cwd
must be exactly a registered project's `.multiverse/worktrees/<task-id>` root.
The broker's own cwd must be within that same lane. No Codex ancestor,
unreadable or changed identity/cwd, a main checkout, a sibling lane, another
project or a deeper/shallower ancestor cwd exits 3 before any queue write, with
no other project's path in the refusal. Operators run the script directly
instead of using the lane broker. The broker uses only that project's registered
main-checkout script and `[heavy] build_host`, and always queues in `remote`.
No registration, unsafe script, missing host or zero remote capacity exits 3.
A present `DYLD_*` or `LD_*` variable also refuses at entry. This is detection
only: a dynamic loader may already have acted before the broker starts.

An exec-policy `allow` does not take the broker outside the Codex sandbox,
which confines queue writes, HOME and the network. So the lane broker only
files a request in its own lane (`<lane>/.multiverse/heavy-suite/`) and
waits. A fixed host service-manager job serves it from outside any lane.
The operator installs that job once with `heavy suite-service install`
(below). It then starts every 60 seconds; the operator or Nexus can also
start it at once:

```sh
/bin/launchctl kickstart gui/$(id -u)/com.multiverse.heavy-suite-serve
/usr/bin/systemctl --user start multiverse-heavy-suite.service
```

`heavy suite-serve` takes no options and is one-shot: it serves at most one
pending request from a registered project's lane, then exits 0. With nothing
pending it prints
`heavy: no pending registered suite request`. It refuses from a lane or with
`MULTIVERSE_TASK_ID` set, and refuses any Codex, Claude, Gemini or Grok worker
ancestor even after cwd and environment changes. Before reading config or
state it asks the service manager for the fixed job and requires all of:

- the job's main PID equals its own PID;
- the job's program is its own canonical executable, and the job's argv is
  exactly that executable, `--config <absolute canonical config>`, `heavy`,
  `suite-serve`, equal to its own raw argv;
- the job is defined by the operator's own file:
  `~/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist` with
  launchd `type = LaunchAgent` on macOS, or a `FragmentPath` of exactly
  `~/.config/systemd/user/multiverse-heavy-suite.service` on Linux. `~` is
  the account database's home, not `$HOME`. A job submitted with
  `launchctl submit`, a plist bootstrapped from any other path (such as a
  lane) and a transient `systemd-run` unit under `/run/user` all refuse.

A terminal, reparenting to init, and the former
`MULTIVERSE_HEAVY_SUITE_HOST_JOB` marker grant no identity.

On macOS the query is `/bin/launchctl print
gui/<uid>/com.multiverse.heavy-suite-serve`. Only the job's own top-level
fields count (nested blocks, such as a resource coalition's own `state`, are
skipped): exactly one `state = running`, one decimal `pid = N`, one
`program`, one `path`, one `type` and one `arguments` block, whose lines are
the argv. On Linux it is `/usr/bin/systemctl --user show -p MainPID -p
ExecStart -p FragmentPath multiverse-heavy-suite.service`: exactly those three
properties once each, a nonzero decimal `MainPID`, and one ExecStart command
whose `path=` is the program and whose space-joined `argv[]=` is the argv.
The query has a two-second timeout and a 64 KiB output cap. It uses an empty
environment except `LC_ALL=C` and, on Linux, `XDG_RUNTIME_DIR=/run/user/<uid>`
and `DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/<uid>/bus`. Caller-supplied
bus addresses, PATH and loader variables are not forwarded. Missing jobs,
invalid output, failed commands, timeouts, repeated fields and any program,
argv or definition mismatch refuse service.

It requires the lane to be a registered worktree on `multiverse/<task>`, opens
every lane path component without following symlinks, ignores malformed or
abandoned requests, and takes nothing from the request but an id for its
result files. The checks, queueing and script launch below happen in
`suite-serve`. The lane broker streams the sanitized output and exits with
the relayed code. The registration, host and state refusals above also exit 3
early in the lane. A request nobody serves within `default_wait` is withdrawn
and exits 1. After claim, the broker also has a deadline: `default_wait` plus
`remote_max_runtime` plus 60 seconds for probes, termination and publication.
When `remote_max_runtime` is unset or `off`, the runtime allowance for this
broker deadline is 24 hours. Expiry exits 1 with a claimed-request timeout;
the supervisor's runtime policy still comes from `remote_max_runtime`.
INT/TERM to the waiting broker is forwarded to the suite's process group.
See [architecture](architecture.md#supervised-exit-a-lane-request-served-from-outside)
for the threat notes.

#### Installing the suite-serve host job

The operator installs the fixed job once per host, outside any lane, with
the installed plugin binary and the fleet config the job should use:

```sh
multiverse --config /absolute/fleet/config.toml heavy suite-service install
multiverse --config /absolute/fleet/config.toml heavy suite-service install --yes
multiverse --config /absolute/fleet/config.toml heavy suite-service status
multiverse --config /absolute/fleet/config.toml heavy suite-service uninstall [--yes]
```

`install` without `--yes` prints the exact files, the program line and the
service-manager commands, and changes nothing. `--yes` writes the files and
then runs those commands. It never runs `launchctl` or `systemctl` to load or
enable anything without `--yes`. The program is the canonical path of the
running `multiverse` executable and the canonical `--config` path, followed
by `heavy suite-serve`; the job runs from `/` and sets `HOME` (the account
database's home), `LC_ALL=C` and `PATH=/usr/bin:/bin:/usr/sbin:/sbin`.
Service managers may inherit other environment variables. The definition does not set
`MULTIVERSE_TASK_ID`; its presence at runtime still causes refusal. Install refuses from a lane or with
`MULTIVERSE_TASK_ID` set, without `[heavy] suite_state_dir`, and when the
executable or config fails the same location checks as `suite-rule`
(not group/world-writable, outside temp, lanes and shared build roots).
Re-run `install --yes` after every plugin upgrade: the executable path is part
of the definition, and a job left on the old path is refused at runtime.

- **macOS** writes `~/Library/LaunchAgents/com.multiverse.heavy-suite-serve.plist`
  (mode `0644`) with `ProgramArguments` as above, `WorkingDirectory` `/`,
  `EnvironmentVariables`, `StartInterval` 60 and `ProcessType` `Background`,
  then runs `launchctl bootstrap gui/<uid> <plist>`. If a job with that label
  is already loaded from anywhere else, it first runs `launchctl bootout
  gui/<uid>/com.multiverse.heavy-suite-serve`. An unchanged file already
  loaded from that path needs no command.
- **Linux** writes `~/.config/systemd/user/multiverse-heavy-suite.service`
  (`Type=exec`, `ExecStart=` as above, `WorkingDirectory=/`, `Environment=`)
  and `multiverse-heavy-suite.timer` (`OnActiveSec=60s`,
  `OnUnitInactiveSec=60s`, `WantedBy=timers.target`), then runs `systemctl
  --user daemon-reload` and `systemctl --user enable --now
  multiverse-heavy-suite.timer`. Because systemd joins `argv[]` with spaces
  and expands `%` and `$` in unit files, Linux refuses executable, config or
  home paths containing whitespace, quotes, backslashes, `;`, `%`, `$` or
  braces.

The job definition prevents manager-inherited loader injection before the
executable starts. On macOS, `EnvironmentVariables` overrides these dyld inputs
with empty strings: `DYLD_INSERT_LIBRARIES`, `DYLD_LIBRARY_PATH`,
`DYLD_FRAMEWORK_PATH`, `DYLD_FALLBACK_LIBRARY_PATH`,
`DYLD_FALLBACK_FRAMEWORK_PATH`, `DYLD_VERSIONED_LIBRARY_PATH`,
`DYLD_VERSIONED_FRAMEWORK_PATH`, `DYLD_IMAGE_SUFFIX`, `DYLD_ROOT_PATH`,
`DYLD_OVERLAY_PATH`, `DYLD_SHARED_REGION`, `DYLD_SHARED_CACHE_DIR`,
`DYLD_SHARED_CACHE_PATH`, `DYLD_SHARED_CACHE_DONT_VALIDATE`, `DYLD_USE_CLOSURES`,
`DYLD_CLOSURE_MODE`, `DYLD_CLOSURE_DIR` and `DYLD_PRINT_TO_FILE`. This covers library insertion,
path substitution, shared-cache and closure overrides, and file logging,
including older dyld inputs. See Apple's [dyld configuration source](https://github.com/apple-oss-distributions/dyld/blob/main/dyld/DyldProcessConfig.cpp).

On Linux, the service uses `UnsetEnvironment=` to remove `LD_AUDIT`,
`LD_ASSUME_KERNEL`, `LD_BIND_NOT`, `LD_BIND_NOW`, `LD_DEBUG`, `LD_DEBUG_OUTPUT`,
`LD_DYNAMIC_WEAK`, `LD_HWCAP_MASK`, `LD_LIBRARY_PATH`, `LD_ORIGIN_PATH`,
`LD_PRELOAD`, `LD_PROFILE`, `LD_PROFILE_OUTPUT`, `LD_SHOW_AUXV`,
`LD_TRACE_LOADED_OBJECTS`, `LD_TRACE_PRELINKING`, `LD_USE_LOAD_BIAS`,
`LD_VERBOSE`, `LD_WARN`, `LD_PREFER_MAP_32BIT_EXEC` and `GLIBC_TUNABLES`.
The list covers glibc's documented current and historical loader controls,
musl's library-path/preload controls and glibc tunables. This requires systemd
235 or newer: unsetting is the final environment assembly step before exec,
regardless of the manager's inherited values. `ExecStart` still runs the
canonical executable directly. See [ld.so](https://man7.org/linux/man-pages/man8/ld.so.8.html)
and [systemd.exec](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec).
These fixed lists must be reviewed when supporting a new loader. They do not
make the entire manager environment empty, authenticate an unrestricted
same-UID process, or protect modified executables or OS loader configuration.

Each generated file has an exact versioned header containing
``Generated by `multiverse heavy suite-service install`; format=1``, the
file kind and a SHA-256 checksum of its body. The header is line 3 after the
fixed XML declaration and doctype for a plist, and line 1 for a unit or timer.
Install and uninstall require an intact header and checksum, the expected
filename, and the fixed job label or unit structure. An embedded marker, an
edited body, a misplaced header, an unknown format version or a symlink
refuses before changes or manager mutations. The checksum detects edits;
it does not prove provenance against someone who can rewrite both body and
header. Older unversioned definitions are refused too: the operator must move
them aside before installing the new definition.

`uninstall` without `--yes` prints what it would do. With `--yes` it removes
recognized intact definitions: on macOS it first runs `launchctl bootout`
only when the loaded job came from that plist; on Linux it disables the fixed
timer, stops the fixed service, removes the files, then reloads the manager.
At the mutation boundary an exact argument allow-list restricts macOS bootout
to `gui/<numeric uid>/com.multiverse.heavy-suite-serve`, bootstrap to that GUI
domain and the fixed plist path, and Linux operations to the fixed service
and timer. Invalid, empty, relative, substituted or domain-only targets refuse
before spawning. `status` is read-only: it reports each definition
(`not installed`, `installed, current`, `installed, differs from this
binary/config`), whether the loaded job matches the runtime pin above, and
the start command.

Use the normal binary without the `test-heavy-suite` feature. A test-feature
build refuses `install --yes` and `uninstall --yes` unless its service manager
is the fixture's injected fake.

The Nexus is nudged when nobody serves a request. `sweep --tick` and
`tasks --reconcile` (including `--read-only`) print one line per lane whose
well-formed request has waited unclaimed (no `<id>.out` yet) for 90 seconds
or more:

```text
heavy: lane <task> (project <name>) has waited <N>s for its suite request to be served; start the host job: /bin/launchctl kickstart gui/<uid>/com.multiverse.heavy-suite-serve
```

That is read-only: it never follows a symlinked request, takes no lock and
never starts the job.

A same-uid process outside any sandbox already has operator rights, including
changing service definitions. The runtime pin stops sandboxed lanes; it does
not isolate an unrestricted operator account from itself.

Result publication renames the supervisor's retained staging inode onto the
final result name, replacing a planted file or symlink entry without following
it or requiring hard links. The broker ignores an exit file while the
supervisor holds the request lock and reads the result only after release.
If publication fails, it unlinks the final entry without following symlinks
before releasing the lock. If that cleanup also fails, it retains the lock
until the supervisor exits. A missing result at release fails the broker.
Selection advances the locked fleet-state cursor before execution; corrupt cursor JSON logs a warning and
starts selection with an empty cursor so serving can continue.

The lane broker ignores the caller's environment for config/state selection.
`suite-serve` starts the script with an empty environment plus these values:

| Variable | Source |
|---|---|
| `PATH` | Fixed `/usr/bin:/bin` |
| `HOME` | Operator account database, not the lane's `HOME` |
| `GIT_CONFIG_NOSYSTEM` / `GIT_CONFIG_GLOBAL` | `1` / `/dev/null` |
| `MULTIVERSE_HEAVY_HOST` | Trusted `[heavy] build_host` |
| `MULTIVERSE_HEAVY_MAIN_ROOT` | Canonical configured main checkout |
| `MULTIVERSE_HEAVY_LANE_ROOT` | Canonical root of the lane that filed the request |
| `MULTIVERSE_TASK_ID` | That lane directory's task id |
| `MULTIVERSE_HEAVY_JOB_ID` | Generated heavy-queue request id |

Fleet queue state for the broker comes only from `[heavy] suite_state_dir`, an
absolute path without `..` components. The broker never takes it from caller
environment variables, including `MULTIVERSE_STATE_DIR`,
`HERDR_PLUGIN_STATE_DIR` or HOME. A missing value exits 3 with
`config error: heavy: suite requires [heavy] suite_state_dir; no command was run`
before touching any queue. Set it to the same state directory ordinary fleet
commands use, even when plugin config and state directories are separate. FIFO,
project held/waiting caps, active grants and `default_wait` use the same heavy
store as `heavy run`. `[heavy] remote_probe`, `remote_max_runtime` and
`remote_max_load` apply before enqueue, during an admitted run, and at
admission respectively. When `remote_probe` is true the
supervisor probes before enqueueing (`ssh -G`, then a 3s TCP connect); an
unreachable host exits 1 with
`registered build host unreachable; no command was run` and takes no slot.
The suite diagnostic omits the endpoint and resolver error.
When `remote_max_runtime` is set, an admitted suite past the bound is sent TERM
to the process group the broker already starts, then KILL after a 5s grace,
exits 1 with `remote run exceeded remote_max_runtime <bound>s after <elapsed>s`,
and releases the slot. `heavy status` shows a suite holder's age against the
bound. When `remote_max_load` is set, a suite whose turn it is reads the build
host's 5-minute load the same way as a remote `heavy run`, bounded by
`default_wait`, and keeps its FIFO place without a slot while the load is over
the limit or unreadable. Unset settings leave suite behaviour unchanged.
Queue failure/timeout and spawn/transport failure exit 1;
script exits pass through, including `128 + signal`. INT/TERM are forwarded to
the script's own local process group and the child is reaped before releasing
the wrapper's slot. An internal error after spawn sends TERM to the local
process group, allows up to 5 seconds for cleanup, ending the grace early if
the group no longer exists, then sends KILL and reaps the child before returning.
The leader is not reaped before the group kill, so its id cannot be reused.
An internal error may release the slot while remote cleanup is still uncertain.
Slot inheritance continues to account for
surviving local descendants after normal completion. Suite output has one strict
1 MiB budget per stream, including newlines and any final unterminated line;
that final line stays unterminated. Oversized lines are discarded, terminal
controls and Unicode format/bidi characters stripped and host/home values
redacted, including every IP address returned by the probe's DNS lookup.
Bounds discard a word that crosses the cap and re-check redaction after
truncation, so cutting a message cannot expose a credential prefix.
Readers keep draining after the cap. One broker diagnostic reports truncation after the readers finish, outside
the suite payload budget. The broker creates no durable output log.

The **registered script's contract** is to use fixed SSH/rsync arguments and
`--` boundaries, preserve rather than follow lane symlinks, exclude `.git`,
`.multiverse`, sockets/devices and untracked secrets, and generate destinations
from the broker's job id. It must run the synced tree in a disposable sandbox or
container without credentials, host mounts or uncontrolled network access, with
fixed entrypoints and resource limits. Remote jobs must stay attached, trap
channel loss/INT/TERM, and finish cleanup before returning. If cleanup is
uncertain, the script must keep the session/slot held and report an orphan for
operator handling. Never daemonize a remote job or report uncertain cleanup as
success. This contract must be verified by the project operator; no remote
harness ships with the broker.

The lane root is untrusted data on the local machine. Never run Git or project
tooling in it or against it, including cwd, `-C`, `--work-tree` or `GIT_DIR`.
Read tracked files through the trusted main repository instead:

```sh
git --git-dir="$MULTIVERSE_HEAVY_MAIN_ROOT/.git" archive "refs/heads/multiverse/$MULTIVERSE_TASK_ID"
```

The broker sets `GIT_CONFIG_NOSYSTEM=1` and `GIT_CONFIG_GLOBAL=/dev/null` for
the script. Never use rsync merge filters (`-F`, `--filter=': ...'`) or
symlink-following options such as `--copy-links`. Keep the registered script
untracked or ignored and denied to lanes. If it is tracked, every change to
that path, including its shebang, needs explicit review before merge.

Scripts must treat a broken output pipe as lost contact and clean up the remote
job. A shell script can use `trap '' PIPE` and handle write failures rather than
let SIGPIPE terminate it before cleanup. If cleanup is uncertain, keep the
session and slot held for operator handling. Lanes must set their tool timeout
above the queue wait (`default_wait`) plus the suite runtime and cleanup time.
The broker cannot forward signals after it is killed.


`multiverse heavy run -- <command>...` runs a heavy command, such as a
cargo build, a full test suite, or a targeted check, only once it holds its
pool's slot. Waiters queue first in, first out. `[heavy]` sets the capacity
of each pool and how long a run waits. The table is optional; a config
without it gets the defaults below.

```toml
[heavy]
local_slots = 1                 # 0..=8; 0 disables local heavy runs
per_project_held = 1            # 0..=8; per project, in each pool
per_project_waiting = 1         # 0..=8; per project, in each pool
default_wait = "30m"            # queue wait when --wait is not given
# local_min_free = "20G"        # hold local admission while cwd's volume is below this
# build_host = "build-alias"    # SSH alias; enables the remote pool
# remote_slots = 1              # 0..=8; only used with build_host
# remote_max_runtime = "2h"     # TERM then KILL an admitted remote run or suite past this; default off
# remote_probe = true           # refuse remote runs and suites if build_host is unreachable; default false
# remote_max_load = 48          # hold a remote run or suite while build_host's 5-minute load is above this; default off
# host_lock = "<<PLACEHOLDER: absolute path shared by every state dir on this host>>"
```

| Key | Values | Default | Meaning |
|---|---|---|---|
| `local_slots` | `0`..=`8` | `1` | Capacity of the `local` pool. `0` refuses `heavy run --pool local` (exit 3). |
| `remote_slots` | `0`..=`8` | `1` | Capacity of the `remote` pool, which exists only when `build_host` is set. `0` refuses remote runs (exit 3). A queued remote run or registered suite re-reads it on each admission poll, so a raised value applies to jobs already waiting. |
| `per_project_held` | `0`..=`8` | `1` | Maximum held slots per configured project in each pool, plus any active grant. `0` prevents admission without a grant. |
| `per_project_waiting` | `0`..=`8` | `1` | Waiting threshold per configured project in each pool, plus any active grant; a new request is refused once both the held and waiting thresholds are reached. |
| `lane_remote` | `"allow"` or `"refuse"` | `"allow"` | Accident guard for dispatched lanes using remote `heavy run`. `allow` prints one stderr warning naming the task, once the config, argument and reachability checks have passed, and preserves stdout and exit status. `refuse` exits 1 before queueing, taking a ticket, probing, or starting SSH; config and argument errors keep their own exit codes. `[projects.<name>] lane_remote` overrides this default for that project's lanes, wherever their cwd is. Local runs and `heavy suite` are unchanged. It also decides what a lane's own `ssh`, `scp`, `sftp` and `rsync` to `build_host` do; see [Lane build host guard](#lane-build-host-guard). |
| `build_host` | SSH alias: letters, digits, `.`, `_`, `-`; not starting with `-` | unset | Enables the `remote` pool. A `user@host` or `host:port` form is a config error. |
| `suite_state_dir` | absolute path without `..` | unset | Fixed fleet state directory required by `heavy suite`; must match ordinary fleet state when installing its rule. |
| `host_lock` | absolute path | unset (off) | An extra lock file the `local` pool must also hold, so heavy runs from fleets with different state directories on the same host still take turns. |
| `default_wait` | duration of whole `s`/`m`/`h`/`d` parts, such as `30m` or `1h30m`; positive, at most `30d` | `30m` | How long `heavy run` queues before giving up when `--wait` is not passed. |
| `local_min_free` | positive 1024-based size with a `B`/`K`/`M`/`G`/`T` suffix, such as `20G`; `off` disables | unset (off) | Floor of unprivileged free space on the volume of `heavy run`'s working directory. Below the floor a **local** run waits in its FIFO position without taking a slot; remote runs ignore it. |
| `remote_max_runtime` | same duration grammar as `default_wait`; `off` disables | unset (off) | Wall-clock bound for an **admitted** remote run or registered suite, starting at spawn. When exceeded, the wrapper sends TERM to the process group it started, then KILL after a 5s grace, exits 1, and names the bound and elapsed time. Local runs ignore it. Unset/`off` leaves remote runs unbounded and leaves registered suites in their own process group without a wall-clock bound. |
| `remote_probe` | boolean | `false` | When true, `heavy run --pool remote` (or `auto` when `build_host` is set) and `heavy suite` check reachability **before enqueueing**. It runs `ssh -G <alias>` locally to print SSH config without connecting, then TCP-connects to the resolved host and port with a 3s timeout. Failure exits 1 with `build_host <alias> unreachable (<host>:<port>: <error>)` and takes no slot. |
| `remote_max_load` | positive whole number, such as `48`; `off` disables | unset (off) | Limit on the build host's 5-minute load average, checked when a remote `heavy run` or registered suite would otherwise take its slot. Above the limit, or when the load cannot be read, the waiter stays in its FIFO position without taking a slot. Local runs ignore it. |

A pool capacity or project cap outside `0`..=`8`, a relative `host_lock`, a
malformed `build_host`, `default_wait`, `local_min_free`, `remote_max_runtime`,
`remote_probe`, `remote_max_load`, or `lane_remote`, or a value of the wrong type is a load-time config error
(exit code 3). An unknown key in `[heavy]` is a warning, like other unknown
keys. With capacity N, the first N eligible waiters in FIFO order hold slots
concurrently. A waiter whose project has reached its held cap keeps its
queue position while other projects can use available capacity.

**Pools.** `heavy run --pool local` (the default) admits against the
`local` pool. `--pool remote` admits against the `remote` pool and needs
`build_host`; without it the run exits 3 and never falls back to running
locally. `--pool auto` picks `remote` when `build_host` is set, otherwise
`local`. A remote run exports `MULTIVERSE_HEAVY_HOST=<build_host>` to the
wrapped command and never opens an SSH session for it: the command is
expected to use that alias. The wrapper runs `ssh` itself in two opt-in cases
only. When `remote_probe` is true, it runs `ssh -G <alias>` locally (prints
config, never connects) and a TCP connect. When `remote_max_load` is set, it
reads the host's load average over one short SSH command. A local
run removes `MULTIVERSE_HEAVY_HOST` from the child's environment. Only the
`local` pool takes `host_lock`. Only the `local` pool honours
`local_min_free`. Only the `remote` pool honours `remote_max_runtime`,
`remote_probe` and `remote_max_load`.

**Lane remote access.** A lane is identified by the presence of
`MULTIVERSE_TASK_ID` or a cwd inside `.multiverse/worktrees/<task-id>`.
The guard applies to `--pool remote` and to `--pool auto` when it resolves
to remote. `--task` alone labels a ticket and does not identify a lane.
An empty `MULTIVERSE_TASK_ID` still counts as a lane; messages then name the
task from the cwd when they can.
The fleet default is `allow`. A project may override it in fleet config:

```toml
[projects.example]
path = "<<PLACEHOLDER: absolute project path>>"
lane_remote = "allow"           # inherits [heavy] lane_remote when omitted
```

The override comes from the lane's own project, which dispatch exports as
`MULTIVERSE_PROJECT`, not from its cwd. A lane launched by an older version
has no such variable, so the project containing its cwd is used. When the
variable names no configured project, or it is unset and the cwd is outside
every project, the run is refused if `[heavy]` or any project says `refuse`.

Both settings accept only `allow` and `refuse`; unknown values or wrong types
are config errors (exit 3). An older binary only warns about the unknown
`lane_remote` key and does not refuse, so upgrade every binary lanes use
before relying on `refuse`. An operator may choose `refuse` to have lanes
list remote checks as owed in result.md for the Nexus. Nexus commands outside
a lane, the local pool, and the registered `heavy suite` broker keep their
existing behavior.

Every generated worker brief says to connect to the shared build host only
when the brief names the exact command to run there. Beyond what that exact
command does itself, a lane must never delete or overwrite anything there,
including its own leftovers. It lists leftover
paths in result.md for the Nexus to remove. Cleanup inside the local lane
still applies. Authorized container commands use `--user` and a
container-local `target/`, without a bind-mounted host `target/`.

These prompt rules, the `heavy run` policy and the
[`ssh` wrapper](#lane-build-host-guard) are an accident guard, not a
security boundary. A lane running as the operator can bypass its own lane
identity or start the real SSH program directly. Host permissions and account isolation
remain necessary for a security boundary.

**Local free space.** When `local_min_free` is set, admission measures
unprivileged free space (`statvfs` `f_bavail * f_frsize`) on the volume
that contains the command's working directory. The check runs at the
moment a waiter would otherwise take a slot, not only at enqueue: a
run already waiting starts once space returns. Below the floor the
waiter neither starts nor takes a slot; the wait message names the
free space, the floor, and the measured path. If `--wait` /
`default_wait` expires while space is still below the floor, the run
exits 1 with the usual wait-timeout and that same reason. Unset or
`off` leaves local admission unchanged.

**Remote runtime bound.** When `remote_max_runtime` is set, an admitted
remote run is spawned in its own process group. A registered suite always
owns its process group, bound or not. If the admitted remote job is still
running when elapsed time since spawn reaches the bound, the wrapper sends
TERM to that group, waits up to 5 seconds (ending early if the group is gone),
sends KILL, reaps the child, and exits 1 with
`remote run exceeded remote_max_runtime <bound>s after <elapsed>s`.
Queue wait does not count toward the bound. A descendant that daemonizes
out of the group keeps the slot until it exits and still shows as
`orphaned`. Unset or `off` leaves remote runs unbounded, including the
spawn (no new process group for `heavy run`). Registered suites keep their
own process group when the setting is unset. Local runs ignore the setting.

**Remote probe.** When `remote_probe` is true, a remote run or registered
suite checks reachability before creating a ticket. `ssh -G <alias>` dumps the
resolved SSH config without connecting; the wrapper then TCP-connects to
the printed `hostname` and `port` (port defaults to 22) with a 3-second
timeout that also covers DNS. If resolve or connect fails, the run or suite
exits 1 with `build_host <alias> unreachable (<host>:<port>: <error>)`, creates
no queue state, and takes no slot. `ssh -G` is a local config lookup, not
an SSH session; the wrapped command still owns any session it opens with
`MULTIVERSE_HEAVY_HOST`. Unset or `false` skips the check.

**Build host load.** When `remote_max_load` is set, a remote `heavy run` or
registered suite whose turn it is reads the build host's 5-minute load average
before it takes the slot: `ssh` in batch mode, running `cat /proc/loadavg`, or
`sysctl -n vm.loadavg` where that file is missing. Each probe is bounded by the
time left in `--wait` / `default_wait`, and is not started once that budget is
zero, so a stalled SSH cannot make `--no-wait` sit for seconds or overrun a
shorter remaining wait. The run or suite starts when the load is at or below
the limit. Above it, it keeps its place at the head of the queue without taking
a slot, and reads the load again every 15 seconds. Later waiters stay behind
it, so the order in which jobs start does not change. A load that cannot be
read counts as over the limit, because an overloaded host often refuses SSH
first; set `remote_probe` too to refuse an unreachable host before queueing.
The wait message names the load, the limit, and the position. `--wait` /
`default_wait` still applies: if it expires first, the job exits 1 with the
usual wait-timeout and that same reason. The check cannot stop the load from
rising afterwards, so set the limit no higher than the one your build
script's own preflight uses. Unset or `off` makes no SSH connection and leaves
remote admission unchanged.

**Project caps.** Counts apply separately to `local` and `remote`. A project
holding a local slot can still enqueue a remote run. The working directory
resolves to the configured project with the longest matching root; lane
worktrees and Nexus-run commands count together. A working directory that
resolves to no configured project is not capped. Only live tickets count:
dead tickets are reaped using their locks, and orphaned slots still consume
pool capacity but cannot be attributed to a project without a live ticket.

Before creating a ticket, `heavy run` checks the project's live held and
waiting counts under the same mutex as enqueueing. It refuses with exit 1
when **both** counts have reached their respective configured caps plus
the active grant's extra slots for that pool. The error names the project,
pool, counts, caps, and the `heavy grant` command. Otherwise it enqueues;
FIFO among eligible waiters, the project's held cap, and pool capacity
still govern admission. The waiting threshold is an enqueue check, not an
eviction rule: reducing a cap or expiring a grant does not terminate jobs
or remove existing waiters.

**Temporary grants.** `multiverse heavy grant <project> --slots N --for DURATION`
adds N held and N waiting slots to that configured project's cap. N is
`1`..=`8`; the positive duration uses the same whole `s`/`m`/`h`/`d` parts
as `--wait` and is at most `24h`. `--pool local|remote|all` defaults to
`all`. Pool capacity is unchanged. For example:

```sh
multiverse heavy grant example --slots 1 --pool local --for 2h
multiverse heavy grant example --revoke
# Equivalent revocation, with no --for required:
multiverse heavy grant example --slots 0
```

Each new grant atomically replaces `<state dir>/heavy/grants/<project>.json`,
including both pools' extra slots and `expires_at`; granting only `remote`
clears any previous local extras. Expired grants are ignored and removed
when next seen by a run or `heavy status`. Each grant or revoke appends one
`event=heavy-grant` record to the hub's routing log using its normal mail
path and lock. If the hub log is unavailable, the grant or revoke still
applies and the command prints a warning. These commands need write access
to the fleet's heavy state and, for successful auditing, the hub mail log.

**Waiting.** `--wait <duration>` overrides `default_wait` for one run, and
`--no-wait` refuses at once when the slot is busy. Either way a run that
has queued but does not get the slot exits 1, naming its queue position. Usage errors,
such as a bad `--wait` value or an invalid `--task` id, exit 2. Once
admitted, the wrapper passes the child's exit code through, mapping a
signal death to `128 + n`, and forwards `SIGINT` and `SIGTERM` to the
child (to the process group when `remote_max_runtime` is set on a remote
run). An admitted remote run or registered suite that exceeds
`remote_max_runtime` exits 1 instead of passing the child's status through. `heavy run` still joins the FIFO queue under
`MULTIVERSE_READ_ONLY=1`; the queue write is allowed, and the wrapped
command still runs inside the lane's own sandbox.

**Slot lifetime.** A slot is an exclusive `flock` that the wrapped command
inherits, so the kernel frees it when the job's last process exits. Slot 0
uses `<state dir>/heavy/<pool>.slot.lock` and `<pool>.holder.json`; slots
1..N-1 use `<pool>.slot-<k>.lock` and `<pool>.holder-<k>.json`. A descendant
that daemonizes keeps the slot until it exits. That shows as `orphaned` in
`heavy status` and in `status --json`'s `fleet.heavy_slots`. The store has
no lease; `remote_max_runtime` is a wrapper-side bound on the process
group it started. The state directory must be on a local filesystem,
because `flock` over a network filesystem does not give these guarantees.
Inheritance is deliberate: closing the slot descriptor in the child would
free the slot while a build's own subprocesses still run, so the plugin
leaves every descendant holding it and attributes the slot instead.

Each holder record names its admission: `request_id`, `admitted_at`, and
the admitted ticket's `project`, `task_id`, `role`, and redacted `label`,
plus the wrapper's `pid` and `cwd` and the wrapped command's `pgid`. An
unbounded run's command stays in the wrapper's process group, so `pgid` is
that group; a bounded remote run or registered suite starts its own group,
and the wrapper rewrites `pgid` to it right after the spawn. Records written
before these fields existed hold only `request_id` and `admitted_at` and
still read; their orphans show no attribution.

**Finding and stopping an orphaned slot holder.** `heavy status` prints one
`orphan slot <k>` entry per orphaned slot: the last admission's label,
project, task, and age, then its recorded `pgid` with a read-only liveness
probe (`alive`, `empty`, or `unprobed`), the wrapper pid, and the cwd.
`heavy status --json` puts the same facts in each pool's `orphans[]` (with
`slot_lock`, `pid`, `pgid_alive`, and `cwd`). The probe is `kill(-pgid, 0)`,
which delivers nothing; the plugin never signals an orphan. To end one:

1. List the group with `ps -o pid,ppid,etime,command -g <pgid>`. Confirm
   every process in it belongs to the stale job. An unbounded run shares
   its caller's group, so a still-running agent shell or tool command can
   be in it too.
2. Confirm who holds the lock itself with `lsof <slot_lock>` (for example
   `lsof <state dir>/heavy/local.slot.lock`). A survivor that called
   `setsid` has left the recorded group (`pgid` reads `empty` while the
   slot stays held), and `lsof` is the only way to find it.
3. If the whole group is the stale job, stop it with `kill -TERM -<pgid>`;
   otherwise `kill -TERM <pid>` each holder `lsof` listed. The kernel frees
   the slot when the last descriptor closes, and `heavy status` stops
   reporting the orphan.

Queue access anchors `heavy/` and its subdirectories to open directory
descriptors. Symlinked queue directories and symlinked, hard-linked, or
non-regular queue files are refused with an error naming the entry. Queue
files remain `0600` and directories `0700`. Records larger than 64 KiB are
refused. Operations inspect only the pool and grants directories they use;
snapshots inspect all pools and skip dot-names in `tickets/`. This protects
filesystem access once every binary sharing the queue on the host has been
upgraded. It does not authenticate the contents of records written by a lane.

Queue readers ignore unknown fields within a schema version, so newer
binaries can add optional fields while sharing the queue with older readers.
A change that an older reader could misinterpret must bump `schema_version`;
readers still refuse unsupported versions and validate all known fields.
Readers leave foreign records unchanged, including fields they do not know.
Already released binaries with stricter readers still need an upgrade.
See the [reader-policy table](architecture.md#damaged-state-reader-policy)
for the other stores, including stores without a schema version that need
a new file name for a breaking format change.

New tickets use no-replace rename on Linux and macOS when the filesystem
supports it. Otherwise, the destination is checked under `heavy.lock` before
rename; that mutex serializes cooperating ticket publishers, so an existing
ticket cannot be overwritten by another publisher. A hostile writer can still
forge queue contents. Holder and grant updates replace their previous records.

**Inspecting.** `multiverse heavy status [--json] [--pool local|remote]`
lists each pool's holders, FIFO waiters, and each project's held/waiting
counts and effective caps. JSON adds a `projects` array to each pool, with
`project`, `held`, `waiting`, `held_cap`, `waiting_cap`, and `grant` (null
or the active grant including per-pool extras and `expires_at`). Text also
shows the grant and expiry. When `local_min_free` is set, the local pool
also shows the floor and the current free space on the status command's
working-directory volume (`local_min_free`, `local_free`, and
`local_free_path` in JSON). When `remote_max_runtime` is set, each remote
holder (including a registered suite) shows its age against the bound (`<age>s / <bound>s`, and
`; over bound` when age has reached the bound). JSON adds
`remote_max_runtime_s` and `over_bound` on those holders. Queue snapshots create no state; expired grant
cleanup uses the queue mutex and may delete grant files. Inspection still
works under `MULTIVERSE_READ_ONLY=1` when those paths are accessible. The
`remote` pool is listed only when `build_host` is set. `--label TEXT` and `--task ID` on
`heavy run` set what these views show; the default label is the
executable plus its first argument when that argument is not a flag, and
labels are redacted before they are stored. `status --json` reports the
same queue as `fleet.heavy_slots`, adding `external` for a `host_lock`
held outside this queue; `build_host` is never emitted. Its `orphans[]`
carries an orphan's identity, `pgid`, and `pgid_alive`, but no `pid`,
`cwd`, or slot path.

### Running the heavy_suite integration tests

`crates/mv-cli/tests/heavy_suite.rs` drives the real broker binary, so its
fixtures must pass the same `heavy suite` path and location checks as a
production install. A Cargo target tree usually fails those checks: it sits
in a shared build-dir, inside a project checkout, or under group-writable
parents. Each affected test then prints
`heavy-suite integration: skipped (<reason>) <test>` and passes without
running its body. A test that runs prints `heavy-suite integration: ran
<test>`. Both lines go to stderr even without `--nocapture`.

Supervisor fixtures require `--features test-heavy-suite`. That explicit test
feature alone enables `MV_TEST_SUITE_SERVICE_QUERY`, which substitutes a
fixture-owned executable for the service-manager query. The fake reports its
parent supervisor's PID. Ordinary builds contain no such override. Never ship
or install a binary built with this feature. The worker-ancestry refusal
remains active; run positive supervisor cases on a host outside any agent
process. A negative Python 3 fixture double-forks, reparents to init, clears
its lane environment and cwd, and adds a PTY or the old host marker; both
cases must refuse service without using the fake query.

The Nexus and CI run the tests from a private fixture root:

```sh
MV_HEAVY_SUITE_FIXTURE_ROOT=$(mktemp -d ~/hs.XXXX) MV_REQUIRE_HEAVY_SUITE_INTEGRATION=1 cargo test -p mv-cli --features test-heavy-suite --test heavy_suite
```

- `MV_HEAVY_SUITE_FIXTURE_ROOT` must be an absolute, existing directory owned
  by the user running the tests, with mode `0700`. The fixtures copy the
  `multiverse` binary and the test binary into it. Its parents must not be
  group- or world-writable, and it must sit outside the system temp
  directory (`$TMPDIR`, `/tmp`, `/var/tmp`) and `~/.cargo/shared-build`.
  `mktemp -d` under your home directory meets these requirements. A root
  that fails its own owner or mode check fails the test instead of
  skipping it. Remove the root afterwards.
- With `MV_REQUIRE_HEAVY_SUITE_INTEGRATION=1`, a fixture that would skip
  fails instead and names the reason. Without it, tests skip as before, so
  lanes on shared build hosts stay green.

### Requiring test capabilities

Some tests need a host capability that a sandboxed lane may lack. Two
shared helpers probe for them, `tests/support/process_inspection.rs` and
`tests/support/non_utf8_names.rs`. When a capability is missing, the
affected test prints `skipping: <reason>` to stderr and Cargo still reports
it `ok`. In the conformance harness, a scenario with `"requires":
["process-inspection"]` prints `SKIP (process inspection unavailable)` and
exits 0 (`conformance/process_inspection.py`).

| Capability | Probe | Missing when |
|---|---|---|
| `process-inspection` | `ps -p <own pid>` succeeds | the sandbox denies `ps` (some lane sandboxes) |
| `non-utf8-names` | a file named `bad-\xff` can be created | always on macOS (APFS rejects the name) |

`MV_REQUIRE_CAPABILITIES` turns those skips into failures on runs whose
results count. Its value is a comma list of the capability names above, or
`all` for every name in the table:

- When a listed capability is missing, the Rust helper panics with
  ``<reason>: MV_REQUIRE_CAPABILITIES requires `<capability>` on this host``,
  and the conformance scenario reports `FAIL` with the same message, making
  `run_all.py` and `run_scenario.py` exit 1.
- An unknown name is an error: the Rust helper panics, and `run_all.py`
  and `run_scenario.py` exit 2 before replaying anything. A misspelled name
  therefore cannot quietly turn the check off.
- When the variable is unset or empty, missing capabilities still skip
  visibly, so lanes in restricted sandboxes stay green.
- The variable never makes a capability available, and helper unit tests
  that inject a probe result do not read it.

`all` means every listed capability, on every platform. Because macOS
cannot have `non-utf8-names`, darwin authority runs list
`process-inspection` only. CI sets `all` on the ubuntu `test` job and the
conformance replay step, and `process-inspection` on the darwin job. The
Nexus verify run on the Linux verify host must export it too:

```sh
MV_REQUIRE_CAPABILITIES=all cargo test --workspace --all-features --locked --no-fail-fast
MV_REQUIRE_CAPABILITIES=all python3 conformance/run_all.py
```

## `[docker]`: read-only Docker probes

Read-only Docker probes (`multiverse sweep`'s host Docker scan and the
critical-disk build-cache probe) never fall back to the default Docker
context. Set `[docker] context` to name the Docker context every probe
passes as `--context <name>`:

```toml
[docker]
context = "build-host"
```

| Key | Values | Default | Meaning |
|---|---|---|---|
| `context` | string; empty or whitespace-only counts as unset | unset | Docker context name passed as `--context <name>` as the first arguments to every read-only `docker` invocation (`dockerreport` and `hostdisk`). |

When `[docker]` is absent or `context` is unset or empty, Multiverse does
not spawn `docker` at all and reports
`docker: not configured ([docker] context unset)` in the same places and
with the same exit codes as an unavailable Docker daemon. A non-string
`context` or a non-table `docker` entry is a load-time config error (exit
code 3); an unknown key under `[docker]` emits a warning like other
unknown keys.

When hub tooling outside Multiverse writes a cached host report at
`.multiverse/dockerreport-cache.json`, `multiverse sweep` accepts it only
when the JSON record carries a non-empty `"context"` string equal to the
configured `[docker] context`. Any record missing `"context"` or naming a
different context is treated as a miss, and `sweep` re-probes with
`--context <name>`.

### Container names and labels

Fleet container names use `<project>-<purpose>-<prod|test|temp>[-id]`, in
lowercase. The project is its configured name in lowercase and `id`, when
present, is the task's six-hex suffix. Lane containers and Compose projects
use `<project>-<purpose>-temp-<task6>`; Nexus one-offs use
`<project>-<purpose>-temp` with no task label.

Required labels are `multiverse.owner=<project>` (project only),
`multiverse.purpose=<short lowercase words>`, and `multiverse.temp=1` for
test/temp or `0` for prod. Test/temp workloads also require
`multiverse.lifetime=<int><m|h|d>`, a positive duration covering the longest
expected run, such as `30m`, `2h`, or `1d`. `multiverse.task=<full task id>` is
optional and is set for dispatched lanes. Compose services set the same labels.

Start test/temp containers with `--rm`. Whoever starts them removes them after
success or failure. A lane's cleanup must filter on BOTH
`label=multiverse.owner=<project>` and `label=multiverse.task=<full task id>`;
owner alone matches every lane of the project. Nexus one-offs retain their
container id for cleanup. Never clean up by image, name grep, or broad prune,
and never touch production or another project's containers. Rename production
containers only at their next planned deploy. Existing `mvt-*` containers count
as temp until renamed.

Docker reports accept both these labels and legacy
`multiverse.owner=<project>/<task>` values. A project-only temp owner is a
project-level workload, not an unowned or finished lane. Workers/stop warnings
and sweep advisories report missing or malformed lifetimes, running containers
`over lifetime`, and missing purpose labels, including Compose workloads and
legacy `mvt-*` temp containers. Lifetime advice uses Docker's `CreatedAt`
time as a conservative age because `docker ps` does not provide the last start
time. No over-lifetime inference is made for stopped containers or unknown
creation times. Reports never stop or remove containers.

## `[secrets_scan]`: the merge gate

`multiverse worktrees <path> --merge <task>` refuses to merge a lane whose
commits trip a secrets scan. `[secrets_scan]` configures it (see
[`config.example.toml`](../config.example.toml) for every key and its
default, spelled out):

- `gitleaks` (default `"gitleaks"`) — a bare command resolved against
  `PATH`, or an explicit path.
- `trufflehog` (optional, unset by default) — when explicitly set, run as
  a second pass after gitleaks passes. When unset, skipped entirely.
- `required` (default `true`) — a missing or non-executable `gitleaks`, or
  a missing or non-executable `trufflehog` when `trufflehog` is explicitly
  configured, blocks the merge (exit code 3, with an install hint) rather
  than letting an unscanned lane land silently; `false` only warns and
  lets the merge proceed.
- `allowlist` (default `".gitleaks.toml"`) — a path relative to the
  project being merged (not to `config.toml`). Always read from the trunk
  commit being merged into, never from the lane or from uncommitted files in
  the checkout. If that commit has no such file, scan with the built-in rules
  and no `--config` argument. Inline `gitleaks:allow` comments are ignored
  (`--ignore-gitleaks-allow`).

When an allowlist exists, the gate parses it as TOML and passes a generated
config to Gitleaks. This config always sets `[extend] useDefault = true`
and imports only the global `[allowlist]` or `[[allowlists]]` tables,
including paths, regexes, stopwords, commits, and other table fields.
When both spellings occur, their tables are combined under `[[allowlists]]`
because Gitleaks rejects both together. Repository `[[rules]]` entries are
dropped with a warning naming each entry. Other settings, including
`extend.path` and `extend.disabledRules`, are discarded. The config is
written atomically at mode `0600` inside a private temporary directory and
removed after the scan, including on failure. Malformed TOML or invalid
allowlist table shapes refuse the merge (exit 1), even with `required = false`.
Gitleaks validates the remaining allowlist fields when it loads the config;
a scanner error also refuses the merge.

Merge output names the allowlist source (`none` or `trunk`)
and whether the lane changed the file relative to its merge base with trunk.
A lane addition, edit, or deletion emits a warning asking for review of the
scan policy change. This information also appears in secrets-scan refusal
messages. A lane's change never affects its own scan; it takes effect once
merged.
Environment configs and Gitleaks' implicit checkout config cannot replace
the gate's built-in rules, including when no allowlist was selected.

The gate scans every commit in `<trunk>..<lane>`. The lane tip is resolved
once; that commit is scanned and merged. The merge is refused if HEAD or the
lane branch moves during the scan. A secret removed in a later lane commit
remains in the history that merging pushes, so scanning only the final diff
would miss it. The repository pins Gitleaks 8.30.1; its
[configuration documentation](https://github.com/gitleaks/gitleaks/blob/v8.30.1/README.md#configuration)
confirms that a custom config replaces built-in rules unless it extends them.

A finding refuses the merge (exit code 1) and writes the triggering
tool's output to `.multiverse/evidence/<task>-secrets.txt` in the
project; nothing is merged. `gitleaks` is run with its own `--redact`
flag, so its output is already redacted before Multiverse ever sees it.
TruffleHog has no verified-offline equivalent of `--redact`, so Multiverse
instead runs it with `--json` and strips the raw-secret fields
(`Raw`/`RawV2`/`Redacted`) from its own output before writing it, then
passes the result through `mv-core::redact` (see [Redaction](#redaction)
below) as a second pass. `multiverse check` reports when `[secrets_scan]`
is required and `gitleaks` cannot be found.

## Merge gate: outcome and ignored files

Apart from the secrets scan, `worktrees --merge <task>` checks two more
things before it lands a lane:

- **Outcome.** `<task>` can be the lane's own task id or the id of any
  `dispatch --into` round that adopted the lane. In both cases the lane's
  own branch, `multiverse/<lane>`, is what merges. The gate looks at every
  task that has owned the lane and takes the newest outcome the
  project's `routing.log` records for them. That includes
  `tasks --supersede` corrections, but only when the correction targets
  that newest outcome line. The merge goes ahead only if that outcome is
  `done` and the task has a non-empty `result.md`. The status file is a
  fallback, used only when the newest round has no recorded outcome yet
  or the log names no owner. `tasks --supersede --status done --yes` also
  rewrites the task's status file inside its worktree (when the worktree
  still exists), so the file matches the corrected record.
- **Ignored files.** The merge refuses on a gitignored file in the lane
  unless that file is regenerable. The built-in list is `.multiverse/`,
  `*.pyc`, any `target/`, `__pycache__/`, `node_modules/`,
  `prisma/generated/` or `*.egg-info/` directory, and root-level `bin/`,
  `.venv/` and `.pytest_cache/`. If a project's `lane_setup` produces
  other ignored output, declare it in the project's own
  `.multiverse/roster.toml`:

  ```toml
  [lane_setup]
  regenerable = ["src/generated/", "*.tsbuildinfo"]
  ```

  Entries follow gitignore rules: a trailing `/` matches only a directory;
  a pattern with a leading or inner `/` is anchored at the repository root;
  a single-component pattern matches at any depth; `*` and `?` match
  within one path component. An entry that is empty, contains a `..`
  component or contains a control character, an unknown key in
  `[lane_setup]`, or a non-list value is a load error (exit code 3). For
  any other ignored file, the refusal names the path and shows the
  `regenerable` entry that would declare it. `--prune --yes` uses the same
  list, discards matching ignored output without rescuing it, and names it as
  `skipped (regenerable) <path>` after removing a lane. Tracked changes,
  unmerged work, and live occupants and processes still prevent removal.
  Other ignored files go with the lane, so the
  [plan](#prune-plans-first) names them.

## Prune plans first

`multiverse worktrees <path> --prune` is a plan. It changes nothing, exactly
like `--prune --dry-run`, and its last line is the command that does it, with
the same `--lane`, `--deep` and `--force`. Only `--yes` removes anything.
`--force` alone is a plan too, and `--dry-run` wins over `--yes`.

The plan gives each lane the verdict the `--yes` run gives it. `--yes` also
confirms the ignored files that go with a lane, and the plan names them:
`would delete N ignored path(s): <the first five>`. A folder that is ignored
as a whole counts as one path. Paths that neither the built-in list nor
`[lane_setup] regenerable` covers come first, because they may exist nowhere
else. The lane's `.multiverse/` is not in that list: it is
[kept](#quarantined-lane-state).

## Git repositories inside a lane's state

`worktrees --prune --yes` removes a lane only after it has copied the lane's
`.multiverse/` to the project's. That copy leaves out folders such as `target`
and `input`, also inside a clone an agent made there. So prune first looks for
git repositories in the lane's `.multiverse/`: a folder with a `.git` folder or
file, a bare repository, and a submodule's own git directory. The lane is kept
while one of them holds:

- an uncommitted or untracked file (an ignored file does not count);
- a stash;
- a commit that a ref or `HEAD` reaches and no remote-tracking branch does.
  Without a remote, every commit counts, unless a ref of the project reaches
  them all.

The reason names the repository and what it holds, for example `kept — git
repository <path> holds 2 commit(s) on no remote-tracking branch; push or move
it first`. The plan says the same, and neither `--yes` nor `--force`
overrides it. Push the work, or move the repository out of the lane.

A repository git cannot read, one of another user, and a folder prune cannot
look into keep the lane too. A mirror clone (`git clone --bare` or `--mirror`)
has no remote-tracking branches, so it always counts as holding work. A
worktree of the project itself shares the project's refs and stash, so a stash
there counts, and so does any unpushed branch once the project has a remote;
remove it with `git worktree remove`.

Reading one is harmless (`nested_work` in `crates/mv-state/src/worktrees.rs`):
it runs no hook, filter or fsmonitor that the repository configures, fetches
nothing and takes no optional lock.

`--deep` uses the same check before it deletes anything from an old task
folder or from scratch, and prints `deep kept <path> — <reason>`.

## Quarantined lane state

When `worktrees --prune --yes` removes a lane, it moves the lane's whole
`.multiverse/` to `.multiverse/worktree-state/<task-id>-<nonce>/` in the
project, so a late write is not lost. Everything else the lane has there is
copied to the project's `.multiverse/` first; the line `N artifact(s) are saved
to .multiverse first` counts the files the project does not have yet.

- **Dropped at once:** the caches rescue skips. These are directories named
  `venv`, `.venv`, `__pycache__`, `node_modules`, `.pytest_cache`, `target`
  or `*.egg-info` at any depth under `tasks/<id>/`, except inside a nested
  `input/` or `worktrees/`. A symlink with one of those names is removed as
  a link; its target is not touched. This does not need `--deep`. The list
  is built in: `[lane_setup] regenerable` does not extend
  it. Do not keep a report or other evidence in a directory with one of
  these names, because rescue does not copy it either. Nothing inside a git
  repository is dropped, and a cache with a repository in it stays whole.
- **Kept:** every other file, including a regular file with one of those
  names. `--prune --deep --yes` removes the copy once everything in it is
  saved in the project's `.multiverse/`, or 14 days after its newest write
  if rescuing it conflicts with nothing. A conflicting copy stays.
- **Kept past the 14 days:** a copy with a git repository that holds work (see
  [above](#git-repositories-inside-a-lanes-state)), and one with a file that
  rescue never copies because it is named `input` or `worktrees` or is in a
  folder of that name. The second goes once the project's `.multiverse/` has
  the same file at the same path. `--deep` names what holds the copy. Files
  staged with `dispatch --input` are in `inputs/`, which rescue copies, so they
  hold nothing. Neither does a `.gitignore`, which every lane has, or a cache.

If a cache cannot be removed, prune prints a warning naming the copy and
the cache stays with it. Copies made by an earlier version keep their
caches until `--deep` removes the whole copy.

`--prune --lane <task-id>` (repeatable) looks at only the named lanes. Every
guard still applies: a lane that is unmerged, dirty or occupied is kept with
the same reason, and the exit code is still 0. If one id has no worktree
here, prune names it, removes nothing and exits 1. Steps that cover the whole
project do not run:

- **`--deep`:** only the named lanes' copies are considered, by the rules
  above. Old task files, scratch and failed-to-start evidence stay, also
  those of the named lanes. A copy of a lane that is already gone needs a
  `--prune --deep --yes` without `--lane`, since its id has no worktree to name.
- **Orphaned branches and orphaned build-dirs:** not looked at. A named
  lane's own branch and build-dir are handled as in any prune.
- **Folder-trust entries:** only those of the lanes this run removed or
  archived go. The entry of any other lane that is gone stays for the next
  `--prune --yes` without `--lane`.

## Merge commit, fast-forward, and the merged-tip ref

`worktrees --merge` lands a lane with a subject that names only the
lane's own task id: `Merge lane <task-id>`. It never puts the
`multiverse/` branch name in the message (git's default
`Merge branch 'multiverse/<task-id>'` is a private term some
project pre-push hooks refuse). `--merge` does not set or override
`user.name` / `user.email` and does not pass `-c user.*`; git uses the
repo's own identity (repo-local, then global).

The default landing is `git merge --no-ff` with that subject. Per
project, `[projects.<name>] merge` selects the strategy:

- `"no-ff"` (default) — always a no-ff merge with `Merge lane <task-id>`.
- `"ff"` — if the lane branch is a descendant of the current `HEAD`,
  `git merge --ff-only <branch>` (no merge commit; `HEAD` becomes the
  lane tip). Otherwise the same no-ff merge as `"no-ff"`.
- Any other value is a load-time config error (exit code 3).

The `--merge` output's printed sha is the new `HEAD` in both modes.

Every successful merge, ff or no-ff, records the landed lane tip at
`refs/multiverse/merged/<task-id>` (the lane's own id, and also the
adopted id when `--merge` was given a `dispatch --into` round). After
`--prune` deletes the lane branch, `review-policy --lane` recovers the
tip from that ref first, then from a merge commit whose subject is
either `Merge lane <task-id>` or the older `Merge branch
'multiverse/<task-id>'` form, then from a `Task: <task-id>` trailer.

## Board colour

`multiverse board` emits ANSI SGR color only when the terminal is
confirmed. A Herdr pane is treated like any other terminal: it passes
SGR through and exports `TERM=xterm-256color` / `COLORTERM=truecolor`,
so the board is colored there by default. `board --watch` draws through
ratatui, which does not interpret ANSI, so the watch view converts each
SGR sequence into a cell style rather than drawing it. (An earlier
build passed the raw sequences straight to ratatui, which dropped the
ESC byte and drew fragments like `[92m` / `[0m` as text; that was the
watch renderer, not Herdr.)

Color stays **off** unless every one of these is true:

- stdout is a tty
- `TERM` is unset or is not `dumb`
- the terminal names color support: a non-empty `COLORTERM`, or `TERM`
  containing `color`, `256`, or `xterm` (matched case-insensitively)

`--no-color` and a non-empty `NO_COLOR` always suppress color, including
when the terminal is confirmed and when `--color always` is passed.
`--color {always,auto,never}` (default `auto`) is the board flag:
`always` forces color on even when stdout is not a tty or the terminal
is unconfirmed; `never` is the same as `--no-color`. `--no-color` wins if
both are passed. `[board].color` is a boolean (default `false`); `true`
is the config equivalent of `--color always`, for a fleet that wants
color in the dashboard / home board tabs Herdr starts. A non-boolean
value such as `"always"` is a load-time type error.

The home `board` tab (and its `board`-named pane) and per-project dashboard
tab that `multiverse start` opens do **not** pass `--color` or `--no-color` on
the pane-run script; the board process applies the rules above itself, so an
operator can opt in with `--color always` or `[board].color = true` without
the launch argv fighting them. On a tty (`TERM != dumb`), one-shot `board`
clears the screen (`ESC[2J ESC[H`) before drawing and derives `--limit auto`
height from the real window rows (`TIOCGWINSZ`) on every run so repeated runs
never stack or overflow the pane. For the `multiverse` hub, `start` runs
`board --all --read-only` once by default; pass `--dashboard` or set
`[board].dashboard_tab = true` / `["multiverse"]` to pass `--watch` inside the
shell-backed `board` pane (so pressing `q` returns to the shell rather than
closing the tab, and a stale tab record whose pane is gone is detected and
reopened on the next `start`).

The plugin `dashboard` pane opened by `multiverse-dashboard` prints the board
once and leaves an interactive shell prompt, also after a report failure.
It does not auto-refresh. Explicit `board --watch` uses an alternate screen;
`q`, Esc and Ctrl-C return promptly even while a refresh is blocked. SIGINT,
SIGTERM and SIGHUP restore cooked input, the primary screen and the cursor
before exiting with status 128 plus the signal number (130, 143 and 129).
Errors and panics also restore the terminal. Frame collection runs on an
owned background thread; quitting does not join a blocked refresh.

## Roster files

Accounts and roles both live in `config.toml` — there is no separate
fleet-wide roster file. The one `roster.toml` the loader reads is
per-project: **`<project>/.multiverse/roster.toml`**, inside the
project's own repository, naming chain overrides (`[chains]`) and,
optionally, the merge gate's `[lane_setup] regenerable` list (see
[Merge gate: outcome and ignored files](#merge-gate-outcome-and-ignored-files)).
An override
replaces the named role's chain entirely; roles the file does not
mention keep the chain from `config.toml`. Dispatch names
`.multiverse/roster.toml` and says it overrides `config.toml` in the card's
`chain` row, the routing log's `reason`, and chain-exhausted refusals when
that role has a local override. An unknown top-level table
there is a hard error, not a warning or a silently ignored key. A
worker chain may not name an `interactive = true` account unless
`lend_interactive_to_workers` is true; the Nexus chain may.

A fallback never leaves a role's chain, so a vendor taken out of
`[projects.<name>.chains]` in `config.toml` still gets that role's work where
the project's roster lists it. `doctor` prints a `warning:` line for each
such project, role and vendor (the seat's `kind`), naming the seats and both
files to edit. It is a warning only: the exit code and the issue count do not
change. A role the roster does not name, or one with no seats in
`config.toml`, is not compared.

A retired role key in a roster's `[chains]` (for example `fixer = [...]`)
blocks that project only; the rest of the fleet loads and works as usual.
While a project is blocked, none of its roster is applied, and:

- `check` prints `project "<name>" is blocked: <roster path>: ...` with the
  key and the migration command, leaves out that project's `chains:` rows,
  and exits 3.
- `dispatch` and `council` (with `--dry-run` or `--yes`) refuse the project
  with the same message and exit 3. Its queued tickets stay queued with that
  reason.
- `board` adds a line above the board when the project is in view:
  ``<name>: blocked: roster.toml: retired role key "<key>"; run `multiverse check` ``.
- `worktrees --merge` and `worktrees --prune` refuse that project, because
  they read the same file for `[lane_setup] regenerable`.
- `doctor` still reports that the fleet config parses, then names each
  blocked project and exits 1.
- `start` and `up` print a skip line for that project (with the migrate
  command) and leave its Nexus unopened; other requested projects still
  start. Naming the blocked project explicitly still skips it.
- `new` on an already registered blocked project prints the same refusal and
  migrate command, leaves its Nexus unopened, and exits 3.
- `sweep --tick` does not resume a blocked quota-parked project. It reports
  the same refusal on that project's line and leaves the park in place, so a
  later tick can resume it after the migration. Other parked projects still
  resume.

Run `multiverse config migrate` to fix it (see [Migrations](#migrations)).
Every other roster error, such as malformed TOML, an unknown table or
role, an empty chain or an unknown account, still refuses the whole
config.

`config.toml`'s own `[accounts.<name>]` / `[roles.<key>]` split (above)
is what lets two roles safely share or avoid sharing the same
underlying vendor account; a project's `roster.toml` only overrides
which accounts a role's chain draws from, per project.

## Environment variables

| Variable | Purpose | Used by |
|---|---|---|
| `HERDR_PLUGIN_CONFIG_DIR` | Herdr-provided directory for `config.toml`; dispatch and council export the parent of their resolved config file on both launch routes | `mv_engine::plugin`; `RealDispatchStore::prepare` / `render_card` |
| `HERDR_PLUGIN_STATE_DIR` | Herdr-provided directory for runtime state; dispatch and council export their resolved fleet state directory on both launch routes | `mv_engine::plugin`; `RealDispatchStore::prepare` / `render_card` |
| `HERDR_PLUGIN_ROOT` | Root of the installed plugin checkout (binary, scripts) | prompt/template resolution |
| `MULTIVERSE_CONFIG` | Absolute config-file path. Plugin command sets it from `$HERDR_PLUGIN_CONFIG_DIR/config.toml`; `dispatch`/`council` set it on every worker or council pane to the dispatcher's already-resolved path, so a worker's own `multiverse` uses the dispatcher's config. Direct `bin/multiverse` invocations also use it as a development/testing override. | plugin command; `RealDispatchStore::prepare` / `render_card`; `mv_config::load::resolve_config_path_from_env` |
| `MULTIVERSE_STATE_DIR` | Absolute fleet state directory. Plugin command sets it from `$HERDR_PLUGIN_STATE_DIR`; `dispatch`/`council` set it on every worker or council pane to the dispatcher's already-resolved state dir, so a worker's own `multiverse` uses the dispatcher's state. Direct `bin/multiverse` invocations also use it as a development/testing override. | plugin command; `RealDispatchStore::prepare` / `render_card`; `mv_config::load::config_state_dir_from_env` |
| `MULTIVERSE_INVOCATION` | The command a pane uses to re-invoke Multiverse; set by the start action | plugin command, Nexus seed renderer |
| `MULTIVERSE_READ_ONLY` | Set on every plugin action except `start` and `import-python`. When `1`, `board` skips reconciliation, `claude-token-scan-cache.tsv` writes (still reading the cache if present), and Codex gauge recording; `sweep --tick` skips live `grok` probes; `status --write` is refused with exit 1 before refreshing usage providers or writing `status.json`; `check` skips its newer-release lookup; `web` only shows the cards; `heavy run` still joins the FIFO queue | plugin command; `board`; `accounts`; `tasks`; `workers`; `sweep`; `timer`; `status`; `check`; `web`; `heavy` |
| `MULTIVERSE_ALLOW_TEMP_PROJECTS` | `1` lets `start` run when every configured project is under a temporary directory; only test and rehearsal sandboxes set it. `check` also skips its newer-release lookup when it is `1` | `start`; `check`; test harnesses |
| `MULTIVERSE_PROMPTS_DIR` | Override embedded `prompts/` | `mv-engine::prompts` |
| `MULTIVERSE_TEMPLATES_DIR` | Override embedded `templates/` | `mv-engine::prompts` |
| `MULTIVERSE_DIRECTIVES` | Override the fleet directives directory | `mv-engine::directives` |
| `MULTIVERSE_TASK_ID` | Full task id of a dispatched lane. `dispatch` and `council` set it on every worker or council pane, for every vendor: a first round, `--into`, `--from-revise`, a drained queue ticket, and the fresh pane after an agent that never started. It is that round's own id and replaces an inherited value, so a lane never has to export it. A `scratch open` pane and a Nexus pane do not get it, and the `dispatch --dry-run` preview does not list it. `activity inbox` does not advance the cursor when it is set, `backlog add` uses it as the card's source when `--source` is missing, `heavy` treats its holder as a lane, and `web` only shows the cards when it is set; `scratch` ignores it | set by `mv-engine::runner` (`prepare_lane`, passed to Herdr by `create_pane`); `activity inbox`; `backlog add`; `heavy`; `web`; the docker skill |
| `MULTIVERSE_PROJECT` | Configured project name of a dispatched lane, exported beside `MULTIVERSE_TASK_ID` | set by `mv-engine::runner`; `heavy run` reads it to apply that project's `lane_remote`. The lane's `ssh` wrapper does not: dispatch writes the setting into it |
| `HERDR_BIN_PATH` | Override the `herdr` binary Multiverse shells out to | `mv-herdr`; tests and conformance against `fake-herdr` |
| `MULTIVERSE_ANTIGRAVITY_USAGE` | Absolute path to Home's Antigravity usage file. Unset or empty keeps `<fleet state dir>/home/.multiverse/seat-usage/antigravity.json` | `mv-engine::usage::antigravity_usage_path`; `accounts usage` / board / dispatch selector |
| `MULTIVERSE_GROK_USAGE` | Absolute path to Home's Grok usage file when the account does not set `usage_file`. Unset or empty keeps `<fleet state dir>/home/.multiverse/seat-usage/grok.json` | `mv-engine::usage::grok_usage_path`; `accounts` / `accounts usage` / board / `sweep` |
| `MULTIVERSE_GROK_BIN` | Override the `grok` binary used for write-path `grok usage --json` probes (`sweep --tick` when not halted and without `MULTIVERSE_READ_ONLY=1`); read paths, including `accounts usage`, never spawn it | `mv-engine::usage::read_grok_usage_raw` |
| `MV_FAKE_HERDR_STATE` | Disposable JSON path for `fake-herdr` mutations | `fake-herdr` |

## Shared cargo build-dir

This repository's `.cargo/config.toml` sets
`[build] build-dir = "{cargo-cache-home}/shared-build/{workspace-path-hash}"`.
Cargo expands `{workspace-path-hash}` from the workspace's manifest path,
so each lane worktree builds into its own hash dir under one shared root
instead of reusing another lane's artifacts. `CARGO_BUILD_BUILD_DIR`
overrides it with the same precedence as any other `[build]` key.

`worktrees --prune` (Rust-only) reclaims these hash dirs, but only when the
active template contains `{workspace-path-hash}`; without it nothing under
the root counts as a per-lane cache.

- **Per lane:** a finished lane's hash dir is computed from its own path,
  then freed only when that dir's dep-info names the lane. The shared root
  and the main checkout's own hash dir are never freed. A lane in the
  routing log whose worktree is gone has its computed hash dir freed only
  when the dir's evidence names nothing outside that lane.
- **Orphan sweep:** any other hash dir under the shared root is freed only
  when every workspace its evidence names is gone. It is kept if it names
  any live workspace or was not read in full.
- **Authorization:** caches are freed only with `--yes`. A
  [plan](#prune-plans-first) only reports `would free`.
- **Output:** `freed`/`would free build-dir (N bytes)` under a lane, or
  `kept build-dir — <reason>` / `build-dir unresolved — <reason>`. The
  orphan sweep prints `cargo shared-build <dir>` followed by the same
  freed / would-free line, or `kept build-dir — <reason>` when a delete
  failed (`crates/mv-cli/src/commands/worktrees.rs`).

The full rules are in the `--prune` row of
[`docs/parity.md`](parity.md#worktrees).

## Codex lane isolation

Every dispatched or council Codex seat launches with
`-c default_permissions="fleet"` and defines that `fleet` permission
profile on the same command line (`apply_codex_worktree_permissions` in
`crates/mv-engine/src/runner/access.rs` always emits
`permissions.fleet.extends=":workspace"` even when the filesystem table
cannot be built), so no `~/.codex/config.toml` setting is needed or
consulted for it:

- `permissions.fleet.extends=":workspace"` — reads anywhere, writes to the
  workspace root (`-C <worktree>`) and temp directories.
- `permissions.fleet.filesystem={...}` — `write` on the worktree, the
  shared git objects and the lane's own gitdir, `~/.docker/buildx`,
  Go's hardcoded caches `$HOME/Library/Caches/go-build` and
  `$HOME/go/pkg/mod`, and Cargo's shared build cache
  `$CARGO_HOME/shared-build` (or `$HOME/.cargo/shared-build` when
  `CARGO_HOME` is unset or empty, without granting the rest of Cargo home)
  (`crates/mv-engine/src/codex_worktree_permissions.rs`);
  `deny` on every entry *beside* the path from the project's parent
  directory down to the worktree — sibling projects, the main checkout's
  own files and `.multiverse` state, and other lanes' worktrees — written
  as complement globs that match every name at that level except the
  path's next component and the names kept there.
- The common gitdir (`.git` in the main checkout) is `read`. A writer
  lane gets `write` only on shared `objects`, its private gitdir
  (`.git/worktrees/<id>`), its own loose branch ref
  `refs/heads/multiverse/<task-id>` and reflog (including their `.lock`
  files), and the shared `packed-refs` and `packed-refs.lock` transaction
  files needed by Git rebase. The ref and `packed-refs` grants require a
  `refs/heads/multiverse/*` branch to be checked out at launch; a reader
  or a lane on a different or detached HEAD gets no shared ref writes.
  Complement globs deny descendants of each granted Git file so a lane
  cannot replace it with a directory of additional branches. Other loose
  branches, tags, and the main checkout's HEAD/index/reflog stay readable
  and cannot be rewritten; granting `packed-refs`/`packed-refs.lock`
  necessarily allows rewriting the shared packed-ref database because
  filesystem permissions cannot limit individual refs inside that file.
  The common gitdir's `config`, `config.worktree`, `info`, and `modules`,
  and the lane gitdir's `config.worktree`, stay `read`. `.git/hooks` is
  always denied, so a lane cannot plant a hook that later runs
  unsandboxed. Other lanes' gitdirs that exist at launch are denied
  outright; later gitdirs inherit the common gitdir's `read` boundary.
- For a writer lane, `write` on the project's `.multiverse` directory
  itself, so the lane-side commands its brief names keep working:
  `multiverse activity update` and `activity inbox --peek` append to
  `routing.log` under `routing.log.lock`, maintain the
  `routing.log.index.fp` fingerprint and rewrite `activity.lastseen`, and
  `multiverse scratch open|read|close` takes the same lock. Those entries,
  a `routing.log.index` from an earlier version, and the `.tmp*` temp files
  the sidecars are replaced through, are left undenied; `worktrees`, `activity.cursor` (a
  lane may read the Nexus's inbox cursor but never advance it), and
  `roster.toml` (every `multiverse` call's config load reads it) are
  narrowed back to `read`, and every other name there — `tasks` (other
  tasks), `briefs`, `inputs`, `evidence`, `rescued`, `worktree-state`,
  the Nexus seed, `PASSDOWN.md`, and anything created later — is
  `deny`, which also refuses creating, renaming, or deleting it. The
  project's `.venv` is `read`. The lane's own
  `result.md` and `status` live in `<worktree>/.multiverse/tasks/<task>`,
  inside the worktree's own grant. Directory-level `write` is needed
  because the lock path sets the directory's mode and the sidecars are
  replaced through a temp file beside them.
- For a reader dispatch (no worktree), `write` on `.multiverse` (the
  lock `chmod` and sidecar temp files), `.multiverse/tasks/<task-id>`,
  and the lane-state files (`routing.log` and its lock/index,
  `activity.lastseen`); `read` on every other existing child of
  `.multiverse` and of the project. `:workspace` already writes the
  project cwd, and a same-path `read` loses to that `write`, so the
  project root is not listed; the child `read` entries are the
  carve-out that stops a rewrite of `PASSDOWN.md`, other tasks, briefs,
  or the checkout. The task directory stays writable as a child `write`
  under `tasks` `read`. That seat can still write its own
  `result.md`/`status` and append to the routing log. Only the code
  root gets complement globs for a reader; a new child of the project or
  its `.multiverse` created after launch stays writable to it.
- Every Codex lane, reader included, gets `write` on exactly
  `<state dir>/heavy/` so `heavy run` can join the FIFO queue. The
  rest of the fleet state directory is not granted.
- For cross-project worker mail to Home (`[projects.multiverse]`, resolved
  through `mv-config` including its pathless default), a lane in another
  project gets `write` only on `<hub>/.multiverse/mail` and its mail files
  (`routing.log`, `routing.log.lock`, `routing.log.index`,
  `routing.log.index.fp`, and `.tmp*` staging files inside `mail/`). The
  hub's `.multiverse` directory itself stays `read` (no directory-level
  `write` there; the `0700` lock-directory `chmod` applies to `mail/`),
  and complement globs deny every other existing or future entry directly
  under `<hub>/.multiverse` — including fleet-control tune scripts, trust
  helpers, the HEAVY queue, legacy `routing.log`, and other hub state — as
  well as non-mail names inside `mail/`. A hub equal to the project or an
  unresolved hub adds no extra grant.

Git rebase and ref transactions in a Codex writer lane can lock
`.git/packed-refs` through the shared `packed-refs`/`packed-refs.lock`
grants above, while loose remote-tracking refs and tags remain read-only.
A `git fetch` inside a lane still must omit a destination refspec
(`git fetch --no-tags --refmap= <remote> <branch>` writes only the
private `FETCH_HEAD` and shared `objects`).

A profile with a `deny` entry is the only Codex setting that restricts
reads: Codex's macOS Seatbelt policy then drops its blanket read allow, so
a denied path is unreadable to every command the agent runs. The parent
directories themselves stay readable (git needs them to resolve the
worktree's real path), so a lane can list sibling names but not open
them. Seatbelt checks a glob deny when a path is accessed, so an entry
created after launch — a later lane's worktree, a new sibling project, a
new file under the project's `.multiverse` — is denied too. A level whose
path or kept names use a character outside `[A-Za-z0-9._-]` cannot be
written as a glob; that level falls back to listing the entries that
exist at launch, and anything created there afterwards stays readable.
Ancestors of `$HOME` are never covered. A project sitting directly in
`$HOME` does deny its HOME-level siblings (`~/other-project`, `~/.ssh`)
except the toolchain directories the builder already names (`~/.cargo`,
`~/.rustup`, `~/.codex`, and the ancestors of the HOME-relative write
grants) and the fleet's own `~/.config` and `~/.local`. If `$HOME` does
not resolve, those HOME-relative grants are omitted rather than
rewritten under `/`. Sibling names that contain C0 control characters
are escaped in the table so a planted newline cannot drop the
filesystem map. A `roster.toml` the process may not read is treated as
absent, so a denied sibling project's roster does not break a lane's
config load. The profile is never combined with
`--sandbox`/`sandbox_mode`, which cannot deny reads. The builder is
`crates/mv-engine/src/codex_worktree_permissions.rs`.

## Reader sandbox (macOS)

A Critic or Scout runs in the shared checkout. The vendors' path rules do
not stop every shell write there: `D=README; echo x > $D.md` gets past
Claude's. With this switch on, macOS itself refuses the write:

```toml
[projects.example]
reader_sandbox = true   # default false
```

Dispatch then runs the whole vendor process, and every shell it starts,
under `/usr/bin/sandbox-exec`
(`crates/mv-engine/src/runner/reader_sandbox.rs`). Other roles, Council
seats included, are not affected. Inside the sandbox every file can be read,
subject to the usual permissions, but only these can be written:

- the project's `.multiverse/`; the rest of the project, `.git` included,
  is read-only
- the seat's own config directory and, for Claude, `~/.cache/claude`,
  `~/.local/state/claude` and `~/Library/Caches/claude-cli-nodejs`; for
  Antigravity, `~/.gemini`
- `/tmp`, `/var/tmp`, the per-user temp and cache directories under
  `/var/folders`, and `/dev`
- `<state dir>/heavy` and the hub's `.multiverse/mail`, for lane-side
  `multiverse` commands

A symlink is judged by the file it leads to, so one inside `.multiverse/`
does not open a file elsewhere. A seat directory that is itself a link
works; a link inside it to somewhere else is read-only.

**It never falls back to an unsandboxed launch.** Dispatch first applies
the profile to a harmless command. The launch is refused with an error
starting `reader_sandbox is on for this project`, before any pane opens,
when:

- `sandbox-exec` is missing or cannot apply the profile, which includes a
  dispatch run from inside another sandbox
- the host is not macOS; there is no Linux backend yet
- the seat is a Codex seat. Codex sandboxes each of its own commands, and
  macOS does not allow one sandbox inside another. Dispatch does not skip
  to the next seat in the chain, so put a seat of another vendor first in
  the project's `critic` and `scout` chains
- the project is on a case-sensitive volume. macOS ignores case in sandbox
  rules even there, so a `.Multiverse` created next to `.multiverse` at any
  time would be writable
- the project holds another spelling of `.multiverse`, such as
  `.Multiverse`
- the seat's config directory is inside the project but outside
  `.multiverse/`, or contains the whole home directory

With a sandboxed seat, dispatch always uses `launch.sh`. The pane sources
`reader-launch.sh` from the lane guard directory in fleet state, which the
sandbox cannot write; it starts a new interactive `$SHELL` inside the
sandbox, which reads the usual startup files and then sources `launch.sh`.

Limits:

- All of `.multiverse/` is writable, including other lanes' checkouts in
  `.multiverse/worktrees/`. Only the vendors' path rules protect those.
- `~/Library/Keychains` is read-only, because it holds more than the seat's
  login. A Claude login that is refreshed inside the sandbox may not be
  saved.
- Commits, in-tree builds and vendor self-updates fail inside it. So do
  setuid programs such as `ps`, which macOS does not run in a sandbox.
- It limits file writes only. A process outside the sandbox that acts on
  the lane's request, such as Herdr or the Docker daemon, is not covered,
  and neither is the network.
- On a volume that ignores case, a file or directory can still be renamed
  to another spelling of its own name. Its contents cannot be changed.
- Apple marks `sandbox-exec` as deprecated. If a macOS release removes it,
  these launches are refused until the switch is turned off.

## Lane Herdr executable

Lane-side commands still need Herdr: backlog resolves caller identity, activity
can contact Nexus panes, and scratch opens, reads and closes panes. Before
creating a pane, dispatch replaces the lane's `HERDR_BIN_PATH` with
`<fleet-state>/lane-guard/<project-key>/tasks/<task>/guard-bin/herdr-proxy`.
This POSIX `sh` wrapper has mode `0555` and forwards arguments and the exit
status to dispatch's original Herdr command. A redirect to `$HERDR_BIN_PATH`
fails with a permission error instead of overwriting the installed binary.

The wrapper uses the existing guard directory outside the worktree, where
Codex's fleet permissions allow reads and execution but no writes. Dispatch
refuses a guard inside the worktree. Both launch routes export the proxy path;
`launch.sh` carries no original Herdr path. The shell startup hooks set it
again only when `HERDR_BIN_PATH` is unset or empty, or names the Herdr that the
proxy starts, which is what a user's startup file that exports it does. Any
other value, such as a test's fake Herdr, stays.
Worktree cleanup removes the proxy with the other guard files. As with the
service-manager guards below, an unsandboxed process running as the same OS
user can deliberately change permissions or replace files. Tests must create
their own fake executable inside the worktree and point `HERDR_BIN_PATH` at it.

## Lane build host guard

With `[heavy] build_host` set, dispatch writes three more POSIX `sh` wrappers
into the lane's guard directory: `ssh`, `scp` and `sftp`, mode `0555`, through
the same no-follow writer. They apply the `lane_remote` setting of the lane's
own project, from the same lookup as `heavy run`. **They stop accidents. They
are not a security boundary.** Without a `build_host` they are written only
when some project lists [production hosts](#lane-production-host-guard), whose
rule they apply first.

| `lane_remote` | A connection to the build host |
|---|---|
| `allow` (default) | goes through, after one warning on stderr naming the task |
| `refuse` | is refused before anything is sent: exit 2 and one message that names the setting and says to list the check as owed in result.md |

- **What counts as the build host.** Dispatch runs one local `ssh -G
  <build_host>` when it starts the lane and records the host name and port.
  The wrapper runs `ssh -G` with the caller's own arguments and compares both,
  so another alias, `user@`, `-l`, `-p`, `-o HostName=`, `ssh://` and `-J` are
  covered. The user is never compared, because `build_host` cannot name one.
  Another port on the same machine is another host. A jump (`-J`,
  `ProxyJump`) through the build host counts too, when it is written as
  `build_host` or as the recorded host name.
- **Everything else is untouched**: arguments, input, output, exit code and
  signals. The cost is one local `ssh -G` per call. `ssh -G`, `-V` and `-Q`
  pass, and so does a call whose `ssh -G` fails.
- **`scp` and `sftp`** have `/usr/bin/ssh` built in, so their wrappers add
  `-S <guard>/ssh`. A caller's own `-S` still wins. `rsync` and `git` find the
  `ssh` wrapper through `PATH`. After a refusal these tools print a line of
  their own and exit with their own code: `scp` and `sftp` with 255.
- **Real programs.** Each wrapper holds the absolute path that dispatch found
  on its own `PATH` outside every guard directory, or `/usr/bin/<name>`. It
  never searches `PATH`. If the file is missing, it says so and exits 127.
- **`heavy run`** decides for itself. What an allowed remote run starts carries
  `MULTIVERSE_HEAVY_HOST`, and the wrapper then passes without a second
  warning. A local run removes that variable, so its `ssh` calls are checked.
- **Deny rules.** Only with `refuse`, Claude and Grok lanes also get
  `Bash(<path>)` and `Bash(<path> *)` denies for `/usr/bin/ssh`,
  `/usr/bin/scp` and `/usr/bin/sftp`. A rule cannot see the destination, so
  these paths are denied for every host. Use the programs by name.
- The setting is fixed when a lane starts. After a change, running lanes keep
  the old wrapper, while `heavy run` reads the new value at once.
- The Nexus's own shell, the timer and the hub never get the wrappers.

What gets round it:

- a direct `/usr/bin/ssh`, `/usr/bin/scp` or `/usr/bin/sftp`, except where a
  deny rule applies; Codex and Antigravity lanes have none
- `rsync -e /usr/bin/ssh`, `RSYNC_RSH`, `GIT_SSH`, `GIT_SSH_COMMAND` or the
  caller's own `-S` naming another program, and an `rsync://` address
- a shell that loses the guard's place on `PATH`, as described under
  [Lane service-manager guard](#lane-service-manager-guard)
- an address that `ssh -G` prints differently from the recorded one, such as
  the IP address of a host that `HostName` gives by name; the wrapper does not
  ask DNS
- a jump through the build host under another alias
- setting `MULTIVERSE_HEAVY_HOST` by hand
- another SSH client or library, and anything that connects from outside the
  lane, such as a daemon
- editing the wrapper, which a process of the same user can do

## Lane production host guard

A project can name the hosts that no dispatched lane may reach over SSH:

```toml
[projects.example]
production_hosts = ["db.example.invalid", "192.0.2.5"]   # default: none
```

**This stops accidents. It is no security boundary**; see what it does not stop
below. It uses the `ssh`, `scp` and `sftp` wrappers of the
[build host guard](#lane-build-host-guard), and what that section says about
the real programs, about calls that pass and about the exit codes of the tools
that start `ssh` holds here too.

- **Entries** are host names, SSH aliases or IP addresses. A value that is not
  a list of strings, an empty string, a leading `-`, whitespace, a `user@`
  part, a port, a wildcard or any other character is a config error (exit 3).
  An older binary only warns about the unknown key and guards nothing.
- **Every project's list holds for every lane**, whatever `lane_remote` says
  and also without a `build_host`. A build host that is listed here as well is
  refused.
- **What counts as a production host.** When dispatch starts the lane, it runs
  one local `ssh -G <name>` for each entry and records the host name. The
  wrapper runs `ssh -G` with the caller's own arguments and refuses, on every
  port, when the destination is a listed name or a recorded host name, or when
  a jump (`-J`, `ProxyJump`) names one. Letter case does not matter. If an
  entry cannot be resolved, dispatch warns and the name itself still counts.
- **`rsync` over SSH and `git` over SSH** find the wrapper through `PATH` and
  are refused with it.
- **A refusal** sends nothing. It exits 2 with one message on stderr that names
  the task, the host, this setting and the flag below. `ssh -G`, which only
  prints, still works.
- **`MULTIVERSE_HEAVY_HOST` does not lift it**, so what `heavy run` starts in a
  lane is refused too.
- **The exception.** `dispatch --allow-production-host <NAME>` (repeatable)
  opens one host for one lane. The lane's own project must list `NAME`,
  otherwise dispatch refuses with exit 1. The host is then open by that name
  and by the address it resolves to; another listed alias of it stays refused.
  The brief, the `--dry-run` preview and the task's line in `routing.log`
  (`allow_production_host=`) name it. A queued dispatch keeps it, and it is
  checked again when the lane starts. A re-dispatch, `--from-revise` included,
  does not inherit it: give the flag again.
- **No wrapper, no lane.** If dispatch cannot write the wrappers, it does not
  start the lane.
- When some project lists a production host, every brief also says never to
  connect to one.
- The list is fixed when a lane starts. After a change, running lanes keep the
  old one.
- The Nexus's own shell, the timer and the hub are not covered.

What it does not stop:

- a direct `/usr/bin/ssh`, `/usr/bin/scp` or `/usr/bin/sftp`; this setting adds
  no deny rule
- another client: an SSH library, a database client, `curl`, a browser
- an `rsync://` address, which does not use SSH
- the API or command line tool of a cloud provider, which can change or delete
  the same machines
- `rsync -e`, `RSYNC_RSH`, `GIT_SSH`, `GIT_SSH_COMMAND` or the caller's own
  `-S` naming another program
- a shell that loses the guard's place on `PATH`, as described under
  [Lane service-manager guard](#lane-service-manager-guard)
- another spelling of the address: the wrapper does not ask DNS, so list both
  the name and the IP address when a lane could use either
- a jump through the host under an alias that is not listed
- a connection that another host makes: a command run there, or a forward
  (`-L`, `-W`) through it
- anything outside the lane that acts for it, such as a daemon, and editing the
  wrapper, which a process of the same user can do

## Lane service-manager guard

A lane never needs to change a service manager, and one bad call can do
host-wide damage: `launchctl bootout gui/<uid>/$D` with `$D` empty boots
out the whole GUI domain and logs the operator out. Every dispatched lane,
council seats included, therefore gets accidental-call protection on both
launch routes. These layers do not enforce a security boundary against an
unsandboxed process running as the same user:

- **A `PATH` guard.** On each launch, and again on the never-started
  retry, dispatch rewrites
  `<fleet-state>/lane-guard/<project-key>/tasks/<task>/guard-bin/` (mode
  `0700`). The project key is the absolute project root encoded as hex,
  split into components of at most 120 characters. Fleet state comes only
  from dispatch's bound `MULTIVERSE_STATE_DIR` launch value, resolving
  `HERDR_PLUGIN_STATE_DIR`. A missing or relative launch value refuses
  launch. Codex's fleet permission profile permits reading and execution
  there, but no lane writes. Creation and replacement use held directory
  descriptors with `O_NOFOLLOW|O_DIRECTORY` and inode checks before and after
  publication; symlinks and replaced directories refuse regeneration.
  It holds three POSIX `sh` wrappers (mode `0755`) and shell startup files
  (mode `0600`), all published through the same no-follow writer. Worktree prune/archive
  and unrecorded dispatch cleanup remove the removed lane's fleet-state guard
  directory; unsafe cleanup paths are refused and prune reports a warning
  without failing.
  On the command route, the first line of
  `launch.sh` sources `<guard>/lane-env.sh`, and the second line is the
  launch line that the dispatch preview prints. A seat with no `command`
  takes the same route when its vendor args cannot safely be typed: the
  fully quoted line is 1024 bytes or more, or an argument holds an
  apostrophe or a control character. That covers a Codex permission table
  and a Grok deny list. Herdr types `agent start` arguments into the pane,
  and a terminal that cuts the line inside a quoted word leaves the shell
  waiting at `quote>`. The dispatch preview does not include those run-time
  arguments, so it still shows `agent start` for such a seat. On the native
  `agent start` route, the same source command is appended to the setup line
  typed into the pane. The setup prepends the guard to PATH and exports `ZDOTDIR` and
  `BASH_ENV`. Generated `.zshenv`, `.zprofile`, `.zshrc`, `.zlogin`, and
  `.zlogout` files chain the user's existing startup and logout files, then
  put the guard back in its place on PATH after system and user startup. The original
  `ZDOTDIR` is retained, including changes made by those user files. Without
  one, zsh reads the files in the current `HOME`, as it does outside a lane.
  Before sourcing the user's `.zshrc`, the hook corrects macOS's default
  `HISTFILE` from `<guard>/.zsh_history` to the user's `ZDOTDIR/.zsh_history`;
  the user file can still choose its own history path. The bash hook chains
  an existing readable `BASH_ENV` file, then puts the guard back too.
  Existing `BASH_ENV` values must name a file directly; shell expansions
  within that value are not evaluated by the chaining hook.
  - **Where the hooks put the guard.** Directly in front of the first `PATH`
    entry that holds real programs, and nowhere else on `PATH`. Such entries
    are `/usr/bin`, `/bin`, `/usr/sbin`, `/sbin` and each absolute entry of
    dispatch's own `PATH` in which it finds `launchctl`, `systemctl`,
    `launchd`, `ssh`, `scp` or `sftp` when the lane starts. Entries before
    that point keep their order, so a fake `ssh` that a test puts first on
    `PATH` is the one that runs, in child shells too. A `PATH` without such an
    entry stays as it is. The guard replaces no fake: a test needs its own
    for every program that must not run.
  - **A test's own startup files.** A child shell started with another
    `BASH_ENV` or `ZDOTDIR` reads that file instead of the hook, so its `PATH`
    and `HERDR_BIN_PATH` stay as the test set them.
  - `launchctl` passes `print`, `list`, `print-disabled`, `print-cache`,
    `blame`, `version`, `help`, `procinfo` and `hostinfo` to
    `/bin/launchctl`.
  - `systemctl` passes `show`, `status`, `is-active`, `is-enabled`,
    `is-failed`, `cat`, `list-units`, `list-unit-files`, `list-timers`
    and `help` to `/usr/bin/systemctl`. If that file is missing, it uses
    the first executable `/bin/systemctl` or absolute `PATH` entry that
    is not a lane guard directory, resolved when dispatch runs. Its verb
    is the first non-option word. An option is accepted only when it is
    one of the no-value flags (`--user`, `--no-pager`, `-q`, ...) or is
    written as `--name=value`, because a two-word option could otherwise
    hide the real verb.
  - `launchd` (`/sbin/launchd` is the only other launchd tool on `PATH`)
    is always refused.
  - Other calls that reach a wrapper exit 126 and run nothing. That covers
    state-changing and unknown subcommands, a missing subcommand, an
    empty argument, and an argument ending in `/` (a domain-only target).
    The refusal prints
    `multiverse: <tool> <subcommand> refused in a multiverse lane (<reason>)`
    to stderr. The wrappers do not read any environment variable to find
    the real binary. Dispatch writes its absolute path into each wrapper.
    `multiverse timer install|refresh|remove` run from inside a lane is
    refused in the same way. Run it from an operator shell.
  - On macOS, login shells run `path_helper` from `/etc/zprofile` or
    `/etc/profile`, which can move a prepended directory behind `/bin`.
    On 2026-12-20, a Codex lane with the guard in its launch script resolved
    `launchctl` to `/bin/launchctl`; its shell reported `/bin/zsh 569X`,
    a non-login shell. This establishes lost PATH priority, not where it
    was lost. The generated hooks put the guard in front of those directories
    again for ordinary zsh startup and noninteractive bash, including
    `zsh -lc` and `bash -lc`. They require
    the vendor to preserve `ZDOTDIR` and `BASH_ENV` and allow startup files.
    `zsh -f` and interactive bash are outside this coverage. Noninteractive
    `sh -lc` runs `/etc/profile` (`path_helper`) on macOS but reads neither
    `ENV` nor `BASH_ENV`, so nothing restores the prefix; plain `sh -c` keeps
    it. Claude Code's Bash tool was observed to keep a prepended directory
    first. A Grok lane reported that its shell reaches `/bin/launchctl` by
    name. When a vendor's shell loses the guard prefix, its calls depend on
    the vendor deny rules described below.
- **Claude deny rules.** A dispatched Claude seat's `--disallowedTools`
  gets both `Bash(<name> <subcommand>)` and
  `Bash(<name> <subcommand> *)` for each state-changing `launchctl`
  subcommand (`bootout`, `bootstrap`, `remove`, `load`, `unload`,
  `submit`, `kill`, `kickstart`, `enable`, `disable`, `reboot`, ...). It
  gets the same for each state-changing `systemctl` verb (`start`, `stop`,
  `restart`, `enable`, `disable`, `mask`, `unmask`, `edit`,
  `set-environment`, `daemon-reload`, ...). Each rule appears under the
  bare name and every absolute path (`/bin/launchctl`,
  `/usr/bin/systemctl`, `/bin/systemctl`). The absolute binaries also get
  whole-command denies (`Bash(<path>)` and `Bash(<path> *)`) because a
  fixed verb prefix misses options before the verb. This denies absolute
  read-only calls too; use `launchctl` or `systemctl` by name for queries.
  `launchd` and `/sbin/launchd` are denied too
  (`mv_engine::trust::service_manager_never_list`). The Nexus's own launch does not get these rules, because the operator or
  Nexus starts the heavy-suite service with `launchctl kickstart`.
- **Grok deny rules.** The same rules are appended to `grok_never_list`,
  in the same exact and argument-wildcard `Bash(...)` syntax. Every
  dispatched Grok seat carries that whole list (including the `git push`,
  `sudo`, `herdr` and `~/.ssh` denies) as one `--deny <rule>` per rule,
  on both the `launch.sh` and `agent start` routes. A Grok reader
  (`write_scope = "none"`) also gets `Bash(rm *)` and an `Edit` deny on
  `<project>/.multiverse/worktrees/**`
  (`mv_engine::trust::grok_specialist_launch_args`). `Bash` is the right
  name even though Grok's shell tool is called `run_terminal_command`.
  In Grok's permission rules, `Bash` is the tool class for that shell
  tool, and the model's tool schema never lists the rules because Grok
  enforces them itself. Grok's docs say deny rules still apply under
  `--always-approve`. They match the command text, not what `PATH`
  resolves, so `Bash(launchctl bootout *)` also catches
  `/bin/launchctl bootout ...`. Grok also strips `env`, `nohup`,
  `timeout` and similar wrappers, looks through `sudo` and `xargs`, and
  checks the script passed to `bash -c`. Grok 1.0.116's `grok inspect`
  loads every rule this list produces with none skipped, and it skips a
  rule that names an unknown tool. It does not show `--deny` flags, so
  that check used the same rule strings in a throwaway `config.toml`.
- **Codex: no exec-policy rule.** Codex loads `prefix_rule` files only
  from `CODEX_HOME/rules`, which is the operator's per-account rules
  directory. Dispatch never writes there (see
  [Registered remote suites](#registered-remote-suites-for-codex-lanes)),
  and Codex has no `-c` key that adds an inline rule. A
  `decision="forbidden"` rule would therefore mean editing the
  operator's global rules, so it is not added. The `PATH` guard and the
  Codex seatbelt still apply.

Limits:

- The `PATH` guard only catches a name that is looked up on `PATH`. A
  direct call to `/bin/launchctl` skips it. The Claude deny rules block
  covered absolute binaries outright. Grok's deny rules cover those paths
  when its command matcher recognizes the call, subject to the parsing
  limit below.
  Codex lanes have no such list. The Codex seatbelt was observed to deny
  `launchctl submit` and `bootstrap`; `bootout` was not probed.
- PATH reassignment (`PATH=/bin:/usr/bin`), `env -i`, shell rc files and
  command wrappers can remove or reorder the prefix. An unsandboxed lane
  running as the same user can edit the wrappers or rename their directory.
  Fleet-state placement prevents Codex seatbelt lane writes, but is not
  same-user isolation for other vendors. Regeneration repairs edited wrappers
  only at launch or the never-started retry.
- Under `--always-approve`, Grok runs a command it cannot split into
  plain segments (command substitution, backticks, a subshell, control
  flow) unless a deny rule matches the whole string. A call such as
  `$(command -v launchctl) bootout ...` therefore passes the Grok deny
  rules.
- A Claude bare-name deny-list prefix rule cannot see a verb that comes after an
  option (`systemctl --user stop x`), an empty argument, or a call made
  through `sh -c` or `env`. The whole-command absolute denies cover options
  before verbs on those absolute paths. A call through `sh -c` or `env` is
  parsed by the wrapper only if it still resolves through the guarded PATH;
  state-changing or malformed calls reaching it are refused.
- `loginctl`, `systemd-run`, `osascript` and `shutdown` are not wrapped.
  `systemd-run --user --scope` is how lanes cap build memory on Linux
  hosts.

## Read-only command allowlist

A dispatched **Critic** or **Scout** runs these commands without a
permission prompt, alone or piped into each other:

`grep`, `rg`, `git grep`, `git show`, `git diff`, `git log`, `git status`,
`git rev-parse`, `cat`, `head`, `tail`, `wc`, `ls`

The list is fixed (`mv_engine::trust::READ_ONLY_COMMANDS`) and depends on
the role, not on `write_scope`: Council seats are readers too and do not get
it. No other role's launch changes. Every deny rule above stays.

`sed` is not on the list, because its script can write a file
(`sed -n 'w <file>'`) and no rule can recognise that.

The same seats are denied the forms of these commands that write a file or
run a program. A deny beats any allow and holds in every permission mode,
including Claude's `bypassPermissions` and Grok's `--always-approve`:

- `--output` on `git diff`, `git show` and `git log`, and `-o` right after
  the subcommand (Git itself rejects `-o` on all three);
- `git grep -O`, also behind other short flags (`git grep -inO<program>`),
  and `--open-files-in-pager`, including its `--op` abbreviations;
- `rg --pre` and `rg --hostname-bin`;
- `tee`;
- any write, by a redirect or by the vendor's own edit tool, to a top-level
  project entry other than `.multiverse/`, or below one, except as listed
  under "Limits" below. Bash rules do not
  see redirects, but both vendors check a redirect's target against `Edit`
  denies, and the files that commands such as `sed -i` and `cp` write.
  `2>/dev/null` and `2>&1` still work, and so does writing the task's own
  result and status files.

`-i` is not denied. Without `sed` it only means "ignore case", or "inode"
for `ls`.

How each vendor gets there:

- **Claude:** denies only, in a second `--disallowedTools` flag, which adds
  to the first. No allow rule is passed. Claude's built-in read-only list
  already runs these reads without a prompt and checks their options, while
  an allow rule skips that check: with `Bash(git diff *)` allowed, Claude
  Code 2.1.358 ran `git diff --output=<file>` unprompted. `-O` behind other
  short flags gets one deny for each flag that can stand right before it
  (`Bash(git grep* -*nO*)`), which covers a cluster of any length.
- **Grok:** one `--allow <rule>` per rule, two rules per command:
  `Bash(<command> *)` and an exact form for the bare command, written as a
  glob (`Bash([l]s)`). A plain `Bash(ls)` is documented as a prefix with no
  word boundary, so it would also allow `lsof`. Then one `--deny <rule>` per
  deny. Grok also gets denies for `-O` behind one to three other short
  flags (`git grep -inO<program>`).
- **Codex:** no rule. Codex reads command rules only from `rules/`
  directories, and the one in `CODEX_HOME` is shared by every role on that
  account. With its default `on-request` approval policy, Codex 0.179.0 runs
  any command inside the `fleet` profile without asking, except those it
  flags as dangerous, and the profile gives a critic or scout only read
  access to the checkout. It still asks when the model requests to run a
  command outside the sandbox, including a read.
- **Antigravity** already launches with `--dangerously-skip-permissions`
  and gets none of these denies.

Limits:

- In a pipe or chain, every command must be on the list. `git log | sort` is
  not covered by these rules, though a vendor's own read-only list may still
  allow it.
- These rules do not cover every way to write. In a mode that approves
  everything, which is how dispatched Claude seats run, a program whose
  writes the vendor cannot see (`python3`, a build tool) still runs without
  a prompt.
- Claude treats some `sed` reads as edits, so `sed -n 's/a/b/p' <file>` is
  denied on a project file. `sed -n 1,5p <file>` is not.
- The option denies match command text. `git -C <dir> diff --output=<file>`
  is not matched on either vendor. These rules do not allow it either, so a
  seat that prompts still prompts.
- On Grok, `-O` behind four or more other short flags in one cluster
  (`git grep -inwlO<program>`) is not matched, and the `git grep` allow rule
  lets it run.
- An option deny can also catch a read whose search text looks like the
  option, such as `git grep -e --option`. On Claude that includes text with
  an `O` right after a digit or a `git grep` flag letter, once the command
  has any option: `git grep -n jsonObject` is denied, `git grep -n TODO` is
  not. Use `rg` or `grep` for those.
- Claude and Grok both ignore case in path rules, so on a case-sensitive disk
  a separate directory whose name differs from `.multiverse` only by case,
  such as `.Multiverse/`, stays writable. No path rule can close this: one
  that denied `.Multiverse/` would deny `.multiverse/` too.
- Claude does not see every redirect target. One it cannot work out from the
  command text, such as `> $D.md` or `> $'NOTES\x2emd'`, is not denied.

## Vendor folder trust

Codex and Grok both ask, the first time they open a folder, whether to
trust it, and park there until someone answers. A dispatch answers that
question ahead of time in the seat's own config directory, for the
project root and the lane worktree (one entry when they are the same
path), immediately before the seat starts:

- Codex: `[projects."<path>"] trust_level = "trusted"` in
  `$CODEX_HOME/config.toml` (`crates/mv-engine/src/codex_trust.rs`). Launches
  pass `--no-daemon` so the Codex TUI reads these entries from disk instead
  of using a shared app-server daemon's cached config.
- Grok: `[folders."<path>"] trusted = true` (plus `decided_at`, the Unix
  time) in `$GROK_HOME/trusted_folders.toml`, holding the
  `trusted_folders.toml.lock` lock Grok itself uses (plus the target's own
  lock when the store is a link; see below)
  (`crates/mv-engine/src/grok_trust.rs`). This is Grok's own folder-trust
  store, the one `grok --trust` and an interactive `y` write. A nested
  git checkout counts as a separate folder to Grok, so the lane gets its
  own entry.

Paths are canonicalized (`/private/var/...`, not `/var/...`, on macOS).
Entries already marked trusted are left alone and everything else in
the file is kept as it was. An explicit "not trusted" entry
(`trust_level` other than `"trusted"`, or `trusted = false`) is never
overwritten: the dispatch is refused and names the folder. Remove or
change that entry to dispatch there. A Grok seat with no `GROK_HOME` in
its launch environment is skipped rather than falling back to `~/.grok`.

Either store may be a symlink, for example into a dotfiles repository.
A dispatch keeps the link and edits the file it resolves to. That target
must be a regular file you own. A dangling link, a FIFO or other
non-regular file, or a file owned by another user refuses the dispatch
without blocking on it, and leaves no lock file behind. The target is
checked before locking and checked again through the opened file after
locking. An edited target keeps its permission bits, except that setuid,
setgid and sticky are dropped, and no directory's mode is changed. Codex
locks `.<target name>.lock` beside the target (`.config.toml.lock` for a
store that is not a link). For a linked store, Grok locks the seat's
`trusted_folders.toml.lock` first and then `<target>.lock` beside the
target. A store that is not a link is written with mode `0600`.

Antigravity (`antigravity` / `agy`) has a narrower rule: dispatch adds only
its own task's canonical `<project>/.multiverse/worktrees/<task>` directory
when the canonical project root already appears in `trustedWorkspaces`, a
string array in `$HOME/.gemini/antigravity-cli/settings.json` (see the
[Antigravity CLI reference](https://antigravity.google/docs/cli/reference.md)).
It never adds the project root, a parent, a sibling lane, another project's
lane, or a path whose symlink resolves outside that exact task directory.
Reader launches at the project root add nothing. The dummy
`ANTIGRAVITY_HOME` does not select this file; dispatch uses the launch's
`HOME`, falling back to the dispatch process's resolved home. Custom launch
commands are skipped because they can change HOME or settings themselves.

The Antigravity edit is atomic and preserves existing trust entries and
other settings. When `[projects.multiverse]` resolves to a different root,
dispatch also adds the single `permissions.allow` rule
`write_file(<hub>/.multiverse/mail)` so a sandboxed lane can mail Home
without ever granting write access to `<hub>/.multiverse` itself (which
holds fleet-control scripts and the HEAVY queue), the hub root, the fleet
state directory, or `HOME`. A dispatch lock beside `settings.json`
serializes these pre-writes. Missing settings, an untrusted project,
malformed settings, or linked settings files are left untouched; read/write
errors produce a warning and launch continues with the usual trust-dialog
handling. Entries already present are a byte-identical no-op. To undo a
pre-trust decision, remove just that lane's string from
`trustedWorkspaces`; it can be added again on dispatch while the project
root remains trusted.

On Windows a dispatch only uses entries that are already there, in any spelling
of the path, and adds none, because the form in which each vendor writes a
folder there is not confirmed yet. Codex and Grok lanes are refused: their
permission rules name paths too. An Antigravity lane starts with a warning and
may show its trust dialog. An existing store that is not private is never
replaced, since its access list could not be kept.

### Removal with the lane

A lane's trust entry goes when the lane does. Before a dispatch adds an entry
for a lane worktree to any of the three stores, it records it in fleet state,
at `<fleet-state>/lane-trust/<project-key>/tasks/<lane>/`, one file per
store. The project key is the one the lane guard uses. If the record cannot
be written, no entry is added: a Codex or Grok dispatch is refused, and an
Antigravity one warns and continues.

`multiverse worktrees <path> --prune --yes` then removes the recorded entries of
every lane of that project whose worktree does not exist: one it has just
removed or archived, and one whose dispatch was killed before the lane was
admitted. With `--lane` it removes only those of the lanes it has just removed
or archived. It checks each lane under the project lock, where lanes are
created, so a lane that is being prepared keeps its entry. So does a lane
that is replaced or continued with `--into`, for as long as its worktree
exists. A dispatch that is refused takes its own entry back at once,
including one that a killed dispatch or drain left for the same lane.

Prune prints `removed trust entry of <lane> from <store>`. Without `--yes`
it prints `would remove trust entry of <lane> from <store>` and writes
nothing. These entries are always kept:

- the project root's, which other dispatches share;
- one that was there before Multiverse would have added it;
- one that has changed since: any other key, value or comment for Codex, any
  other key, comment or `decided_at` for Grok, and a lane listed more than
  once for Antigravity;
- one with no record, which includes every entry added before Multiverse
  kept these records. Remove those by hand.

Before adding or removing an entry, Multiverse prepares and syncs its edit,
then reads the store again just before publishing. If the bytes or file
identity changed, it discards the edit and retries from the new content, up
to three attempts without sleeping. A changed link target is refused. This
narrows the window for overwriting a vendor's concurrent write to the final
check and rename itself; it does not close that window. If the store keeps
changing, Multiverse publishes nothing. Removal warns and keeps its record
for the next prune; adding follows the failed trust-write behavior above.

An entry that cannot be removed never keeps the lane. When the store cannot
be read, is locked by somebody else (prune does not wait for it), or now
resolves to another file, prune prints `warning: trust entry cleanup failed
for <lane>: ...`, keeps the record, and tries again on the next run.

The record cannot tell apart an identical Codex or Antigravity entry that
you add by hand after deleting the recorded one. That entry goes with the
lane too. The same applies when a dispatch was killed after writing its
record but before adding the entry, and a human or vendor later adds a
matching entry: once that lane folder no longer exists, the entry goes
with it.

If a trust dialog shows up anyway (a seat not configured as above, or a
Claude "Do you trust the files in this folder?"), the dispatch never
answers it. It waits up to the readiness budget for someone to clear it,
plus the one extra wait described under [Start screens](#start-screens),
then delivers the brief. If the dialog swallowed a brief that had
already been typed, the brief is sent again once. If the dialog is still
up when the wait ends, the pane is kept, the task is **not** recorded
`failed-to-start` (it stays awaiting on that live pane), and
`.multiverse/evidence/<task>-failed-to-start.txt` is written with
`reason: needs-attention:trust-dialog`. If the pane has already left
the dialog when the wait ends, the dispatch is recorded
`failed-to-start` with that reason as usual. A later write pass of
`tasks --reconcile` or `sweep` re-delivers the brief once that
still-awaiting pane is idle at a composer with the dialog gone,
appending `event=started` so the send happens at most once. If its input
line already holds text, the pass prints `not re-delivered: <id> (…)` and a
later pass tries again. A
`tasks --reconcile --read-only` or `sweep --dry-run` pass reports
`would re-deliver` and sends nothing.

**Failed-to-start evidence.** When a dispatch fails after a pane exists,
`finalize_dispatch_attempt` writes
`.multiverse/evidence/<task>-failed-to-start.txt`
(`capture_failed_to_start_evidence` in `crates/mv-engine/src/runner/failed_start.rs`)
unless a tripped breaker already wrote pane evidence under that
directory. A failure before the pane exists writes none. The file
starts with `reason: <tag>`. The same tag is the routing-log `reason=`
field (`failed_to_start_reason`):

- `needs-attention` — a parked dialog or menu other than a still-up
  trust dialog
- `needs-attention:input-line: …` — text was already in the input box, so
  the brief was held back (see [Input line check](#input-line-check)). The
  rest of the field says that the pane was left open and how to go on (see
  [A held first brief](#held-first-brief)). This is not a prompt for a human
  to answer
- `needs-attention:trust-dialog` — a trust dialog (evidence is written;
  the task is not recorded `failed-to-start` while the dialog is still
  up)
- `never-started` — in the whole readiness budget, no `agent list`
  entry for the agent ever appeared or no pane read ever showed any text.
  This is recorded only after a retry in a fresh pane also never started
  (see below)
- `not-ready-timeout` — the agent was detected and readable but never
  became ready
- `unreadable-pane` — the pane is unreadable
- `blank-after-prompt` — the pane went blank after the prompt was typed
- `start-error` — every other start failure
- `dispatch interrupted` — a signal stopped the dispatch first (see
  below). No evidence file is written for this one

**Interrupted dispatch.** SIGINT, SIGTERM or SIGHUP can reach a dispatch
after it has reserved its seat and before the lane is recorded as started:
a Ctrl-C, a closed terminal, or a caller's time limit. The dispatch then
does not deliver the brief. It closes the pane it opened, or the workspace
a queue drain opened for it, even though a failed dispatch otherwise keeps
its pane. It records the lane `failed-to-start` with
`reason=dispatch interrupted`, which releases the seat, and then ends by
that same signal. A running `lane_setup` is ended first, with 2 s to clean
up. The lane's worktree is kept, as for any failed start. If the brief had
already been held back for text in the pane's input line, the pane stays open
and the reason is the one for [a held first brief](#held-first-brief). It also
stays open, under `reason=dispatch interrupted`, if someone is typing in it.

- Once `event=started` is recorded, a signal ends only the `multiverse`
  process. The lane and its pane are left alone.
- Before the seat is reserved there is no pane, and a signal ends the
  process at once.
- A queue drain stops the same way. Its other tickets stay queued.
  `council` closes the panes of the seats it has not prompted yet.
- A signal that was already ignored when `multiverse` started stays
  ignored, so `nohup multiverse dispatch ...` survives a closed terminal.
- Cleanup needs two Herdr calls: a look at the pane's input line, at most 2 s,
  and the close, at most 30 s. A pane that is being opened
  when the signal arrives is waited for first, for up to 30 s more, so that
  it can be closed. SIGKILL cannot be caught: give the caller's time limit
  a grace period between its TERM and its KILL, or the pane stays open.

**A finished pane keeps background work and unsent drafts.** Before an
automatic close, one read with terminal styling checks both the input line
and running background work. This applies to sweep reclaim,
pre-dispatch reclaim, `tasks` reconciliation and `--reclaimable --yes`, board
reconciliation, `dispatch --into`, re-dispatch cleanup, and the teardown of a
successful `dispatch --wait` or council turn. A person's draft keeps the pane
open and the pass says why. A dispatch into another lane can still proceed.
`tasks`, `tasks --reconcile`, and board reconciliation only attempt to close
panes whose outcomes they have just recorded. Once the text is submitted or
cleared, sweep reclaim, pre-dispatch reclaim, or `tasks --reclaimable --yes`
can check a kept pane again and close it.

Grey suggestions, vendor placeholders, messages already sent above the input
box, and the run's own brief do not keep a pane. Finished panes use the same
input-line rule as ordinary failed starts: an unrecognised box permits
closing. Claude panes with a running shell or monitor and Antigravity panes
with a running task stay open, and so do unreadable panes of those vendors.
The pass reports `waiting-on-shell: a background shell is still running`,
`waiting-on-task: a background task is still running`, or that the pane could
not be read to rule out background work. This is a normal keep: the recorded
outcome and exit code stay the same, and a later reclaim can close the pane
once the work ends. Other vendors keep their existing input-line behavior,
including permitting a close when the read fails, with no extra pane read.
A first brief held back for an unreadable input line keeps
its stricter rule below. There is still a small gap between the final read
and the close during which a person can start typing. Named operator closes
such as `down`, `stop`, and forced closes keep their existing behavior.

**A failed start's dead pane is closed.** Once a dispatch is recorded
`failed-to-start` and its screen is saved, its pane is closed if nothing in it
can go on: a launch line cut at `quote>` or `>`, a bare shell, an empty pane,
or an agent that never came up. The screen is in `failed-start-pane.txt` in
the task directory, or in the evidence file above. If the dispatch opened a workspace for the pane, the workspace closes
with it, unless another pane has been opened there since. The dispatch then
asks Herdr whether the pane is gone and prints
`closed failed-to-start pane <pane>, confirmed gone` with the path of the
saved screen (`close_failed_start_pane` in `crates/mv-engine/src/runner/failed_start.rs`).

The pane is left open, with a warning that says why, when:

- it shows a vendor dialog waiting for a human: a usage-limit prompt such as
  `Request increase?`, a login prompt, a trust or permission dialog, or any
  other dialog or menu dispatch recognises (`human_dialog` in
  `crates/mv-engine/src/runner/screens.rs`). The warning names it, as in
  `needs a human: usage-limit prompt`. The screen is read again just before
  the close
- its agent is blocked, reported as `needs a human: unrecognised dialog`
- its agent is alive and on this task's brief. This is the same match that
  lets `tasks`, `sweep` and dispatch adopt a failed start as running: the
  task's own agent name in its own pane, either working or with a status file
  in the task directory that carries this run's launch id
- another agent is in the pane, or the pane's label does not name the task
- its brief was held back for text in its input line (see below)
- someone's unsent text is in its input line, reported as `someone is typing in
  the pane; submit or clear the text there, then dispatch again`. The input line
  is read right before every automatic close: here, on a breaker trip, with
  `keep_pane_on_failure = false`, and on an interrupt (`holds_typed_text` in
  `crates/mv-engine/src/runner/failed_start.rs`). Only text that is really there keeps the
  pane. An input line that is not recognised or cannot be read does not, or
  every launch that died would leave its pane behind. Nor does the brief itself,
  when it sits there unsubmitted with nothing else in the line
- no screen could be saved, the outcome could not be recorded, or Herdr could
  not list its panes or agents, or read the pane

A pane on a dialog is still recorded `failed-to-start`, except one still on a
trust dialog, which is not recorded. A failed `lane_setup` is recorded
`lane-setup-failed`. Both of those panes stay open too. A plain limit banner
that asks nothing is not a dialog: its pane is closed when the breaker trips.

The clean-ups that later close a failed start's pane look for such text in the
same way: `sweep`, the reclaim pass before a dispatch, `tasks --reclaimable
--yes`, `--into` and a `-N` retry (`holds_unsent_text` in
`crates/mv-cli/src/commands/dispatch.rs`). `stop` does not: it closes what you
tell it to.

<a id="held-first-brief"></a>
**A held first brief.** If someone is typing in the new pane when the first
brief is due, the brief is not sent and the dispatch exits 1. The lane is
recorded `failed-to-start` with a reason that starts with
`needs-attention:input-line`, so its seat and slot are free again. The pane is
left open with the text in it, whatever `keep_pane_on_failure` says and even if
a breaker trips. Submit or clear the text there, then dispatch again.

No clean-up closes that pane while text is in its input line: not `sweep`, not the
reclaim pass before a dispatch, not `tasks --reclaimable --yes`, not a `-N`
retry and not `--into`. Each of them reads the input line again first. A screen
that cannot be read counts as text, and so does one with no recognisable input
box while an agent is in the pane. Once the input line is empty, the pane is
treated like any other failed start's.

The pane does not block a new dispatch and is not in the board's BLOCKED
column. The one exception is `--into` that same lane, which is refused until
the text is gone, because two agents would share one worktree. An agent that
works on the text someone submitted is not taken for one that got the brief, so
the lane is not adopted as running.

`tasks --reclaimable` lists every failed-to-start lane whose pane is still
open, under `failed to start, pane still open:`, including lanes from before
panes were closed this way. Each is printed as `would close`, or as `kept`
with the reason. A pane waiting on a dialog is always `kept`, as
`needs a human: <dialog>`, and so is one whose screen cannot be read. `--yes`
checks each one again, closes it and prints `confirmed gone`. An agent still
in the pane must also be idle or done, with no uncommitted work in its lane.
An older pane with no agent in it is closed
only this way, never by `sweep` or by the reclaim pass a dispatch runs first.
A lane still parked on a trust dialog is listed after these, under `brief not
sent, pane waiting on a dialog:`, and is never closed.

**Breaker evidence.** When a limit banner fences a pool, or `sweep` marks
a lane failed over a lost connection or a vendor error, the redacted pane
text is saved as `.multiverse/evidence/<time>-<pool>+<task>+<n>.txt`
(`write_evidence` in `crates/mv-engine/src/breaker.rs`). `<time>` is UTC to
the second, such as `20261102T120304Z`. In `<pool>` and `<task>`, any
character other than an ASCII letter, digit, `_`, `.` or `-` becomes `_`,
and so does `..`. `<n>` starts at 1 and goes up when that name is taken, so
two lanes fenced in the same second each keep their own file and no file is
ever replaced. Files named `<time>-<pool>.txt` by an earlier version are
still read: they count in the `accounts` escalation line and in deciding
whether a banner has already been acted on.

`worktrees --prune --deep --yes` removes
`.multiverse/evidence/<task>-failed-to-start.txt` files older than 30 days
(`prune_failed_start_evidence` in `crates/mv-state/src/worktrees.rs`).
Without `--yes` it only lists them. At any age, it keeps:

- a file that a breaker entry names. If the breaker state cannot be read,
  every file stays;
- the file of a task with no `done`, `blocked` or `failed` outcome in the
  routing log;
- every other file in `.multiverse/evidence/`, including
  `<task>-secrets.txt`, `<task>-never-started-first-pane.txt` and the pane
  text saved by a breaker trip.

**Never-started retry.** A dispatch whose agent never started gets one
retry; the plain `not-ready-timeout` above gets none. The retry works
like this:

1. The dead pane's evidence is saved as
   `.multiverse/evidence/<task>-never-started-first-pane.txt`.
2. That pane is closed, even with `keep_pane_on_failure`, because it
   shows nothing.
3. Under the fleet lock, the fleet halt is checked again and a fresh pane
   is opened, which writes a second `event=pane` line to `routing.log`.
   The agent is then started there under the same name. A dispatch, queue
   drain or `council` released that lock before its first agent start, so
   the retry takes it again and releases it before this second start.

If the second pane never starts either, the dispatch is recorded
`failed-to-start` with `reason=never-started`, and that pane is closed like
any other failed start's.
A command-routed seat that Herdr never detects (`Herdr never detected
an agent`) is this same class: one retry in a fresh pane. A trust
dialog or other dialog, an agent that was detected but stayed busy, a
brief that never submitted, and a command-routed bad command or spawn
failure all fail on their one pane.

**`-N` retries.** Dispatching the same goal, role and project again on the
same UTC day gives the new task the first id with a `-2`, `-3`, ... suffix.
Two lanes never run on one task, so before a `-N` dispatch starts, every
earlier run under that id is checked. The check also runs with
`--no-reconcile` and when the queue drain starts a ticket whose id has the
suffix.

1. **The original is alive: no retry starts.** The dispatch is refused with
   `no retry <task>-2 was started: ...` and exits 1; a queued ticket stays
   queued with that reason. If the original was recorded `failed-to-start`
   but its agent is alive and on its brief, it is first adopted, exactly as
   `tasks --reconcile` and `sweep` adopt it: `event=started` is appended and
   the lane counts against the cap again. The retry is also refused when
   - the original's agent is working, blocked or in an unknown state, unless
     its brief was [held back](#held-first-brief),
   - the original was dispatched or started within the last 10 minutes and
     has no outcome and no status file yet, or
   - Herdr cannot say what is in the original's pane.
2. **The original is not running: its pane is closed first.** This covers a
   pane with no agent left in it and one whose agent is idle. The pane must
   carry the original's own label. A pane id that now belongs to something
   else is left alone. The retry starts only after `pane list` no longer
   shows the closed pane; otherwise it is refused. An idle agent's pane, or
   the pane of a run with no recorded outcome, is not closed while the lane
   has uncommitted changes or unrescued output, and the retry is refused.
   These checks run under the fleet lock, so each `git` call that reads a
   lane's files gets 30 seconds. One that runs out also refuses the retry,
   with `a git check timed out` and the lane's name, and closes nothing.
   A failed start's pane is left open beside the retry while its input line
   holds someone's text. One whose brief was [held back](#held-first-brief) is
   also left open while its agent is busy.
3. **The reason is recorded and printed.** The retry's `event=dispatch` line
   ends with `retry_of=<task>` and `retry_reason="..."`, and dispatch prints
   `dispatch: <task>-2 is a retry of <task>: <reason>` on stderr. For
   example: `<task> was recorded failed, failed-to-start (never-started); its
   pane w1:p1 was closed first`.

An agent stuck on a dialog counts as alive. Answer it, or close its pane by
hand, and dispatch again. Convening the same `council` question again on the
same UTC day makes this check for every seat that will be asked, before any
seat is reserved. One refusal refuses the whole council.

**Load-scaled budgets.** `dispatch` and `council` stretch the 120 s
readiness and prompt budgets when the host is overloaded. The
multiplier is the 1-minute load average divided by the CPU count
(`/proc/loadavg`, or `sysctl -n vm.loadavg` on macOS), applied only
above 1.0 and capped at 3.0, so each budget is at most 360 s. The poll
interval does not change. If the load cannot be read, the budgets stay
at 120 s (`Timing::for_host` in `crates/mv-engine/src/runner/waits.rs`).

### Start screens

A new agent that stops at a folder-trust screen or a permission prompt is
one answer away from running, so the start check counts it as still
starting. If the screen is still up when the start wait ends, the dispatch
prints this to stderr and waits once more, for
`start_screen_wait_seconds` (default `120`):

```text
warning: task "<task>": waiting at permission prompt in pane <pane>; answer it there, the start check ends in 120s
```

`<screen>` is `folder-trust screen` or `permission prompt`. Answer it in that
pane and the dispatch carries on and delivers the brief. Multiverse never
answers or dismisses the screen. If it is still up after the extra wait, the
dispatch ends as it would have without it: a permission prompt is recorded
`failed-to-start`, a trust screen is left awaiting, and the pane text
with the screen in it is in the evidence file. See
[Vendor folder trust](#vendor-folder-trust) for both.

These screens are recognised:

| Vendor | Folder trust | Permission prompt |
|---|---|---|
| Claude | `Yes, I trust this folder`, `Do you trust the files in this folder?` | `Do you want to proceed?`, `Do you want to create …`, `Do you want to make this edit …`, `Do you want to allow this connection?` |
| Codex | `Trust this folder?`, `Do you trust the contents of this directory?` | `Would you like to run the following command?`, `… make the following edits?`, `… grant these permissions?`, `Do you want to approve network access to …` |
| Grok | `Do you trust the contents of this directory?` | the tool-approval option list (`Yes, proceed` / `No, reject`) |

A permission question counts only when numbered options show with it. Any
other dialog, such as a billing, update or model-switch notice, still fails
the start at once.

The extra time is bounded:

- The extension is given once per dispatch, even if the agent is retried in
  a fresh pane, and is not stretched by host load.
- A start check that times out is first looked at once more, one 2 s poll
  later. A timed-out check therefore ends at most 2 s plus
  `start_screen_wait_seconds` (122 s by default) after its own wait, plus
  the time the Herdr calls take.
- A permission prompt used to fail the start as soon as it was seen. It now
  also gets the rest of the readiness budget before the extension.
- `council` releases the fleet lock before starting its seats, so a seat
  can use its one extension during launch or the readiness check.

`start_screen_wait_seconds = 0` turns all of this off, and a permission
prompt fails the start as soon as it is seen.

## The local decisions page (`multiverse web`)

`multiverse web` shows the open decision cards of every configured project on
a small web page on your own computer. An ordinary question can be answered
there with one click; all others are answered in the hub pane. The page can do
nothing else. There is nothing to configure; the limits below are fixed.

It runs in the foreground. It stops on Ctrl-C (also Ctrl+Break on Windows),
or by itself after 15 minutes in which no open page asked for the cards.
An open page asks every 10 seconds, so close its tab to let the program stop.
It reads `config.toml` once, at the start.

**Getting in.** The command opens your browser with a link that works once,
within 2 minutes. The page trades the link's code for a session, which it keeps
in that browser tab, never in a cookie. The session survives a reload, and the
browser copies it if you duplicate or restore the tab. It ends when the program
stops. Any other tab needs a new `multiverse web`.

The browser does not get the link itself, because other accounts can list the
arguments of every process. It gets the path of a small file that only your
account can read, and that file leads to the link. It is in a new private
directory under `XDG_RUNTIME_DIR` if that is set, or else under your temporary
directory. Both are removed when the link is used or expires and when the
program stops. If the program is killed, they stay behind, but the link in the
file is dead by then.

On Windows, `rundll32.exe url.dll,FileProtocolHandler` opens that file using
your default browser. The executable is the first `rundll32.exe` in an absolute
folder on `PATH`; the current folder and relative entries are skipped. The
file path goes directly to the executable, including spaces, `&`, `%` and `^`.
No command shell is used, no console window is opened, and Ctrl-C in this
terminal does not end the browser. The opener's exit code cannot say whether
the browser used the link, so the same 10-second fallback below applies.

The link is printed instead with `--no-open`, over ssh, on Linux without a
display, or when no browser opened. It is printed as well when the browser has
not used it after 10 seconds: some browsers on Linux run in a sandbox that
cannot read the file. Over ssh the command also prints an `ssh -L` port forward
to run on the computer you sit at. Run it first, then open the link, both within
the 2 minutes.

**What the page keeps out.** Other machines, other websites open in your browser
and other accounts on the computer cannot read or answer the cards.

- It listens on 127.0.0.1 only, on a new port at each start, and no option
  changes that.
- Every request must name that exact address. The session, the cards and an
  answer are also refused unless the browser says that the page itself asks. A browser that
  sends neither `Origin` nor `Sec-Fetch-Site` with them cannot be used.
- The cards and an answer need the session, and the session needs the link.

**What it does not keep out.**

- A program that runs as you. It can read the file with the link, and read and
  write the cards on disk anyway. So an answer from the page is never taken as
  proof that a person gave it.
- Another account that only wants to get in the way. It cannot read the cards,
  but it can use up the connections (32 at a time) and so make the page
  unavailable.

### Answering an ordinary question

A question has a button for each option when all of this is true. The program
checks it for the list and again when you click:

- Whoever asked it used `multiverse backlog ask --ordinary`. That says that
  every option can be undone, and that none deletes, spends, touches
  credentials, or changes production or a release. Changing the question or
  its options without that flag removes the mark, and older cards have none.
- Its question, its why and its options hold none of
  [the words below](#words-that-keep-a-question-off-the-page), and no letters or
  hidden characters that this check cannot read. They also hold neither of the
  phrases that mark the hub's own messages, `HUMAN (verbatim, via hub)` and
  `ANSWERED ON THE LOCAL PAGE`, however these are spaced or punctuated.
- It has 2 to 20 options, and all of its text can be shown in full. The options
  must also need no cleaning or redaction.
- It was never answered before.

Any other card is shown without buttons and says why. Answer it in the hub
pane. The page takes no free text.

One click records the answer; there is no second question. The card then stays
where it is and shows `Recorded` with your option in place of its buttons, or
says in plain words why nothing was recorded. No other card moves because of it.
The card moves to `Answered` when you reload the page, or once that text was on
the screen for 30 seconds and neither the pointer nor the focus is on the card.
A click within half a second after a card appeared or moved does not count. A
button works once, for 10 minutes, and 30 seconds after a newer list was made,
which the page asks for every 10 seconds. An answer is refused if anything on
the card changed after it was shown, a note included, or if the card was
answered, closed or reopened. Of two clicks at the same time, one is recorded.

The answer is written to the card, marked `answered on the local page`: the
number of the option, its exact text, and a digest of the question, the why, the
options and the recommendation you saw. Everything that shows or passes on the
answer uses this record, never the card's present options. If any of these
changes later, or the record is damaged, the answer does not count. It is then
shown with that reason and not passed on, and the question waits for you in the
hub pane. If the hub had already passed it on, the list says that too. A notice
goes to the hub's inbox, and nothing else is sent or run. If the notice cannot
be written, the page says so, and the next start of `multiverse web` that takes
answers writes it. The hub [passes the answer
on](cheat-sheet.md#passing-on-an-answer-from-the-local-page) and repeats it to
you; to change it, tell the hub. An answer from the page never approves a
delete, spending, credentials, production or a release.

A page answer is also a note on the card. If it arrives after a lane was
linked, merging that lane keeps the card `asked`, even with `--covers-card`.
The merge is annotated and the finished task link is cleared; the answer
and its recorded choice stay on the card for the Nexus to act on.

**When the page only shows the cards.** The page and the terminal say so:

- 8 hours after the link was used. Start `multiverse web` again to answer.
- When an agent started it: `MULTIVERSE_TASK_ID` is set, the directory is inside
  `.multiverse/worktrees`, or Herdr lists an agent in the pane or cannot be
  asked. This stops accidents, not a program acting as you.
- Under `MULTIVERSE_READ_ONLY=1`.

### Words that keep a question off the page

These count as whole words, in capitals or not, even in a question marked
`--ordinary`. A false alarm only sends you to the hub pane. The word `cost` is
not among them, because an option may well say what it costs.

Accents, fullwidth letters and ligatures make no difference: `délète` counts as
`delete`. A question with a letter outside the Latin script, or with an
invisible or direction-changing character, never gets buttons, since such a
character can hide a word. The same goes for rare Latin letters, for signs that
look like letters, and for emoji that contain an invisible character.

This list is only the second safeguard. It is in English and cannot know every
way to name a step, and the project that asks also writes the text and sets
`--ordinary`. The first safeguard does not depend on the text: an answer from
the page never approves a delete, spending, credentials, production or a
release, whatever the card says. Nexuses are told to ask for your own words for
those. There is no separate check that a project cannot influence.

<!-- sensitive-words:start -->
- Deleting: delete, deletes, deleted, deleting, deletion, deletions, remove,
  removes, removed, removing, removal, removals, erase, erases, erased, erasing,
  wipe, wipes, wiped, wiping, purge, purges, purged, purging, prune, prunes,
  pruned, pruning, destroy, destroys, destroyed, destroying, destructive, nuke,
  nukes, nuked, nuking, shred, shreds, shredded, shredding, drop, drops,
  dropped, dropping, discard, discards, discarded, discarding, truncate,
  truncates, truncated, truncating, overwrite, overwrites, overwritten,
  overwriting, reset, resets, resetting, uninstall, uninstalls, uninstalled,
  uninstalling, rm.
- Stopping: terminate, terminates, terminated, terminating, termination, kill,
  kills, killed, killing, shut, shuts, shutting, shutdown, shutdowns.
- Spending: spend, spends, spending, spent, pay, pays, paid, paying, payment,
  payments, buy, buys, buying, bought, purchase, purchases, purchased,
  purchasing, price, prices, invoice, invoices, invoiced, invoicing, money,
  budget, budgets, bill, bills, billed, billing, charge, charges, charged,
  charging, subscribe, subscribes, subscribed, subscribing, subscription,
  subscriptions, transfer, transfers, transferred, transferring, refund,
  refunds, refunded, refunding, withdraw, withdraws, withdrawn, withdrawing.
- Credentials: credential, credentials, password, passwords, passphrase,
  passphrases, passkey, passkeys, secret, secrets, token, tokens, key, keys,
  certificate, certificates, login, logins, revoke, revokes, revoked, revoking,
  revocation.
- Production: production, prod, deploy, deploys, deployed, deploying,
  deployment, deployments, rollout, rollouts.
- Release and publishing: release, releases, released, releasing, ship, ships,
  shipped, shipping, publish, publishes, published, publishing, publication,
  public, push, pushes, pushed, pushing.
- Force and irreversible steps: force, forces, forced, forcing, forcibly,
  bypass, bypasses, bypassed, bypassing, irreversible, irreversibly,
  irrevocable, irrevocably, permanent, permanently, unrecoverable, forever.
<!-- sensitive-words:end -->

### What the page shows

Card text is shown as plain text, never as HTML and never
as a link. Control characters are cleaned as in the terminal list. Invisible
characters that change the direction of text or hide inside a word are removed;
joiners stay where emoji and some scripts need them. What looks like a secret is
[redacted](#redaction), and your home directory is shown as `~`. A project whose
history cannot be read is named. Pictures and files are not served.

It shows at most 200 cards, those that need an answer first. Of each card it
shows at most 4,000 characters of the why, 500 of every other text, and 20
options. The page says when something was shortened or left out. `multiverse
backlog show ID` prints the full card in a terminal, and `multiverse pickers
--decisions` lists them all.

**Platforms.** The local decisions page runs on macOS, Linux and native
Windows. Its Windows tests use a stand-in opener; opening a default browser
still needs a desktop check. WSL is not tested. This does not establish Windows
support for the rest of the CLI or plugin lifecycle.

## Redaction

Config and state files may contain account identifiers or paths that
shouldn't appear verbatim in logs, activity records, or bug reports.
`mv-core::redact` implements that cleaning (PEM blocks, bearer tokens,
AWS-shaped keys, and credential-named assignments) and is called from
`backlog`, `activity`, `result`, `inspect`, brief rendering, and the
`[secrets_scan]` merge gate's TruffleHog path (above). When
filing a bug report, still redact anything the
[bug report template](../.github/ISSUE_TEMPLATE/bug_report.yml) asks you to
check for — automated redaction is a safety net, not a substitute for
reading what you are about to paste.

## Migrations

When a config shape changes between releases — for example, a role key
rename — loading an old-format file is refused, not auto-migrated: every
retired role key, wherever it appears (`[roles.<old>]`, a chain entry,
or a `roles_allowed` value), fails config loading with a message naming
the key and pointing at `multiverse config migrate`
(`crates/mv-config/src/load.rs`). The one exception is a retired key in a
project's own `.multiverse/roster.toml`, which blocks only that project
(see [Roster files](#roster-files)). Migration itself is always the
explicit, manual step below — a human decides when to rewrite the live
file, keeping comments and a backup. No alias is accepted on new input
after migration; history (existing task directories, routing logs) is
still read under the old names. See
[legacy on-disk names](roles.md#legacy-on-disk-names).

`mv-config::migrate` implements the rewrite (`migrate_role_keys` /
`migrate_file`). `multiverse config migrate` is the operator-facing CLI for
it — a manual step run once per fleet at cutover, not something triggered
automatically on every start:

```sh
multiverse config migrate [--config PATH] [--dry-run] [--backup]
```

- `--config PATH` selects the file to migrate, with the same precedence as
  everywhere else: `--config` beats `MULTIVERSE_CONFIG` beats the default
  `~/.config/multiverse/config.toml`.
- `--dry-run` prints a diff of what would change and writes nothing.
- `--backup` is required to actually write. It writes a timestamped
  `<file>.bak-<UTC timestamp>` copy of the original next to it, then
  replaces the file atomically. Without `--backup` (and without
  `--dry-run`), the command refuses and names both flags — there is no way
  to migrate a file in place without a safety copy.
- Running it again against an already-migrated file reports nothing to do
  and writes neither a backup nor a new file.
- If a config or roster sets both the retired and the current spelling
  of a role key, or an account's `roles_allowed` lists both names,
  migration refuses with exit code 1 before rewriting any file or writing
  a backup, with or without `--dry-run`. The message names the file and
  what to remove, for example `both roles.fixer and roles.builder are
  set; remove roles.fixer and rerun (keep the value you want under
  roles.builder)` or `accounts.<name>.roles_allowed lists both "fixer" and
  "builder"; remove "fixer" and rerun`. The human keeps the wanted value
  under the current name and reruns.

The `mv-config` library also supports Windows configuration and roster
migration. This is crate support; it does not mean that the full Windows CLI
or plugin lifecycle is available. On Windows, `HOME` overrides the OS profile
only when it is an absolute Windows path. Git Bash values such as
`/c/Profiles/example` fall back to `dirs::home_dir`. Both `~/` and `~\` prefixes
expand against that home when selecting a config path. Configured paths must
be absolute for the platform; `C:relative` and `/current-drive-rooted` are
not absolute Windows paths. The cargo test sentinels are checked before path
resolution, including their leading `/` on Windows.

Windows config aliases are compared by volume and 128-bit file identity,
with both handles open, so case aliases, symlinks and hard links share the
default's state directory. A missing config or default still permits first
setup. Other identity query errors are refused loudly rather than selecting
a separate state directory. The existing infallible `config_state_dir` API
panics on those Windows errors instead of returning a misleading path.
Unix behavior is unchanged.

Migration preflights every changed config and roster, including its backup
path, before writing. Each file's canonical `<target>.lock` sidecar is held
while checking its planned identity and bytes, publishing, and attempting
rollback. Taking these locks leaves each file's directory mode
unchanged. A file changed since planning is refused without overwriting
it; earlier publications are rolled back. These are advisory locks for
cooperating writers. An arbitrary external writer can still race a check
or edit a file after publication.

A config or roster may be a symlink to a file outside its config directory
or project, including a dotfiles repository. Migration preserves the link
and replaces its resolved target. The target must be a regular file owned
by the current user, and two distinct named files may not resolve
to the same target in one run. This trusts the operator-selected target
and its containing directories; it does not restrict targets to the
config directory or project. Backups sit next to the named config or
roster link and contain the target's original bytes. On Unix, backups use
mode `0600`; forward writes and rollback preserve the target's original
permission bits.

On Windows, `read_source` retains the source handle and file identity rather
than inventing Unix permission bits. It refuses another owner, including a
file owned by Administrators or SYSTEM rather than the current user. The
source may permit public reading but may grant writing only to the current
user, Administrators and SYSTEM. Forward writes, backups and rollback use
`mv-core`'s private-file equivalent of `0600`: the current user owns the new
file and a protected DACL grants full access only to that user, Administrators
and SYSTEM. The old DACL is not copied. A source that grants the owner only
reading therefore produces readable and writable replacements and backups,
without adding access for other users. Volumes without persistent ACLs are
refused. After resolving an operator-selected symlink, reparse points among
the resolved target's directories are refused by the handle-based reader.
See Microsoft's [DACLs and ACEs](https://learn.microsoft.com/en-us/windows/win32/secauthz/dacls-and-aces)
and [file identity information](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-getfileinformationbyhandleex).

Reported write errors trigger rollback attempts, including when the new
bytes were published before a directory-fsync error. If publication is
uncertain or rollback fails, the error names the retained backup. There is
no transaction journal: a crash, kill, or host failure between files can
leave a migrated prefix and an unmigrated suffix. After an interrupted run,
use `config migrate --dry-run` to identify remaining role changes and compare
**every** named config and roster with the backups from that generation.
The CLI names backups `<file>.bak-<UTC timestamp>`; the library's
`migrate_file` and `migrate_file_and_project_rosters` use `<file>.pre-rename`.
A backup alone does not prove that its live file was published. To finish,
review the dry-run and migrate the remaining files with `--backup` using a
new timestamp, moving any colliding backup aside first. To undo, stop
config/roster writers and restore each original from the same generation's
backup to its resolved target, preserving the symlink and original mode.
Keep the backups until all files load successfully; backups are private
copies and do not themselves record the original mode.

The Windows `lane_env` validator checks the open handle with
`mv_core::secure_open::validate_private_file`: a regular single-link file,
no reparse point, the current user as owner, and a protected DACL granting
only that user, Administrators and SYSTEM. An unreadable DACL is an error.
Windows environment names are compared without ASCII case, including the
existing reserved keys and prefixes. Additional reserved names are
`USERPROFILE`, `HOMEDRIVE`, `HOMEPATH`, `APPDATA`, `LOCALAPPDATA`, `PROGRAMDATA`,
`COMSPEC`, `PATHEXT`, `SYSTEMROOT`, `WINDIR`, `TEMP`, `TMP`, `USERNAME` and
`PSMODULEPATH`; for example `Path` is refused as `PATH`. The file grammar
remains uppercase ASCII keys and LF endings on both systems; CRLF input is
refused, not normalized before sourcing. Unix checks and case sensitivity
stay unchanged. Windows credential `auth_file` validation uses the same
private open, without reading credential bytes. Missing credentials may
still be provisioned later.

Config edits by `add`, `new`, `onboard`, `projects rename`, and `config
migrate` preserve CRLF or LF endings. A changed file mixing CRLF and LF is
refused with exit code 3; convert it to one style and retry. On a migration
that needs changes, missing `--backup` still takes precedence with exit 1
before rendering the edited files.

### Hub mail directory migration

Ordinary projects keep their routing log directly under
`<project>/.multiverse/routing.log` alongside its lock and its fingerprint,
`routing.log.index.fp` ([format](architecture.md)). A `routing.log.index`
left by an earlier version is ignored and can be deleted.
A failed append truncates back to the last complete record; a torn tail
already on disk is moved to `routing.log.torn-<unix-ts>` (mode 0600) so
later writes can continue, and the fingerprint is dropped if it
would point past the new EOF.
The hub project (`multiverse`, resolved via `mv-config` including its
pathless default) isolates its mail files in a dedicated subdirectory,
`<hub>/.multiverse/mail/`, holding `routing.log`, `routing.log.lock`,
`routing.log.index.fp`, and the `.tmp*` staging files used for atomic
fingerprint rewrites. Keeping those files out of
`<hub>/.multiverse` lets worker sandboxes (Codex and Antigravity) from
other projects write only `<hub>/.multiverse/mail` without gaining write
access to fleet-control scripts or the HEAVY queue in `<hub>/.multiverse`.
Lanes dispatched into the hub itself retain their normal project-state
permissions and also receive the live mail-directory grant.

After installing this version:

1. Stop old Multiverse binaries and restart long-running processes with the
   new binary, including board watch, sweep loops, and hub panes. Old binaries
   read the empty tombstone as an empty hub log, showing no tasks or mail.
   Mixing old and new binaries also breaks mutual exclusion for the hub's
   other project-lock users (`start`, `scratch`, and `backlog`): they use
   different lock paths after migration.
2. Let a non-sandboxed caller migrate the hub before relying on worker mail.
   Dispatch prepares the hub's live mail directory before granting access,
   including dispatches into the hub project itself. If preparation falls
   back to the legacy layout, dispatch warns once, names the permissions to
   fix on `<hub>/.multiverse/routing.log.lock` or the mail directory, and
   grants no extra mail access. A forked pair of logs asks you to stop old
   binaries and reconcile both files. Other preparation failures keep a
   generic tail: the lane cannot mail home until a non-sandboxed caller
   migrates the hub.
3. Restart long-running processes again after changing the configured hub
   root: successful config-derived hub detection is cached per config path
   for each process (lookup errors are not cached). An existing `mail/`
   directory also marks a hub, including a fresh hub whose routing log has
   not been created yet.

Hub identity on disk outlives the configured path. An existing
`<project>/.multiverse/mail/` directory (even empty) or the empty
mode-`0400` tombstone at `<project>/.multiverse/routing.log` still marks
that project as the hub after `projects.multiverse.path` points somewhere
else.

To move the hub to a different project:

1. Stop old binaries and long-running processes as above.
2. Remove the old hub's `<old-hub>/.multiverse/mail/` directory and the
   tombstone at `<old-hub>/.multiverse/routing.log`. Until both are gone,
   the old project still identifies as the hub.
3. Point config at the new hub project and restart long-running processes
   so the per-process hub-root cache reloads.

To keep the original project as hub and undo a migration instead, move
`mail/routing.log` and its lock and index sidecars back to
`<hub>/.multiverse/`, remove `mail/` and the tombstone, then let a
non-sandboxed caller migrate again if you still want the `mail/` layout.

The resolver (`mv_state::log::mail_dir`) and automatic migration
(`mv_state::log::migrate_hub_mail`) prevent split brain across upgrades:

1. **Migrated or fresh hub:** if `<hub>/.multiverse/mail/routing.log`
   exists and the legacy log is absent or is the migration tombstone (or
   neither log exists), all callers use `<hub>/.multiverse/mail/`.
2. **Legacy hub and one-time atomic migration:** if only the legacy
   `<hub>/.multiverse/routing.log` exists, readers and writers remain
   compatible with the legacy layout until a non-sandboxed caller acquires
   the legacy `<hub>/.multiverse/routing.log.lock`. Under that lock it
   creates `mail/` at mode `0700`, creates and locks
   `mail/routing.log.lock` at mode `0600`, renames `routing.log.index.fp`
   and any leftover `routing.log.index` into `mail/`, atomically renames `routing.log`
   into `mail/` (same filesystem), fsyncs both directories, leaves an empty
   mode-`0400` tombstone at `<hub>/.multiverse/routing.log`, and leaves the
   legacy lock file in place. A stale old binary that tries to append to
   the legacy path fails loudly on the `0400` tombstone instead of silently
   splitting the log. A sandboxed lane that cannot open or lock the legacy
   lock falls back to the legacy directory for reads; its writes still fail
   until a non-sandboxed caller migrates the hub.
3. **Crash safety and tombstone guard:** a crash before the atomic
   `routing.log` rename leaves the legacy layout working; a crash after it
   leaves `mail/` complete (and the next non-sandboxed caller finishes
   writing the tombstone idempotently). If a reader or writer finds the
   `0400` empty tombstone at `<hub>/.multiverse/routing.log` without a
   `<hub>/.multiverse/mail` directory, it returns a clear error instead of
   treating the log as empty. If `mail/routing.log` coexists with a
   non-empty leftover at the legacy `routing.log` path (for example,
   recreated by an old binary after a crash), resolution and migration
   report a fork error. Stop old binaries and reconcile both logs before
   continuing; neither log is overwritten automatically. An empty leftover
   (for example after `chmod -R u+w` widened the tombstone's mode) is
   treated as the tombstone; a non-sandboxed caller restores mode `0400`
   under the legacy lock. Errors finishing the tombstone are propagated.

## Host timer on Windows

`multiverse timer install|status|refresh|uninstall` uses Task Scheduler on
Windows, with one task for each job: `\Multiverse\sweep-tick-<SID>` and, with
`--status-interval-seconds N`, `\Multiverse\status-write-<SID>`. All users of a
computer share one tree of tasks, so the name ends with the identifier of the
user. The commands, `--dry-run` and the last line of `status` are the same as on
macOS and Linux ([install guide](install.md#host-timer-for-the-quota-park)).

- **Rights.** The task belongs to the current user, runs with least privileges
  and only while that user is signed in. It stores no password and needs no
  administrator.
- **Runs.** A second run never starts beside the first. The task runs on battery
  too, has no time limit, and starts late if the computer was off or asleep. The
  first run is one interval after `install`.
- **Files.** `%LOCALAPPDATA%\multiverse-timer` holds two private files for each
  job: `<job>.xml`, which is the definition of the task, and `<job>.json` with
  the environment and the log file of the job. The definition has no value from
  your configuration, because others may be able to read a task. The logs are in
  the state directory, as on the other systems.
- **How it runs.** The task starts `multiverse timer run-job <job>`, a hidden
  command that reads the `.json` file, starts the job, and ends with its exit
  code. If `multiverse-quiet.exe` is beside `multiverse.exe`, the task starts that
  one, which starts the hidden command without a window. No `cmd` or PowerShell
  takes part.
- **Program.** The task runs the `multiverse.exe` that ran `install`, or the one
  that `MULTIVERSE_INVOCATION` names. That must be the path of an `.exe` without
  further words and without `%` or `$(`. Run `install` again after you move it.
- **Helper.** `multiverse-quiet.exe` takes the name of a job and nothing else. It
  starts only a regular file with the name `multiverse.exe` in its own folder and
  never looks into `PATH`. It ends with the exit code of the job, with 2 for wrong
  words, and with 1 if it could not start the job. It is in the Windows package and
  in a build with `--features quiet-timer`
  ([how to build](install.md#windows-preview)).
- **Which one is used.** `install`, `status` and `refresh` name the program that
  each run starts and say whether a window opens. `install` decides it: run it
  again if you add the helper later. If the helper, or `multiverse.exe` beside it,
  disappears after that, `status` says `loaded: no` and names the file, and
  `refresh` refuses. The task itself only shows an error in Task Scheduler.
- **Refusals.** `install`, `refresh` and `uninstall` refuse a task or a file with
  one of these names that `install` did not make, and one that they cannot read.
  `refresh` also refuses while a tick holds `sweep.lock`.

What differs from macOS and Linux:

- **Without the helper, a console window is open while a job runs.** Windows gives
  a console program a window when Task Scheduler starts it, and a task has no
  setting against that (its `Hidden` setting only hides it in the list of tasks).
  The job itself has no window. If you close the window, the job goes on, but Task
  Scheduler no longer knows that it runs. `sweep.lock` still keeps two ticks apart.
  Ending the task in Task Scheduler can leave the job running in the same way, with
  or without the helper.
- **The status job runs once a minute at most.** `install` refuses a
  `--status-interval-seconds` below 60, the shortest interval that a task can have.
- **The empty folder `\Multiverse` stays in Task Scheduler** after `uninstall`,
  because `schtasks.exe` cannot delete a folder.

Source: [`timer/task_scheduler.rs`](../crates/mv-cli/src/commands/timer/task_scheduler.rs).
Microsoft: [`schtasks /create`](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/schtasks-create),
[settings of a task](https://learn.microsoft.com/en-us/windows/win32/taskschd/taskschedulerschema-settingstype-complextype),
[creation of a console](https://learn.microsoft.com/en-us/windows/console/creation-of-a-console),
[process creation flags](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags).

## See also

- [`docs/roles.md`](roles.md) — what each role is allowed to do once
  configured.
- [`docs/architecture.md`](architecture.md) — which crate owns configuration
  loading and validation.
- The README's [Configuration](../README.md#configuration) section for the
  minimal path to a working config.
- [`docs/install.md`](install.md) for plugin config/state directories and
  the wrapper's refusal to guess a config path.

## Project halts

`multiverse down P [Q ...]` halts only the named projects when they are a
strict subset of configured projects. It writes one JSON marker per project
at `<state_dir>/halt.projects/<project>`, with the same `reason` and `since`
fields, atomic replacement and `halt.lock` mutation lock as the fleet marker.
Names use percent encoding for bytes other than ASCII letters, digits, `-`
and `_`. The reason keeps the `fleet down: ` prefix. The fleet marker at
`<state_dir>/halt` is a file and remains untouched by subset down.

A project halt refuses dispatch, including `--into`, `--force`, queued
launches and Council, with exit 3 and `project P is halted (<reason>, since
<time>); run multiverse up P`. `council` reads the project halt again
immediately before it starts each seat's agent. A halt set while its seats
are starting stops every seat not yet started: each is recorded
`failed-to-start` and its unused pane is closed. Seats already started keep
running, and the command still exits 3. Sweep skips that project's Nexus
ticks and quota resumes. Other projects keep running. An unreadable project record
fails closed for that project. Status, board and other read commands remain
available. `halt status` and the board list project halts; `status --json`
adds a `projects` array under `fleet.halt`, with `name`, `halted`, `kind`,
`reason` and `since` for each halted project. When no project is halted, the
array is omitted and existing halt fields keep their previous values.

`up P` clears only P's project marker after bring-up succeeds, and only if
its reason starts with `fleet down: `. Bare `up` clears the fleet down halt
and all project down halts, including records for dormant or removed
projects. Operator reasons survive both forms. `halt off` still clears only
the fleet marker. Bare `down`, or naming every configured project, keeps the
fleet halt and its existing output. `down --dry-run` writes nothing and
prints `would halt project: P` for each selected project in a subset.
The `down --for-upgrade` alias keeps `upgrade-prep`'s existing fleet halt and
resume-manifest behavior.
