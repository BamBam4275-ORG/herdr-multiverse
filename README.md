# Herdr Multiverse

[![CI](https://github.com/BamBam4275-ORG/herdr-multiverse/actions/workflows/ci.yml/badge.svg)](https://github.com/BamBam4275-ORG/herdr-multiverse/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/BamBam4275-ORG/herdr-multiverse?include_prereleases&sort=semver)](https://github.com/BamBam4275-ORG/herdr-multiverse/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![MSRV: stable, see Cargo.toml](https://img.shields.io/badge/MSRV-stable-blue.svg)](CONTRIBUTING.md#msrv-policy)

**A single Rust binary that coordinates Claude, Codex, and Grok through
isolated Herdr worktrees — one binary, native vendor CLIs, no API-key
proxy.**

![Multiverse board, workers, and tasks output against a throwaway fixture fleet: two fake projects, a fake account, and the repository's own fake-herdr binary standing in for Herdr](docs/assets/board-demo.svg)

Rendered by `scripts/docs/render-demo.sh` from a real `multiverse board`,
`workers`, and `tasks` run — reproduce it yourself with
`sh scripts/docs/render-demo.sh`.

## Features

- **Cross-vendor orchestration** — route work to Claude, Codex, and Grok
  from one fleet, without a shared API-key proxy.
- **Isolated git worktrees** — every implementation task runs in its own
  worktree, so parallel work can't collide on the same files.
- **Role-based routing** — work is dispatched to named roles with explicit
  write scopes (see [Roles](#roles) below), not an open-ended agent loop.
- **Explicit review and approval gates** — destructive or quota-consuming
  actions require an explicit flag; nothing escalates silently.
- **Durable task/result trail** — every task leaves a brief, a result, and
  a status file on disk as its own audit trail.

## Status

Herdr Multiverse is a **pre-1.0 rewrite**, currently released as `v0.1.89`.
It is a from-scratch Rust port of a Python reference implementation, built
so the two can be checked against each other for
behavioral parity before the Rust binary becomes the only implementation.

What is on this tree today:

- Eight crates (`mv-win`, `mv-core`, `mv-config`, `mv-herdr`, `mv-state`,
  `mv-engine`, `mv-board`, `mv-cli`) and a `multiverse` binary. `mv-win`
  sits at the base below `mv-core`; its implementation compiles only on
  Windows, and the crate is empty elsewhere. It is the only crate allowed
  to contain `unsafe` code.
- Clap parsing for 38 top-level subcommands, exit codes 0/1/2/3, and `--yes`
  authorization on `dispatch` / `council`.
- Crate unit/integration tests and verification commands; see
  [`docs/install.md`](docs/install.md#verification-and-troubleshooting)
  for how to run them.
- A conformance harness under `conformance/` that replays
  identical CLI invocations through this binary and the frozen Python
  reference and diffs exit code, stdout/stderr, and the resulting
  `.multiverse/` files; see the same
  [verification reference](docs/install.md#verification-and-troubleshooting)
  for how to run it.
- `conformance/diff_fuzz.py`, a seeded differential fuzzer: random
  write sequences plus a fixed battery of read probes after each
  write (`board`, `tasks`, `dispatch --dry-run` for Scout / Builder /
  Critic, and others) compared against the frozen Python oracle.
  Four `dispatch --dry-run` rendering differences are accepted and
  folded before comparison: agent short-codes and prompt-file names
  follow the role rename; appended prompt-file line counts differ;
  the `WOULD RUN` pane-command section is this binary's own real
  runner; and prompt wrapping is a width artifact that can split a
  sandbox path mid-string. Any other `--dry-run` divergence still
  fails the comparison.
- On one machine, warm `board --all --read-only --no-reconcile
  --no-color` is 4.56 s after the task-event index, and warm
  `sweep --stale-only` went from 6.94 s to 2.50 s after caching the
  mail index and skipping extra routing-log walks. Those figures are
  a single-host measurement, not a performance guarantee.
- History compatibility: task directories, routing-log entries, and
  `board`/`result`/`tasks`/`worktrees` output written under the retired
  role names (`orchestrator`, `explorer`, `fixer`, `librarian`,
  `reviewer`, `oracle`, `designer`, `observer`) still read correctly —
  see [`docs/roles.md`](docs/roles.md#legacy-on-disk-names) for the
  mapping. The `history-*` conformance scenarios cover these readers.
- Directory-trust handling for the two agent kinds that need it before a
  seat can start: Codex's `trust_level = "trusted"` is written into that
  seat's `CODEX_HOME/config.toml` automatically, immediately before launch
  (`crates/mv-engine/src/codex_trust.rs`); Claude's own one-time "do you
  trust the files in this folder?" dialog is not automated — it is
  detected and left for a human to accept once per project, naming the
  pane rather than typing into it (`crates/mv-engine/src/runner/screens.rs`'s
  `attention_reason`); a live `dispatch --yes` that lands on one refuses
  with a non-zero exit naming the pane, rather than reporting a
  successful dispatch. The first `start` into any folder a Claude seat
  has never opened — including the home folder — can park on this same
  dialog; see [`docs/install.md`](docs/install.md#actions-and-their-effects)
  for the first-run case.
- A Herdr client, `fake-herdr`, routing log, task/brief rendering,
  embedded prompts/skills, Nexus seeds, config loading and validation
  (including `[accounts.<name>.usage]` provider configs for `file`,
  `command`, and `http-json` with `auth_env`/`auth_file` and curl-stdin
  auth in `mv-engine::usage`, refreshed by `status --write`, `sweep --tick`
  and non-dry-run `dispatch`), comment-preserving config edits, a one-shot role-key config
  migrator, a fleet halt/sweep maintenance tick, an opt-in host `timer`
  (`sweep --tick` plus optional `--status-interval-seconds` status writer),
  operator lane grants (`grant`, including `--card`/`--brief`), an
  effective review-policy inspector, a versioned `status --json` /
  `status --write` fleet feed (`fleet.grants`, `blocked[]`, and atomic
  snapshot at `$HERDR_PLUGIN_STATE_DIR/status/status.json`), and the
  conformance harness itself.
- Fleet lifecycle and housekeeping commands: `down` / `up`,
  `upgrade-prep` (alias `down --for-upgrade`) with a resumable upgrade
  manifest that bare `up` consumes, `projects rename` (transactional, with
  an optional `--path` move and `previous_names` aliases), single-seat
  projects (`add` / `new --seat`), and `heavy run` / `heavy status`, a FIFO
  slot queue for heavy local or remote build commands configured by
  `[heavy]` and reported as `status --json`'s `fleet.heavy_slots`.
- `multiverse start` opens a live Nexus pane through
  `mv-engine::fleet_start`, not a placeholder, and `--reseed` on an
  already-open project now re-points that live session (dialog/blocked
  detection, agent-identity-by-name matching, retry-with-probe landing
  confirmation) rather than only rewriting the seed file. The
  project-level concurrency lock around check-then-create, the Claude
  deny-list launch wrapper (`mv-engine::trust::claude_orchestrator_launch`),
  the dashboard tab (`--dashboard`), the seed's per-role
  dispatch-availability table, and Python's agent-naming budget (with the
  current `nexu` role code and legacy `orch` matching) are all ported; see
  `crates/mv-cli/src/commands/start.rs`'s own module doc for details.
  No Python-parity scope cuts remain for `start`.

What is real but short of full Python parity, specifically:

- `multiverse council --yes` seats a real roster and convenes it through
  `mv-engine::council::convene` against the real Herdr runner, not a
  refusal — a missing `--yes` seats the roster and prints it before
  refusing, rather than refusing generically. Seating reads one live
  `agent list` for capped seats' open counts, `accounts prefer` reorders
  the council chain, and a convened council prints per-seat result lines
  before the tally. That listing fails closed: a failed reply, or one
  without an `agents` array, leaves capped-seat capacity unknown, which
  counts as full rather than as an empty fleet. Remaining scope cut: no
  post-start grace-window credit on that open count (`crates/mv-cli/src/commands/council.rs`).
- `multiverse dispatch --yes` drives the real
  `mv-engine::runner::dispatch` against the real Herdr runner, not a
  refusal; `--dry-run`'s planner (seat selection, breaker state,
  degrade/fallback policy, the printed plan) is real and
  conformance-tested too. `--into` lane adoption, a bounded
  `lane_setup` timeout, and real breaker trial claims are all wired now;
  agent names use the shared 32-char naming budget, and task-id collision
  rebind handles both branch/task-dir collisions (with predecessor
  supersede) and `--into` / `--from-revise` failed-to-start leftovers by
  minting a `-N` suffix. A dispatch that fails before its routing-log
  record rolls back only what that attempt created under a task id it
  proved unused beforehand: its task directory and, for a writer, the
  fresh lane, branch, and base ref. A lane holding commits, tracked or
  staged changes, or untracked or ignored files other than this
  attempt's own unchanged ones, a lane a live pane is inside, or one
  Herdr cannot list panes for is kept with its branch, with a warning;
  an unreadable routing log keeps everything. The remaining scope cut
  is Python's race-narrowing second dirty check immediately before closing a
  superseded predecessor pane (`crates/mv-cli/src/commands/dispatch.rs`). Landing a dispatch's
  first prompt now confirms the brief was actually submitted, not just
  pasted: `confirm_submitted` treats a `Working` agent as landed only
  when the brief is no longer in the pane's own composer region
  (`prompt_still_in_composer`); `Working` alone keeps polling. If the
  window closes with the brief still unsubmitted, `nudge_stuck_composer`
  sends at most one bare Enter (never the brief again) only when a fresh
  `agent get` shows idle/done; a `Working` read is re-polled and then
  refused rather than Entered into. A budget that ends still `Working`
  with the brief in the composer fails the dispatch loudly
  (`deliver_prompt` / `confirm_submitted` / `nudge_stuck_composer` /
  `prompt_still_in_composer` in `crates/mv-engine/src/runner/delivery.rs` and `runner/screens.rs`).

See [`CHANGELOG.md`](CHANGELOG.md) for what has shipped release by
release, and [`docs/architecture.md`](docs/architecture.md) for crate
and command maps. Expect breaking changes between pre-1.0 releases.

## Requirements

- [Herdr](https://herdr.dev/tui/docs/) installed and on your `PATH`.
- At least one supported vendor CLI already installed and authenticated
  (Claude, Codex, or Grok) — Multiverse starts these as native
  subprocesses and never handles their API keys itself.
- No Rust toolchain required to install a release binary; a Rust
  toolchain is only needed to build from source (see
  [Install](#install) below).
- On Linux, glibc 2.31 or newer to run a release binary.

On Windows itself only a part of Multiverse works, and there is no download
yet: see [Windows (preview)](docs/install.md#windows-preview). To run a fleet
on a Windows PC, use
[Multiverse on Windows through WSL](docs/windows-wsl.md).

## Install

The primary install path is through Herdr's plugin manager, which fetches a
prebuilt, checksummed release binary — no Rust toolchain required. Replace
`vX.Y.Z` with a published tag whose release notes cover the commands you
need:

```sh
herdr plugin install BamBam4275-ORG/herdr-multiverse --ref vX.Y.Z --yes
```

`herdr plugin update` keeps re-fetching the tag you installed. To move to
the newest release, follow
[Upgrade to the latest release](docs/install.md#upgrade-to-the-latest-release):
look up the latest tag, rerun `plugin install` with it, and confirm with
`multiverse --version`.

For local development against a checkout instead of a release:

```sh
herdr plugin link /absolute/path/to/herdr-multiverse
```

`herdr plugin link` skips the plugin's build hook, so build the binary
yourself first (see [Building from source](#building-from-source)).

### Building from source

```sh
cargo build --release --locked -p mv-cli
```

### Full install reference

See [`docs/install.md`](docs/install.md) for platform-specific steps,
release asset naming, plugin actions, and troubleshooting a failed build
hook. That page also records that packaging checks do not mean fleet
commands are ready for production.

## Quick start

1. Install or link the plugin (above), or run the binary from
   `target/release/multiverse`. Installing the plugin does not add a
   `multiverse` command to your shell. To run the commands below, first
   [put `multiverse` on your `PATH`](docs/install.md#put-multiverse-on-your-path).
2. Confirm the parser is alive. This does not consume quota:

   ```sh
   multiverse --help
   multiverse --version
   ```

3. First-run setup writes a config from `config.example.toml`, walks
   vendor seats, offers recommended chains and model tiers, and can
   register the first project:

   ```sh
   multiverse onboard
   ```

   `--non-interactive --config <path>` applies those defaults for scripts
   and tests; `--dry-run` prints the plan without writing (`Would write`
   only on a dry-run or a `[Y/n]` preview; live runs say `Writing` /
   `Wrote`). A config that already has accounts is merged into unless you
   decline (or, non-interactively, unless you pass `--yes`). The day-one
   commands and the words `board` / `workers` / `check` print are in
   [`docs/cheat-sheet.md`](docs/cheat-sheet.md).

4. Try a read-only command against your own `config.toml`, such as
   `multiverse doctor`, `multiverse check`, or `multiverse board`.
   `check` and `workers` list a built-in `multiverse` hub project — the
   home workspace from `[projects.multiverse]` in the example config, not
   a repository you added. `dispatch` and `council` without `--yes` or
   `--dry-run` exit 1 naming the flag; `dispatch --dry-run` plans a real
   dispatch (seat selection, breaker/degrade policy) without spending
   quota. Retired `--role` names such as `fixer` exit 3.

5. Plugin actions (`multiverse-doctor`, `multiverse-board`,
   `multiverse-start`, and the rest listed in
   [`docs/install.md`](docs/install.md)) invoke the same binary.
   `multiverse-start` opens a live Nexus pane, and `dispatch`/`council`
   are deliberately absent from the plugin action menu — both spend
   subscription quota, which a manifest action should never do silently.
   See
   [Status](#status) above for the exact gaps before treating a plugin
   install as a complete port of the Python fleet.

## Documentation

- [`docs/ONBOARDING.md`](docs/ONBOARDING.md): start here. Setup per
  vendor, the nine roles, chains, model choice, a day-one cheat sheet,
  and a legend for every word the board prints. `multiverse check` links
  its notes to it.
- [`docs/cheat-sheet.md`](docs/cheat-sheet.md): the day-one commands and
  the words `board`, `workers`, `check`, and `status` print.
- [`docs/install.md`](docs/install.md): installing, plugin actions,
  upgrades (`upgrade-prep` / `up`), and troubleshooting.
- [`docs/windows-wsl.md`](docs/windows-wsl.md): a stopgap for running the
  Linux version on Windows through WSL.
- [`docs/configuration.md`](docs/configuration.md): file locations,
  environment variables, single-seat projects, `[heavy]` slots, roster
  overrides, and migrations.
- [`docs/roles.md`](docs/roles.md): the full contract for each role.
- [`docs/architecture.md`](docs/architecture.md): the crates and how they
  depend on each other.
- [`docs/migrating-from-python.md`](docs/migrating-from-python.md):
  upgrading from the Python reference.
- [`docs/parity.md`](docs/parity.md): Python/Rust parity status.
- [`docs/release/publishing-checklist.md`](docs/release/publishing-checklist.md):
  how a release is gated and published.

## Configuration

Configuration lives under Herdr's own plugin config directory
(`HERDR_PLUGIN_CONFIG_DIR`), never inside the managed plugin checkout.
The plugin wrapper requires a readable `config.toml` there before it will
exec the binary, and it ignores `~/.config/multiverse/config.toml` and
`$XDG_CONFIG_HOME`. A standalone `multiverse onboard` with no
`--config` writes that default `~/.config/multiverse/config.toml` path
(`Config location (default location)`); copy it into the plugin config
dir, or pass `--config` / `MULTIVERSE_CONFIG`, if you also run through
Herdr. Why those paths, and what `check` / `board` / `workers` then
print: [`docs/cheat-sheet.md`](docs/cheat-sheet.md).

The minimum intended shape, matching
[`config.example.toml`](config.example.toml), is one account, one role,
and one project chain:

```toml
# config.toml (redacted example — fill in your own account names)
[accounts.claude]
kind = "claude"
config_dir_var = "CLAUDE_CONFIG_DIR"
config_dir = "<<PLACEHOLDER: absolute path to the Claude config dir>>"
pool = "claude"
available = true

[roles.scout]
write_scope = "none"
[roles.scout.models]
claude = "<<PLACEHOLDER: model id>>"

[projects.example]
path = "<<PLACEHOLDER: absolute path to the project root>>"
[projects.example.chains]
scout = ["claude"]
```

The loader honors `<<PLACEHOLDER: ...>>` values (never guessing at
one). `multiverse config migrate --dry-run` previews the rewrite of
retired role keys; `--backup` is required to write. Migration preflights
the config and every project roster before the first write, preserves
comments, file modes, symlinks, and CRLF/LF style (a file mixing both is
refused with exit 3), and attempts rollback after a reported write error.
There is no transaction journal, so a crash between files can leave a
partial migration; recover from that run's retained backups. See
[`docs/configuration.md`](docs/configuration.md) for file locations,
environment variables, roster overrides, and the migration command.
Upgrading from the Python reference? See
[`docs/migrating-from-python.md`](docs/migrating-from-python.md).

### Single-seat projects

A project can run on one seat only, on its own queue, with its own cap on
that seat:

```toml
[seats.seat-a]
max_lanes = 4                 # operator ceiling on seat-a, all projects

[projects.solo-app]
path = "<<PLACEHOLDER: absolute path to the project root>>"
seat = "seat-a"               # every role, Nexus and Critic included
max_lanes = 2                 # own queue (the default once `seat` is set)
seat_caps = { seat-a = 1 }    # this project's own ceiling on seat-a
```

`multiverse add <path> --seat seat-a` or `multiverse new <name> --seat
seat-a` writes the `seat` line for you; an unknown seat exits 2 and writes
nothing.

Every role for `solo-app` then dispatches to `seat-a` and never falls back
to another seat; `--prefer` and `accounts prefer` do not move it. When the
seat is full, dispatch refuses with a message naming the seat and its cap
(exit 1), or waits under `--wait-for-seat`. Own-queue lanes count against
the project's `max_lanes`, not the fleet's `max_concurrent`. They still
count toward the seat's limit across every project. `start`, `up`, and
the other Nexus commands open the project's Nexus on `seat-a` too, even when
it is not the interactive seat, and a quota park waits for `seat-a`'s reset
rather than resuming on a backup seat. A pinned project's
Critic reviews on the same seat, flagged `single_vendor_review`, unless
`borrow_critic = true`. `multiverse workers` and `status --json` show the
counts, and plain `multiverse status` prints each project's seat and
queue. The full reference is
[Single-seat projects](docs/configuration.md#single-seat-projects).

## Roles

Roles are process boundaries, not model promises. The actual vendor CLI,
account, model, quota, write scope, and approval policy come from
configuration; no role silently broadens its scope.

| Role | Purpose | Default interaction | Writes / side effects | Escalates to |
|---|---|---|---|---|
| **Nexus** | Long-lived coordinator and task router | Reads project/config state; starts explicit role work in Herdr panes | Orchestration metadata, briefs, routing log; may open panes; must not silently spend quota or modify a worktree | Human; Council; Critic |
| **Scout** | Fast codebase reconnaissance; returns a map, not file contents | Read-only vendor CLI in the target worktree | Result, status, and the fleet heavy queue folder | Nexus |
| **Builder** | Implement a scoped, already-decided change in an isolated worktree | Vendor CLI with the task worktree as cwd | Only the brief's write scope | Critic, then Nexus |
| **Archivist** | External knowledge retrieval (library docs, APIs, web) | Read-only network/docs lookup | Result, status, and the fleet heavy queue folder | Nexus |
| **Critic** | Adversarial, cross-vendor review of another agent's work | Read-only review of the Builder worktree plus test/log output | Result, status, and the fleet heavy queue folder; never the code under review | Council or Nexus |
| **Seer** | Architecture, risk, and hard debugging | Read-only analysis of the brief | Result, status, and the fleet heavy queue folder; never implements its recommendation | Nexus |
| **Council** | High-stakes multi-vendor decision support | Explicit `multiverse council` (requires `--yes`) | Highest quota; result, status, and the fleet heavy queue folder; no automatic code changes | Nexus |
| **Artisan** | UI/UX design and the edits that implement it | Designs and ships scoped presentation changes | Files the brief names; nothing on a review card | Critic, then Nexus |
| **Watcher** | Visual and media analysis (images, PDFs, diagrams) | Read-only inspection of the named media | Result, status, and the fleet heavy queue folder | Nexus |

`--role` accepts `scout`, `builder`, `archivist`, `critic`, `seer`,
`council`, `artisan`, `watcher`. Nexus is not a `--role`; it is launched
by `start`. History already on disk still reads the retired names
(`orchestrator`, `explorer`, `fixer`, `librarian`, `reviewer`, `oracle`,
`designer`, `observer`). See [`docs/roles.md`](docs/roles.md) for the full
contract, including that mapping.

## How it works

```mermaid
flowchart TD
    subgraph Herdr workspace
        Nexus["Nexus pane (interactive coordinator)"]
        Others["Scout / Builder / Critic / Seer / Artisan panes"]
        Opt["Council / Watcher panes (explicitly enabled)"]
    end

    Nexus --> Vendors
    Others --> Vendors
    Opt --> Vendors["Native Claude / Codex / Grok CLIs"]
    Vendors --> Worktrees["Isolated git worktrees"]
    Worktrees --> Gate["Tests / review / approval"]
    Gate --> Record[".multiverse task record: brief.md then result.md then status"]
    Record --> Reconcile["Nexus reconciles the result"]
    Reconcile --> Human["A human chooses whether to merge or publish"]
```

Three invariants hold regardless of implementation detail:

- Native vendor authentication stays inside each CLI; Multiverse never
  receives or proxies an API key.
- Builders get their own worktree; no two roles write the same files at
  the same time.
- The task/result/status files on disk are provenance, not a hidden
  message bus — anything a role decided is readable after the fact.

See [`docs/architecture.md`](docs/architecture.md) for the crate-level
breakdown, the command inventory, and the design decisions behind this
shape.

## Security and permissions

- Herdr plugins are ordinary user code; Herdr does not sandbox them.
  Installing this plugin gives its build hook and binary your local user
  permissions.
- Multiverse does not receive or proxy Claude/Codex/Grok API keys. It
  starts the native vendor CLIs, which own their own authentication — but
  it can still inherit environment variables and reach any repository,
  process, or network resource available to your user. Configured
  `[accounts.<name>.usage]` HTTP providers accept only `auth_env` or
  owner-only `auth_file` references (never inline secrets), refuse to send
  them over plain `http://` except to this machine, and pass bearer
  tokens only on `curl`'s stdin, never on argv or in logs.
- Read-only actions (`multiverse-doctor`, `multiverse-board`, status
  inspection) only inspect config, task records, and pane state.
  Write-capable actions create or update task records, open panes,
  create worktrees, send prompts to vendor CLIs, or run tests/builds —
  see the [Roles](#roles) table for which role does which. `start` opens
  a real pane.
- Council is explicit because it can start several vendor processes at
  once and consume multiple quota pools simultaneously. `dispatch` and
  `council` require `--yes` (or `--dry-run`) before either reaches its
  handler — `dispatch` without either prints the generic "requires
  --yes" refusal, while a missing `--yes` on `council` seats the real
  roster and prints it before refusing. `dispatch --yes` and
  `council --yes` each drive a real run, each with scope cuts (see
  [Status](#status)).
- Configuration and runtime state live in Herdr-provided directories
  (`HERDR_PLUGIN_CONFIG_DIR`, `HERDR_PLUGIN_STATE_DIR`), never inside the
  managed plugin checkout.
- See [`SECURITY.md`](SECURITY.md) to report a vulnerability.

## FAQ

**Does it need Rust?**
No, if you install via `herdr plugin install` — that fetches a prebuilt
binary. Rust is only needed to build from source.

**Which CLIs/accounts must already be installed?**
At least one of Claude, Codex, or Grok's native CLI, already authenticated.
Multiverse starts them as subprocesses; it does not install or authenticate
them for you.

**Does it send API keys to Herdr?**
No. Multiverse never receives or proxies vendor API keys; each native CLI
owns its own authentication.

**What is written?**
Task briefs, results, and status files under each project's `.multiverse/`
directory, plus any files a dispatched role's write scope names (typically
an isolated git worktree). See [Security and permissions](#security-and-permissions).
`dispatch --yes` and `start` both perform these writes for real today;
see [Status](#status) for `dispatch`'s remaining scope cut short of full
Python parity.

**How do I update/uninstall?**
Use Herdr's own plugin update/uninstall flow
(`herdr plugin update` / `herdr plugin uninstall`); see
[`docs/install.md`](docs/install.md) for details and what state, if any,
survives.

**Can I run one role only?**
Yes — dispatch targets a specific role and task; nothing requires running
the full role set. `dispatch --dry-run` plans and prints the real seat
selection for one role/task; `dispatch --yes` actually runs it, with the
scope cuts noted in [Status](#status).

**What happens if a vendor CLI is unavailable?**
A configuration error (exit code 3), not a silent vendor swap: when every
account in a role's chain is unavailable, `dispatch --dry-run` refuses
and names each seat's reason rather than routing around the chain. A
chain with at least one available entry falls back to it and reports the
skip (`conformance/scenarios/dispatch-fallback-unavailable.json`,
`dispatch-chain-exhausted.json`).

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for build/test commands, commit
conventions, and PR expectations, and
[`CODE_OF_CONDUCT.md`](CODE_OF_CONDUCT.md) for community standards. Bug
reports and feature requests use the templates under
[`.github/ISSUE_TEMPLATE/`](.github/ISSUE_TEMPLATE/).

## License

Licensed under either the [MIT license](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.

## Acknowledgements

- [Herdr](https://herdr.dev/tui/docs/), the terminal multiplexer and plugin
  host this project is built on.
- [oh-my-opencode-slim](https://github.com/alvinunreal/oh-my-opencode-slim),
  acknowledged for inspiring this project's role taxonomy.
