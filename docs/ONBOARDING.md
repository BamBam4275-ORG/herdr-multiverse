# Onboarding

You have installed Multiverse, opened the board, and found it full of words
you have not been told about. This page explains them. Read it top to
bottom on day one, then come back to the [Board legend](#board-legend)
whenever a card says something new.

1. [Setup](#setup): where the config lives, how to add a seat for each
   vendor, and how to check a seat works.
2. [Roles](#roles): the nine roles on one screen.
3. [Chains](#chains): which seat each role runs on, and in what order.
4. [Model choice](#model-choice): which model tier to give each role.
5. [Day-one cheat sheet](#day-one-cheat-sheet): the dozen commands you
   will actually run.
6. [Board legend](#board-legend): every word the board and `workers` print,
   and the one command that fixes each.
7. [Operator lane grants](#operator-lane-grants): create, inspect, revoke
   and notify grants, and how dispatch admission enforces them.

`multiverse check` links its notes and warnings to sections of this page,
as `see docs/ONBOARDING.md#<section>`. The shorter command list that
`multiverse onboard` prints at the end, and a word-by-word table of what
`check`, `workers` and the board print, are in
[`docs/cheat-sheet.md`](cheat-sheet.md).

## Setup

### Where the config file lives

There is one fleet config file, `config.toml`. Multiverse uses the first
of these locations that applies:

| How you run Multiverse | Config file |
|---|---|
| Through Herdr (plugin actions, the Start action, dashboards) | `$HERDR_PLUGIN_CONFIG_DIR/config.toml`. Find the directory with `herdr plugin config-dir multiverse` |
| `multiverse --config <path> ...` | `<path>` |
| `MULTIVERSE_CONFIG=<path>` exported | `<path>` |
| Neither of the above | `~/.config/multiverse/config.toml` |

The default path is the same on Linux and macOS. Multiverse does not read
`$XDG_CONFIG_HOME` or `~/Library/Application Support`. A leading `~` in
`--config` or `MULTIVERSE_CONFIG` is expanded to your home directory.

When Multiverse runs through Herdr, the plugin command sets
`MULTIVERSE_CONFIG` from Herdr's config directory and ignores
`~/.config/multiverse/config.toml` and `$XDG_CONFIG_HOME`. If the file is
missing there, the command exits 3 and does nothing else. A standalone
`multiverse onboard` (run from a plain terminal, with no `--config`)
writes `~/.config/multiverse/config.toml` and says
`Config location (default location)`. That is the one file the plugin
command will not see: copy it to `$HERDR_PLUGIN_CONFIG_DIR/config.toml`,
or pass `--config` / export `MULTIVERSE_CONFIG`, if you also run through
Herdr.

Runtime actions, panes, and events call `bin/multiverse plugin ...` directly.
For a linked checkout, [build and copy the binary before linking](install.md#local-development),
and repeat that after source updates. A missing executable produces a launch
failure; there is no first-action build. Managed installs still use the build hook.

Fleet runtime state (locks, breakers, gauges, halt marker) lives in a
separate directory. Inside Herdr that is `$HERDR_PLUGIN_STATE_DIR`.
`MULTIVERSE_STATE_DIR` overrides it. With neither set, it is the directory
the config file sits in. `multiverse check` prints both paths on its first
two lines. Each project's own history (briefs, results, routing log,
backlog, worktrees) lives in that project's `.multiverse/` directory.

Create the config with `multiverse onboard`. It starts from
[`config.example.toml`](../config.example.toml) with its comments kept,
walks you through one seat per vendor, offers the recommended chains and
model tiers below, and can register your first project. Add `--dry-run`
to see the plan without writing anything, or `--non-interactive --config
<path>` to apply the defaults from a script. `onboard` prints
`Would write` only on `--dry-run` or before a `[Y/n]` confirmation; when
it is actually writing it says `Writing`, then `Wrote`. Run over a config
that already has accounts, it merges into it only after you confirm
(`--yes` when non-interactive).

You can also copy `config.example.toml` to the location above by hand.
Either way, fill in every `<<PLACEHOLDER: ...>>` that is left. Multiverse
will not guess a placeholder: `check` lists each one you have left, and
real dispatch is refused until they are all filled in.

### The built-in multiverse hub

`config.example.toml` ships a `[projects.multiverse]` table, and `onboard`
keeps it. It is the home hub: the home workspace for cross-project chat,
opened by `multiverse start multiverse`, bare `multiverse start` from
`<state dir>/home`, or the `Multiverse: Start` plugin action. It is not a
repository you added. `check` marks it `(built-in home hub: cross-project
chat; not a project you added)` in its `projects:` list, and `workers`
marks it `(home hub)` on its `projects:` line. Leave its `path` unset so
it defaults to `<state dir>/home`. Before the first `start`, `check
--verbose` may say `multiverse worktree pile check unavailable`, because
that directory does not exist yet; `start` creates it.

### Accounts

A seat is one vendor login, declared as one `[accounts.<name>]` table:

```toml
[accounts.claude-personal]
kind = "claude"                  # which CLI: claude, codex, grok, antigravity, or local
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/home/you/.claude-personal"   # absolute; `~` is not expanded
pool = "claude:personal"         # quota pool: two logins means two pools
available = true
short = "cp"                     # 2-3 letters shown in agent names
```

What each field does:

- **`config_dir_var` + `config_dir`** choose the login. Multiverse sets
  this variable to this directory when it launches the seat. That is the
  only thing that chooses an account. An API key in your environment
  chooses a billing route, not an account. Never export
  `ANTHROPIC_API_KEY`: a spawned `claude` uses it and bills the API
  instead of your subscription.
- **`kind`** must agree with `config_dir_var`. `claude` reads
  `CLAUDE_CONFIG_DIR`, `codex` reads `CODEX_HOME`, and `grok` reads
  `GROK_HOME`. A mismatch is a config error.
- **`pool`** decides concurrency. The part before the first `:` is the
  vendor, and the vendor decides diversity: Critic avoids the author's
  vendor, and Council seats one account per vendor.
- **`interactive = true`** marks the seat you talk to. `multiverse start`
  runs each project's Nexus on it. Only one account may set it. Worker
  chains may not name it unless the top-level
  `lend_interactive_to_workers = true` is set.
- **`available = false`**, optionally with `unavailable_reason` or
  `unavailable_until`, takes a seat out of rotation without deleting it.

### Claude seats

```toml
[accounts.claude-personal]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "/home/you/.claude-personal"
pool = "claude:personal"
command = "claude-personal"      # required for every claude seat
```

`CLAUDE_CONFIG_DIR` is where Claude Code keeps that login's credentials,
settings and session history. A different directory is a different
account. Sign in once, by hand:

```sh
CLAUDE_CONFIG_DIR=/home/you/.claude-personal claude    # then /login and /status
```

Every Claude seat also needs `command`, the command that launches that
seat. It is usually a shell function in your interactive shell's rc file:

```sh
claude-personal() { CLAUDE_CONFIG_DIR="$HOME/.claude-personal" claude "$@"; }
```

Multiverse adds the model and effort arguments to that command. A Claude
seat without `command` makes every chain that names it fail, and `check`
reports it. Keep `~/.claude/CLAUDE.md` empty: when `CLAUDE_CONFIG_DIR` is
set, Claude Code loads `CLAUDE.md` from both the config directory and
`~/.claude`, so text in the default directory leaks into every seat.

### Codex seats

```toml
[accounts.chatgpt-personal]
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "/home/you/.codex-personal"
pool = "chatgpt:personal"
short = "gp"
```

`CODEX_HOME` is where the Codex CLI keeps its `auth.json`, its
`config.toml`, and its session logs. Sign in once with
`CODEX_HOME=/home/you/.codex-personal codex login`. Codex seats need no
`command`, because Herdr starts them directly. Codex still asks, the
first time it opens a folder, whether to trust it, and parks there until
someone answers. Just before each launch, Multiverse records the project
root and the lane worktree as trusted in that seat's
`$CODEX_HOME/config.toml` (`[projects."<path>"] trust_level = "trusted"`)
and starts the interactive TUI with `--no-daemon` so it reads that file
itself rather than a shared app-server daemon that would not reload an
out-of-band write. If a trust dialog appears anyway, the dispatch never
answers it — see [Vendor folder trust](configuration.md#vendor-folder-trust).

### Grok seats

```toml
[accounts.grok]
kind = "grok"
config_dir_var = "GROK_HOME"
config_dir = "/home/you/.grok"
pool = "grok"
```

`GROK_HOME` is where the Grok CLI keeps its login and session logs. If you
leave it unset, Herdr uses whatever its server process had, so always set
it. Grok seats need no `command`. Grok has no real usage counter, so
`multiverse accounts usage` estimates usage from the session logs in
`<config_dir>/sessions/`.

### Local seats

A local model (served by ollama or LM Studio) has no agent loop of its own.
It runs behind the Codex CLI's open-source mode, so it is a `codex` seat
with its own `CODEX_HOME`:

```toml
[accounts.local]                 # keep this exact name
kind = "codex"
config_dir_var = "CODEX_HOME"
config_dir = "/home/you/.codex-local"      # never the cloud seat's directory
pool = "local"                             # vendor "local"
command = "codex --oss --local-provider ollama"   # or lmstudio
model = "<the model id your server serves>"
health_url = "http://127.0.0.1:11434/"     # check skips the seat while this is down
roles_allowed = ["scout", "archivist"]
max_brief_chars = 5000
```

For LM Studio, use `--local-provider lmstudio` and that server's URL. Add
`CODEX_OSS_BASE_URL=<url>` in front of the command if the server is not on
its default port. Keep the table name `local`: Multiverse recognises that
name and sends this seat a shorter brief written for a small model.
`roles_allowed` and `max_brief_chars` stop long or open-ended work from
reaching it. Leave it out of Seer, Watcher and Council chains (see
[Chains](#chains)).

### Verify a seat

```sh
multiverse accounts          # one row per seat: ACCOUNT, POOL, STATE, CONFIG DIR
multiverse check             # placeholders, chains, and what each would pick
```

A healthy seat shows `available`. Other states are explained in the
[Board legend](#seats-card). `multiverse accounts usage` shows the last
usage gauge read for each pool.

### Configured usage providers

An account table may declare `[accounts.<name>.usage]` (validated by
`mv-config` on load, with normalization and explicit refresh in
`mv-engine::usage`):

- **`kind = "file"`** — reads a JSON file at an absolute `path` (forbids
  `argv`, `url`, `auth_env`, `auth_file`).
- **`kind = "command"`** — runs `argv` directly with no shell (forbids
  `path`, `url`, `auth_env`, `auth_file`).
- **`kind = "http-json"`** — fetches an `http://` or `https://` `url`
  (forbids `path`, `argv`) via bounded `curl` (`-q` to ignore `.curlrc`,
  HTTP/HTTPS only, no redirects, 1 MiB output cap, stderr discarded).
  Optional bearer auth uses either `auth_env` (environment variable name)
  or `auth_file` (absolute path to an owner-only regular file,
  `mode & 0o077 == 0`, checked at config load and re-checked on the opened
  file at refresh time); the two are mutually exclusive. Either one needs
  an `https://` `url`: over plain `http://` the config fails to load
  (exit 3), unless the host is a loopback address (`127.0.0.0/8`, `::1` or
  `localhost`). The `Authorization: Bearer <token>` header is passed **only**
  on `curl`'s stdin (`--header @-`), never on argv, and `auth_env` is
  removed from `curl`'s environment.
- **Timing and mapping:** `timeout_ms` (default `5000`, integer `1`–`20000`),
  `min_interval_s` (default `300`, minimum `0`, throttling both successes
  and failures), and `[accounts.<name>.usage.map]` with RFC 6901 JSON
  Pointers: exactly one of `pct_used` or `pct_left`, `scale = "unit" |
  "percent"`, optional `resets_at` (RFC 3339 or Unix seconds), `window`
  (positive integer minutes), `rows` (array pointer), and `aggregate =
  "max" | "min"` (default `"max"`). Validation errors never echo invalid
  values, and refresh failures record only fixed error kinds (`timeout`,
  `parse`, `spawn`, `http_status`, `auth_missing`) while preserving prior
  gauge readings.

**When providers run:** configured providers refresh only from
`status --write`, `sweep --tick` and non-dry-run `dispatch` seat selection,
at most once per `min_interval_s` per pool, keeping the prior reading on
failure. Read paths (`accounts`, `accounts usage`, `board`, `board --watch`,
`status --json`, `workers`, `dispatch --dry-run`) never spawn a provider,
`curl` or `grok` and never write `<state>/gauge-state.json`: they all read
the same stored, normalized gauge. Seats without a `usage` table keep their
builtin vendor readers, and `usage_file` works unchanged.

### Host readiness

`multiverse check` also reports problems with the host machine. Each note
below is one that `check` links to.

#### gitleaks

`worktrees <path> --merge <task>` scans a lane's commits with gitleaks
before it merges them. With `[secrets_scan] required = true` (the default)
and no gitleaks installed, every merge is refused with exit 3. Install
gitleaks, or set `[secrets_scan] required = false` to merge with only a
warning.

#### Docker build context

A project with a root `Dockerfile` and no `.multiverse` entry in
`.dockerignore` sends every lane's worktree to Docker as build context.
Add `.multiverse` to that project's `.dockerignore`.

#### Idle sleep

When a Mac sleeps, background lanes stop with it. If `check` reports a
non-zero AC-power idle-sleep setting, set AC-power sleep to 0 for an
always-on fleet. "Unknown" means the `pmset` probe failed or timed out.
Run `pmset -g custom` yourself to see the setting. Linux hosts get no such
note.

#### Scratch copies in tmp

`check --verbose` warns when copies of a project in `$TMPDIR` or
`/private/tmp` (left behind by tools) together pass 10 GB. The warning
names the directories and gives a command to remove them. Nothing deletes
them automatically.

#### Routing log size

A project's `.multiverse/routing.log` (or `.multiverse/mail/routing.log`
for the `multiverse` hub — see
[`docs/configuration.md#hub-mail-directory-migration`](configuration.md#hub-mail-directory-migration))
is append-only. A write that fails partway (disk full, a crash mid-line)
truncates the log back to its last complete record before returning the
error. A torn tail left by an older binary or a kill is copied to
`routing.log.torn-<unix-ts>` (mode 0600) and then truncated so later
appends can continue; if that sidecar cannot be written, the append is
refused so the fragment stays in the log. Past 10,000 lines or 2 MB,
`check` mentions its size. Nothing is wrong, and there is no compaction
command. When you want it smaller, archive or truncate it by hand.

#### Outside a Herdr pane

`dispatch` opens a pane by splitting the pane it runs in, so it fails
outside Herdr. `multiverse start` works from any terminal. Run dispatches
from a project's own pane, where `HERDR_PANE_ID` is set.

<!-- source: crates/mv-config/src/load.rs (default_config_path, config_path,
config_state_dir), crates/mv-engine/src/plugin.rs, config.example.toml
([accounts.*]), crates/mv-cli/src/commands/accounts.rs (account_state),
crates/mv-cli/src/commands/check.rs (hub_project_note),
crates/mv-cli/src/commands/doctor.rs (resolve_config_path),
crates/mv-cli/src/commands/onboard.rs, docs/install.md -->

## Roles

Each role is a process boundary: a write scope, a typical job, and the
role it escalates to. The vendor and model come from your config. The full
contract for each role is in [`docs/roles.md`](roles.md).

| Role | Config key | Does | Writes | Dispatched |
|---|---|---|---|---|
| Nexus | `nexus` | Coordinates one project: plans, routes, reconciles, verifies | Briefs, routing log; never the worktree | By `multiverse start`, on the interactive seat; never `--role` |
| Scout | `scout` | Fast read-only reconnaissance; returns a map, not file contents | Result/status and the fleet heavy queue folder | `dispatch --role scout`, before a change is planned |
| Builder | `builder` | Carries out a change that has already been decided, in its own worktree | Exactly the files the brief names | `dispatch --role builder`, with a declared write scope |
| Archivist | `archivist` | Looks things up outside the repo: docs, APIs, release notes | Result/status and the fleet heavy queue folder | `dispatch --role archivist` |
| Critic | `critic` | Adversarial review on a vendor other than the author's | Result/status and the fleet heavy queue folder | `dispatch --role critic [--reviewing <task>]`, before a merge |
| Seer | `seer` | Architecture, risk, hard debugging | Result/status and the fleet heavy queue folder | `dispatch --role seer`; waits for capacity rather than settling for a weaker seat |
| Council | `council` | Several vendors weigh in on a high-stakes decision; the disagreement is the output | Result/status and the fleet heavy queue folder | `multiverse council --yes` only |
| Artisan | `artisan` | UI/UX design and the edits that ship it | The visual files the brief names (nothing on a review card) | `dispatch --role artisan` |
| Watcher | `watcher` | Reads images, PDFs and screenshots and reports them as text | Result/status and the fleet heavy queue folder | `dispatch --role watcher`; multimodal seats only |

Read-only roles write their result and status files, which live under
`.multiverse/`, and the fleet heavy queue folder (`<state dir>/heavy/`).
History written under the old names
(`orchestrator`, `explorer`, `fixer`, `librarian`, `reviewer`, `oracle`,
`designer`, `observer`) still reads correctly. Config files must use the
new keys; `multiverse config migrate` rewrites old ones.

<!-- source: docs/roles.md, crates/mv-config/src/roles.rs (Role::ALL),
config.example.toml (Roles section) -->

## Chains

A chain is an ordered list of account names for one role in one project:

```toml
[projects.webapp.chains]
builder = ["claude-personal", "chatgpt-personal"]
critic  = ["chatgpt-personal", "grok"]
scout   = ["claude-personal", "grok", "local"]
```

The entries mean:

1. **First entry**: the seat this role runs on whenever that seat can take
   the work.
2. **Second entry**: the fallback, used when the first is unavailable.
   That covers `available = false`, a future `unavailable_until`, a
   FENCED breaker, DRAINING below the quota floor, AT CAP, a local seat
   whose `health_url` is down, or a brief the seat may not take
   (`roles_allowed`, `max_brief_chars`). The card and the routing log say
   which seat was used and why.
3. **Third entry**: the last resort, usually the cheapest seat or the
   local floor.

How far down the list dispatch will go is set by the role's
`on_exhausted` policy. Skips caused by vendor exclusion, a missing model,
or brief length never count against it.

| `on_exhausted` | Default for | Behaviour |
|---|---|---|
| `degrade` | Scout, Archivist, Watcher | Try every entry in turn |
| `degrade_once` | Builder, Artisan | Allow one step down past an unavailable or full seat, then stop |
| `queue` | Seer, Critic | Wait when a seat is full or back soon, rather than settle for a weaker one |
| `warn` | Nexus | Never swap seats; warn and stop |
| `shrink` | Council | Seat fewer councillors rather than substitute |

A role with no chain does not fall back to a default: dispatch asks.

### A recommended default set

For a fleet with one Claude, one ChatGPT/Codex, one Grok and one local
seat, this is the set `multiverse onboard` offers and writes:

```toml
[projects.webapp.chains]
nexus     = ["claude-personal"]                      # the interactive seat
builder   = ["claude-personal", "chatgpt-personal"]
seer      = ["chatgpt-personal", "claude-personal"]
critic    = ["chatgpt-personal", "grok"]
artisan   = ["grok", "chatgpt-personal"]
scout     = ["grok", "claude-personal", "local"]
archivist = ["grok", "chatgpt-personal", "local"]
watcher   = ["claude-personal", "chatgpt-personal"]  # multimodal seats only
council   = ["claude-personal", "chatgpt-personal", "grok"]
```

Why each one looks like this:

- **Critic leads on a vendor other than Builder's.** A model reviewing
  its own vendor's code shares that code's blind spots and tends to
  approve them. `multiverse add` puts Critic's first entry on a different
  vendor from Builder's for this reason. Nothing in this set keeps Seer
  off Critic's vendor: both lead on `chatgpt-personal`, so a Seer
  checking a Critic's finding runs on the same vendor unless you reorder
  one of the two chains.
- **Artisan does not run on the house vendor** (the vendor that leads
  Builder). Design work gains from a different style, and it keeps your
  main seat free.
- **Read-only roles run on the cheap seat first.** Scout and Archivist
  compress and fetch; a cheaper seat does that well and saves your
  capable seats for Builder, Seer and Critic. The local floor goes last,
  and only in these two chains.
- **No local seat for Seer, Watcher or Council.** Seer takes the hardest
  questions and waits rather than settle for a weaker answer. Watcher
  needs a model that can see images. Council seats every entry at once,
  one per vendor, so a local seat in its list would always sit on the
  council.
- **Single-seat Claude fleets:** if your only Claude login is the
  interactive seat, worker chains cannot name it unless you set
  `lend_interactive_to_workers = true` at the top of the config. With
  that set, Builder and Nexus share one budget.

### What `multiverse add` and `multiverse new` write

`multiverse add <path>` and `multiverse new <name>` write the same
recommended set as `onboard`, built by the same code, so all three write
identical chains for the same seats. Only seats you have are named:

- A seat goes in when it is available, its kind has a model for the role,
  and its `roles_allowed` admits the role. The interactive seat is left
  out unless `lend_interactive_to_workers = true`.
- Each role lists its seats in the vendor order shown above. A role with
  none of its recommended vendors falls back to every eligible seat,
  cloud seats first.
- Critic and Artisan lead on a seat off Builder's vendor when one exists;
  if none does, a `# critic:` or `# artisan:` comment says so.
- A local seat goes last, and only into Scout and Archivist. Council
  takes one seat per vendor.
- Nexus names the interactive seat.

`--seat SEAT` on either command also writes `seat = "SEAT"` into the new
`[projects.<name>]` table, pinning every role (Nexus and Critic included)
to that one seat; see
[Single-seat projects](configuration.md#single-seat-projects). An unknown
seat exits 2 before anything is written. `new` registers into and starts
from the config file you named with the global `--config <path>`, if any.

This replaced an older vendor-family order inherited from the Python CLI
(card `20261123-b-4700bb`). For example, with a ChatGPT seat `seat-a`, a
Grok seat `seat-b`, Claude only on the interactive seat `seat-i`, and
every role having a model for all three kinds, `add` writes:

```toml
# Recommended set: critic off builder's vendor, artisan off the house vendor (builder's lead), read-only roles on the cheap seat first, local only last in scout and archivist.
nexus = ["seat-i"]
builder = ["seat-a"]
seer = ["seat-a"]
critic = ["seat-b", "seat-a"]
artisan = ["seat-b", "seat-a"]
scout = ["seat-b"]
archivist = ["seat-b", "seat-a"]
watcher = ["seat-a"]
council = ["seat-a", "seat-b"]
```

To reorder a chain, edit that role's array under
`[projects.<name>.chains]` in `config.toml`: the first entry leads, so
move the seat you want first to the front (for the example, change
Archivist to `["seat-a", "seat-b"]` to lead it on ChatGPT). You can also override one project's chains in its
`.multiverse/roster.toml`, as described next. Run `multiverse check`
afterwards to see which seat each role would pick.

### Editing chains

- **Fleet-wide:** edit `[projects.<name>.chains]` in `config.toml`.
- **Per project:** a project's own `.multiverse/roster.toml` may override
  `[chains]` (and optionally declare `[lane_setup] regenerable` paths for
  `worktrees --merge`), and nothing else:

  ```toml
  # <project>/.multiverse/roster.toml
  [chains]
  critic = ["grok", "chatgpt-personal"]
  ```

  An override replaces that role's chain entirely; roles the file does
  not mention keep the `config.toml` chain. Unknown tables are refused.
  `multiverse check` marks an overridden chain, and its `chains:` block
  shows which seat each role would pick right now.

<!-- source: crates/mv-cli/src/commands/onboard.rs (RECOMMENDED, CHAIN_RULES,
recommended_chains, recommended_chain_lines), crates/mv-cli/src/commands/add.rs
(register), crates/mv-engine/src/selector.rs (should_stop),
crates/mv-cli/src/commands/check.rs (default_on_exhausted),
config.example.toml (Projects and account chains, roster overrides) -->

## Model choice

A role's models are set per kind of seat, in `[roles.<key>.models]`. The
key is the account's `kind` (`claude`, `codex`, `grok`, `antigravity`, `local`). The value is the
exact model id that vendor's CLI accepts:

```toml
[roles.builder]
write_scope = "declared"
effort = "high"                       # minimal / low / medium / high / xhigh / max

[roles.builder.models]
claude = "<capable-tier model id>"
codex  = "<capable-tier model id>"
```

That table also decides which seats a role can use: a role can run on an
account only if `[roles.<key>.models]` has an entry for that account's
kind. A chain that names a seat with no matching entry is a config error.
Do not make up a model id. Leave the placeholder until you have the exact
string from the vendor's CLI. `check` lists every placeholder still
unfilled.

Recommended tiers (vendor-neutral, because model names change):

| Role | Tier | Why |
|---|---|---|
| Builder, Seer, Critic | Each vendor's **capable** tier | Mistakes here cost the most: a wrong change, a wrong diagnosis, or a missed review finding |
| Artisan, Council, Nexus | **Capable** tier | Design judgement, high-stakes decisions, and the coordinator every other lane depends on |
| Scout, Archivist, Watcher | The **fast/cheaper** tier | Compressing, fetching and describing work fine on a cheaper model; Watcher's must still accept images |
| Scout, Archivist on the local seat | A **local** model, with `max_brief_chars` and `roles_allowed` set on the account | Free and never rate-limited, but small; the brief cap keeps long work away from it |

Two other settings change cost without changing the model:

- `roles.<key>.effort` sets the reasoning effort. Scout suits `low`.
  Critic's effort comes from `[review_policy] review_effort` instead.
- `accounts.<name>.model` overrides the role's model for that one seat.
  The local seat needs this, because it cannot run the cloud model named
  for its kind.

<!-- source: config.example.toml (Roles section, [accounts.local]),
crates/mv-config/src/load.rs (Account.model, role models) -->

## Day-one cheat sheet

| Command | What it shows or does | Run it when |
|---|---|---|
| `multiverse start [<project>...] [--all]` | Starts or focuses the current project's Nexus (or lists projects with a hint if outside any registered project); names or `--all` open selected projects | Starting work in a project, after configuring, or after a reboot |
| `multiverse board [--all]` | BLOCKED / IN PROGRESS / BACKLOG cards plus the seat, mail and Nexus status cards | Any time you want to see the state of the fleet |
| `multiverse workers` | Every live worker pane: project, task, age, role, seat, STATUS, outcome; plus `workers N/CAP`. Records finished-but-unrecorded outcomes before printing; `--read-only` (or `MULTIVERSE_READ_ONLY=1`) skips that write | A card looks stuck, or the fleet looks full |
| `multiverse pickers [--focus N\|PANE]` | Panes with an open picker (Herdr `blocked` or a visible AskUserQuestion / menu footer). `--focus` jumps to that pane without typing into it | An agent is waiting on an in-pane menu |
| `multiverse pickers --decisions` / `multiverse web` | Questions waiting on you across every project, as a list or as a local web page where one click answers an ordinary one | A Nexus filed a question and kept working |
| `multiverse queue` / `queue list` / `queue cancel <task>` | Waiting dispatch-queue tickets (position, task, project, role, wait, eta, last recorded skip); `--json` for the machine-readable roll-up. `cancel` takes an exact task id | A dispatch printed `queued … position N`, or you need to drop a waiting ticket |
| `multiverse tasks <project> --reconcile` | Records outcomes that finished after their dispatch gave up | A card says `unrecorded`, or `workers --read-only` still shows `done-unrecorded` |
| `multiverse backlog list` | Open and asked cards for the project | Deciding what to do next |
| `multiverse backlog add "<title>" --why "<evidence>"` | Files a durable card | You notice something that should not be lost |
| `multiverse activity inbox` | Unread messages between projects | The MAIL card shows unread messages |
| `multiverse check [--verbose]` | Read-only readiness report; exit 0 ready, 3 needs config | After any config edit, and when something won't dispatch |
| `multiverse down` / `multiverse up` | `down` halts dispatch, asks each Nexus to wrap up, then closes its workspace; `up` reopens them and clears the halt | Before leaving the fleet idle, and when coming back |
| `multiverse upgrade-prep` / `multiverse down --for-upgrade` | Halts dispatch first, wraps open Nexus sessions hub-last with a live progress view, rescues lane artifacts before closing (keeping conflicts/busy workspaces open), writes the upgrade-resume manifest, and prints `Safe to shut down / upgrade now` only when every project completes | Before a host or binary upgrade |
| `multiverse stop [<project>...] --force` | Closes project sessions even when an agent is not idle or done | A plain `stop` refused because an agent was still busy |
| `multiverse worktrees <path> --prune [--lane <task-id>...] [--yes]` | Shows which finished lanes and branches would be reclaimed, archived or removed; does it only with `--yes`. `--lane` limits it to the named lanes | `check --verbose` reports prunable lanes |
| `multiverse status --json` / `--write` | Prints schema v1 fleet status JSON (`--json`) or atomically writes `$HERDR_PLUGIN_STATE_DIR/status/status.json` (`--write`, mode `0600`). Plain `status` prints each project's seat, queue, and Critic review mode | Feeding widgets or scripts (`blocked[]`, `fleet.grants`, `fleet.heavy_slots`, seats, projects) |
| `multiverse heavy run -- <command>...` / `multiverse heavy status` | Runs a heavy command once it holds the FIFO slot set by [`[heavy]`](configuration.md#heavy-heavy-job-slots); `status` shows holders and waiters | Before a build or test suite that should not overlap another on the same host |
| `multiverse grant <project> [--lanes N] [--seat S] [--for 2h] [--role R] [--reason TEXT] [--card CARD_ID] [--brief PATH]` | Reserves fleet lanes for a project and notifies its Nexus (`--list`, `--revoke`, `--notify`) | Giving one project temporary capacity past `max_concurrent` / `max_slots` |
| `multiverse timer install [--interval-minutes N] [--status-interval-seconds N]` | Installs opt-in host timer for `sweep --tick` and (with `--status-interval-seconds`, 10–3600) `status --write --trigger timer --interval-seconds N` | Waking a quota-parked fleet or refreshing `status.json` periodically |
| `multiverse timer refresh [--dry-run]` | Re-bootstraps installed host timers after an upgrade or PATH relink | After the atomic symlink rename in [Upgrade to the latest release](install.md#upgrade-to-the-latest-release) |

`multiverse onboard` prints a shorter version of this list when it
finishes; [`docs/cheat-sheet.md`](cheat-sheet.md) keeps the two in step.

### Reading check output

A few `check` lines are easy to misread:

| Words | Meaning |
|---|---|
| `short=(none — derived slug)` | The project has no `short = "..."`, so agent names use a shortened form of its name. Set `short` to choose the letters |
| `slots: N open, floor F, ceiling C` | Live agents in that project, its configured minimum, and its ceiling (`max_slots`, or the fleet `max_concurrent`) |
| `advisory scans skipped` / `worktree pile check skipped` | A plain `check` skips the slower scans (lane pile, scratch size, stale seed, review policy). Run `check --verbose` for them |
| ``scratch size is unknown (`du` timed out)`` | The verbose scratch scan could not finish in time. This is not the 10 GB warning ([Scratch copies in tmp](#scratch-copies-in-tmp)); look at the directory by hand if you care |
| `unfilled placeholders` | `<<PLACEHOLDER: ...>>` values still in the config. Dry-runs work; real dispatch is blocked until they are set |
| `warning: multiverse vX.Y.Z is available` | A newer release tag exists. Only a warning: the exit code is unchanged. Upgrade with [Upgrade to the latest release](install.md#upgrade-to-the-latest-release) |

### Stale Nexus seed

A project's Nexus reads its instructions from `.multiverse/nexus.md` when
it starts. When the dispatch table or role prompt changes after that,
`check --verbose` reports the seed as stale. Run `multiverse stop
<project>` and then `multiverse start <project>` to regenerate it. `start`
without `--reseed` does not regenerate a stale seed on an already-open
workspace (bare `start` focuses the open Nexus pane; `start <project>` skips
it). A seed `check` cannot read is reported as a warning naming the file.

The built-in home hub uses `home_seed_is_stale` to compare its stored
home-seed digest with its current project list, directives, fleet limit,
and home instructions. A fresh home seed produces no stale note. An older
seed with a missing or different digest gets a note describing that digest
mismatch; home seeds do not record per-part digests.

`start <project> --reseed` writes the new file and then prompts the open
Nexus to read it. When that prompt does not land (the pane is blocked,
unreadable, on a dialog or menu, or holds a half-typed line, or the send
fails), the re-point stays owed. Every `check`, with or without
`--verbose`, then says `<project>'s Nexus is still owed a re-point`. Clear
the pane and run `multiverse start <project> --reseed` again: it makes the
same checks and sends the prompt although the file is already current. If the
project is not open, `multiverse start <project>` settles it too. See
[Owed re-points](configuration.md#owed-re-points).

### Prunable lanes

Finished lanes keep their worktree and branch until you reclaim them.
Nothing removes them automatically. `multiverse worktrees <path> --prune`
lists what would be reclaimed, archived or removed, with the ignored files
that go with each lane, and changes nothing. Its last line is the command
that does it, with `--yes`. When one finished lane must stay, name
the others: `--prune --lane <task-id>`, once per lane. The same guards apply,
and a wrong id removes nothing.

A merged lane's reports are safe: `N artifact(s) are saved to .multiverse
first` means prune copies them to the project before it removes the lane. A
clone inside the lane's `.multiverse/` with uncommitted, stashed or unpushed
work keeps the lane, also with `--force`; push or move it first. See
[Git repositories inside a lane's state](configuration.md#git-repositories-inside-a-lanes-state).

When prune records a merged lane's result from its terminal status file,
it reclaims that lane's branch in the same pass. A separate reconcile or
second prune pass is not needed to make that newly recorded result count.

A removed lane's `.multiverse/` moves to `.multiverse/worktree-state/`. Prune
drops caches such as `venv` and `node_modules` from that copy at once and
keeps everything else; `--prune --deep --yes` clears old copies, except one
that alone holds unpushed work or an `input` file. See
[Quarantined lane state](configuration.md#quarantined-lane-state).

<!-- source: crates/mv-cli/src/args.rs (start, board, workers, tasks,
backlog, activity, check, down, up, stop, worktrees),
crates/mv-cli/src/commands/check.rs (stale_seed_note, owed_repoint_note, prunable_count) -->

## Board legend

### Columns

| Column | What lands there |
|---|---|
| **BLOCKED** | Only what waits for your own answer: a backlog question you have not answered, or an agent stopped at a prompt that agents may not answer |
| **IN PROGRESS** | First the tasks marked `its Nexus has to look`, with the reason: a new `blocked` outcome, a lane whose pane is gone, a `done` lane with uncommitted changes or that git could not read, or a status file Multiverse cannot read. Then dispatched tasks that are still running, waiting, stalled, or finished but not yet recorded |
| **BACKLOG** | Open backlog cards and answered questions, by priority. `OVERDUE` means the card's due date has passed |

Tasks recorded `done` or `failed` leave the board. So does a `blocked`
outcome that its Nexus has acknowledged, once its pane is gone: the board
counts those in one line per project, `N acknowledged outcomes`, and
`multiverse tasks <project> --acknowledged` lists them. If the task is
blocked again, it gets a card again.

### Task cards

A task card's status line reads `<seat> <elapsed>`, then any of these:

| Word on the card | Meaning | Fix |
|---|---|---|
| `unrecorded, needs --reconcile` | The agent wrote its status file, but no result has been recorded yet | `multiverse tasks <project> --reconcile` |
| `unrecorded, but its pane is still working` | A status exists, but the agent is still working on it (a fix round) | Wait for it to finish |
| `its Nexus has to look: <reason>` | Not for you: the project's Nexus closes these out, and the reason says what it has to look at | Nothing; the Nexus does it every cycle |
| `pane gone, status <s>` | The pane closed after writing status `<s>` | `multiverse tasks <project> --reconcile` |
| `done but lane has uncommitted changes(...)` | The agent said done but left its worktree dirty | Commit in the lane, then `multiverse tasks <project> --reconcile`; to record a different outcome instead, see `multiverse tasks --help` for `--supersede` |
| `done but git could not read the lane` | The agent said done, but `git status` failed or timed out in its worktree, so nobody knows whether it holds uncommitted work | Check the lane before pruning it: run `git status` in `.multiverse/worktrees/<task>` and fix what it reports, then `multiverse tasks <project> --reconcile` |
| `awaiting, no live agent` | No status file, and no pane or one that another agent has by now | `multiverse tasks <project> --close-stranded`, or let `sweep` record it `failed` after the lease (60 minutes by default) |
| `stale: pane gone <age>` | Same as above, for longer than 30 minutes | `multiverse tasks <project> --close-stranded` |
| `stalled, agent is live but not working` | The pane exists but Herdr says it is idle | `multiverse workers` to see the pane, then prompt the agent |
| `possibly frozen: agent reports idle ...` | Idle with no status file for more than 30 minutes (often after host sleep) | `herdr agent prompt <agent>` or `multiverse dispatch --into <task>` |
| `waiting-on-shell: a background shell is still running` | A Claude lane looks idle but its own background job is still running | Nothing; leave it alone |
| `blocked on prompt: <rule>` | The agent is stopped at a menu or a trust dialog | Answer it in that pane |
| `status file holds an unrecognized value` | The status file contains something other than done/blocked/failed | `multiverse tasks <project> --close-stranded` |
| `limited ×N` | The seat hit its rate limit N times during this task | Nothing, unless N keeps growing; then check `multiverse accounts` |
| `nudged: <task>` | A reminder to finish has already been sent once | Wait; it is not sent again |
| `not nudged: <task> (<reason>)` | A prompt was due, but the lane's input line holds text or could not be read, so nothing was typed | Submit or clear the text in that pane; the next sweep tries again |
| `acknowledged` | The Nexus already looked at this outcome, but the agent's pane is still open | Nothing |

### Unrecorded and stranded lanes

A task is **recorded** when a result line for it is written to the
project's routing log. An agent finishes by writing its status file. If
the dispatch that started it had already stopped waiting, nothing records
that status, and the task stays **unrecorded**. `multiverse workers`
records every finished one before it prints (unless `--read-only`);
`multiverse tasks <project> --reconcile` does the same for one project
without listing workers, and `multiverse sweep` for every project. A task with neither a status file nor a
live pane is **awaiting**. `sweep` records it `failed` once its lease
(`awaiting_lease_minutes`, default 60) runs out, and `multiverse tasks
<project> --close-stranded` decides it straight away.

### workers STATUS and outcome

`multiverse workers` prints one row per live worker pane:

| Column value | Meaning | Fix |
|---|---|---|
| STATUS `working` | Herdr reports the agent busy | Nothing |
| STATUS `idle` / `done` | Ready for input; the same state in Herdr. `done` does not mean the session ended | Look at the outcome column |
| STATUS `stalled` | Idle with no status file | Prompt the agent, or `dispatch --into <task>` |
| STATUS `parked-on-prompt` | A running lane is waiting at a permission, tool-approval, trust or question prompt | Look at the pane and answer it there |
| STATUS `dead-launch` | A running lane's pane shows a bare shell, an unfinished shell line (`quote>`), or nothing: the agent never started or has exited | Look at the pane, then close it and dispatch again |
| STATUS `waiting-on-shell` | A Claude pane is waiting on its own background shell | Nothing; do not reclaim it |
| STATUS `blocked` | Waiting at a prompt | Answer it in the pane |
| outcome `running` | No status file yet | Nothing |
| outcome `done-unrecorded` | The status file is written, but no result is recorded yet; the pane still uses a slot. A plain `workers` records it first, so you see this mostly with `--read-only` | `multiverse tasks <project> --reconcile`, or `workers` without `--read-only` |
| outcome `done` / `failed` / `blocked` | Recorded; the pane no longer uses a slot | Close the pane, or `worktrees <path> --prune --yes` |

The `workers N/CAP` line counts every unrecorded lane against
`max_concurrent`. If it reads full while nothing is working, reconcile.
Its `projects:` line marks the built-in hub `(home hub)` (see
[The built-in multiverse hub](#the-built-in-multiverse-hub)).

### Scope line and ACCOUNTS row

| Words | Meaning |
|---|---|
| `project: NAME only (one-project view; --all for the fleet)` | This board shows one project. Pass `--all`, or name several projects, for the fleet |
| `projects: a, b, c` | The fleet view of those projects |
| `fleet N/CAP` | Live workers against `max_concurrent` |
| `name · model` | A seat card's title: the account and the model it is showing |
| `✓ AVAILABLE` | The seat can take work. The other states are in the [Seats card](#seats-card) table below |
| `window: n/a (no usage gauge)` | A Claude seat with no usage reading recorded yet. It is not a billing warning; a subscription seat has no window to show until something records one |
| `window: n/a (not reported)` | A non-Claude seat with no usage reading |
| `tok 24h n/a` | No 24-hour token count yet |
| `provider error: <kind>` | The last refresh of a configured `[accounts.<name>.usage]` provider failed with this kind (`timeout`, `http_status`, `parse`, `auth_missing`, `spawn`) |

### Seats card

| Line | Meaning | Fix |
|---|---|---|
| `N working` | Agents Herdr reports busy | Nothing |
| `N held / C cap` | Live agents using a seat, against the fleet cap (`max_concurrent`) | At the cap: `multiverse workers`, then reconcile or prune |
| `AT CAP` | The seat's open-agent limit is reached | Wait, or raise it with `multiverse accounts limit` |
| `FENCED` | The pool's breaker tripped (rate limit or failures) | It closes by itself, or `multiverse accounts reset <pool>` |
| `DRAINING` | The usage gauge is at or below `dispatch_min_quota_percent` | Wait for the window to reset; dispatch uses the next seat in the chain |
| `HALF-OPEN` | One trial task is testing a fenced pool | Wait for the trial to finish |
| `unrecognized: ...` | Live agents whose names match no configured seat | `multiverse workers`; close anything you did not start |

### Nexus last pass and mail

The NEXUS LAST PASS card's header line reads
`mail/reconcile/backlog (? never, 0s just now) · ⚠ overdue · warn=overdue`.
Each project row then shows three ages: the last inbox read, the last
reconcile pass, and the last backlog pass. `?` means that pass has never
happened, so a Nexus you have just started shows `⚠ overdue` until it
runs its first passes.

| Word | Meaning | Fix |
|---|---|---|
| `✓` | The project's Nexus read its mail and ran reconcile and backlog passes in the last 30 minutes | Nothing |
| `⚠ overdue` (`warn` on a narrow board) | One of those passes is more than 30 minutes old, or has never happened | Prompt that project's Nexus, or run `multiverse sweep` |
| `✗ parked` | The project's Nexus pane is blocked at a prompt | Answer it in that pane |
| `offline (no live Nexus)` | The project has no live Nexus pane, so nobody is reading its mail | `multiverse start <project>` |
| `never opened` | The inbox has never been read | `multiverse activity inbox` from that project |
| `OWED REPLIES (N)` | The card listing unanswered `activity --ask` messages | One reply per line below |
| `<project> owes <sender> a reply to #N` | An `--ask` message is waiting for a reply (marked ⚠ after 24 hours) | `multiverse activity reply <project>#N "..."`, or `activity close` |

### Plain terminals

The board and `workers` draw Unicode boxes and status marks. With
`TERM=dumb`, a non-empty `NO_COLOR`, or `board --no-color`, they draw
one-cell ASCII instead: `+` `-` `|` for boxes and `*` `x` `!` for the
status marks, so `✓ AVAILABLE` reads `* AVAILABLE`. `board --color never`
only drops the colours and keeps the Unicode.

### Questions for you

When a Nexus or worker needs a decision from you, it files a backlog
question with `multiverse backlog ask`. The card sits in **BLOCKED** with
`asked` on its bottom border until you answer. A Nexus may also title
such a card `FOR <your name>: ...`; it is the same kind of card. Read it with `multiverse backlog
show <id>` and answer with `multiverse backlog answer <id> --note "..."`,
or list the questions of every project with `multiverse pickers --decisions`.
`multiverse web` shows the same list in your browser, where one click answers a
question that its asker marked as ordinary. Everything else is answered in the
hub pane. See
[the local decisions page](configuration.md#the-local-decisions-page-multiverse-web).
An answered card moves to BACKLOG and shows `answered` instead. If an
open card carries a stale title (for example a `FOR <your name>: ...`
card that was already decided), update it with `multiverse backlog
retitle <id> <title...>`; the old title is kept as a `retitled from:`
annotation on the card.

<!-- source: crates/mv-board/src/columns.rs, crates/mv-board/src/card.rs
(split_dispatched, task_card, backlog_card),
crates/mv-board/src/status_cards.rs, crates/mv-board/src/layout.rs
(STALE_AFTER_MINUTES), crates/mv-cli/src/commands/board_data.rs
(resolve_dispatched state_note, mail_entries, cycling_and_parked,
scope_header, account_snapshot), crates/mv-board/src/accounts.rs,
crates/mv-board/src/layout.rs (to_ascii_plain),
crates/mv-cli/src/commands/workers.rs (build_report, render_text,
auto_reconcile_unrecorded) -->

## Operator lane grants

`multiverse grant` records a time-limited lane reservation for one project
in `<state>/grant-state.json`. Creation, listing, revocation, notifications,
dispatch admission, sweep expiry, `workers`/`accounts`/board displays, and
`status --json`'s `fleet.grants` field are all built.

    multiverse grant <project> [--lanes N] [--seat S] [--for 2h] [--role R] [--reason TEXT] [--card CARD_ID] [--brief PATH]
    multiverse grant --list [<project>]
    multiverse grant --revoke <grant-id>
    multiverse grant --notify <grant-id>

Creation defaults to one lane for two hours. `--lanes` must be a positive
whole number; `--for` accepts durations such as `30m`, `2h`, `1h30m` or
`1d`, up to 30 days. The project must be configured. `--seat` accepts a
configured account name or short label; `--role` uses a current worker
role name. An omitted seat or role leaves that constraint open. The
optional reason is folded to one line, limited to 200 characters and
redacted before storage; the default is `operator grant`. `--card`
accepts an open backlog card ID (or unique prefix) in the target project
and validates that it exists and is open before reserving lanes; `--brief`
records a single-line brief path. Both are stored on the grant.

Creation commits the reservation before attempting hub activity mail and
a safe Nexus nudge. The notice text reflects what the operator specified:

- `--card` names that card: `You have a granted lane: dispatch <card-id> (<card-title>) --covers-card now`
  (or `dispatch <card-id> (<card-title>) --covers-card using brief <path> now` when `--brief` is also set).
- `--brief` alone names the brief path: `You have a granted lane: dispatch brief <path> now`.
- Neither `--card` nor `--brief`, with a non-default `--reason`, quotes
  the reason without auto-suggesting any backlog card:
  `You have a granted lane: "<reason>" — dispatch now`.
- Only when none of `--card`, `--brief`, or a custom `--reason` is given
  does the notice auto-suggest the project's top READY card (an open card
  not linked to a task, ordered by priority then creation time).

The suggested `--covers-card` closes the card when the lane merges. Drop it
when the lane will do only part of the card. A card that gained a note after
the lane was linked stays open either way, with an annotation naming the note.

A fleet halt, no READY card in the default fallback, or a granted `--card`
that is no longer open at `--notify` time withholds both notices without
spending an attempt. The reservation remains recorded if notification
fails. Run `--notify` while the grant is active to send pending notices
or retry a known failure once per channel. Delivered or possibly delivered
notices are never resent.

**A grant never answers a prompt.** A blocked Nexus, an unreadable pane,
or an idle pane classified as a dialog, menu or trust prompt receives no
typing. Neither does a pane, idle or working, whose input line already holds
text or cannot be read; that spends no attempt, so run `--notify` again. A
working Nexus otherwise receives one prompt without landing confirmation; that
prompt is not retried.

`--list` shows remaining and used lanes, expiry, constraints, reason,
any recorded `card`/`brief`, and notice state, plus a count of retained
finished grants. A due entry awaiting
sweep is labelled expired, never available. `--revoke` releases only
unused lanes. Bare `sweep` and `sweep --tick` expire due grants once per
pass, even during a fleet halt; `--dry-run` reports without changing the
grant JSON. Expiry and revoke never stop running workers, and consumed
lanes stay on record.

`workers` and `workers --json` show active reservations separately from
live occupancy and configured caps. `accounts` shows seat-targeted grants
under that seat and untargeted grants separately. `accounts usage` shows
only seat-targeted grants, including a per-row `grants` object with
`--json`; it also appends `· provider error: <kind>` to a row whose
configured provider last failed, and `--json` emits per-row `source` and
`last_error` keys. These views read `grant-state.json` from a lock-free atomic
snapshot (without taking or creating `dispatch.lock`) and exclude due
grants without expiring them or rewriting the grant JSON. An unreadable
grant store is an error, not zero reservations. `multiverse board` adds a
`GRANTS` status card when grants are active (or `GRANTS (?)` if the grant
store is unreadable) and lists seat-targeted grants on each matching seat
card; an absent store reads as empty without creating `dispatch.lock`.

`status --json` (and `status --write`, which writes the same document
atomically to `$HERDR_PLUGIN_STATE_DIR/status/status.json` at mode `0600`)
emits `fleet.grants`: `reserved` (remaining lanes over active grants) and
`entries`, one per unfinished grant, in ID order. A due grant awaiting
sweep appears with `state: "expired"` and reserves nothing. Grants are
read from an atomic snapshot without taking or creating `dispatch.lock`,
even while dispatch holds it. A missing grant store is
`{"reserved": 0, "entries": []}`. Corrupt or unsupported state or a read
error is `"grants": null`, meaning unknown. The command still exits 0 in
that case. Herdr being unreachable does not null grants. Reasons,
operators and notice state are never emitted.

### Dispatch admission

Other projects' active unused granted lanes count as occupied for ordinary
dispatch (`effective_open = live_open + other_project_remaining`), while
other projects retain their configured floors (each granted project's own
reservation is subtracted from its floor gap so it is not double-counted).

A matching active grant lets its project start past the fleet
`max_concurrent` limit, the project's ceiling (`max_slots`), and
floor-borrowing refusals. If the grant explicitly names a role, it can
also override a seat's `roles_allowed` restriction for that role (and for
that seat only, if `--seat` is also set); a grant without `--role` never
bypasses `roles_allowed`. When capacity requires a grant and every
matching grant specifies `--seat`, seat selection restricts candidates to
those targeted seats. Reservations may exceed `max_concurrent` on purpose.

During final admission under the fleet `dispatch.lock`, dispatch rechecks
halt, quota park, live Herdr state, capacity, and every seat safety rule.
After preparation, validation, and a second halt check succeed, dispatch
atomically consumes one lane and appends the dispatch line to
`routing.log` inside a single `grant-state.json` store transaction. Failed
safety checks, failed preparation or validation, an intervening halt, or an
error inside the store transaction leave the lane unused.

A grant is a capacity override only: it never bypasses per-seat `AT CAP`
limits, the quota floor (`DRAINING`) or passive quota limits, seat
availability/lending/local health, breakers (`FENCED`, `HALF-OPEN`), fleet
halt or project quota park, blocking or trust dialogs, model/command/config
validity, or Herdr connectivity failures. `--force` is not a grant.

If `grant-state.json` is unreadable (corrupt JSON, unsupported schema
version, or I/O error), dispatch emits one stderr warning per invocation
(`warning: grant state unreadable (<err>); grants ignored, ordinary caps
enforced`), ignores grants for that attempt (leaving `grant-state.json`
untouched and consuming nothing), and enforces ordinary capacity and
`roles_allowed` caps.

The status-feed field and reservation math are documented in
[`docs/proposals/status-feed.md`](proposals/status-feed.md) §4a. Its shape
is separate from the reservation objects emitted by `workers` and
`accounts usage --json`.

<!-- source: crates/mv-cli/src/args.rs (grant),
crates/mv-cli/src/commands/grant.rs (validate_request, create, list_lines,
renotify, resolve_notice_text, top_ready_card, deliver_notices, nudge_nexus),
crates/mv-state/src/grant_store.rs (Grant::is_active, GrantState::active_at,
LockedGrants::consume/revoke/expire/claim_notice/release_notice),
crates/mv-engine/src/input_line.rs (send_prompt),
crates/mv-engine/src/dispatch.rs (GrantCapacityView, grant_capacity_view,
check_fleet_capacity_with_grants, evaluate_final_admission_with_grants),
crates/mv-engine/src/selector.rs (GrantSelectorRules,
check_seat_with_quota_and_grants),
crates/mv-cli/src/commands/dispatch.rs (load_grants_for_plan_with_warn,
recheck_admission, record_dispatch),
crates/mv-cli/src/commands/sweep.rs (grant_expiry_lines),
crates/mv-cli/src/commands/workers.rs (GrantReservations),
crates/mv-cli/src/commands/accounts.rs (list, usage_rows),
crates/mv-cli/src/commands/board_data.rs (grants_snapshot),
crates/mv-board/src/status_cards.rs (GrantsSnapshot, grants_card_lines),
crates/mv-board/src/accounts.rs (account_grant_lines),
crates/mv-cli/src/commands/status.rs (Fleet, grants),
crates/mv-state/src/grant_store.rs (load_snapshot) -->

## Registered remote suites

Projects may opt into `[heavy.suites.<project>] script = ".multiverse/remote-suite.sh"`. Set `[heavy] suite_state_dir` to the ordinary fleet state directory, which may differ from the config directory. Only register a trusted main-checkout script that runs lane code remotely without host credentials or host mounts. Outside a lane, preview `heavy suite-rule` using the fleet config and selected Codex home, then add `--install --yes` to validate and install. Re-run the installer after every plugin upgrade to update the executable binding. Dispatch only reads the rule and supplies the exact broker command, or launches with a warning and tells the lane to record the suite as owed. See [configuration and operator contract](configuration.md#registered-remote-suites-for-codex-lanes).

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
