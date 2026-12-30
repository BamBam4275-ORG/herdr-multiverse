# Python / Rust CLI parity

Side-by-side of every Python `multiverse` subcommand and flag against `target/debug/multiverse`. Built from the frozen Python argparse tree (`multiverse.cli.build_parser`, `PYTHONPATH` pointed at the reference checkout) and from this binary's clap `--help` (`crates/mv-cli/src/args.rs`).

Role names on Rust **write** surfaces (config keys, `--role`, help text) use the current names. Python still uses the retired names on the same positions. History readers on both sides accept the old on-disk names. This page translates the names in the tables below; it does not claim byte-identical help prose.

## Role-name translation

| Python (retired) | Rust (current) |
|---|---|
| `orchestrator` / Orchestrator | `nexus` / Nexus |
| `explorer` / Explorer | `scout` / Scout |
| `fixer` / Fixer | `builder` / Builder |
| `librarian` / Librarian | `archivist` / Archivist |
| `reviewer` / Reviewer | `critic` / Critic |
| `oracle` / Oracle | `seer` / Seer |
| `designer` / Designer | `artisan` / Artisan |
| `observer` / Observer | `watcher` / Watcher |
| `council` / Council | `council` / Council (unchanged) |

`nexus` is not a valid `--role` on either side (Python: undispatchable with `orchestrator`; Rust: exit 3). Nexus is launched by `start`.

## How to read this page

