# Day-one cheat sheet

Commands a first-run user actually runs, plus the words `board`,
`workers`, and `check` print that are easy to misread. A shorter subset
of this command list is printed at the end of `multiverse onboard`
(`crates/mv-cli/src/commands/onboard.rs`, `CHEAT_SHEET`).

For project-specific worker variables, set `[projects.<name>] lane_env_file`
to an absolute private file (`chmod 600`) containing `KEY=VALUE` lines.
Values allow only letters, digits, and `_./:@%+,=-`, including empty values.
`multiverse check` shows the path and key count. Dispatch validates the file
before creating a lane and sources it at startup; values stay out of previews
and dispatch records. See [project keys](configuration.md) for reserved keys
and limits.

## Commands

| Command | What it shows or does | Run it when |
|---|---|---|
| `multiverse start <project>... --reseed` (or `--all --reseed`) | Rewrites a stale Nexus seed and prompts the open Nexus to read it. If the pane is blocked, on a dialog or half-typed, nothing is typed and the re-point stays owed: run it again. The last line counts `reloaded`, `already current`, `refused`, `failed` and `not open` ([owed re-points](configuration.md#owed-re-points)) | After an upgrade or a config change, or when `check` says a re-point is owed |
| `multiverse start [<project>...] [--all] [--dashboard]` | Starts or focuses the current project's Nexus (or lists projects with a hint if outside any registered project); names or `--all` open selected projects. On the `multiverse` hub, opens an unfocused `board` tab and pane running `board --all --read-only` once by default; pass `--dashboard` (or set `[board].dashboard_tab`) to watch | Starting work in a project, after configuring, or after a reboot |
| `multiverse board [--all]` | BLOCKED / IN PROGRESS / BACKLOG cards plus the seat, mail and Nexus status cards. On a tty, clears the screen before drawing and derives `--limit auto` height from the live window rows on every run | Any time you want to see the state of the fleet |
| `herdr plugin action invoke multiverse-dashboard --plugin multiverse` | Focus the board pane if it is already open; otherwise print the board once and leave a shell prompt | You want a board pane you can refresh by running the command again |
| `multiverse pickers [--json] [--focus N\|PANE]` | Panes that currently show an open picker (Herdr `blocked`, or a visible AskUserQuestion / menu footer, including `done`+menu). `--focus` runs `herdr agent focus` only — it never types into the target | You want to jump to an in-pane menu without hunting |
| `multiverse pickers --decisions [--json]` | Every project's `asked` cards, oldest first: `open`, `recorded` (the project wrote the answer down itself), `waiting` (answered on the local page, not yet passed on by the hub; says when the hub is down), `sent`, or `void` (answered on the local page, but the card changed after that, the record is damaged, or its option holds a phrase that marks the hub's own messages, so the answer does not count) | You want to see every question waiting on you, or whether an answer has gone out |
| `multiverse pickers --pass-on <card>` | Sends the answer from the local page that waits on this card to its project, once, and prints what it sent. Works only in the hub's own claimed session; see [passing on an answer](#passing-on-an-answer-from-the-local-page) | You are the hub, and a card is `waiting` |
| `multiverse web [--no-open]` | Opens a small page in your browser with the same cards as `pickers --decisions`: question, why, options, age, state, and whether the hub is running. One click answers an [ordinary question](configuration.md#answering-an-ordinary-question); all others are answered in the hub pane. Runs until Ctrl-C, or 15 minutes without use; see [its limits](configuration.md#the-local-decisions-page-multiverse-web) | You want to read the questions waiting on you in a browser, or answer the ordinary ones |
| `herdr plugin action invoke multiverse-pickers --plugin multiverse` | Focus the pickers pane if it is already open; otherwise list open pickers and decisions once, offer a prompt on a tty (`N` focuses a picker), and leave a shell | You want both lists in a Herdr pane |
| Pane action `multiverse-inspect-task` (keybinding: `multiverse.multiverse-inspect-task`) | Focused pane's task ID, role, status, card, worktree, and reclaim preview; read the output in `herdr plugin log list --plugin multiverse` | You want to identify a task pane; reads only, closes nothing |
| `herdr plugin action invoke multiverse-reclaim-preview --plugin multiverse` | Reclaim preview for every configured project; output in `herdr plugin log list --plugin multiverse` | You want to see which panes could close; reads only, closes nothing |
| `multiverse workers` | Every live worker pane (project, task, age, role, seat, STATUS, outcome) plus occupancy totals. Auto-reconciles finished-but-unrecorded outcomes before printing; `--read-only` skips that write | A card looks stuck, or the fleet looks full |
| `multiverse queue` / `queue list` / `queue --json` / `queue cancel <task>` | Waiting fleet dispatch-queue tickets (position, task, project, role, wait, eta, last recorded skip). Empty prints `queue empty` and creates nothing. A ticket whose project is no longer configured stays waiting with a skip reason: restore the project for the next drain, or cancel the ticket. `cancel` needs the exact task id and still works for an unconfigured project, with a note that history was not checked | A dispatch printed `queued … position N`, or you want to drop a waiting ticket |
| `multiverse tasks <project> --reconcile` | Records outcomes that finished after their dispatch gave up | `workers --read-only` still shows `done-unrecorded`, or you want to reconcile without listing workers |
| `multiverse backlog list` | Open and asked cards for the project | Deciding what to do next |
| `multiverse backlog add "<title>" --why "<evidence>"` | Files a durable card. From a dispatched lane, a missing `--source` is filled with the lane's task id. Then prints, on stderr, the open count and up to three similar open cards as a hint; the card is added either way | You notice something that should not be lost, and `backlog list` shows no card with the same root cause |
| `multiverse backlog annotate <id> --note "<text>"` | Adds a note to an existing card | The finding shares a root cause with that card, or follows up on it |
| `multiverse backlog add "<title>" --source 'proj#6000'` | Links a card to a source reference such as a project's activity sequence | Recording where the evidence came from |
| `multiverse backlog retitle <id> <title...>` | Changes an open or asked card's title and records the old title as an annotation (`retitled from: <old>`) | A card's title is stale (for example an open `FOR ...:` card whose decision is already settled) |
| `multiverse activity inbox` | Unread messages between projects | The MAIL card shows unread messages |
| `multiverse notify --check` | Read-only: the alerts ntfy holds for your topic, and how many it still takes today | An alert did not reach your phone |
| `multiverse check [--verbose]` | Read-only readiness report; exit 0 ready, 3 needs config | After any config edit, and when something will not dispatch |
| `multiverse down [P ...]` / `multiverse up [P ...]` | Subset `down` halts only the named projects, wraps their Nexus sessions and closes their workspaces; `up P` clears only P’s down halt after bring-up. Bare `down` or naming every project halts the fleet; bare `up` also clears all project down halts. Operator halt reasons survive `up` | Before leaving the fleet idle, and when coming back |
| `multiverse upgrade-prep` / `multiverse down --for-upgrade` | Halts dispatch first, wraps open Nexus sessions hub-last with a live progress view, rescues lane artifacts before closing (keeping conflicts/busy workspaces open), writes `<state_dir>/lifecycle/upgrade-resume.json`, and prints `Safe to shut down / upgrade now` only when every project completes | Before a host or binary upgrade |
| `multiverse timer install/status/refresh/uninstall` | Host clock for `sweep --tick` after a quota park. `install --status-interval-seconds N` (10–3600) adds a second unit running `status --write --trigger timer --interval-seconds N` every N seconds; without it, `install` writes only the tick. `status` reports both units and the snapshot's last write before `backup tick: needed` or `not needed`, and flags a stale LWCR. `refresh` re-bootstraps installed agents after an upgrade/relink (macOS LWCR) then kickstarts without `-k`. `uninstall` removes both, never an unmarked file. On Windows both are tasks in Task Scheduler and N is 60–3600 ([what differs](configuration.md#host-timer-on-windows)). Dispatch refuses a `quota-pending`/`quota-wrapped` project until a backup seat or the reset; `--force` overrides | After a weekly-quota park, so a parked fleet still wakes, or to keep `status.json` fresh |
| `multiverse status --json` / `--write` | `--json` prints one line of schema v1 fleet status JSON without writing; `--write` atomically writes the same document to `$HERDR_PLUGIN_STATE_DIR/status/status.json` (mode `0600`). Combine both to write and print identical bytes. Plain `status` prints a short text view of each project's seat, queue, and Critic review mode from config and routing logs only | Feeding status widgets or scripts without scraping text tables |
| `multiverse heavy run [--pool local\|remote\|auto] [--wait 30m \| --no-wait] [--task ID] [--label TEXT] -- <command>...` / `multiverse heavy status [--json] [--pool local\|remote]` | Runs `<command>` only once it holds the pool's FIFO slot (one per pool, configured in [`[heavy]`](configuration.md#heavy-heavy-job-slots)); busy or timed out exits 1, the child's exit code passes through. `status` lists holders and waiters without creating state | Before a cargo build, a full suite, or any other check that should not overlap another one on the same host |
| `multiverse add <path> [--name NAME] [--seat SEAT]` / `multiverse new <name> [--path PATH] [--seat SEAT] --yes` | Registers an existing project, or creates, registers and starts a new one. `--seat` pins it with `seat = "SEAT"` (an unknown seat exits 2, writing nothing). With global `--config <path>`, `new` registers into and starts from that same file | Adding a project, optionally on one seat only ([single-seat projects](configuration.md#single-seat-projects)) |
| `multiverse grant <project> [--lanes N] [--seat S] [--for 2h] [--role R] [--reason TEXT] [--card CARD_ID] [--brief PATH]` | Reserves fleet lanes in `<state>/grant-state.json` and notifies the project's Nexus (mail + safe nudge); `--list [<project>]`, `--revoke <id>`, and `--notify <id>` inspect, release unused lanes, or retry notices | Giving one project temporary capacity past `max_concurrent` / `max_slots` |
| `multiverse projects [--names]` / `multiverse projects rename <old> <new> [--path <new-dir>] [--dry-run] [--wait <dur>]` | Lists configured projects, or transactionally renames a registered project (and optionally moves its repo directory with `git worktree repair`) while preserving history, open cards, grants, directives, the Herdr workspace label, and live Nexus/lane agent names. Holds every rewritten store's lock in one order, refuses if running lanes cannot be verified or if `--path` would leave queued dispatch tickets pointing at the old path, writes a timestamped backup under `<state_dir>/backups/`, and rolls back on any file or worktree-repair failure; Herdr failure warns without rollback | Inspecting registered projects or renaming a project without losing history or breaking running lanes |
| `multiverse stop [<project>...] --force` | Closes project sessions even when an agent is not idle or done | A plain `stop` refused because an agent was still busy |
| `multiverse worktrees <path> --prune [--lane <task-id>...] [--yes]` | Shows which finished lanes and branches would be reclaimed, archived or removed, and names the ignored files that go with them; does it only with `--yes`. A merged lane whose result prune records has its branch reclaimed in that same pass. `--lane` limits it to the named lanes; a wrong id removes nothing. A clone in the lane's `.multiverse/` with unpushed work keeps the lane | `check --verbose` reports prunable lanes |
| `multiverse dispatch <path> --from-revise <task-id> [--dry-run]` | Re-dispatches a task from its original brief plus its `revise` sidecar, reusing its lane via `--into` when present (`--yes` to run) | A Builder stopped with a `revise` sidecar asking for wider write scope |
| `multiverse dispatch <path> "<task>" --prefer <seat> [--prefer <seat>...]` | Moves named eligible seats to the front of the role's chain in order for this dispatch (overrides fleet preference); configured seats outside the effective chain refuse with exit 2 and name the chain and source file; ineligible chain seats are skipped with a logged reason. Seat-pinned projects ignore `--prefer` | You want one dispatch to try a specific seat first |
| `multiverse dispatch <path> "<task>" --role scout --input <file> [--input <file>...]` | Gives Scout, Seer, Archivist and Critic a `Read these inputs:` section naming absolute paths to read in place; writer roles copy inputs into their lane | Passing evidence to a task (`--dry-run` to preview, `--yes` to dispatch) |
| `multiverse dispatch <path> "<task>" --covers-card` | Links every known backlog card whose id appears in the title or goal, and marks this lane as covering those cards so a merge closes them. A standalone `covers-card` token in the title or goal counts the same way. Without it, a merge annotates each linked card with the merge commit and leaves it open. A card that gained a note after the lane was linked is never closed by the merge: it is annotated with the merge and that note, and left open | Dispatching a lane that finishes the whole card. Leave the flag off for a part of one |
| `multiverse dispatch <path> "<task>" --allow-production-host <NAME>` | Lets this one lane reach a host in its project's [`production_hosts`](configuration.md#lane-production-host-guard), which every lane is otherwise refused over SSH. Repeatable; the brief, the preview and `routing.log` name the host, and a re-dispatch does not inherit it | The task itself is work on that host |
| `multiverse accounts prefer <seat>...` / `multiverse accounts prefer --clear` | Sets or clears the fleet-wide ordered default seat preference in `$HERDR_PLUGIN_STATE_DIR` for all dispatches (`--prefer` on `dispatch` overrides it) | Acting on fleet advice like preferring one seat ahead of others without editing `config.toml` |

`workers` auto-reconcile lives in `crates/mv-cli/src/commands/workers.rs`
(`auto_reconcile_unrecorded`, skipped when `--read-only` or
`MULTIVERSE_READ_ONLY=1`).

`--input` paths resolve from the directory where you invoke dispatch. Inputs
must exist as files. Writer copies remain under
`.multiverse/inputs/<task-id>/<basename>` and require distinct basenames;
read-only roles can receive separate paths with the same basename. In a
writer's goal, cite an input as `` `.multiverse/input/<basename>` ``: the brief
then names the lane's copy. A cited name that no `--input` has is refused.
A goal that names task ids of the same project (`YYYYMMDD-<role>-<6hex>`,
optional `-N`) gets each cited task's `result.md` copied, at actual launch,
to `.multiverse/tasks/<new-id>/cited/<cited-id>.result.md` (mode 0400,
gitignored) and listed in a `Cited task results (read-only copies)` brief
section. Dispatch looks in the main checkout's `.multiverse/tasks/<id>/`
first, then in each lane worktree's. It copies at most 8 files of up to
256 KiB each and names truncated, skipped, missing, or refused ids; it
refuses a `result.md` that resolves outside the project. Backlog card ids
(`YYYYMMDD-b-<6hex>`) are not citations. `--dry-run` lists the would-be
copies without writing them; queued and `--into` launches resolve at launch.
`backlog add` and `backlog ask` sources accept 1–64 ASCII characters,
starting with a letter or digit, followed by letters, digits, `.`, `_`, `-`
or `#`. Quote `PROJECT#SEQ` references in shell commands.

## Retired Nexus sessions

A new Nexus launch writes `.multiverse/nexus.claim` (JSON, mode `0600`) and
passes `MULTIVERSE_NEXUS_TOKEN` to that session. `start --reseed` keeps its
token. A newer launch retires the previous token. Guarded writes from an old
session refuse with exit `2` and say `this session is no longer the Nexus
for <project> (a newer one started at <time>); stop this session`.

Stop that old session. Delete a claim by hand only when no Nexus for the
project is running. An unreadable or malformed claim names the file in the
refusal. Missing claims permit legacy sessions. Read-only commands and
`--read-only` still work; tokenless human shells, host timers and worker
lanes are unaffected. See [Current Nexus session](configuration.md#current-nexus-session)
for the guarded commands and lifecycle rules.

Activity inbox, show and replay mark messages from the current claimed Nexus
as `verified`. Tokenless messages and relayed replies are unverified. The
`--json` forms of inbox and show include `nexus_verified`; old records read
as false.

Project Nexus seeds accept human authority through hub mail only when all
checks pass: `from=multiverse`, shown `verified`, no relay tag, and
`HUMAN (verbatim, via hub)` with quoted human words and their typing time.
Only those quoted words carry the human's authority, including approvals
they name. Other projects' mail, unverified or relayed hub mail, hub notes,
ticks and nudges do not. The hub never marks mail, pastes, other projects'
text or [an answer from the local page](#passing-on-an-answer-from-the-local-page)
as words the human typed. Approval cannot override
seat settings or grant a scheduled job or capability they do not already
allow; irreversible steps need quoted human words naming the step. A relay
never proves presence.
Projects ask through `multiverse activity send multiverse "..." --ask`,
one question per card with the card id, numbered options and recommendation
first. The hub presents it in its pane and replies with the human's timed
verbatim answer; a local project picker is optional.

A click on the [local page](configuration.md#the-local-decisions-page-multiverse-web)
is recorded on the card as `answered on the local page`, never as the human's
words, and the hub's inbox gets an unverified pointer to it that does not
repeat the answer. The answer shows as `waiting` until the hub passes it on,
and the card stays open until its Nexus closes it. If the pointer was lost, the
next start of `multiverse web` writes it again.

A click is not proof that a person gave it: any program that runs as you could
have made it. So it settles that one card only, and it never approves a delete,
spending, credentials, production or a release.

What a project writes with `backlog answer` is its own note. It shows as
`recorded`, and the hub never passes it on.

### Passing on an answer from the local page

The hub passes an answer on with one command, run in its own claimed session:

```sh
multiverse pickers --pass-on 20261229-b-abc123
```

It does so on a notice in its inbox, which names the card and this command but
never the answer, and checks once each cycle for any it missed. The command
sends the card's project one message, the same way as `multiverse activity
send`, and prints what it sent and to whom:

```text
ANSWERED ON THE LOCAL PAGE <answered_at> <card>: option <number>, "<option>"
```

`<option>` is the option's own text as it was when somebody clicked it, so the
line alone tells the project what was chosen. Everything after
`option <number>,` is the text of a button, never the human's own words. Nobody
copies it into a shell: it can hold quotes, `$(...)` or anything else, and the
command takes it from the card itself. `multiverse pickers --decisions --json`
shows the same line as `pass_on`.

The command sends nothing when:

- it does not run in the hub's directory with the token of the hub's current
  claim.
- the card has no answer from the local page, or it was already passed on.
- the answer does not count (`void`): the card's question, why, options or
  recommendation changed after the click, the record of the click is damaged,
  or the option holds a phrase that marks the hub's own messages. Answer such a
  question in the hub pane.
- the card is the hub's own. The hub acts on it and closes it.
- the line looks like it holds a secret, which would be
  [redacted](configuration.md#redaction) on the way.

The hub then tells the human which answer it passed on. To change it, tell the
hub in its pane; it relays those words as usual.

The project takes the line as the choice for that card and nothing else. A
delete, spending, credentials, production or a release still needs the human's
own words naming the action and the target, even if the chosen option names it.

The list shows the answer as `sent` once one verified, unrelayed hub message to
that project holds exactly this line, alone on its line. Any other message
leaves the answer `waiting`.

## Where the config lives

There is one fleet config file, `config.toml`. Multiverse uses the first
of these that applies (`crates/mv-cli/src/commands/doctor.rs`,
`resolve_config_path`):

| How you run Multiverse | Config file |
|---|---|
| Through Herdr (plugin actions, Start, dashboards) | `$HERDR_PLUGIN_CONFIG_DIR/config.toml`. Find the directory with `herdr plugin config-dir multiverse` |
| `multiverse --config <path> ...` | `<path>` |
| `MULTIVERSE_CONFIG=<path>` exported | `<path>` |
| None of the above (`default location`) | `~/.config/multiverse/config.toml` |

The default path is the same on Linux and macOS. Multiverse does not read
`$XDG_CONFIG_HOME` or `~/Library/Application Support`. When Multiverse
runs through Herdr, the plugin command sets `MULTIVERSE_CONFIG` from
Herdr's config directory and ignores a standalone
`~/.config/multiverse/config.toml`. If the file is missing there, the
command exits 3 and does nothing else.

Runtime actions, panes, and events call `bin/multiverse plugin ...` directly.
For a linked checkout, [build and copy the binary before linking](install.md#local-development),
and repeat that after source updates. A missing executable produces a launch
failure; there is no first-action build. Managed installs still use the build hook.

`multiverse onboard` prints `Config location (default location): …` when
it is about to write that standalone path. A config written from a plain
terminal is the one the plugin command will not see; copy it to
`$HERDR_PLUGIN_CONFIG_DIR/config.toml` or pass `--config` / export
`MULTIVERSE_CONFIG` if you need the same file in both places.

Fleet runtime state lives in `$HERDR_PLUGIN_STATE_DIR` (or
`MULTIVERSE_STATE_DIR`). Each project's own history lives in that
project's `.multiverse/` directory. `multiverse check` prints the config
and state paths on its first two lines.

## The built-in `multiverse` hub

`config.example.toml` ships `[projects.multiverse]` (`short = "mv"`).
`onboard` keeps it. It is the home workspace: a cross-project chat opened by
`multiverse start multiverse`, bare `multiverse start` from the hub home
directory, or the `Multiverse: Start` plugin action — not a repository you
added. `check` labels it `(built-in home hub: cross-project chat; not a
project you added)` on the `projects:` list
(`crates/mv-cli/src/commands/check.rs`, `hub_project_note`). `workers`
labels it `(home hub)` on the `projects:` totals line
(`crates/mv-cli/src/commands/workers.rs`, `render_text`). Leave `path`
unset so it defaults to `<state dir>/home`; do not point it at a
development checkout of this repository.

A `check --verbose` line `multiverse worktree pile check unavailable`
before the first `start` means that home directory does not exist yet.
`multiverse start` creates it.

## Sweep tick recovery

`sweep --tick` finds a named Nexus first, then checks the project's
`.multiverse/nexus.claim` and Nexus pane labels for an unnamed agent in
its own labelled workspace. The agent's cwd must resolve to the project
root, including for the hub home. Worker lanes and other projects' panes
are excluded. Multiple candidates produce
`skipped (no Nexus: N unnamed candidates)`.

A recovered agent gets its current Nexus name again. The tick outcome adds
` (renamed)`, or ` (would rename)` with `--dry-run`, which renames nothing.
If the rename fails, the command reports the failure and uses the pane id;
the tick outcome adds ` (rename failed)`. A labelled pane with no listed
agent is still a valid target, with no rename note; a failed rename is
addressed by pane id.
When no Nexus is named, sweep also checks for a labelled pane with no
roster agent before reporting `skipped (no Nexus)`. This last check requires
a known project workspace and runs at most one `pane list --workspace`
per project, shared across seat checks, gauge reads, and the tick. Named
Nexus lookups add no calls. Dry runs preview without renaming or sending.
Activity nudges, grant notices, reseeding, and lifecycle prompts use the
same lookup.

A Nexus the tick finds parked on a prompt is mailed to the hub once per
episode; see [Parked Nexus](configuration.md#parked-nexus). A Nexus whose input
line already holds text gets no heartbeat until the text is gone; see
[Input line check](configuration.md#input-line-check).

## `check` wording

Printed by `crates/mv-cli/src/commands/check.rs` `run`:

| Words | Meaning |
|---|---|
| `short=(none — derived slug)` | The project has no `short = "…"` in config, so agent names use a derived, truncated slug |
| `slots: N open, floor F, ceiling C` | Live dispatched agents in that project (`N`), configured minimum (`F`, usually 0), and `max_slots` or fleet `max_concurrent` (`C`) |
| `advisory scans skipped` / `worktree pile check skipped` | The non-verbose run skipped the slower worktree-pile, scratch-size, stale-seed, and review-policy scans. Re-run `check --verbose` |
| `review policy:` | Effective `[review_policy]` for Critic / Council (verbose only) |
| `scratch size is unknown (\`du\` timed out)` | Verbose scratch scan could not finish a `du` in time. This is not the >10 GB warning; check the directory by hand if you care about tmp size |
| `unfilled placeholders` | `<<PLACEHOLDER: …>>` values still in config. Multiverse will not guess them. Dry-runs work; real dispatch is blocked until they are set |

## `workers` totals

Printed after the table by `render_text` in
`crates/mv-cli/src/commands/workers.rs`:

| Line | Meaning |
|---|---|
| `workers N/CAP` | Live workers against fleet `max_concurrent`. Unrecorded finished lanes still count until reconcile |
| `seats: <account> N` | Open worker panes on that seat (working/blocked, plus startup grace). `?` means Herdr was unreachable |
| `projects: <name> N open, ceiling C` | Live panes attributed to that project, against that project's ceiling. `(home hub)` marks `[projects.multiverse]` |
| `nexus sessions N (excluded from workers; they do not count against max_concurrent)` | Live Nexus panes, counted separately from workers |
| `dispatch health (last 24 h): failed to start N (<seat> N, ...); retries N (<seat> N, ...)` | Lanes recorded in the last 24 hours, across every project, by seat. See below |

The dispatch-health line reads only the projects' routing logs, so it
prints even when Herdr is unreachable, and nothing in dispatch acts on it:

- `failed to start` counts lanes with a `state=failed-to-start` result, even
  if a later record corrected the outcome. A lane whose `lane_setup` command
  failed (`lane-setup-failed`) did start and is not counted. A pane still
  waiting at a trust dialog has no such record and is not counted either.
- `retries` counts lanes dispatched under a `-N` task id. Dispatch adds `-N`
  whenever the same task for the same role and project was already dispatched
  that day, so a deliberate second dispatch counts too.
- `unknown` stands for a seat the log does not name.
- `N project log(s) unreadable` is added when a log could not be read; the
  other numbers then leave that project out.
- With no dispatch or failed start in the window, the line is not printed.
  `workers --json` always carries the same counts as `dispatch_health`.

STATUS `stalled` / `waiting-on-shell` / `parked-on-prompt` / `dead-launch`
are display-only overlays on the table (see `workers.rs` module docs and
[Lane screen check](configuration.md#lane-screen-check)). `done` on STATUS is Herdr's idle
state, not "the session ended".

`workers --json` rows also carry `last_activity`: the newest of the lane
branch `multiverse/<task>`'s last commit time and the mtimes of the task's
`status`/`result.md` and the lane worktree's `HEAD`/`index`, as RFC 3339
UTC (`2026-01-02T08:04:05+00:00`). It is `null` when none of those exist
(a Scout with no branch, a row with no joined task), never `0` or the
epoch. Herdr's `agent list` carries no output timestamp, so pane activity
is not part of it, and computing it makes no extra Herdr call. The text
table has no such column.

## `status --json` feed

`multiverse status --json` prints one line of versioned JSON for status
widgets and scripts (`crates/mv-cli/src/commands/status.rs`; schema v1 in
`docs/proposals/status-feed.md` §4 and §4a). `multiverse status --write`
atomically writes that exact same JSON line to
`$HERDR_PLUGIN_STATE_DIR/status/status.json` (`<state>/status/status.json`,
mode `0600`, refusing a symlinked `status` directory); `--json --write`
writes and prints the identical bytes, while `--write` alone is silent.
Plain `status` with neither `--json` nor `--write` prints a short text view
instead: one line per project with its seat, its queue (`own queue (max N
lanes)` or `fleet queue`), and `single-vendor review` or `critic may borrow`
for a pinned project, followed by any `borrowed critic: <task>` lines. It
reads only config and routing logs, never asks Herdr, and writes nothing.
A damaged gauge store or dispatch-queue telemetry file adds one `degraded:`
line each, naming the file (see [Degraded state](#degraded-state)).

`status --json` never writes or runs a seat-usage provider;
`status --write` first refreshes configured `[accounts.<name>.usage]`
providers (throttled by `min_interval_s`) and is refused with exit 1 under
`MULTIVERSE_READ_ONLY=1` before refreshing or writing. Neither mode
reconciles, stamps `orchestrator-pass`, spawns `grok`, or touches the
Claude token cache. Herdr is queried with one `agent list`,
plus exactly one visible pane read per agent Herdr reports `blocked`
(zero pane reads for non-blocked panes); each blocked pane's text is
classified in memory and immediately discarded, never emitted.

| Field | Meaning |
|---|---|
| `schema_version`, `kind` | `1` and `multiverse.status`. A consumer refuses a version it does not know and ignores unknown fields |
| `producer.herdr_ok` | Whether `herdr agent list` returned a trustworthy `agents` array. A failed run, a reply that is not JSON or has no `agents` array, or a record that is not an object or lacks a string `pane_id` sets it to `false`. When `false`, every Herdr-derived field (`fleet.workers`/`working`/`unrecognized`, `seats[].open`, `projects[].nexus.*`, `projects[].lanes.*`, `blocked`) is `null`, never `0` or `[]` |
| `fleet.halt` | `halted`, `kind` (`fleet_down` for `down`/`upgrade-prep`, `manual`, `unreadable`, which fails closed as halted), the reason (redacted and cut to 120 characters), and `since`; when projects are halted, `projects[]` adds each `name` and the same halt fields. Omitted when empty |
| `fleet.heavy_slots` | `pools[]` per configured pool (`local`; `remote` only with `[heavy] build_host`): `capacity`, `held`, `orphaned` (slot held by a process that outlived its `heavy run`), `external` (the `[heavy] host_lock` held outside the queue), `holders[]`, `waiting[]` in FIFO order, `orphans[]` (per orphaned slot: `slot`, the last admission's `request_id`, `project`, `task`, `role`, `label`, `since`, `age_s`, its recorded `pgid`, and `pgid_alive` from a signal-0 probe; never signalled, see [Slot lifetime](configuration.md#heavy-heavy-job-slots)). No `heavy/` dir reads as idle; an unreadable heavy store is `null`, never `held: 0`; Herdr unreachable does not null it |
| `fleet.grants` | `reserved` (remaining lanes over active grants) and `entries[]` (unfinished grants in ID order, `state`: `active` or `expired` awaiting sweep). Read lock-free from `<state>/grant-state.json` without creating `dispatch.lock`: absent is `{"reserved": 0, "entries": []}`, unreadable is `null` (never zero), and Herdr unreachable does not null it. Never emits `reason`, `operator`, or notice state |
| `fleet.degraded` | Present only when a fleet state file is damaged, absent otherwise: `gauge_store` (`"unparseable"` or `"unreadable"` when `<state>/gauge-state.json` exists but was ignored, so every `seats[].usage` is `null`; `null` for a healthy or missing store) and `damaged_telemetry_lines` (dispatch-queue `telemetry.jsonl` lines skipped as unparseable, so `fleet.dispatch_queue` wait figures may be incomplete; `0` when none, `null` when the file cannot be read). Enums and counts only, never the path. Both files are read once per run, and nothing is printed on stderr. See [Degraded state](#degraded-state) |
| `seats[].usage` | The stored gauge (`<state>/gauge-state.json`) for the seat's pool only, or `null`. The document itself never makes a live vendor read; `--json` alone reads only the store, while `--write` refreshes configured providers into it before reading (`source` is `builtin:<vendor>` or `provider:file`/`provider:command`/`provider:http-json` for a configured `[accounts.<name>.usage]` table; `last_error` is the provider's last fixed error kind — `timeout`, `http_status`, `parse`, `auth_missing`, `spawn` — or `null`). `window` comes from the window length (`5h`, `weekly`); `stale` follows `accounts`' rule |
| `seats[].available` | Config `available`, no future `unavailable_until`, and lent. The breaker and cap have their own fields |
| `seats[].cap_unknown` | `true` only when `seat-state.json` is unreadable or damaged; omitted for healthy or missing state. In this case `cap: null` means unknown, `available` is `false`, and `degraded` names the refusal. Consumers must check `cap_unknown` before treating `cap: null` as uncapped |
| `fleet.own_queues`, `seats[].max_lanes` / `effective_cap`, `projects[].seat` / `queue` / `max_lanes` / `seat_caps` / `single_vendor_review` / `borrowed_critics` / `seat_lanes` | [Single-seat project](configuration.md#where-to-see-it) placement and lane counts. Own-queue lanes are reported under `fleet.own_queues` and excluded from `fleet.workers` |
| `projects[].error` | Omitted for readable or missing history. Unreadable history reports `routing history unreadable: <project-relative file>: <fixed reason>`, never an absolute path or OS error. That project's every `lanes.*` count, `owed_replies`, `unread_mail`, `p1_open`, `seat_lanes`, `borrowed_critics`, `degraded.damaged_routing_lines`, and `fleet.own_queues[].used` are `null`; config placement, cycle sidecars and healthy projects remain available. A placeholder project path also keeps history counts and `seat_lanes` null; an unreadable or ahead-of-log cursor, or a `routing.log` that is not UTF-8, makes `unread_mail` null |
| `projects[].lanes` | Dispatched tasks as the board places them. `blocked`: at a prompt only you may answer (asked cards are not lanes). `needs_nexus`: its Nexus has to look. `awaiting`: no status file and no live agent. `running`: the rest of IN PROGRESS. `acknowledged`: the outcomes behind the board's `N acknowledged outcomes` line. The feed does not read pane text, so a prompt Herdr calls `idle` counts under `running` here |
| `projects[].last_cycle_at` | The oldest of the Nexus mail look and the reconcile and backlog stamps, or `null` if any is missing |
| `projects[].degraded` | Present only when the project's routing history is incomplete, absent otherwise: `unrecorded_outcomes` (outcomes a sweep could not append, still owed; `0` when none), `retry_since` (when that sweep retry began, or `null`), and `damaged_routing_lines` (lines every reader skips; `0` when none, `null` when history is unreadable). Unreadable history emits this object even without a retry marker (`unrecorded_outcomes: 0`, `retry_since: null`). See [Degraded state](#degraded-state) |
| `blocked[]` | One entry per Herdr-`blocked` agent: `project`, `task` (`null` for a blocked Nexus), `role`, `seat`, `dialog_kind` (`money`, `permission`, `update`, `trust`, `other`), `rule`, `since`, and `age_s`; `null` when Herdr is unreachable |

All timestamps are UTC RFC 3339 ending in `Z`. The feed emits names,
counts, percentages, enums and timestamps only. The only file name is the fixed project-relative routing-log path in `projects[].error`. It never emits an absolute path, URL,
credential, account identity, pane, dialog/brief/mail text, gauge label, or
breaker evidence path.

Who writes `$HERDR_PLUGIN_STATE_DIR/status/status.json`:

- Manual `multiverse status --write` (`producer.trigger = "command"`).
- The Herdr event hook `bin/multiverse plugin event` (on
  `pane.agent_status_changed` and `pane.exited`), after its debounced
  `tasks --reconcile` (`producer.trigger = "event"`; runs even if reconcile
  fails, preserving reconcile's exit code).
- `multiverse sweep --tick` (`producer.trigger = "tick"`, including during
  a halt; skipped under `--dry-run` or `MULTIVERSE_READ_ONLY=1`).
- Optional host timer job: `multiverse timer install --status-interval-seconds N`
  (10–3600, e.g. `60`) writes `multiverse.status-write.plist` (macOS) or
  `multiverse-status-write.{service,timer}` (Linux, with `AccuracySec=1s`
  and `UnsetEnvironment=MULTIVERSE_READ_ONLY`) beside the sweep tick,
  running `status --write --trigger timer --interval-seconds N`
  (`producer.trigger = "timer"`, `producer.interval_s = N`)
  with the same environment and never `MULTIVERSE_READ_ONLY`. Without
  `systemd --user` it prints a crontab line, which needs a multiple of 60.
  On Windows it registers the task `\Multiverse\status-write-<SID>`, and N
  must be at least 60.

## Degraded state

When part of the fleet's state could not be read or written, sweep, board
and status say so per project instead of showing an incomplete view as
healthy. A healthy fleet prints none of these lines. Board and status keep
rendering degraded data. `check` exits 1 for unreadable breaker or
seat state. Sweep finishes other work and exits 1 for unreadable breaker
state (including dry-run/read-only passes) or a quota tick's damaged park
record. A routing-history skip alone still leaves sweep at exit 0. Sources:
[check (`run`)](../crates/mv-cli/src/commands/check.rs),
[sweep store checks (`run_with`)](../crates/mv-cli/src/commands/sweep.rs),
[final sweep result (`run_with`)](../crates/mv-cli/src/commands/sweep.rs), and
[routing skips (`run_with`)](../crates/mv-cli/src/commands/sweep.rs).
The [reader-policy table](architecture.md#damaged-state-reader-policy) also
covers heavy, notification outbox, and lifecycle files and their recovery.

| Condition | `sweep` summary line | `board` header | `status` |
|---|---|---|---|
| Herdr `agent list` failed or returned a malformed listing | `degraded: herdr listing unavailable; reconcile skipped` (reconcile, reclaim, supersede and lease expiry all wait for the next pass) | `herdr unavailable — showing recorded state unchanged (...)` | `producer.herdr_ok: false` |
| A routing-log append failed | `degraded: routing append failed; N outcomes not recorded (<ids>); retry pending`. Those tasks are not counted in `recorded`, and `$HERDR_PLUGIN_STATE_DIR/routing-retry/<project>.json` is written | `<project>: degraded: routing append failed; N outcomes not recorded; next sweep retries` (this board's own reconcile), else `<project>: routing retry pending since <stamp> (N outcomes not recorded)` while the marker exists | `projects[].degraded.unrecorded_outcomes` / `retry_since`; text `degraded: N outcomes not recorded (routing append failed); retry pending since <stamp>` |
| Routing history unreadable ([reader (`read_history`)](../crates/mv-state/src/log.rs)) | `<project>: degraded: routing history unreadable: <path>: <reason>; inspect <path>; damaged lines are skipped, so an unreadable FILE needs its permissions or file type fixed (do not delete history); reconcile skipped`; queued starts wait | Project header names unreadable history | `projects[].error`, history counts null, `degraded.damaged_routing_lines: null` even without a retry marker; text `degraded: routing history unreadable: <project-relative file>: <fixed reason>` |
| Damaged routing lines | — | `<project>: N damaged routing lines skipped` | `projects[].degraded.damaged_routing_lines`; text `degraded: N damaged routing lines skipped` |
| `routing.log` is not UTF-8 | — | MAIL card `mail unreadable` | `projects[].unread_mail: null`, never `0` |
| Gauge store damaged (`gauge-state.json` unparseable, a symlink, a directory, or unreadable; [reader (`read`)](../crates/mv-state/src/gauge.rs), [display (`gauge_degraded_line`)](../crates/mv-cli/src/commands/board_data.rs)) | — | `degraded: gauge store <path> did not parse (...); quota gauges show as unknown` (or `is unreadable (...)`), once per frame, never on stderr | `fleet.degraded.gauge_store` (`"unparseable"` / `"unreadable"`); text: the same `degraded: gauge store ...` line |
| Dispatch-queue telemetry lines skipped ([reader (`QueueStore::read_telemetry_checked`)](../crates/mv-state/src/queue_store.rs), [status (`fleet_degraded_text_lines`)](../crates/mv-cli/src/commands/status.rs)) | — | — (the board does not read telemetry) | `fleet.degraded.damaged_telemetry_lines` (`null` when the file cannot be read); text `degraded: dispatch-queue telemetry <path>: skipped N unreadable line(s) (line 3); wait and ETA figures may be incomplete`, or `degraded: cannot read dispatch-queue path <path>: <reason>; wait and ETA figures may be incomplete` |
| Breaker store damaged or unreadable (`breaker-state.json`; [reader (`load`)](../crates/mv-state/src/breaker_store.rs), [display (`admission_degraded_lines`)](../crates/mv-cli/src/commands/board_data.rs)) | `degraded: admission state unreadable: <path>: <reason>; move <path> aside to reset`; Nexus holds and park state stay in place; finishes other work, then exits 1 | Same sanitized degraded note in header, never board stderr | Plain degraded note; JSON per-seat `degraded`, breaker `state: "unknown"` ([status (`seats`)](../crates/mv-cli/src/commands/status.rs)); check and admission refuse with exit 1 |
| Seat state damaged or unreadable (`seat-state.json`; [reader (`load`)](../crates/mv-state/src/seatstate_store.rs), [display (`admission_degraded_lines`)](../crates/mv-cli/src/commands/board_data.rs)) | No separate unconditional seat-store check; quota admission can report a hold | `degraded: admission state unreadable: <path>: <reason>; move <path> aside to reset` in header | Same plain note; JSON per-seat `degraded`, `cap_unknown: true`, `cap: null`, `available: false` ([status (`seats`)](../crates/mv-cli/src/commands/status.rs)); check and admission refuse with exit 1. Unknown per-entry fields survive rewrites |
| Passdown sidecar unreadable or unknown/empty (`passdown.state`; [lifecycle reader (`sidecar_value`)](../crates/mv-cli/src/commands/lifecycle.rs), [tick (`quota_pass`)](../crates/mv-cli/src/commands/sweep.rs)) | `quota held: passdown.state unreadable at <path>: <reason>; inspect it, then remove it or restore a known value`; leaves that project's quota work alone; finishes other projects and the tick snapshot, then exits 1 (also 1 in dry-run) | No dedicated sidecar-error header | Sidecar `unreadable` ([status (`passdown_state`)](../crates/mv-cli/src/commands/status.rs)); dispatch refusal includes `inspect it, then remove it or restore a known value` ([checked reader (`read_passdown_state`)](../crates/mv-engine/src/nexus_seed.rs)) |
| Quota park record damaged, unreadable, or non-regular (`quota-park.state`; [reader (`QuotaPark::read`)](../crates/mv-cli/src/commands/sweep.rs), [tick (`quota_pass`)](../crates/mv-cli/src/commands/sweep.rs)) | `quota held: quota-park.state unreadable at <path>: <reason>; inspect <path>; to release the hold, fix it or move it aside (a missing record uses a legacy park if passdown.state is quota-wrapped, otherwise no recorded park)`; preserves bytes and sidecar, finishes other projects and tick snapshot, then exits 1 | No dedicated park-store header | No dedicated park-store degradation field; inspect the tick diagnostic and [quota recovery](configuration.md#configtoml) |

A failed reconcile, auto-supersede or lease-expiry append preserves the task's
prior routing state, so the next sweep with a Herdr listing retries the same
kind of record. Failed supersedes and expiries appear as
`not recorded: superseded <task>` or `not recorded: expired <task>` under the
degraded note, without a `superseded:` or `expired:` success fragment. When that
pass appends cleanly, it deletes the retry marker and prints
`routing append recovered; retry marker cleared`
once. A sweep without a listing, or a `--dry-run`, keeps the marker and
prints `routing retry pending since <stamp> (N outcomes not recorded)`.

## Board legend

Rendered by `crates/mv-board` (`accounts.rs`, `status_cards.rs`,
`columns.rs`) and scoped by `crates/mv-cli/src/commands/board_data.rs`
(`scope_header`, `account_snapshot`).

### Scope line

| Words | Meaning |
|---|---|
| `project: NAME only (one-project view; --all for the fleet)` | This board is one project. Pass `--all` (or name several) for the fleet view |
| `projects: a, b, c` | Pooled fleet view of those projects |

### ACCOUNTS row

| Words | Meaning |
|---|---|
| `fleet N/CAP` | Live workers vs `max_concurrent` |
| `✓ AVAILABLE` | This seat can take work |
| `◐ AT CAP` / `HALF-OPEN` | Seat cap reached, or one trial task is testing a fenced pool |
| `✗ FENCED` | Breaker tripped |
| `◔ DRAINING` | Usage gauge at or below `dispatch_min_quota_percent` |
| `name · model` | Card title: account name and the model that card is showing |
| `window: n/a (no usage gauge)` | Claude with nothing in the gauge store. This is not an API-billing warning; a Claude subscription seat has no usage window to show until something records one |
| `window: n/a (not reported)` | Non-Claude seat with no gauge |
| `tok 24h n/a` | No 24h token reading yet |
| `provider error: <kind>` | Last refresh failure kind (`timeout`, `http_status`, `parse`, `auth_missing`, `spawn`) for a configured `[accounts.<name>.usage]` provider |

### STATUS cards

| Words | Meaning |
|---|---|
| `N working` | Agents Herdr reports busy |
| `N held / C cap` | Live workers using a seat, against `max_concurrent` |
| `OWED REPLIES (N)` | Unanswered `activity --ask` messages. A ⚠ prefix means older than 24 hours |
| `offline (no live Nexus)` | That project has no live Nexus pane |
| `never opened` | The inbox has never been read |
| NEXUS LAST PASS `mail/reconcile/backlog` | Last inbox read, last reconcile pass, last backlog pass. `?` means never; `0s just now` means this second |
| `⚠ overdue` | One of those passes is older than 30 minutes, or has never happened |
| `warn` | The same overdue flag on a narrow board |
| `✓` | All three passes in the last 30 minutes |
| `✗ parked` | That project's Nexus is blocked at a prompt |

### Columns

| Column | What lands there |
|---|---|
| **BLOCKED** | Waits for your own answer: an unanswered backlog question, or an agent at a prompt that agents may not answer. Nothing else |
| **IN PROGRESS** | First what its Nexus has to look at, with the reason: a new `blocked` outcome, a gone pane, a `done` lane that is dirty or that git could not read, an unreadable status. Then what is still running, waiting, stalled, or finished but not yet recorded |
| **BACKLOG** | Open cards and answered questions. `OVERDUE` means the card's due date has passed |

`N acknowledged outcomes` under a project's columns counts `blocked`
outcomes its Nexus has already looked at and whose pane is gone. They have
no card; `multiverse tasks <project> --acknowledged` lists them. A task that
is blocked again gets its card back.

Herdr uses pane ids again. A task's pane counts as its own only while no later
task was started in it and the agent there has the name the task was dispatched
under (`TaskEvents::run_agent` and `TaskEvents::own_agent` for the board and
`status`, `SweepTask::own_agent` for `sweep` and `tasks --reconcile`).
Otherwise its pane is gone, whatever the new agent in it does: an unfinished
task shows `awaiting, no live agent`, and one with a status file can be
recorded. Old history without an agent name, or a listing without one, is
matched by the pane alone. `workers` goes the other way, from each live agent
to the newest task dispatched under its name.

## `Would write` vs `Wrote` / `Writing`

`onboard` prints `Would write` only for a dry-run or a preview that still
needs a `[Y/n]` confirmation (a seat block before `Write this seat`, or
the chain table before `Write the recommended … chains`). Once it is
actually writing with no further prompt, the label is `Writing` and the
success line is `Wrote`. Dry-run ends with `Dry-run: config not written.`
(`crates/mv-cli/src/commands/onboard.rs`).

## TERM=dumb and NO_COLOR

`board` and `workers` draw Unicode boxes and markers by default. With
`TERM=dumb`, a non-empty `NO_COLOR`, or `board --no-color`, those glyphs
become one-cell ASCII (`+` `-` `|` for boxes, `*` `x` `!` for status)
via `crates/mv-board/src/layout.rs` `to_ascii_plain`. `start` never
prints literal `**Nexus**` markdown
(`crates/mv-cli/src/commands/start.rs`, `batch_summary`).

## Registered remote suite

When a Codex brief provides an exact absolute `multiverse --config … heavy suite` command, run it unchanged. No arguments or outer `heavy run` wrapper. The broker files a request in its own lane and waits for sanitized output and an exit result. The installed host job runs `multiverse --config /absolute/fleet/config.toml heavy suite-serve` with no options to serve one request per run. Selection rotates across projects and lanes using a cursor in fleet state, including after failures. The supervisor refuses worker ancestry even when cwd and environment change. A pickup timeout or missing or stale rule means the suite is owed. Operators re-run the installer after every plugin upgrade. Outside lanes, operators preview with `multiverse --config /absolute/fleet/config.toml heavy suite-rule` and install with `--install --yes` after reviewing [the script isolation contract](configuration.md#registered-remote-suites-for-codex-lanes).

Subset `down` stores project markers in `<state_dir>/halt.projects/` with the
`fleet down: ` reason prefix. A halted project's dispatch (including
`--into`, `--force`, queued launches and Council) exits 3; `sweep --tick`
skips its Nexus ticks and quota resumes. Use `up P` to resume it. Other
projects and read commands remain available. `halt status`, `status` and
the board show project halts. `down --dry-run` prints `would halt project: P`
and writes nothing. See [project halts](configuration.md#project-halts).