- **Match** — same flag name and shape (flag vs value vs repeat). Help prose may differ; that is not a gap by itself.
- **Shape gap** — same flag name, different arity, metavar, or requiredness. Called out in the Notes column and in [Gaps](#gaps).
- **Python-only / Rust-only** — the other parser does not accept the flag or subcommand.
- Global `--config PATH` is on every leaf on both sides and is omitted from per-command tables. `-h` / `--help` likewise. Rust also has `-V` / `--version` on the root (clap); Python has no `--version`.

## Command inventory

Python top-level subcommands: 27. Rust top-level subcommands: 40 (`config`, `down`, `grant`, `heavy`, `import-python`, `onboard`, `pickers`, `queue`, `status`, `timer`, `up`, `upgrade-prep`, and `web` are Rust-only). Counts exclude clap's generated `help` command. Nested Rust-only leaves: `accounts statusline`, `activity show`, `backlog retitle`, `config migrate`, `heavy run`, `heavy status`, `heavy suite`, `heavy suite-rule`, `heavy suite-serve`, `heavy suite-service install`, `heavy suite-service uninstall`, `heavy suite-service status`, `projects rename`, `queue list`, `queue cancel`, `timer install`, `timer status`, `timer refresh`, and `timer uninstall`.

| Command | Python | Rust |
|---|---|---|
| `accounts` | yes | yes |
| `accounts lend` | yes | yes |
| `accounts limit` | yes | yes |
| `accounts prefer` | yes | yes |
| `accounts reset` | yes | yes |
| `accounts statusline` | — | yes (Rust-only) |
| `accounts trip` | yes | yes |
| `accounts usage` | yes | yes |
| `activity` | yes | yes |
| `activity broadcast` | yes | yes |
| `activity close` | yes | yes |
| `activity inbox` | yes | yes |
| `activity nudge` | yes | yes |
| `activity reply` | yes | yes |
| `activity send` | yes | yes |
| `activity show` | — | yes (Rust-only) |
| `activity update` | yes | yes |
| `add` | yes | yes |
| `backlog` | yes | yes |
| `backlog add` | yes | yes |
| `backlog annotate` | yes | yes |
| `backlog answer` | yes | yes |
| `backlog ask` | yes | yes |
| `backlog done` | yes | yes |
| `backlog list` | yes | yes |
| `backlog mark-asked` | yes | yes |
| `backlog reopen` | yes | yes |
| `backlog reprioritize` | yes | yes |
| `backlog retitle` | no | yes |
| `backlog show` | yes | yes |
| `board` | yes | yes |
| `check` | yes | yes |
| `council` | yes | yes |
| `directives` | yes | yes |
| `directives set` | yes | yes |
| `directives show` | yes | yes |
| `dispatch` | yes | yes |
| `doctor` | yes | yes |
| `down` | — | yes (Rust-only) |
| `grant` | — | yes (Rust-only) |
| `halt` | yes | yes |
| `halt off` | yes | yes |
| `halt on` | yes | yes |
| `halt status` | yes | yes |
| `health` | yes | yes |
| `heavy` | — | yes (Rust-only) |
| `heavy run` | — | yes (Rust-only) |
| `heavy status` | — | yes (Rust-only) |
| `heavy suite` | — | yes (Rust-only) |
| `heavy suite-rule` | — | yes (Rust-only) |
| `heavy suite-serve` | — | yes (Rust-only) |
| `heavy suite-service install` | — | yes (Rust-only) |
| `heavy suite-service uninstall` | — | yes (Rust-only) |
| `heavy suite-service status` | — | yes (Rust-only) |
| `import-python` | — | yes (Rust-only) |
| `inspect` | yes | yes |
| `new` | yes | yes |
| `notify` | yes | yes |
| `onboard` | — | yes (Rust-only) |
| `pickers` | — | yes (Rust-only) |
| `presence` | yes | yes |
| `projects` | yes | yes |
| `projects rename` | — | yes (Rust-only) |
| `queue` | — | yes (Rust-only) |
| `queue cancel` | — | yes (Rust-only) |
| `queue list` | — | yes (Rust-only) |
| `result` | yes | yes |
| `review-policy` | yes | yes |
| `scratch` | yes | yes |
| `scratch close` | yes | yes |
| `scratch open` | yes | yes |
| `scratch read` | yes | yes |
| `seat` | yes | yes |
| `seat show` | yes | yes |
| `start` | yes | yes |
| `status` | — | yes (Rust-only) |
| `stop` | yes | yes |
| `sweep` | yes | yes |
| `tasks` | yes | yes |
| `timer` | — | yes (Rust-only) |
| `timer install` | — | yes (Rust-only) |
| `timer status` | — | yes (Rust-only) |
| `timer refresh` | — | yes (Rust-only) |
| `timer uninstall` | — | yes (Rust-only) |
| `up` | — | yes (Rust-only) |
| `upgrade-prep` | — | yes (Rust-only) |
| `web` | — | yes (Rust-only) |
| `workers` | yes | yes |
| `worktrees` | yes | yes |
| `config` | — | yes (Rust-only) |
| `config migrate` | — | yes (Rust-only) |

## Global flags

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--config PATH` | yes | yes | Same name; default resolution differs (`$MULTIVERSE_CONFIG` / plugin config dir). |
| `-h` / `--help` | yes | yes | |
| `-V` / `--version` | — | yes | Clap default on the Rust root. |

## Per-command surface

### `accounts`

Rust about: List accounts or manage seat availability

No flags besides global `--config` / `--help`.

### `accounts lend`

Rust about: Set interactive seat lending

| Positional | Python | Rust |
|---|---|---|
| `seat` | required | required |
| `state` | required | required |

No flags besides global `--config` / `--help`.

### `accounts limit`

Rust about: Set a seat capacity limit

| Positional | Python | Rust |
|---|---|---|
| `seat` | required | required |
| `cap` | optional, nargs=? | optional |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--off` | flag | flag |  |

### `accounts prefer`

Rust about: Set the preferred seat

| Positional | Python | Rust |
|---|---|---|
| `seat` | optional, nargs=? | variadic (1+ seat names in preference order), required unless `--clear`, conflicts with `--clear` |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--clear` | flag | flag |  |

### `accounts reset`

Rust about: Reset a pool breaker

| Positional | Python | Rust |
|---|---|---|
| `pool` | required | required |

No flags besides global `--config` / `--help`.

### `accounts statusline`

Rust-only. Python has no matching subcommand.

Rust about: Install or remove a claude seat's usage statusLine

No positionals. Requires one of `--install` or `--uninstall` (hidden internal `--emit` / `--state-dir` flags are written by `--install` for Claude Code to invoke, not user-facing).

| Flag | Shape | Help |
|---|---|---|
| `--install` | ACCOUNT | Set statusLine in the seat's settings.json to report its usage |
| `--uninstall` | ACCOUNT | Remove the usage statusLine from the seat's settings.json |
| `--dry-run` | flag | Print the settings.json diff; write nothing |
| `--force` | flag | Replace or remove a statusLine Multiverse did not write |

### `accounts trip`

Rust about: Trip a pool breaker

| Positional | Python | Rust |
|---|---|---|
| `pool` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--kind` | VAL {budget, rolling, weekly} | KIND |  |
| `--until` | ISO8601 | TIMESTAMP |  |

### `accounts usage`

Rust about: Show account usage

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--detail` | ACCOUNT | ACCOUNT | Same optional flag taking an account name. |
| `--json` | — | flag | Rust-only (task `20261117-builder-0cbb48`, Scout finding `20261117-scout-c950ad`#4). Emits one line of JSON instead of the text table/tables; never changes the plain-text output. |

**`--json` shape (stable script surface).** Bare `accounts usage --json`
prints one JSON array, one object per configured account, sorted by
account name, alphabetical keys:

```json
[{"account": "scout-1", "gauge": {"label": "daily window", "observed_at": null, "percent_left": 42, "resets_at": null, "stale": false}, "grants": {"active_count": 0, "reservations": [], "reserved_lanes": 0}, "last_error": null, "pool": "grok:test", "source": "builtin:grok", "status": null, "usage": "42% left · daily window", "warn": null}]
```

- `account` — the configured account name.
- `pool` — the pool the account belongs to.
- `source` — `builtin:<vendor>` for a seat read by its builtin vendor
  reader, or `provider:file` / `provider:command` / `provider:http-json`
  for a configured `[accounts.<name>.usage]` table.
- `last_error` — the configured provider's last fixed refresh error kind
  (`timeout`, `http_status`, `parse`, `auth_missing`, `spawn`), or `null`.
  The text line appends `· provider error: <kind>` for the same state.
- `grants` — this seat's targeted operator lane grants
  (`active_count`, `reservations[]`, `reserved_lanes`).
- `gauge` — structured gauge object (`percent_left`, `label`, `resets_at`,
  `observed_at`, `stale`), or `null` when no gauge reading exists for the
  pool.
- `usage` — the same gauge/grok-summary text the plain line shows after the
  account name, or `null` for "unknown" (no usage source produced
  anything).
- `status` — the breaker/draining suffix (`FENCED`/`FENCED (manual)` and
  its detail), with the text line's leading `" · "` stripped, or `null`
  when there is none.
- `warn` — the WARN line's trailing message (grok session-volume warning),
  or `null`.

`accounts usage --detail ACCOUNT --json` prints one JSON object instead,
with the per-day/per-project tables as typed arrays — field names taken
straight from `mv_engine::grok_usage::{DailyUsage,ProjectUsage}`:

```json
{"account": "scout-2", "by_day": [{"day": "2026-11-17", "estimated_tokens": 1000, "sessions": 1}], "by_project": [{"estimated_tokens": 1000, "project": "demo", "sessions": 1}], "reason": null, "vendor": "grok"}
```

`by_day`/`by_project` are `null` together with a `reason` of
`"unsupported_vendor"` (any vendor but grok) or `"no_sessions"` (a grok
account with no sessions in the window) — never a partial pair.

### `activity`

Rust about: Send messages and inspect task activity

No flags besides global `--config` / `--help`.

### `activity broadcast`

Rust about: Broadcast a message

| Positional | Python | Rust |
|---|---|---|
| `message` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--ask` | — | flag | New in Rust (card `20261115-b-d4cf40`): requests a reply from each recipient, same per-recipient semantics as `activity send --ask`. |
| `--id` | ID | ID |  |

### `activity close`

Rust about: Close a message thread

| Positional | Python | Rust |
|---|---|---|
| `seq` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--reason` | VAL, required | TEXT, required |  |

### `activity inbox`

Rust about: Read the activity inbox

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--as-orchestrator` | flag | — | Rejected outright (`UnknownArgument`); no alias. Use `--as-nexus`. |
| `--as-nexus` | — | flag | Rust-only spelling of Python's `--as-orchestrator`; handler reads it to authorize acknowledgment. |
| `--limit` | N | N |  |
| `--peek` | flag | flag | Conflicts with `--replay-since` / `--replay-last`. |
| `--replay-last` | N | N | Re-show the last N messages without acknowledging. Conflicts with `--replay-since`, `--peek`, and `--as-nexus`. |
| `--replay-since` | SEQ | SEQ | Re-show every message from this event forward without acknowledging. Conflicts with `--replay-last`, `--peek`, and `--as-nexus`. |

### `activity nudge`

Rust about: Nudge project coordinators

| Positional | Python | Rust |
|---|---|---|
| `projects` | optional, nargs=* | optional, variadic |

No flags besides global `--config` / `--help`.

### `activity reply`

Rust about: Reply to a message

| Positional | Python | Rust |
|---|---|---|
| `seq` | required | required |
| `message` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--id` | ID | ID |  |

`reply Holder#SEQ`, run by the ask's own sender rather than its holder, still
posts the answer as the holder — but the stored line and every printed view
(`inbox`/`show`/`replay`) now mark it `relayed_by=<sender>`/`(relayed by
<sender>)`, and the sender's own `[activity.pairs]` permission into the
holder is re-checked at reply time, the same as `close`'s remote-close check
(card `20261116-b-57998b` finding 2, `20261116-b-40aecf`). A reply the
holder posts itself is unaffected and unmarked.

### `activity send`

Rust about: Send a project message

| Positional | Python | Rust |
|---|---|---|
| `project` | required | required |
| `message` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--ask` | flag | flag | Rust sends a fixed phone notice only for a hub recipient, through the shared rate-limited sender with sender deduplication. Other project mail uses the nudge. Ask delivery and exit status are independent of alert failures. |
| `--id` | ID | ID |  |
| `--not-a-reply` | flag | flag |  |
| `--re` | N | SEQ |  |

### `activity show`

Rust-only. Python has no matching subcommand.

Rust about: Print one message in full, read-only

| Positional | Rust |
|---|---|
| `seq` | required (`SEQ` or `Project#SEQ`) |

No flags besides global `--config` / `--help`.

### `activity update`

Rust about: Update card progress

| Positional | Python | Rust |
|---|---|---|
| `card` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--note` | VAL | TEXT |  |
| `--phase` | VAL, required {finding, wait, working} | PHASE, required {working, finding, wait} |  |

### `add`

Rust about: Register an existing project

| Positional | Python | Rust |
|---|---|---|
| `path` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--dry-run` | flag | flag |  |
| `--name` | VAL | NAME |  |
| `--seat` | — | SEAT | Rust-only. Writes `seat = "SEAT"` into the new `[projects.<name>]` table; an unknown seat exits 2 before anything is written. |

### `backlog`

Rust about: Manage durable project backlog cards

No flags besides global `--config` / `--help`.

### `backlog add`

Rust about: Add a backlog card

| Positional | Python | Rust |
|---|---|---|
| `title` | required, nargs=+ | required, variadic (`<title>...`) |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--due` | YYYY-MM-DD | DATE |  |
| `--priority` | VAL {P1, P2, P3} | PRIORITY |  |
| `--role` | VAL | ROLE | Python free text; Rust closed worker-role list. |
| `--source` | VAL | SOURCE | Rust also accepts `#`, e.g. `proj#6000`; see source grammar below. |
| `--why` | VAL | TEXT |  |

### `backlog annotate`

Rust about: Annotate a backlog card

| Positional | Python | Rust |
|---|---|---|
| `item` | required, nargs=+ | required |

Python's cwd-scoped backlog writes take `nargs='+'` on the item positional so a mistaken project-name token is explained in-handler rather than as argparse surplus. Rust takes a single `item` positional plus a hidden trailing overflow positional so mistaken extra tokens still reach the in-handler refusal.

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--note` | VAL, required | TEXT |  |

### `backlog answer`

Rust about: Record an answer

| Positional | Python | Rust |
|---|---|---|
| `item` | required, nargs=+ | required |

Python's cwd-scoped backlog writes take `nargs='+'` on the item positional so a mistaken project-name token is explained in-handler rather than as argparse surplus. Rust takes a single `item` positional plus a hidden trailing overflow positional so mistaken extra tokens still reach the in-handler refusal.

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--note` | VAL, required | TEXT |  |

### `backlog ask`

Rust about: Record a question for the operator

| Positional | Python | Rust |
|---|---|---|
| `question` | required, nargs=+ | required, variadic (`<question>...`) |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--option` | repeat TEXT | repeat TEXT |  |
| `--ordinary` | absent | flag | Rust-only. Every option can be undone and none deletes, spends, touches credentials, or changes production or a release, so the card may be answered with one click on the [local page](configuration.md#answering-an-ordinary-question). |
| `--priority` | VAL {P1, P2, P3} | PRIORITY |  |
| `--recommend` | N, required | N |  |
| `--role` | VAL | ROLE | Python free text; Rust closed worker-role list. |
| `--source` | VAL | SOURCE | Same Rust source grammar as `backlog add`. |
| `--why` | VAL | TEXT |  |

### `backlog done`

Rust about: Complete a backlog card

| Positional | Python | Rust |
|---|---|---|
| `item` | required, nargs=+ | required |

Python's cwd-scoped backlog writes take `nargs='+'` on the item positional so a mistaken project-name token is explained in-handler rather than as argparse surplus. Rust takes a single `item` positional plus a hidden trailing overflow positional so mistaken extra tokens still reach the in-handler refusal.

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--evidence` | VAL | TEXT |  |

### `backlog list`

Rust about: List backlog cards

| Positional | Python | Rust |
|---|---|---|
| `projects` | optional, nargs=* | optional, variadic |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--all` | flag | flag |  |
| `--done` | flag | flag |  |
| `--open` | flag | flag |  |

### `backlog mark-asked`

Rust about: Mark a card as asked

| Positional | Python | Rust |
|---|---|---|
| `item` | required, nargs=+ | required |

Python's cwd-scoped backlog writes take `nargs='+'` on the item positional so a mistaken project-name token is explained in-handler rather than as argparse surplus. Rust takes a single `item` positional plus a hidden trailing overflow positional so mistaken extra tokens still reach the in-handler refusal.

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--option` | repeat TEXT | repeat TEXT |  |
| `--recommend` | N, required | N, required | Required integer on both sides (Rust parses `i64` in clap and validates 1-based range in handler). |

### `backlog reopen`

Rust about: Reopen a backlog card

| Positional | Python | Rust |
|---|---|---|
| `item` | required, nargs=+ | required |

Python's cwd-scoped backlog writes take `nargs='+'` on the item positional so a mistaken project-name token is explained in-handler rather than as argparse surplus. Rust takes a single `item` positional plus a hidden trailing overflow positional so mistaken extra tokens still reach the in-handler refusal.

No flags besides global `--config` / `--help`.

### `backlog reprioritize`

Rust about: Change card priority

| Positional | Python | Rust |
|---|---|---|
| `item` | required, nargs=+ | required |

Python's cwd-scoped backlog writes take `nargs='+'` on the item positional so a mistaken project-name token is explained in-handler rather than as argparse surplus. Rust takes a single `item` positional plus a hidden trailing overflow positional so mistaken extra tokens still reach the in-handler refusal.

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--priority` | VAL, required {P1, P2, P3} | PRIORITY |  |

### `backlog retitle`

Rust about: Change card title

| Positional | Python | Rust |
|---|---|---|
| `item` | — | required |
| `title` | — | required, variadic |

No flags besides global `--config` / `--help`. Rust-only; appends a standard `v=1` `event=backlog` (`title=`) record and a `retitled from: <old>` `event=annotation` record so older readers fold it unchanged.

### `backlog show`

Rust about: Show a backlog card

| Positional | Python | Rust |
|---|---|---|
| `item` | required, nargs=+ | required |

Python's cwd-scoped backlog writes take `nargs='+'` on the item positional so a mistaken project-name token is explained in-handler rather than as argparse surplus. Rust takes a single `item` positional plus a hidden trailing overflow positional so mistaken extra tokens still reach the in-handler refusal.

No flags besides global `--config` / `--help`.

### `board`

Rust about: Show the task board

| Positional | Python | Rust |
|---|---|---|
| `projects` | optional, nargs=* | optional, variadic |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--active` | flag | flag |  |
| `--all` | flag | flag |  |
| `--by-project` | flag | flag |  |
| `--cards-per-row` | VAL {1, 2, auto} | {auto,1,2} | Same `{auto,1,2}` default auto. |
| `--here` | flag | flag |  |
| `--limit` | {auto,N} | {auto,N} | Same `{auto,N}` default auto. Off a tty, `auto` falls back to 10 cards. |
| `--no-color` | flag | flag | Same as `--color never`. Wins if both `--color` and `--no-color` are passed. |
| `--color` | — | {always,auto,never} | Rust-only (card `20261122-b-71379f`). Default `auto`: only a confirmed color terminal, including a Herdr pane (`crates/mv-cli/src/args.rs`). |
| `--no-reconcile` | flag | flag |  |
| `--read-only` | flag | flag |  |
| `--status` | repeat {blocked,in-progress,backlog} {backlog, blocked, in-progress} | repeat {blocked,in-progress,backlog} | Repeatable column filter; a single selected column uses the full width. |
| `--watch` | SECONDS | SECONDS | Optional SECONDS (`nargs='?'` / clap `num_args(0..=1)`). Bare `--watch` uses `[board].refresh_seconds` (default 300s). |

### `check`

Rust about: Report readiness (exit 0 ready, 3 needs configuration)

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--dispatch-only` | flag | flag |  |
| `--no-reconcile` | flag | flag |  |
| `--read-only` | flag | flag |  |
| `--verbose` | flag | flag |  |

### `council`

Rust about: Ask Council; execution requires --yes

| Positional | Python | Rust |
|---|---|---|
| `path` | required | required |
| `question` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--dry-run` | flag | flag |  |
| `--timeout` | SECONDS | SECONDS |  |
| `--yes` | flag | flag |  |

### `directives`

Rust about: Manage standing project directives

No flags besides global `--config` / `--help`.

### `directives set`

Rust about: Set a directive

| Positional | Python | Rust |
|---|---|---|
| `projects` | optional, nargs=* | optional, variadic |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--body` | VAL, required | TEXT |  |
| `--until` | ISO8601 | TIMESTAMP |  |

### `directives show`

Rust about: Show project directives

| Positional | Python | Rust |
|---|---|---|
| `projects` | optional, nargs=* | optional, variadic |

No flags besides global `--config` / `--help`.

### `dispatch`

Rust about: Dispatch a scoped task to a worker; execution requires --yes

| Positional | Python | Rust |
|---|---|---|
| `path` | required | required |
| `task` | required | required unless `--from-revise` (conflicts with it) |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--column` | COLUMN {Execute, Explore, Review} | COLUMN |  |
| `--commits` | repeat SHA | repeat SHA | Repeatable, oldest first. Warns and ignores unless exactly one `--reviewing` id. |
| `--covers-card` | — | flag | Rust-only. A merge closes linked backlog cards. A card that gained a note after the link is annotated and left open instead. A standalone `covers-card` token in the title or goal also counts. |
| `--allow-production-host NAME` | — | flag, repeatable | Rust-only. Lets this lane reach a host in its own project's `production_hosts`; any other name is refused (exit 1). Not inherited by a re-dispatch. |
| `--dry-run` | flag | flag |  |
| `--exclude-vendor` | repeat VENDOR | repeat VENDOR |  |
| `--force` | flag | flag |  |
| `--from-revise` | — | TASK_ID | Rust-only. Re-dispatches a task from its original brief and `revise` sidecar; replaces the `task` positional. |
| `--full` | flag | flag |  |
| `--input` | repeat PATH | repeat PATH | Rust readers receive absolute read-in-place pointers; writers retain input copies. See behavior below. |
| `--into` | TASK_ID | TASK_ID |  |
| `--no-reconcile` | flag | flag |  |
| `--prefer` | — | repeat SEAT | Rust-only. Seats to try first when eligible, in order; overrides the fleet preference. |
| `--reviewing` | repeat TASK_ID | repeat TASK_ID |  |
| `--role` | ROLE {council, designer, explorer, fixer, librarian, observer, oracle, orchestrator, reviewer} | ROLE | Python choices are old role keys (default explorer); Rust write surface uses current names only. |
| `--scope` | repeat PATH | repeat PATH |  |
| `--timeout` | SECONDS | SECONDS |  |
| `--title` | TEXT | TITLE |  |
| `--wait` | flag | flag |  |
| `--wait-for-seat` | flag | flag |  |
| `--wait-for-seat-seconds` | SECONDS | SECONDS |  |
| `--yes` | flag | flag |  |

Rust intentionally accepts `--input` for read-only roles (Scout, Seer,
Archivist and Critic), where frozen Python refuses it. Each existing file
is resolved against the invocation cwd and canonicalized, then listed in a
`Read these inputs:` brief section. Preview and execution share that
section; readers create no input copies or worktree. Duplicate basenames
are allowed for readers. Writer behavior is unchanged: files are copied to
`.multiverse/inputs/<task-id>/<basename>` in their lane, with colliding
basenames refused. Missing files and directories still fail. `--scope`
still warns for a reader, and a citation of a nonexistent shared
`.multiverse/input/<name>` still fails; a pointer does not create that path.

Rust-only (card `20260914-b-811e56`'s check, extended by `20261230-b-2b030c`):
when a writer's goal cites `` `.multiverse/input/<name>` `` in a code span and
an `--input` lands under that name, the goal in the brief names the copy,
`.multiverse/inputs/<task-id>/<name>`, instead. That holds for `--dry-run`,
queued and `--into` briefs too; the task text a queue ticket keeps stays as
written. A symlink lands, and is cited, under its target's name. A cited name
no `--input` has is still refused, and a name with an angle bracket is a
placeholder, not a citation. `--from-revise` keeps the stored path while it
reuses the original's lane; in any other lane the file must be passed with
`--input` again. Frozen Python leaves the cited path as written.

Rust-only (card `20261219-b-888291`): when the goal names task ids of the
same project, dispatch snapshots each cited task's `result.md` into
`.multiverse/tasks/<new-id>/cited/<cited-id>.result.md` (mode 0400) and adds
a `Cited task results (read-only copies)` section after the context section.
That section lists each copy, plus ids that were not found, truncated past
256 KiB, skipped past 8 files, or refused because the file resolves outside
the project or is not a `result.md`. The main checkout is searched before
lane worktrees. Resolution happens at actual launch, so a queued ticket's
frozen brief and an `--into` round get it too; `--dry-run` previews the
copies and the section without writing anything. Frozen Python has no
equivalent; a brief citing no task id is byte-identical to before.

### `doctor`

Rust about: Check installation prerequisites (exit 0 pass, 1 fail)

No flags besides global `--config` / `--help`.

Rust-only: a `warning:` line, not counted as an issue, for each vendor a
project's `roster.toml` puts in a role chain that `config.toml`'s chain for
that role leaves out (see [Roster files](configuration.md#roster-files)).

### `down`

Rust-only. Python has no matching subcommand.

Rust about: Halt dispatch, ask each project's Nexus to wrap, then close its workspace

| Positional | Rust |
|---|---|
| `projects...` | optional, variadic (defaults to every configured project, including the hub) |

| Flag | Shape | Help |
|---|---|---|
| `--reason` | TEXT, default `operator requested` | Reason recorded on the halt |
| `--timeout` | SECONDS, default `1800` | Seconds to wait for each project to wrap (`0` means forever) |
| `--dry-run` | flag | Show the plan without performing the operation |
| `--for-upgrade` | flag | Prepare the fleet for a host or binary upgrade (alias for `multiverse upgrade-prep`) |

### `grant`

Rust-only. Python has no matching subcommand.

Rust about: Reserve fleet lanes for a project and tell its Nexus; --list, --revoke, or --notify manage grants

| Positional | Rust |
|---|---|
| `project` | required unless `--list`, `--revoke`, or `--notify`; with `--list`, filters to that project |

| Flag | Shape | Help |
|---|---|---|
| `--lanes` | N | Lanes to reserve, a positive whole number (default 1) |
| `--seat` | SEAT | Only dispatches on this seat may use the grant |
| `--for` | DURATION | How long the grant lasts, e.g. 30m, 2h, 1h30m, 1d (default 2h, at most 30d) |
| `--role` | ROLE | Role the grant is limited to |
| `--reason` | TEXT | Why the lanes are granted (redacted before it is stored) |
| `--card` | CARD_ID | Open backlog card ID (or unique prefix) to name in the grant notice |
| `--brief` | PATH | Brief path to name in the grant notice |
| `--list` | flag | List grants without changing them |
| `--revoke` | GRANT_ID | Revoke a grant, releasing its unused lanes; running workers are not stopped |
| `--notify` | GRANT_ID | Send a grant's pending notices, or retry a failed one once |

`--list`, `--revoke`, and `--notify` are separate modes; each conflicts with
the create-only flags (`--lanes`, `--seat`, `--for`, `--role`, `--reason`,
`--card`, `--brief`) and with the other two modes. Values are validated in
`commands::grant`, not in clap.

### `halt`

Rust about: Control the fleet halt

No flags besides global `--config` / `--help`.

### `halt off`

Rust about: Clear the fleet halt

No flags besides global `--config` / `--help`.

### `halt on`

Rust about: Halt new work

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--reason` | TEXT | TEXT |  |

### `halt status`

Rust about: Show fleet halt status

No flags besides global `--config` / `--help`.

### `health`

Rust about: Report fleet health

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--json` | flag | flag |  |

### `heavy`

Rust-only. Python has no matching subcommand.

Rust about: Serialize heavy commands through FIFO job slots

No flags besides global `--config` / `--help`.

### `heavy run`

Rust-only. Python has no matching subcommand.

Rust about: Hold a slot until the wrapped command and its inheriting descendants exit

| Positional | Rust |
|---|---|
| `CMD...` | required, after `--`; the command and its arguments |

| Flag | Shape | Help |
|---|---|---|
| `--pool` | POOL {local, remote, auto}, default `local` | Pool to admit against; auto selects remote when configured |
| `--task` | ID | Optional task ID for status attribution |
| `--label` | TEXT | Short display label; redacted before storing |
| `--wait` | DURATION | Maximum queue wait, e.g. 30m or 1h30m (default `[heavy] default_wait`); conflicts with `--no-wait` |
| `--no-wait` | flag | Refuse immediately if the slot is busy (exit 1) |

Busy or timed out exits 1, usage 2, configuration 3; otherwise the child's exit code passes through (signal deaths as 128+n). Configuration: [`[heavy]`](configuration.md#heavy-heavy-job-slots).

### `heavy status`

Rust-only. Python has no matching subcommand.

Rust about: Read holder and FIFO waiter snapshots without creating state

| Flag | Shape | Help |
|---|---|---|
| `--json` | flag | Emit machine-readable JSON |
| `--pool` | POOL {local, remote} | Restrict status to one pool |

### `import-python`

Rust-only. Python has no matching subcommand.

Rust about: Copy a Python install's config and fleet state into this install's config/state directories (copies only; never moves or deletes the source)

| Flag | Shape | Help |
|---|---|---|
| `--from` | DIR | Source directory to copy from (default: `$HOME/.config/multiverse`) |
| `--dry-run` | flag | Show the plan without performing the operation |
| `--force` | flag | Overwrite an existing destination file |

### `inspect`

Rust about: Inspect project context

| Positional | Python | Rust |
|---|---|---|
| `paths` | required, nargs=+ | required, variadic |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--lines` | START:END | START:END | Parser accepts START:END, N, and N-M. |
| `--match` | TEXT | TEXT |  |
| `--reason` | VAL, required | TEXT, required |  |

### `new`

Rust about: Create, register, and start a project

| Positional | Python | Rust |
|---|---|---|
| `name` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--dry-run` | flag | flag |  |
| `--path` | DIR | PATH |  |
| `--seat` | — | SEAT | Rust-only. Same as `add --seat`; an unknown seat exits 2 before any directory is created. |
| `--yes` | flag | flag |  |

The final `start` runs in-process from the same resolved config file, so a global `--config <path>` applies to both the registration and the start.

### `notify`

Rust about: Queue, flush or check operator notifications

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--check` | — | flag | Rust-only and read-only: lists the messages ntfy holds for the topic (time, priority, title) and the number left today. Conflicts with `--flush` and with `--project`, `--title`, `--message`, `--tag` and the episode flags. |
| `--episode-key` | KEY | KEY |  |
| `--episode-state` | PATH | PATH | JSON episode file; only used together with `--episode-key`. |
| `--flush` | flag | flag | Rust-only bounds: records over 24 hours old are not sent but logged as expired in `notify-sent.jsonl`, kept in full in `notify-digested.jsonl` and mailed to the hub once, and replays count against the fleet hourly cap. It stops at the first 429, refusal, server error, timeout or network failure. `sweep --tick` runs it too, at most five pushes per tick, and without a topic only to let old records expire. |
| `--message` | MESSAGE | TEXT |  |
| `--priority` | VAL {default, high, low, urgent} | PRIORITY |  |
| `--project` | NAME | PROJECT |  |
| `--tag` | repeat TAG | repeat TAG | Repeatable; joined with commas on the ntfy `Tags` header. |
| `--title` | TITLE | TITLE |  |

Rust-only output: `sent` is followed by the server's message id, time and HTTP
status; a 2xx without a readable id prints `accepted, no id` and is not queued;
stderr names why a failed push was queued. With no topic configured both sides
still print `ntfy unreachable, queued to outbox`; Rust adds a line naming the
topic file when that file is empty or unreadable, or when no config was named.
Both sides keep 200 queued records and drop the oldest; Rust also writes a line
with `"status": "dropped"` for each to `notify-sent.jsonl`, and drops none while
that file cannot be written.

### `onboard`

Rust-only. Python has no matching subcommand.

Rust about: Interactive first-run setup: write config, seats, chains, models, and the first project

No positionals.

| Flag | Shape | Help |
|---|---|---|
| `--non-interactive` | flag | Apply recommended defaults without prompting |
| `--dry-run` | flag | Show the plan without performing the operation |
| `--yes` | flag | Explicitly authorize the operation (here: merging new seats into a config that already has accounts) |
| `--project` | PATH | Register this existing git repository as the first project |
| `--name` | NAME | Configured name for `--project` |
| `--start` | flag | After adding the first project, run `multiverse start` |

### `presence`

Rust about: Report operator presence (exit 2 if unknown)

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--json` | flag | flag |  |

### `projects`

Rust about: List or manage configured projects

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--names` | flag | flag |  |

### `projects rename`

Rust-only. Python has no matching subcommand.

Rust about: Rename a registered project (and optionally move its repo directory)

| Positional | Rust |
|---|---|
| `old` | required (current registered project name) |
| `new` | required (new project name) |

| Flag | Shape | Help |
|---|---|---|
| `--path` | NEW_DIR | Move the project directory to NEW_DIR and repair git worktrees |
| `--dry-run` | flag | Show the plan without performing the operation |
| `--wait` | DUR | Wait up to DUR (e.g. 30s, 5m) for running lanes to finish before renaming |

Behavior, locks, and the rewritten-state inventory: [Renaming a project](configuration.md#renaming-a-project-multiverse-projects-rename).

### `queue`

Rust-only. Python has no matching subcommand.

Rust about: List or cancel tickets in the fleet dispatch queue

Default verb is `list`. `--json` is accepted on `queue` and on `queue list`.

| Flag | Shape | Help |
|---|---|---|
| `--json` | flag | One JSON object (`schema_version`, `waiting[]`, `wait_seconds_by_project`) instead of the text table; never includes brief text |

Text columns: POSITION, TASK, PROJECT, ROLE, WAIT, ETA, LAST SKIP. LAST SKIP is the most recent telemetry `skip` reason for that ticket, if any. The enqueue recorded it when full seats queued the ticket, otherwise a drain round did. `queue list` does not re-probe it, so it is the last observation, not necessarily the current blocker. JSON keeps the field name `skip_reason`. Wait uses `format_elapsed` (the workers AGE formatter). ETA is `median(start wait_seconds) * ceil(position / free_slots)` when telemetry has at least three `start` events and Herdr occupancy is known; otherwise `?`. A zero free-slot count uses 1 for the ceil so ETA is never "now". Missing or empty queue: `queue empty` (text) or `waiting: []` (JSON), exit 0, creates nothing.

### `queue list`

Rust about: List waiting tickets (the default)

Same `--json` as `queue`.

### `queue cancel`

Rust about: Remove a waiting ticket; the task id must be exact

| Positional | Rust |
|---|---|
| `task` | required; exact task id, not a prefix |

Exit 0 on remove. Exit 1 if the routing log already names the id as `event=dispatch` or `event=started`, or under `MULTIVERSE_READ_ONLY=1` (no write). Exit 3 for an unknown id. Exit 2 for missing argv (clap).

### `result`

Rust about: Read a task result

| Positional | Python | Rust |
|---|---|---|
| `task_id` | required | required |

No flags besides global `--config` / `--help`.

### `review-policy`

Rust about: Show effective review policy

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--lane` | TASK_ID | TASK_ID |  |

### `scratch`

Rust about: Manage isolated scratch panes

No flags besides global `--config` / `--help`.

### `scratch close`

Rust about: Close a scratch pane

| Positional | Python | Rust |
|---|---|---|
| `pane` | optional, nargs=? | optional |

No flags besides global `--config` / `--help`.

### `scratch open`

Rust about: Open a scratch pane

No flags besides global `--config` / `--help`.

### `scratch read`

Rust about: Read scratch output

| Positional | Python | Rust |
|---|---|---|
| `pane` | optional, nargs=? | optional |

No flags besides global `--config` / `--help`.

### `seat`

Rust about: Inspect an account seat

No flags besides global `--config` / `--help`.

### `seat show`

Rust about: Show seat state

| Positional | Python | Rust |
|---|---|---|
| `seat` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--json` | flag | flag |  |

### `start`

Rust about: Start or focus Nexus for the current or selected projects

With no project arguments and no `--all`, Rust resolves the registered project
for the current working directory (including `multiverse` when run from its
home directory), focusing its open Nexus pane if already running or starting it
as `multiverse start <project>` otherwise; outside any registered project, it
keeps the configured-projects listing and adds a one-line hint.

| Positional | Python | Rust |
|---|---|---|
| `projects` | optional, nargs=* | optional, variadic |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--all` | flag | flag |  |
| `--dashboard` | flag | flag |  |
| `--reseed` | flag | flag | Rust also re-points a Nexus on a current seed when an earlier prompt never landed, and closes with `reloaded X of Y; ...` instead of `opened X of Y` ([Owed re-points](configuration.md#owed-re-points)) |

### `status`

Rust-only. Python has no matching subcommand.

Rust about: Read or atomically write the versioned fleet status feed

No positionals. Plain `status` with neither `--json` nor `--write` prints a short text view: one line per project with its seat, queue, and `single-vendor review` / `critic may borrow` flag, plus any borrowed Critics, read from config and routing logs only (never Herdr, never a write).

| Flag | Shape | Help |
|---|---|---|
| `--json` | flag | Emit machine-readable JSON |
| `--write` | flag | Write <state>/status/status.json atomically (mode 0600) |
| `--trigger` | SOURCE {command, event, tick, timer} | Hidden; requires `--write`. Snapshot producer trigger (`producer.trigger`) |
| `--interval-seconds` | N (≥ 1) | Hidden; requires `--write`. Periodic producer's interval, recorded as `producer.interval_s` |

Emits one line of schema v1 JSON (`schema_version: 1`, `kind: "multiverse.status"`, `generated_at`, `producer`, `fleet` including `fleet.grants`, `fleet.heavy_slots`, and `fleet.own_queues`, `seats`, `projects`, and `blocked[]`) from typed structs (`crates/mv-cli/src/commands/status.rs`; schema in [`docs/proposals/status-feed.md`](proposals/status-feed.md)). `--write` atomically writes the same line to `<state>/status/status.json`; `--json --write` writes and prints identical bytes. Never reconciles, stamps `orchestrator-pass`, spawns `grok`, or touches the Claude token cache. `--json` alone never runs usage providers; `--write` first refreshes configured `[accounts.<name>.usage]` providers and is refused with exit 1 under `MULTIVERSE_READ_ONLY=1`. `blocked[]` makes one visible pane read per Herdr-`blocked` agent, classified in memory and never emitted. When Herdr is unreachable (`producer.herdr_ok: false`), every Herdr-derived field (including `blocked`) is `null`, never `0` or `[]`; `fleet.grants` and `fleet.heavy_slots` stay populated from disk. `projects[].degraded` (`unrecorded_outcomes`, `retry_since`, `damaged_routing_lines`) is added only for a project whose routing history is incomplete — a pending sweep retry marker or damaged routing lines — and is absent otherwise; plain `status` prints a matching `degraded:` line (see [Degraded state](cheat-sheet.md#degraded-state)).

### `stop`

Rust about: Stop project sessions

| Positional | Python | Rust |
|---|---|---|
| `projects` | optional, nargs=* | optional, variadic |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--force` | flag | flag |  |

### `sweep`

Rust about: Inspect and maintain fleet state

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--dry-run` | flag | flag |  |
| `--stale-only` | flag | flag |  |
| `--tick` | flag | flag |  |
| `--verbose` | flag | flag |  |

### `tasks`

Rust about: Inspect or update project tasks

| Positional | Python | Rust |
|---|---|---|
| `projects` | optional, nargs=* | optional, variadic |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--acknowledge` | TASK | TASK_ID |  |
| `--acknowledged` | — | flag | Rust-only. Lists only the acknowledged `blocked` outcomes the board counts in one line per project; read-only, conflicts with the write and `--reclaimable` flags. |
| `--acknowledges` | ORDINAL | ORDINAL |  |
| `--close-stranded` | flag | flag |  |
| `--for-pane` | — | PANE_OR_AGENT | Rust-only. Read-only task details for an exact pane ID or agent name; conflicts with `projects` and the write/select flags. |
| `--no-reconcile` | flag | flag |  |
| `--read-only` | flag | flag |  |
| `--reason` | TEXT | TEXT |  |
| `--reclaimable` | flag | flag | Rust adds one skip (card `20261122-b-4ad223`): a recorded Claude lane whose pane footer still shows a running shell, or whose pane text cannot be read, prints `kept … waiting-on-shell` (or the unreadable reason) and is never closed. The pre-dispatch reclaim applies the same skip. Rust also lists every failed-to-start lane whose pane is still open, with or without an agent in it (task `20261225-builder-d41830`), and keeps one that shows a vendor dialog as `needs a human: <dialog>` (task `20261225-builder-f9a816`). A lane whose first brief was held back for text in its input line is kept until that line is empty, here and in the pre-dispatch reclaim (card `20261230-b-e5d490`). Any other failed-to-start lane is kept there while someone's unsent text is in its input line (card `20261230-b-bfa520`). Finished panes also keep an unsent draft, with one styled read immediately before the close; suggestions, sent messages, and the run's own brief do not hold them (card `20261230-b-8dc519`). Every automatic finished-pane close uses one shared check for both background work and input text (card `20261230-b-a9c80e`): sweep reclaim, pre-dispatch reclaim, `tasks`, `tasks --reconcile`, board reconciliation, `--reclaimable`, `dispatch --into`, re-dispatch cleanup, and successful `dispatch --wait` / council teardown. Claude/Antigravity panes with running background work or an unreadable screen are kept, with the same reasons above, without changing the recorded outcome or exit code. The styled read serves both checks; its escapes are removed for the footer classifier. Other vendors keep the existing input-line rule, including allowing an unknown box or failed read, with no extra read. Plain `tasks`, `tasks --reconcile`, and board reconciliation attempt to close only panes whose outcomes they just recorded. A kept pane can be checked again by sweep reclaim, pre-dispatch reclaim, or `tasks --reclaimable --yes`. |
| `--reconcile` | flag | flag |  |
| `--revisions` | VAL | N |  |
| `--state` | STATE | STATE |  |
| `--status` | VAL {blocked, done, failed} | STATUS |  |
| `--supersede` | TASK | TASK_ID |  |
| `--supersedes` | ORDINAL | ORDINAL |  |
| `--task` | TASK | TASK_ID |  |
| `--yes` | flag | flag |  |

Python matches a task to a live agent by pane id alone. Rust also needs the
agent's name to fit and no later task started in that pane, here and on the
board, in `status --json` and in `sweep` (card `20261230-b-f84818`). A history
line without `agent=` is still matched by the pane.

### `timer`

Rust-only. Python has no matching subcommand.

Rust about: Opt-in host timer (launchd or systemd --user) that runs `sweep --tick` outside any Nexus

No flags besides global `--config` / `--help`.

### `timer install`

Rust-only. Python has no matching subcommand.

Rust about: Write and load the host timer; --dry-run prints the files and commands and writes nothing

| Flag | Shape | Help |
|---|---|---|
| `--interval-minutes` | N (1–1440, default `60`) | Minutes between ticks, 1-1440 |
| `--status-interval-seconds` | N (10–3600) | Also install a second job running `status --write --trigger timer --interval-seconds N` every N seconds |
| `--dry-run` | flag | Show the plan without performing the operation |

### `timer status`

Rust-only. Python has no matching subcommand.

Rust about: Report whether the host timer is installed and loaded, and its last run

No flags besides global `--config` / `--help`.

### `timer refresh`

Rust-only. Python has no matching subcommand.

Rust about: Re-bootstrap installed host timers after an upgrade (macOS launchd LWCR) then kickstart; --dry-run prints the commands and runs nothing

| Flag | Shape | Help |
|---|---|---|
| `--dry-run` | flag | Show the plan without performing the operation |

### `timer uninstall`

Rust-only. Python has no matching subcommand.

Rust about: Unload the host timer and remove exactly the files install wrote

| Flag | Shape | Help |
|---|---|---|
| `--dry-run` | flag | Show the plan without performing the operation |

### `up`

Rust-only. Python has no matching subcommand.

Rust about: Start project Nexus sessions and clear a halt `down` set

| Positional | Rust |
|---|---|
| `projects...` | optional, variadic (defaults to every configured project, including the hub) |

| Flag | Shape | Help |
|---|---|---|
| `--timeout` | SECONDS, default `1800` | Seconds to wait for each pending project's bring-up (`0` means forever) |
| `--dry-run` | flag | Show the plan without performing the operation |

### `upgrade-prep`

Rust-only. Python has no matching subcommand.

Rust about: Halt dispatch, wrap each open Nexus hub-last, and write the upgrade-resume manifest

| Positional | Rust |
|---|---|
| `projects...` | optional, variadic (defaults to every configured project, including the hub) |

| Flag | Shape | Help |
|---|---|---|
| `--reason` | TEXT, default `operator requested` | Reason recorded on the halt |
| `--timeout` | SECONDS, default `1800` | Seconds to wait for each project to wrap (`0` means forever) |
| `--dry-run` | flag | Show the plan without performing the operation |
| `--project` | repeat NAME | Project name to prepare; repeatable |

### `pickers`

Rust-only. Python has no matching subcommand.

Rust about: List panes with an open picker, or the open decisions; focus a pane or pass an answer on

No positionals.

| Flag | Shape | Help |
|---|---|---|
| `--json` | flag | Emit machine-readable JSON |
| `--focus` | N\|PANE | Focus picker N (1-based) or this pane id; never types into the pane. Conflicts with `--json`. |
| `--decisions` | flag | List open decision cards instead of pickers. Conflicts with `--focus`. |
| `--pass-on` | CARD | Send the local page's answer on this card to its project; hub session only. Conflicts with every other flag here. |

Read-only except for `--pass-on`. One `herdr agent list`, then one `pane read --source visible` per live agent. A pane is listed when its Herdr status is `blocked` or its visible tail matches `pane_has_open_menu` / `parse_orchestrator_picker` (the `done`+menu case). Empty prints `no open pickers` and exits 0. `--focus` runs `herdr agent focus` only — never `agent prompt`, never send-keys, never dismisses the picker. `--watch` is not implemented yet.

`--json` shape (stable script surface). One JSON object, alphabetical keys:

```json
{"pickers":[{"agent":"sandbox-buil-ts","options":2,"pane":"w1:p1","project":"sandbox","question":"Which fix should ship first?","status":"blocked"}]}
```

`--decisions` lists every configured project's `asked` cards, those that need an answer first and oldest first, as `dN  project  card  state  asked-at  question`. `state` is `open`, `recorded` (the project wrote the answer with `backlog answer`), `waiting` (answered on the local page; the hub has not passed it on), `sent`, or `void` (answered on the local page, but that answer does not count). `answered_by` says who recorded the answer, or is null. `chosen` is the text of the option clicked on the page, from the answer's own record and never from the card's present options; it is null for any other answer. `void` is the reason why an answer from the page does not count, or null. Empty prints `no open decisions` and exits 0. A project whose backlog cannot be read is named on stderr and the command exits 1 after listing the rest. With `--json`, `pass_on` is the line the hub still has to send to the card's project, or null, and `hub` is `up`, `down`, `unknown`, `not-configured`, or null when no answer waits on it:

```json
{"decisions":[{"answer":"2","answered_at":"2026-12-29T10:05:00+00:00","answered_by":"answered on the local page","card":"20261229-b-abc123","chosen":"the tests","created_at":"2026-12-29T10:00:00+00:00","options":["the parser","the tests"],"pass_on":"ANSWERED ON THE LOCAL PAGE 2026-12-29T10:05:00+00:00 20261229-b-abc123: option 2, \"the tests\"","project":"sandbox","question":"Which fix ships first?","recommendation":2,"state":"waiting","void":null}],"hub":"down"}
```

An answer is `sent` when one verified, unrelayed hub message to the project holds the line `ANSWERED ON THE LOCAL PAGE <answered_at> <card>: option <number>, "<option>"`, built from the answer's own record and compared character for character. `<option>` is the option's text as it was clicked, with nothing escaped: quotes in it stay as they are, and the line's last quote ends it. A control character, which only a card written by hand can hold, is cleaned as in the list. The line must stand alone, from the start of the body or of a line to the end of the body or of a line; other lines are allowed around it. Any difference leaves the answer `waiting`, including a body that `activity send` redacted.

`--pass-on CARD` sends that line, for a `waiting` card of another project, from the card straight into the message, and prints `sent to <project>: <line>`. It uses the code of `activity send`: the same pairing check, which the hub always passes, and the same signature. It takes the full card id. It exits 1 without sending outside the hub's own claimed session, or when the card has nothing to pass on; 2 when the session's claim was replaced, as for every other write; and 3 for an unknown card. A second run finds the answer `sent` and exits 1. See [how the hub passes an answer on](cheat-sheet.md#passing-on-an-answer-from-the-local-page).

### `web`

Rust-only. Python has no matching subcommand.

Rust about: Show the open decision cards on a local web page and answer ordinary ones

No positionals.

| Flag | Shape | Help |
|---|---|---|
| `--no-open` | flag | Print the link instead of opening a browser |

Shows the cards of `pickers --decisions` on a page at `http://127.0.0.1:<port>/`, on a port the system picks at each start. One click answers a card filed with `backlog ask --ordinary`: it is recorded as an annotation with `by=local-page` whose note is the option's number. The same line keeps the option's exact text (`option=`) and a SHA-256 digest of the question, why, options and recommendation (`digest=`); older versions read the line and skip both. The answer stops counting once the card no longer matches them. Then the hub's inbox gets a notice. Only shows the cards when an agent started it or under `MULTIVERSE_READ_ONLY=1`. Runs in the foreground and exits 0 on Ctrl-C, `SIGTERM`, or after 15 minutes without a request from a session. Exits 1 if it cannot listen and 3 if the config cannot be loaded. The routes and the JSON behind the page are not a script surface; scripts use `pickers --decisions --json`. Limits: [the local decisions page](configuration.md#the-local-decisions-page-multiverse-web).

### `workers`

Rust about: List worker sessions; auto-reconciles unrecorded outcomes unless --read-only

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--json` | — | flag | Rust-only (task `20261117-builder-0cbb48`, Scout finding `20261117-scout-c950ad`#4). Emits one line of JSON instead of the table and summary lines; never changes the plain-text output. |
| `--read-only` | — | flag | Rust-only. Skip auto-reconcile of unrecorded outcomes; listing only. |

**`--json` shape (stable script surface).** One JSON object, alphabetical
keys:

```json
{"dispatch_health": {"failed_to_start": 1, "retries": 1, "seats": [{"failed_to_start": 1, "name": "seat-b", "retries": 1}], "unreadable_logs": 0, "window_hours": 24}, "grants": {"active_count": 0, "reservations": [], "reserved_lanes": 0}, "halted": null, "max_concurrent": 3, "nexus_sessions": 0, "projects": [{"ceiling": 3, "name": "sandbox", "open": 0}], "seats": [{"name": "seat-b", "open": 0}], "worker_count": 1, "workers": [{"age": null, "outcome": null, "project": null, "role": "scout", "seat": "seat-b", "status": "working", "task": null}]}
```

- `dispatch_health` — Rust-only, always present: lanes recorded
  `failed-to-start` and lanes dispatched under a `-N` retry id within the
  last `window_hours`, summed over every project's routing log. `seats[]`
  lists only seats with a nonzero count, by name. `unreadable_logs` counts
  project logs that could not be read and so are missing from the sums. The
  text output has the same counts on a `dispatch health` line, printed only
  when the window holds a dispatch or failed start, or a log is unreadable
  ([what each count means](cheat-sheet.md#workers-totals)).
- `grants` — active operator lane grant reservations: `active_count`,
  `reserved_lanes`, and `reservations[]` (one object per active grant with
  `consumed_lanes`, `expires_at`, `id`, `project`, `remaining_lanes`,
  `role`, `seat`, `status`, `total_lanes`; never the reason or operator).
  An unreadable grant store is an error, not zero reservations.
- `workers` — the table's own rows (`age`/`outcome`/`project`/`role`/
  `seat`/`status`/`task`), or `null` when Herdr was unreachable (an empty,
  reachable fleet is `[]`). A field the text table shows as `\u{2014}`
  (no data joined) is JSON `null`, never `""`.
- `status` — Herdr's own `agent_status`, except these display-only,
  Rust-only overrides read from the pane's text: `waiting-on-shell` (a
  Claude seat's idle/done pane whose footer still shows a running
  background shell or monitor, card `20261122-b-e98304`), then
  `parked-on-prompt` or `dead-launch` (a running lane past
  `liveness_check_after_minutes` whose pane shows an unanswered prompt, or
  a bare shell, unfinished shell line or nothing), and otherwise `stalled`
  (pane text unchanged for 30 minutes). None changes seat or project
  occupancy.
- `worker_count` / `max_concurrent` — the `workers N/CAP` line's own two
  numbers; `worker_count` is `null` exactly when `workers` is.
- `seats` / `projects` — the `seats:`/`projects:` lines, one object per
  configured seat/project; `open` is `null` only when Herdr was
  unreachable.
- `nexus_sessions` — the `nexus sessions N` line's count, `null` under the
  same condition.
- `halted` — `{"at": ..., "reason": ...}` when the fleet halt marker is
  set, else `null`. Plain text still prints `halt_banner`'s separate line
  first; `--json` folds the same state into this key instead, so stdout
  stays one parseable value.

### `worktrees`

Rust about: Inspect, prune, rescue, restore, or merge task worktrees

| Positional | Python | Rust |
|---|---|---|
| `path` | required | required |

| Flag | Python | Rust | Notes |
|---|---|---|---|
| `--deep` | flag | flag | Rust also sweeps the `.multiverse/worktree-state/` quarantine copies of removed lanes. A copy goes once everything in it is saved in the project's `.multiverse/`, or 14 days after its newest write if rescuing it conflicts with nothing and it holds no git repository with work and no unsaved file from an `input` or `worktrees` folder. Its regenerable caches are already gone: removing the lane drops them (see [configuration](configuration.md#quarantined-lane-state)). It then removes `.multiverse/evidence/<task>-failed-to-start.txt` files older than 30 days, except those a breaker entry names or whose task has no recorded outcome (see "Failed-to-start evidence" in [configuration](configuration.md)). |
| `--dry-run` | flag | flag | With `--prune`, the same plan as `--prune` alone; wins over `--yes` |
| `--force` | flag | flag | With `--prune`, Rust also needs `--yes` to act; alone it is a plan |
| `--lane` | — | repeat TASK_ID | Rust-only (card `20261230-b-d8a8e7`). Only with `--prune`; without it, or with `--rescue`, `--restore` or `--merge`, a usage error (exit 2). Prune then looks at exactly the named lanes, under the same guards, and `--yes`, `--force` and `--dry-run` keep their meaning. An id with no worktree here exits 1 and names it before anything is removed. A named lane that is kept is still exit 0, as without `--lane`. The project-wide steps do not run, and only the removed lanes' folder-trust entries go (see [configuration](configuration.md#quarantined-lane-state)). |
| `--merge` | — | TASK_ID | Rust-only (commit `6984508`). Scan the lane's commits for secrets (gitleaks, and trufflehog when configured), then merge it into this checkout with `git merge --no-ff -m "Merge lane <task-id>"` (or `--ff-only` when `[projects.<name>] merge = "ff"` and the lane is a descendant of HEAD). Records the landed tip at `refs/multiverse/merged/<task-id>`. Uses the repo's own `user.name`/`user.email`. Refuses on a finding or a missing required scanner. |
| `--prune` | flag | flag | Without `--yes`, Rust only plans, where Python removes (card `20261230-b-048b2d`, see [configuration](configuration.md#prune-plans-first)). The plan lists the lanes `--yes` takes, names the ignored paths that go with them, never uses the past tense, and ends with the command that does it. `normalize_prune_plan` in `conformance/diff_fuzz.py` folds the wording. Rust keeps a lane while a git repository inside its `.multiverse/` holds uncommitted, untracked, stashed or unpushed work, or cannot be read; `--yes` and `--force` do not override it (card `20261230-b-371618`, see [configuration](configuration.md#git-repositories-inside-a-lanes-state)). Frozen Python does not look. For a lane it removes, Rust prints `[clean, N artifact(s) are saved to .multiverse first]  holds nothing else` where Python prints `[clean, N artifact(s) only here]  holds work`; both copy them first. This wording is an intentional divergence, folded by `normalize_saved_artifacts` in `conformance/diff_fuzz.py`. Rust-only shared-build reclaim, active only when `.cargo/config.toml` (or `CARGO_BUILD_BUILD_DIR`) sets a `build-dir` containing `{workspace-path-hash}` (see [configuration](configuration.md#shared-cargo-build-dir)). Per lane: once a lane has no live pane, every occupant has a terminal status and no process has its cwd there, its build-dir is the hash dir computed from the lane's own manifest path, freed only when that dir's dep-info names the lane; the full shared-root scan runs only when the computed dir does not exist, and the shared root itself and the main checkout's own build-dir are never freed. A lane listed in this project's routing log whose worktree path no longer exists has its computed hash dir freed when that dir's evidence names only paths under the vanished lane. Then a global orphan sweep over every hash dir under the shared root frees one only when its evidence names at least one workspace root, all of them gone; it keeps any dir naming a live workspace, any dir whose relative sources could still belong to an existing workspace root, any dir it could not read in full, and any dir a lane above already reported. Caches are freed only with `--yes`, as the `--yes` row says. Output: per lane `would free build-dir (N bytes)` / `freed build-dir (N bytes)`, or `kept build-dir — <reason>` when a hash dir was resolved but not freed, or `build-dir unresolved — <reason>` when none was found; the sweep prints `cargo shared-build <dir>` followed by `would free build-dir (N bytes)` or `freed build-dir (N bytes)`, or `kept build-dir — <reason>` when a delete failed (`crates/mv-cli/src/commands/worktrees.rs`). Leftover host processes in a kept dead lane are listed (pid, command, cwd) and never signalled. |
| `--rescue` | flag | flag |  |
| `--restore` | TASK_ID | TASK_ID |  |
| `--yes` | flag | flag | With `--prune`, Rust removes nothing without it (card `20261230-b-048b2d`): no lane, branch, ignored file, trust entry or guard folder, no cache (a lane's `target/` and shared-cache build-dir, the orphaned shared-build sweep), and nothing `--deep` sweeps. The regenerable caches in a removed lane's own quarantined state go with the lane, without `--deep` (card `20261224-b-d4a0e8`). |

### `config`

Rust-only. Python has no matching subcommand.

Rust about: Manage the configuration file

No flags besides global `--config` / `--help`.

### `config migrate`

Rust-only. Python has no matching subcommand.

Rust about: Rewrite retired role keys to their current names in place

| Flag | Shape | Help |
|---|---|---|
| `--dry-run` | flag | Show the plan without performing the operation |
| `--backup` | flag | Required to write: back up each changed file with a timestamp, then migrate it in place |

`--backup` is required; without it (and without `--dry-run`) the command
exits 1. Before the first write it preflights every changed config,
roster, and backup path; it preserves symlinks (replacing the resolved
target), file modes, and CRLF/LF endings, and a changed file mixing
both exits 3. A reported write error triggers a rollback attempt. There
is no transaction journal, so a crash between files can leave a partial
run; recovery from that run's backups is documented in
[Migrations](configuration.md#migrations).

## Behavioral parity (conformance and diff-fuzz)

Parser coverage above is clap versus argparse. Runtime parity is checked separately:

- Every committed JSON scenario under `conformance/scenarios/` (`python3 conformance/run_all.py`) must pass against Rust. Seven of them (`history-*`) pin retired on-disk role names that history readers must still accept.
- `conformance/diff_fuzz.py`, a seeded differential fuzzer. It generates random sequences of state-changing commands that need no live agent (`backlog add` / `done` / `annotate` / `reopen` / `reprioritize`, `accounts trip` / `reset`, `halt on` / `off`, `notify` / `--flush`, `activity send`), replays the same sequence against the frozen Python oracle and this binary, and after each write runs a fixed battery of read probes (`backlog list` / `show`, `tasks`, `workers`, `health`, `board --no-reconcile --read-only --no-color`, `review-policy`, `accounts usage`, `activity inbox --peek`, `halt status`, and `dispatch --dry-run` for Scout, Builder, and Critic). There is no pre-recorded expectation: Python's own behavior for that sequence is the oracle. Requires `MV_CONFORMANCE_PYTHON_REPO` or `--python-repo`; without an oracle the harness prints `skipped` and exits 0.

Four `dispatch --dry-run` rendering differences are accepted and folded before comparison. They are not bugs in this binary:

1. Agent short-codes follow the role rename (retired four-letter codes versus current, for example Scout's `scou`).
2. Prompt-file names follow the role rename (`prompts/role-scout.md` versus the retired filename). Appended prompt-file line counts differ with the files and are folded to `(N lines)`.
3. The `WOULD RUN` pane-command section is this binary's own real runner, not Python's.
4. Prompt wrapping is a rendering-width artifact that can split a sandbox path mid-string, which a literal path replace cannot re-stitch, so leftover tmp-dir text would never match across runs.

Any other `--dry-run` divergence still fails the comparison. `normalize_dry_run` in `conformance/diff_fuzz.py` is scoped to `dispatch --dry-run` argv only.

## Gaps

Parser name-and-shape coverage, not behavioral parity of every handler. Several commands that share a flag still implement a subset of Python's runtime (see each handler's module doc and the README Status section). Those cuts are out of this page's scope unless they change the clap/argparse surface. Runtime checks live in [Behavioral parity](#behavioral-parity-conformance-and-diff-fuzz).

### Small (fixed this pass)

| Change | Where |
|---|---|
| `activity inbox --as-orchestrator` is renamed to `--as-nexus`, rejected outright rather than kept as an alias | `crates/mv-cli/src/args.rs` (`activity::inbox`) |
| `inspect --lines` metavar is `START:END`; help lists `START:END`, `N`, and `N-M` (the parser already accepted all three) | `crates/mv-cli/src/args.rs` |
| `backlog mark-asked --recommend` metavar is `N`; help matches `backlog ask` (1-based index into `--option`) | `crates/mv-cli/src/args.rs` |
| `dispatch --exclude-vendor` / `--input` / `--scope` help names them repeatable | `crates/mv-cli/src/args.rs` |
| `activity inbox --replay-since` / `--replay-last` match Python's argparse shapes (card `20261103-b-be6653`) | `crates/mv-cli/src/args.rs` (`activity::inbox`); handler in `commands::activity` |

`--as-orchestrator` no longer parses (`UnknownArgument`) — the role-rename spelling is `--as-nexus`, and the handler now reads it to authorize acknowledgment.

### Larger (backlog)

No remaining clap-surface gaps are carded. Board `--watch`/`--limit`/`--cards-per-row`/`--status` and `accounts usage --detail` / `notify --tag` / `notify --episode-state` / `dispatch --commits` / `activity inbox --replay-since` / `--replay-last` now match Python's argparse shapes (`crates/mv-cli/src/args.rs`, handlers in `commands::{board,accounts,notify,dispatch,activity}`). Both behavioral cuts previously noted here are closed: live-tty `--limit auto` now packs cards against the real terminal height (`crates/mv-cli/src/commands/board.rs`'s `auto_height`, `mv_board::layout::terminal_height`) rather than the fixed off-tty fallback of 10 cards; and `dispatch --commits` (with exactly one `--reviewing` lane) now overrides the Critic diff to only those commits, mirroring Python's `worktrees._commits_diff` (`RealDispatchStore::review_scope` in `crates/mv-cli/src/commands/dispatch.rs`, backed by `mv_engine::lane_diff::commit_set_diff`).

### Smaller surface notes (not carded)

Handlers already reject several of these at runtime; clap is looser than argparse.

- `inspect --reason`, `activity close --reason`, and `activity update --phase` are required in clap on Rust, matching Python (`activity update --phase` also enforces `{working, finding, wait}` in clap; `command` and `activity` in `crates/mv-cli/src/args.rs`).
- `backlog mark-asked --recommend` is a required integer on both sides (`i64` in clap, `backlog` in `crates/mv-cli/src/args.rs`, with 1-based range checked in `commands::backlog`).
- Cwd-scoped `backlog` writes: `backlog add` (`<title>...`), `backlog ask` (`<question>...`), and `backlog retitle` (`<item> <title>...`) accept multi-word variadic positionals (`num_args(1..)`, `backlog` in `crates/mv-cli/src/args.rs`). Single-card cwd-scoped commands (`done` / `reopen` / `annotate` / `reprioritize` / `show` / `mark-asked` / `answer`) take a single `item` positional plus a hidden trailing overflow positional so mistaken extra tokens (such as a leading project name) still reach the friendly in-handler refusal rather than a generic clap usage error.
- `dispatch --column` is a closed, case-sensitive `{Explore, Execute, Review}` choice on both sides (`command` in `crates/mv-cli/src/args.rs`) — not free text as this page previously said; the accepted value is only looked up case-insensitively further downstream, as `column-{name}.md` (`crates/mv-engine/src/prompts.rs`).
- Leftover host processes with cwd still inside a finished lane are report-only on both `--prune` and `tasks --reclaimable` (pid, command, cwd; operator ends them by hand). `sweep` reports the same class (`crates/mv-cli/src/commands/sweep.rs`'s `lane_process_notes`). Shared process-probe primitives live in `mv_engine::dockerreport` (`process_cwds`, `processes_under`, `protected`). `--reap` was removed (the operator's kill rule: never signal a pid found by a cwd scan).
- `dispatch --role` / `backlog add --role` / `backlog ask --role`: Python argparse still lists the retired keys (and treats `orchestrator`/`council` as undispatchable on `dispatch`). Rust write surfaces accept current worker names only; unknown and retired names exit 3.
- `notify --priority` is a closed, case-sensitive `{low, default, high, urgent}` choice on both sides (`command` in `crates/mv-cli/src/args.rs`) — not free text as this page previously said; Rust treats `urgent` as the bypass and every other value as normal (`commands::notify`).
- `backlog retitle <id> <title...>` is Rust-only. It updates a non-`done` card's title using existing `event=backlog` (`title=`) and `event=annotation` (`retitled from: <old>`) log records, so older readers continue folding the log unchanged.
- `dispatch` backlog linking (card `20261226-b-2a0b2f` step b): Rust scans the title and goal for every `YYYYMMDD-b-<6hex>` id and links known cards. Frozen Python still links only when the title *is* exactly a card id. A merge closes a linked card only when the dispatch recorded `covers_card` (`--covers-card`, or a standalone `covers-card` token in the title or goal); otherwise it annotates the card with the merge commit (`by=multiverse`) and leaves it open. A covered card that gained any annotation after the link is not closed either: it is annotated with the merge and that note, and unlinked. Every author counts, because `by=` is the project name for a lane and its Nexus alike. `REQUEST_SCHEMA_VERSION` is unchanged; `FrozenRequest.covers_card` defaults false so older tickets still deserialize.
- `backlog add` (card `20261226-b-2a0b2f`): Rust fills a missing `--source` from `MULTIVERSE_TASK_ID`, and after a successful add prints the open count and up to three similar open cards on stderr. Stdout and exit codes match frozen Python; the extra stderr lines are Rust-only.
- `backlog add --source` / `backlog ask --source` widen only the source grammar to `[A-Za-z0-9][A-Za-z0-9._#-]{0,63}`. The routing-log codec splits on tabs and the first `=`, so `#` is stored literally with no quoting or format change and is covered by the existing CRC. Rust backlog history decoding accepts the same grammar and still accepts all old identifier sources and retired role names. This is an intentional divergence from frozen Python's identifier-only source validation; replay `backlog-source-reference` and `dispatch-read-only-input-pointers` against Rust only.
- Chain-exhausted refusals: Rust ends with `No seat was admitted: <cause per seat>` and prints the "will not route to an account outside the chain" sentence only when a seat outside the chain would have had room. Frozen Python always prints that sentence and has no cause line. Exit codes match. This is an intentional divergence; replay `dispatch-chain-exhausted` and `dispatch-degrade-once-budget` against Rust only. See [When no seat takes a dispatch](configuration.md#when-no-seat-takes-a-dispatch).
- Routing history damage (card `20261221-b-75433e`): when `routing.log` exists but cannot be read (a directory, a symlink, another non-regular file, mode 000), `tasks`, `tasks --reconcile`, `backlog list`, and backlog item lookup exit 1 with `routing history unreadable: <path>: <reason>`. Frozen Python reads such a log as an empty history and exits 0. `board` still exits 0 but adds `reconcile skipped` to its header and does not reconcile that project. `tasks` and `backlog list` print one `warning: routing log <path> line <n>: ...` line on stderr for each line the folds skip. Readers decode CRLF lines as LF and skip newer-schema (`v=2`+) records. An append completes only a validated v1 routing record missing its newline; unterminated legacy routing and mail-event TSV tails are always quarantined. Fleet `tasks --reconcile` (outside-project cwd, hub cwd, or several named projects) reports unreadable projects, skips them and their queued starts, continues healthy projects, and exits 1 at the end. This is an intentional divergence. No conformance scenario uses a damaged or unreadable log, so `conformance/run_all.py` is unchanged; replay any such scenario against Rust only. See [Architecture](architecture.md) for the full policy.
- Routing history damage, continued (cards `20261221-b-1996b4`, `20261221-b-136511`): `sweep` prints `<project>: degraded: routing history unreadable: <path>: <reason>; reconcile skipped` for a project whose `routing.log` cannot be read, skips that project's pass and queued starts, sweeps the rest, and exits 0. Per the entry above, frozen Python reads such a log as an empty history. `status` is Rust-only; it reports the condition as an `error` field and `null` history fields. A malformed Herdr `agent list` reply (a zero-exit reply with no `result.agents` array, or a record that is not an object or has no string `pane_id`) makes `sweep` skip reconcile and the queue drain for that tick; the earlier Rust sweep read such a reply as an empty roster. Both are intentional. No conformance scenario uses an unreadable log or a malformed listing, so `conformance/run_all.py` is unchanged.
- `config migrate` (`--dry-run`, `--backup`) is Rust-only. It rewrites retired role keys so an unmigrated Python `config.toml` can load.
- `import-python` (`--from`, `--dry-run`, `--force`) is Rust-only. It copies a Python install's config and fleet state into this install's config/state directories.
- Root `-V` / `--version` is Rust-only (clap).

## Sources

- Python parser: `multiverse/cli.py` `build_parser()` in the frozen reference checkout.
- Rust parser: `crates/mv-cli/src/args.rs`.
- Role rename: `conformance/role_translate.py` `ROLE_RENAME`.
- Inbox replay: `crates/mv-cli/src/args.rs` (`--replay-since` / `--replay-last`); handler `crates/mv-cli/src/commands/activity.rs`; library `crates/mv-state/src/activity.rs` `replay_inbox`.
- Differential fuzz: `conformance/diff_fuzz.py` (`normalize_dry_run`, read probes); tests in `conformance/test_diff_fuzz.py`.

### Halt marker safety

An existing unreadable or corrupt fleet `halt` marker is treated as halted,
with reason `halt state is unreadable`. Only a missing canonical marker permits
legacy fallback. `halt off` explicitly clears the marker.

Inspect and result open file components with `O_NOFOLLOW | O_NONBLOCK` and
check the opened descriptor. Named pipes and other non-regular files are refused
without waiting for a writer.

`result` resolves a worktree or subdirectory cwd to the longest containing
configured project. Task results are read from that project's history, so a
lane can read a sibling result even if its checkout contains an older copy.
A Codex writer lane's `fleet` profile denies other entries under
`.multiverse/tasks`, so that sibling read is refused at the sandbox for
those lanes (`crates/mv-engine/src/codex_worktree_permissions.rs`).

Inspect emits selected file text as-is, including credentials and terminal
control characters; only audit metadata is redacted. An audit append failure
prints a warning on stderr and preserves the inspection's outcome.

Health reports a failed pane read as `UNREADABLE`, scans the remaining panes,
and exits 3 if any problem is found. Reads target the pane ID when available;
failure to list the fleet still exits 1.

Health skips the hub's interactive Nexus pane, recognizing both current `nexu`
and historical `orch` names derived from the configured project and seat shorts.

Scratch requires a git-registered `multiverse/<lane-id>` worktree and the
routing-log occupant of `HERDR_PANE_ID` on that branch. It ignores
`MULTIVERSE_TASK_ID`, keeps the scratch record in the lane's own task directory,
and treats the optional read/close argument as a pane ID that must match.

Health follows Python's LIMIT/RATE/CONTEXT/DEAD/DIALOG order. DEAD requires
connection-loss vocabulary on the last event, skipping input-bar chrome and
recognizing progress as a later event. Context overflow includes `prompt is too
long` and `exceeds the available context`; trust, approval, vendor dialogs, and
question-menu footers use the existing prompt detectors.

Scratch open holds the owning project's routing-log lock, writes a mode-0600
intent record with an empty pane ID, and only then splits the current pane.
Success records the pane ID; split, rename, or completion failure attempts to
close any created pane and unlinks intent. Empty intent is retryable and cannot
be used by read/close. Rollback is best effort if Herdr or the filesystem also
fails during cleanup; a killed process cannot execute rollback.

## Registered heavy suites

Rust-only opt-in: `heavy suite` accepts only the absolute canonical executable, `--config` and canonical config path, followed by `heavy suite`. It files a request in its own lane and relays sanitized output and a bounded, sanitized result message. The installed host job runs `heavy suite-serve` with no options to claim one request, validate the registered worktree and script, and run it through the remote queue. A cursor in trusted fleet state rotates selection across projects and lanes before execution, including failed or sabotaged requests. Publication errors stay with that lane and scanning continues. Worker ancestry or an incomplete ancestor walk refuses the supervisor before config or state access. `heavy suite-rule` previews an operator rule and writes only with `--install --yes`, validating via an injectable Codex executable. Dispatch leaves rules untouched. Existing `heavy run -- <cmd>` behavior and sandbox grants/denies are unchanged. `heavy suite-serve` honours `[heavy] remote_probe`, `remote_max_runtime` and `remote_max_load`; lane diagnostics hide host endpoints and operator paths while preserving exit codes. See [configuration](configuration.md#registered-remote-suites-for-codex-lanes); process fixtures are in `crates/mv-cli/tests/heavy_suite.rs`.
