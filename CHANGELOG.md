# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html)
once it reaches `1.0.0`. Before `1.0.0`, minor versions may include breaking
changes.

## [Unreleased]

## [0.1.90] - 2026-12-31

Upgrade notes: nothing to do for an installed plugin; running coordinators and
lanes need no reseed and no new dispatch. A linked checkout needs its own
`bin/multiverse` before Herdr's actions work again: see the first entry under
"Changed".

### Added

- Windows: `multiverse web` opens the local decisions page through a private
  redirect file and stops cleanly on Ctrl+Break as well as Ctrl+C. Its page
  tests now run on Windows with a compiled opener stand-in and isolated console
  groups, including private-file cleanup, path handling and LF answer records.

### Changed

- Herdr actions, panes, and events now call `bin/multiverse plugin ...` directly.
  For a linked checkout, run `scripts/build.sh`, copy the release executable
  into `bin/multiverse` by rename, then relink after updating. A missing binary
  no longer builds itself on the first action. The previous runtime scripts
  remain for one more release; managed installs still run the bootstrap hook.

### Fixed

- CLI: on Windows, `new` and the quota resume of `sweep --tick` name the
  retired role key that blocks a project, and `new` ends with exit code 3 for
  it. Both said only that starting a Nexus is not supported on Windows yet.
- Windows: alerts through ntfy start the `curl` that `doctor` reports, the first
  one on `PATH`, instead of the one in the system folder of Windows, and a
  missing one is named. Nothing changes on macOS and Linux.
- Windows: `worktrees --prune --deep` names a quarantine copy with `\` between all
  parts of its path.

## [0.1.89] - 2026-12-30

Upgrade notes: nothing to do on macOS and Linux; running coordinators and lanes
need no reseed and no new dispatch. Most of this release prepares Windows, where
Multiverse still cannot start agents and has no download: see "Windows
(preview)" in `docs/install.md`.

### Added

- Windows: the fleet commands no longer depend on Unix. Reading works
  (`status`, `tasks`, `workers`, `board`, `web`, `heavy status`, the queue
  listing and `--dry-run`). What is not done there yet stops before it writes
  anything and says so: a real `dispatch` or `council`,
  `tasks --reclaimable --yes` and `--close-stranded --yes`, and every `heavy`
  command that runs a process. Nothing changes on macOS and Linux.
- Windows: the engine's trust, permission, brief, queue, directive, breaker,
  Nexus seed and project rename code no longer depends on Unix. What cannot be
  done safely there yet is refused with the reason: every Codex and Grok lane,
  because the form in which they compare Windows paths is not known, and also
  `projects rename --path` and `heavy suite-rule`. Nothing changes on macOS
  and Linux.
- CLI: `plugin open dashboard|pickers` and `plugin pane dashboard|pickers` in
  the hidden command group `multiverse plugin`, which behave as the plugin
  scripts `open-dashboard.sh`, `open-pickers.sh`, `dashboard-pane.sh` and
  `pickers-pane.sh`. `plugin open` gives `herdr pane list` 30 seconds. The
  plugin manifest does not use them yet.
- CLI: `multiverse timer install|status|refresh|uninstall` works on Windows. It
  makes one task for each job in Task Scheduler, for the current user, without a
  password or administrator rights. The settings of a job are in a private file
  and not in the task. Without the helper described below, a console window is
  open while a job runs. The status job runs once a minute at most
  (`docs/configuration.md`, "Host timer on Windows").
- Windows: `worktrees --prune --yes` and `worktrees --merge` work, with the same
  checks and refusals as on macOS and Linux. Windows does not list the processes
  that work in a lane, but it does not rename a folder that one works in or has
  a file open in. So the removal starts by renaming the lane, and a lane in use
  is kept with a message that says what to close. If a run is cut short, the
  next `--prune --yes` or `--merge` gives the lane its name back or finishes the
  removal, and says so. Shared cargo build folders are not freed there yet.
- Windows: git is told to handle paths of more than 260 characters.
- CLI: `plugin event` in the hidden command group `multiverse plugin`, which
  behaves as the plugin script `reconcile-event.sh`: it records the outcome of
  the task whose pane an event names, at most once per task in 5 seconds
  (`MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS`). Script and command read each
  other's stamps, so both can run side by side. The plugin manifest does not
  use it yet.
- `mv-state` builds and is tested on Windows: the routing log, tasks, mail,
  queues, halts, grants, scratch panes, lanes and the heavy queue keep their
  file formats, and files written on one system are read on the other.
- On Windows, task ids that it cannot keep as a file name, such as `nul` or
  `t1.`, are refused. Nothing changes on Unix.
- Windows: the setup commands of `multiverse` and the board's watch mode no
  longer depend on Unix: config, projects, seats, backlog, review policy,
  queue, grants, notifications, `doctor`, `check`, `inspect` and `onboard`.
  Every config file they write there is private. What cannot work there yet is
  refused before anything is written, and says so: `start`, `up`,
  `onboard --start`, `accounts statusline --install` and `plugin pane`. Nothing
  changes on macOS and Linux.
- Windows: `multiverse-quiet.exe`, a small helper that runs the jobs of
  `multiverse timer` without opening a window. `timer install` uses it when it is
  beside `multiverse.exe` and otherwise says that a window will open; `status` and
  `refresh` name the program that is used, and `status` says so if the helper
  disappears. Other systems, their archives and `cargo install` do not get it.
- Windows: a release run also builds a preview zip with both programs and the
  licence files, and keeps it for 14 days as an artifact of that run. It is not a
  release asset, and its failure does not stop a release. The programs carry their
  name and version, accept paths of more than 260 characters if the PC does, need
  no Visual C++ package, and are not signed. See "Windows (preview)" in
  `docs/install.md`.

### Fixed

- A finished task no longer reconciles the wrong project when its project's name
  holds a tab or another control character. The plugin event now does nothing for
  such a project; `multiverse tasks <project> --reconcile` still works.
- On Windows, a heavy slot is looked at and taken in the queue folder that is
  held open. If that folder was replaced meanwhile, this is an error and not a
  free slot, and a refused attempt leaves no slot file behind.
- On Windows, creating or tightening a private folder, also for a lock file,
  refuses a link or junction anywhere on the way, before anything behind it is
  created or changed.
- On Windows, a queue file is removed through the handle that was checked, so a
  file that takes its name meanwhile stays.
- On Unix, a lock that the system refuses with `EACCES` is again an error when a
  sweep starts or a heavy ticket is queued, instead of a sweep or ticket that
  seems to be running already.
- Windows: `doctor` no longer says that the sweep timer is not supported, and
  `check` no longer advises `multiverse start`, which Windows refuses.
  `check --verbose` names what it does not look at there: idle sleep and
  leftover temporary copies.
- Windows: `add` recognises a project that the config names in another
  spelling, such as `c:/code/app` for `C:\Code\app`, and does not register
  it twice.
- Windows: `onboard` writes a `~/…` answer with one kind of separator and says
  that `start`, `up` and `dispatch` are not supported yet; the plan of
  `new --dry-run` says that the start will be left out.
- Windows: every path the program builds, in prompts, briefs, reports and
  records, has `\` between all its parts instead of a mix of `\` and `/`. A
  prompt, a session's folder or a record written with either separator still
  belongs to the same lane.
- Windows: the outcome recorded for a task whose pane is gone names its
  `result.md` with `/` in the path, as records on every other system do.
- Windows: a usage provider of the kind `http-json` starts the `curl` that `check`
  and `doctor` report, the first one on `PATH`, instead of the one in the system
  folder of Windows. Nothing changes on macOS and Linux.
- On Windows, `inspect` accepts paths with a drive letter, and reading a
  directive no longer fails while the directive is being replaced.

## [0.1.88] - 2026-12-30

Upgrade notes: a running lane keeps the lane guard it was started with, so
dispatch a lane again to give it the fixed one. `worktrees <path> --prune` no
longer removes anything by itself; scripts that prune need `--yes`. The Nexus
prompt changed, so `multiverse check` reports running coordinators as stale until
each one is reseeded; do that while its pane is idle, without an open prompt or a
half-typed line.

### Added

- Windows: add nonblocking far-byte file locks, file-identity reentry, private
  queue tickets and POSIX ticket removal, with Windows process and queue tests.
  Lock hand-over to a child remains explicitly unsupported.
- Windows: local times now use the system's time zone, with the daylight rules
  of the year in question, instead of silently showing UTC. `TZ` may be a POSIX
  rule such as `EST5EDT,M3.2.0,M11.1.0`; a name such as `Europe/Berlin` cannot
  be used there and gives no local time.
- Lanes: `production_hosts` in `[projects.<name>]` lists hosts that no
  dispatched lane of any project may reach over SSH, on any port or through a
  jump host, whatever `lane_remote` says and also without a build host. The
  `ssh`, `scp` and `sftp` wrappers refuse before anything is sent, `rsync` and
  `git` over SSH included, and a lane whose wrappers cannot be written does not
  start. It stops accidents and is no security boundary.
- CLI: `dispatch --allow-production-host <NAME>` lets one lane reach a host that
  its own project lists. The brief, the preview and `routing.log` name it, and a
  re-dispatch does not inherit it.
- Add Windows support for `mv-config`, including file-identity config aliases,
  native home paths, private environment and credential validation, private
  migration rewrites and backups, and Windows CI coverage for the crate.
- Added Windows coverage for the Herdr client and compiled fake, including
  case-insensitive test guards and environment names, exact argument transport,
  explicit command-line limit errors, screen CRLF handling and descendant cleanup.
- Windows: secure regular-file reads now walk directory handles and refuse all
  reparse points, hard links, ambiguous names and unsupported path namespaces.
  Owned-file reads inspect the same handle and require a trusted owner and writers;
  public reading is allowed, matching Unix. Atomic replacement and deletion still refuse.
- Windows: `mv-core` writes guarded folders and removes whole trees through
  held folder handles, so that a link or a junction, also one put there
  meanwhile, never leads outside. New folders are private from their creation.
  Removal stops at a link inside the tree and leaves it. Read-only files and
  files with unusual names are removed. A file that another program holds is an
  error after one second, and the error names it. `fsync_dir` still refuses.
- Windows: a cloud placeholder is recognised even if Windows disguises it as an
  ordinary file. This needs Windows 10, version 1709, or later.
- CLI: the hidden command group `multiverse plugin` with `plugin action`,
  `plugin inspect-task` and `plugin reclaim-preview`, which behave as the
  plugin scripts `plugin-action.sh`, `inspect-task.sh` and
  `reclaim-preview.sh`. The plugin manifest does not use them yet.
- Windows: `mv-core` writes and replaces files atomically. A new file is
  private from its creation, is flushed, and takes its name in one rename, so a
  reader sees the whole old or the whole new file. A mode that lets the group
  or others in, a folder under the target's name, and a link among the folders
  above are refused. `fsync_dir`, guarded multi-file writes and recursive
  deletion still refuse.
- Windows: `mv-core` can start a bounded child with any mix of pipes and the
  null device, not only one with both outputs captured. Such a child is a
  member of its own job object from its first instruction.
- Windows: `mv_core::proc::suite` holds a heavy slot for a suite that ends with
  its wrapper. Nobody gets the slot while a process of the suite still lives,
  also when the wrapper is killed. The `heavy` command does not use it yet.

### Changed

- **Breaking:** `worktrees <path> --prune` is now a plan and removes nothing.
  Add `--yes` to remove what it lists; scripts that prune need it. `--force`
  alone is a plan too, and `--dry-run` wins over `--yes`. With `--yes`, prune
  does what `--prune --yes` did before, ignored files and caches included; the
  mode that removed lanes and only reported caches is gone.
- The prune plan lists the same lanes as the run, names the ignored files and
  folders that go with each lane, no longer says "removed" or "reclaimed", and
  ends with the exact command that does it. `check --verbose` counts the same
  lanes, and the low-disk line and the live-pane hint name the `--yes` step.

### Fixed

- Automatic closes of finished lane panes now keep a person's unsent draft,
  explain the keep once per pass, and let sweep reclaim, pre-dispatch reclaim,
  or `tasks --reclaimable --yes` check again after the text is cleared.
  Plain `tasks`, `tasks --reconcile`, and board reconciliation only attempt
  to close panes whose outcomes they just recorded.
  Vendor suggestions, sent messages, and the run's own brief still allow
  closing; named operator closes keep their existing behavior.
- CLI: every automatic close of a finished pane now checks background work
  and input text together using one styled read. Running Claude shells and
  Antigravity tasks, or unreadable panes of those vendors, stay open with a
  reason and can be closed by a later reclaim after the work ends. Keeping
  the pane does not change its recorded outcome or the command exit code.
- Lanes: a shell started in a lane no longer moves the lane guard in front of a
  test's fake `ssh`, `launchctl` or `systemctl`. The startup hooks put the guard
  directly before the first `PATH` entry that holds real programs and leave
  everything ahead of it, and a `PATH` without such an entry, as they are.
  Before, a test that put its fake `ssh` first and started a bash or zsh script
  could reach the real host.
- Lanes: the startup hooks keep a `HERDR_BIN_PATH` that a test set to its own
  fake. They bind the lane's proxy only when the variable is empty or names the
  real Herdr.
- Lanes: a zsh started with another `HOME` reads the startup files there when
  the lane was started without a `ZDOTDIR`, not the ones of the lane's user.
- The configuration tests that failed on real Windows now use paths that are
  absolute there. A project roster that another program holds open is an error
  on Windows, not a missing roster; the test now says so.

## [0.1.87] - 2026-12-30

Upgrade notes: `worktrees --prune` now keeps a lane whose `.multiverse/` holds a
git repository with uncommitted, stashed or unpushed work; push or move that
work to clear the lane. The Nexus prompt changed, so `multiverse check` reports
running coordinators as stale until each one is reseeded; do that while its pane
is idle, without an open prompt or a half-typed line.

### Added

- CLI: `worktrees <path> --prune --lane <task-id>` (repeatable) limits prune to
  the named lanes, so one lane that must stay no longer blocks the cleanup of
  the others. Every guard still applies, and an id with no worktree there is an
  error before anything is removed. Steps that cover the whole project, such as
  the orphaned branch sweep, do not run; `--deep` then considers only the named
  lanes' `worktree-state/` copies.
- Lanes: with `[heavy] build_host` set, a dispatched lane's own `ssh`, `scp`,
  `sftp` and `rsync` to that host now follow the project's `lane_remote`
  setting. `allow`, still the default, lets the connection through with one
  warning on stderr. `refuse` stops it before anything is sent, with exit 2,
  and also denies Claude and Grok lanes the absolute `/usr/bin/ssh`, `scp` and
  `sftp` paths. Other hosts, including Git over SSH, are untouched. This stops
  accidents and is not a security boundary.
- Windows port: `mv-win` creates files and folders that are private from the
  first moment: owned by the current user, with a protected access list that
  names only that user, SYSTEM and Administrators. It also reads the owner and
  the list back from an open handle. FAT and exFAT volumes are refused with a
  message that names the filesystem. In `mv-core`,
  `create_owner_read_write_only` now works on Windows; the other file and lock
  operations still refuse.
- Windows port: `mv-core` can run a bounded child process on Windows. The child
  and everything it starts live in one job object, which is killed at the
  deadline or when its handle is dropped, and the child inherits only its own
  standard handles. There is no `TERM` on Windows, so a stopped `git` may leave
  `*.lock` files behind. `.bat` and `.cmd` programs are refused. Group children
  with a caller's own stdio still refuse. Multiverse itself does not run on
  Windows yet.
- Windows port: new crate `mv-win`, the only one that may contain `unsafe`. It
  opens a file or folder for questions only and reports its identity, link
  count, reparse tag, and whether its volume enforces access lists. CI checks
  and tests it for Windows, and `cargo deny` now covers Windows dependencies.

### Changed

- Docs: the architecture, configuration and parity pages name source files and
  functions instead of line numbers, and CI rejects any numbered source
  reference in docs, with no exceptions.
- CI: run all workspace crates on macOS alongside the Windows core checks, bound verification subprocesses, and check documentation source references.

### Fixed

- CLI: `start --reseed` keeps trying until the Nexus was really pointed at its
  new seed. A blocked or unreadable pane, a dialog, a half-typed line, a failed
  send or a crash now leaves the re-point owed
  (`.multiverse/nexus.md.repoint`), so the next `--reseed` prompts again instead
  of answering `already current — not re-pointed`. `check` names a project whose
  re-point is still owed. The hub follows the same rule.
- CLI: `start --reseed` closes with what happened, for example
  `reloaded 1 of 3; 1 already current, 1 refused, 0 failed, 0 not open`,
  instead of `opened 0 of 3`. Exit codes and the line without `--reseed` are
  unchanged.
- Dispatch: an attempt whose lane a queue drain replaces the moment the project
  lock is free no longer takes the replacement's launch id for its own, and so
  no longer removes the replacement's lane and trust entry when it cleans up.
- Dispatch: a writer's brief that cites `` `.multiverse/input/<name>` `` now
  names the lane's real copy, `.multiverse/inputs/<task-id>/<name>`; the cited
  path existed in no lane. The refusal for a name that was not passed with
  `--input` says so, a symlinked input goes by its target's name, and a
  placeholder such as `` `.multiverse/input/<name>` `` no longer counts as a
  citation.
- CLI: `check` counts an awaiting run when its old pane belongs to another
  agent or a later run, matching `tasks`.
- CLI: `check --verbose` compares the hub's seed with the hub's own context, so a
  fresh hub seed gets no note, and an old or changed one is described correctly.
- Prompts: the project Nexus must name the exact build-host command in a lane's
  brief when that lane owes a check there.
- Docs: correct the workspace count to eight crates and describe `mv-win` as
  the Windows base crate that contains the workspace's unsafe code.
- CLI: `worktrees <path> --prune` keeps a lane while a git repository inside its
  `.multiverse/` holds uncommitted, untracked, stashed or unpushed work, or
  cannot be read, and names the repository and what it holds. `--yes` and
  `--force` do not override it. Before, such a lane was called clean, and parts
  of the clone were lost with it.
- CLI: `--prune` no longer deletes folders named `target`, `node_modules` and so
  on inside a git repository in a removed lane's `worktree-state/` copy, and
  `--deep` keeps old task folders, scratch and copies that hold such work. It
  also keeps a copy with a file from an `input` or `worktrees` folder that is
  not saved in the project.
- CLI: prune says `N artifact(s) are saved to .multiverse first` for a lane it
  removes. It used to say `only here` and `holds work`, which read as a loss.
- CLI: `--prune --lane` removes the folder-trust entries of the lanes it removed,
  and of no others. It used to leave them for the next full prune.
- The local decisions page keeps answered cards at the same height until you
  refresh the page. Their facts, recorded answer and buttons stay available,
  with extra text inside the card reached by scrolling. Refused answers and
  answers from another tab also leave the cards below them in place.
- Dispatch: a failed start no longer closes its pane while someone's unsent text
  is in the pane's input line, whatever made the start fail. The input line is
  read right before the close, at the end of the dispatch, on a breaker trip and
  on an interrupt, and later in `sweep`, the reclaim before a dispatch,
  `tasks --reclaimable --yes` and a `-N` retry. Dead launches still close: an
  input line that is not recognised or cannot be read does not keep a pane.
- Board, `status --json`, `tasks` and `sweep`: an unfinished task no longer shows
  the state of another agent that Herdr has since put in its old pane. It reads
  as awaiting, or can be recorded when it left a status file, even while that
  agent works. `sweep` and `tasks --reconcile` no longer close the idle pane of
  a later task that got the same pane id and the same agent name.
- Phone alerts: in a fleet without an ntfy topic, queued alerts older than 24
  hours now expire on `sweep --tick` as they do with one: a line each in
  `notify-sent.jsonl` and one mail to the hub, and nothing is pushed. An alert
  dropped because the queue holds more than 200 is no longer dropped silently:
  it gets a line with `"status": "dropped"` in `notify-sent.jsonl`, and stays
  queued while that file cannot be written.
- Tests: the prompt command test finds every `multiverse` command in
  `prompts/**` itself and fails, naming file and command, when one no longer
  parses. It checks parsing only and runs no command.
- Docs: the configuration page says that dispatch sets `MULTIVERSE_TASK_ID` on
  every worker and council pane, and names the panes that do not get it. It no
  longer asks the lane to export it.

## [0.1.86] - 2026-12-29

Upgrade notes: two changes reach every project. A lane may use the shared
build host only when its brief names the exact command, so write that command
into the brief. The role prompts changed, so `multiverse check` reports running
coordinators as stale until each one is reseeded; do that while its pane is
idle, without an open prompt or a half-typed line.

### Added

- Plugin: an action run from a linked checkout warns once on stderr when
  `bin/multiverse --version` differs from the version in `herdr-plugin.toml`,
  as after a pull without a rebuild. The action still runs and keeps its exit
  status.
- Release: added `scripts/gate.sh` for the full build-host checks through
  `multiverse heavy run`, including required heavy-suite integration in an
  invocation-owned private fixture root. Cache paths come from the host
  environment, concurrency is capped at four, and cleanup removes only that
  invocation's root. The release checklist now uses the existing local
  installer after Release succeeds and documents its rollback limits.
- CLI: `multiverse pickers` lists panes with an open picker (Herdr
  `blocked`, or a visible AskUserQuestion / menu footer, including
  `done`+menu) and `--focus N|PANE` jumps to that pane via `herdr pane
  focus` only. Never types into the target, never answers, never mails.
  Plugin action `multiverse-pickers` opens or focuses the pickers pane.
- Docs: added `docs/windows-wsl.md`, a short guide to running Multiverse on
  Windows through WSL until native support exists. It lists what was tested
  and what was not. The README and `docs/install.md` link to it.
- Docs: `docs/install.md` now says how to put the `multiverse` command on your
  `PATH` after a first `herdr plugin install`, and that an upgrade may need the
  link changed. The README quick start points to it.
- Sweep: `sweep --tick` mails the hub once when a project's own Nexus pane has
  sat on a login, usage-limit, update, trust, permission or unreadable menu
  prompt for `liveness_check_after_minutes`. The message names the project,
  pane, duration and kind of prompt, never the pane's text. The tick no longer
  sends its heartbeat into a vendor's login screen; an answer that only quotes
  login text, or asks about a usage limit, still gets it. An answer that talks
  about or quotes any of these prompts is not mailed. A decision picker worded
  like a permission or usage question keeps its own report, with its question
  and options.
- Doctor: `doctor` warns, without changing its exit code, when a project's
  `roster.toml` puts a vendor in a role chain that `config.toml`'s chain for
  that role leaves out.
- CLI: `multiverse web` opens a small page in your browser that shows every
  project's open decision cards, and one click answers an ordinary one. Ordinary
  means that the asker used the new `backlog ask --ordinary`, that no text on
  the card is about deleting, stopping, spending, credentials, production or a
  release, that the word check can read all of it (Latin letters, no hidden
  characters), and that the card did not change since it was shown. All other
  cards are answered in the hub pane. The answer is recorded as `answered on the
  local page`, not as the human's words, and never approves any of those steps.
  It keeps the number and text of the option you clicked. If the card changes
  after it, the answer no longer counts, and the page and `backlog show` say so.
  The page listens on 127.0.0.1 only, opens through a link that works once
  within 2 minutes, and takes answers for 8 hours. Started by an agent or with
  `MULTIVERSE_READ_ONLY=1`, it only shows the cards. It stops on Ctrl-C or after
  15 minutes without use. macOS and Linux.
- CLI: `multiverse pickers --decisions` lists the same cards in the terminal and
  shows whether an answer still waits for the hub. The pickers pane shows this
  list too. `multiverse pickers --pass-on <card>`, run in the hub's own claimed
  session, sends the recorded answer to the card's project once and prints what
  it sent; no option text passes through a shell. Reseed running Nexuses to pick
  up the new rules.
- `worktrees --prune` now also removes the Codex, Grok and Antigravity
  folder-trust entries that Multiverse added for a lane whose worktree is
  gone, including one left by a dispatch or queue drain that was killed
  before its lane was admitted. Each entry is recorded in fleet state before
  it is added. A project root's entry, one that was there before, one changed
  since, and one added by an earlier version are kept. An entry that cannot be
  removed is a warning, and the next prune tries again. `--dry-run` lists the
  entries and writes nothing. Adding and removing entries rechecks the store
  just before publication and retries changed snapshots up to three times;
  a store that keeps changing is left alone, with removal records kept for
  retry. A vendor write in the final check/rename window can still be lost.

### Changed

- Dispatch: a `-N` retry never runs beside the run it retries. If the original
  is alive, or Herdr cannot say, no retry starts; an original wrongly recorded
  failed-to-start is adopted instead. Previously the retry started alongside a
  working original. This also holds for queued `-N` tickets.
- Dispatch: when a retry is needed, the original's pane is closed and confirmed
  gone before the retry starts, including a failed start's kept pane.
- Dispatch: every retry records why it runs (`retry_of=` and `retry_reason=` on
  its `event=dispatch` line) and prints it on stderr.
- Release: a `v*` tag now builds and publishes nothing unless the tagged
  commit is on `main` and both CI and conformance passed for exactly that
  commit. `verify-version` polls those runs for up to 45 minutes; a red,
  missing, or late run blocks the release with a message naming it.
- Release: the Linux binaries are now built in an Ubuntu 20.04 image pinned
  by digest, so they run on hosts with glibc 2.31 or newer. The install guide
  states that minimum.
- Dispatch: an agent stopped at its vendor's folder-trust screen or a
  permission prompt now counts as still starting. If the screen is still up
  when the start wait ends, dispatch prints `waiting at <screen>` and waits
  once more, 120 seconds by default (`start_screen_wait_seconds`, `0` turns it
  off). A screen still up after that ends the dispatch as before, with the
  screen in the evidence file. Multiverse never answers it.
- Worktrees: `--prune --deep --yes` now removes
  `.multiverse/evidence/<task>-failed-to-start.txt` files older than 30 days.
  It keeps files a breaker entry names and files of tasks with no recorded
  outcome. No other evidence file is touched.
- State: appends to `routing.log` no longer write `routing.log.index`, which
  nothing read. `routing.log.index.fp` stays, without its `index_len`,
  `index_mtime_secs`, `index_mtime_nanos` and `count` fields. An existing
  index file is ignored and can be deleted; an existing fingerprint still
  works.
- Dispatch queue: a drain now fills every free slot at once. It reserves a
  ticket per free slot under the lock, with the same caps and fairness, then
  starts and prompts those agents in parallel. Each start can take minutes, and
  they used to run one after another while other slots stayed free. A start that
  fails drops only its own ticket.
- Dispatch queue: Ctrl-C or SIGTERM during a drain ends every `lane_setup`
  command that is running, now that several can run at once.
- Dispatch: when a lane is recorded failed-to-start and its screen has been
  saved, its pane is now closed, along with the workspace if the dispatch
  opened one. Dispatch checks that the pane is gone and says so, with the path
  of the saved screen. A pane whose agent is alive and on the task's brief is
  never closed, and neither is one that Herdr cannot confirm is the task's own.
- `tasks --reclaimable` now lists every failed-to-start lane whose pane is
  still open, including older ones and panes with no agent in them. `--yes`
  closes those that nothing alive is using.
- Release: the local installer and build-host gate now require their source
  commit to be an ancestor of freshly fetched origin/main before proceeding.
  Fetches use a private ref, noninteractive SSH, a bounded deadline and one
  retry after five seconds. Each real invocation records its ancestry decision
  in the checkout's Git directory; installer dry runs leave no record.
- Dispatch: a live dispatch links every known backlog card whose id appears
  in the title or goal. Previously it linked only when the title was exactly
  a card id, so a merge never closed a named card.
- Dispatch: `--covers-card` (or a standalone `covers-card` token in the title
  or goal) marks the lane as covering those cards. A merge then closes them.
  Without it, a merge annotates each linked card with the merge commit and
  leaves it open.
- Dispatch: read-only roles preserve the writer’s card link and coverage flag.
  Partial-merge cleanup clears only the finished task’s link, preserving any
  newer dispatch linked before the cleanup takes its lock.
- Every worker brief and both Nexus seeds now carry a short rule on deleting
  files: prefer a fresh folder over a delete, never delete through a variable
  that can be empty or with a wildcard behind one, name each file, and keep a
  delete out of commands that do other work. `check` reports project seeds
  written before this as stale.
- Generated worker briefs require an exact command before shared build host access and leave remote cleanup to the Nexus beyond what that command does itself. Local cleanup stays in the lane.
- Added `[heavy] lane_remote = "allow" | "refuse"` with a project override that follows the lane's own project, exported to lanes as `MULTIVERSE_PROJECT`, rather than its cwd. The default allows remote lane runs with one stderr warning naming the task; refusal stops before queueing or SSH. This is an accident guard, not a security boundary.
- Prompts: the seven roles that file findings now run `backlog list` first and
  annotate a card with the same root cause, or the card their lane is on,
  instead of filing another. Otherwise they file one card per root cause, and
  write "not reproduced" when they only read it. A severe or urgent finding
  still gets its own card.
- Prompts: the Nexus is told when to pass `--covers-card` and when to leave it
  off. The prompt no longer says a merge closes any card the brief names.
- Dispatch: a merge with `--covers-card` no longer closes a card that gained a
  note after the lane was linked. The card is annotated with the merge and
  that note, unlinked, and left open. Notes from the lane and from the Nexus
  count too, because the log signs both with the project name.
- CLI: `backlog add` fills a missing `--source` from `MULTIVERSE_TASK_ID`, and
  prints the open count and up to three similar open cards on stderr. This is
  a hint only: the card is always added, and stdout and the exit code are
  unchanged.
- Board: BLOCKED holds only what waits for the human's own answer: asked cards
  without an answer that counts, and live panes at a prompt that agents may
  not answer. Work that waits for its Nexus (a new `blocked` outcome, a dirty
  or unreadable `done` lane, a gone pane, an unrecognized status) comes first
  in IN PROGRESS, as "its Nexus has to look" with the reason.
- Board: an acknowledged `blocked` outcome without a live pane has no card any
  more. One line per project counts them, `N acknowledged outcomes`, and the
  new read-only `multiverse tasks PROJECT --acknowledged` lists them. A task
  that is blocked again after the acknowledgement gets its card back.
- `status --json`: `projects[].lanes` gained `needs_nexus` and `acknowledged`.
  `lanes.blocked` now counts only lanes at a prompt, as the board does.
  `schema_version` stays 1.

### Removed

- CI: removed the `private-names` job. CI has no deny list, so the job always
  passed. The check still runs in the pre-push hook and `scripts/ci/gate.sh`.

### Fixed

- Council: `council --yes` reads the project halt again immediately before it
  starts each seat's agent. A halt set while seats are starting now stops the
  seats not yet started, even when their panes are already open, and closes
  those unused panes.
- Dispatch: a lane that wrote `done`, `blocked` or `failed` but is still
  working, or is `done` with uncommitted changes, now keeps its place under
  its project's own-queue `max_lanes` and its `seat_caps`. Before, it stopped
  counting at once, so dispatch, the queue drain or a council could start a
  lane past the limit. `workers` and `status` show the same count. An own-queue
  project's `max_slots` now counts these lanes too.
- Dispatch: a lane that comes up just after its start check runs out of time is
  no longer recorded failed-to-start. The pane gets one more bounded look, and
  an agent that is ready is recorded as a normal start. A pane that is still
  not up fails as before, with the same evidence file and message, and so does
  a brief that could not be submitted.
- Dispatch, `tasks` and `sweep`: a lane recorded failed-to-start whose own agent
  is alive in its pane and on its brief is now adopted. It is recorded as
  started, so it counts against the fleet cap again and its result is read
  normally. The pane's agent name and label, and the launch id in the task
  directory, must all match the run.
- Config: a retired role key in one project's `.multiverse/roster.toml` now
  blocks only that project instead of refusing the whole fleet config.
  `check` names the project and exits 3, `dispatch` and `council` refuse it
  with exit 3, and `board` shows it above the board. Other projects keep
  working. Any other roster error still refuses the whole config.
- Dispatch: when Herdr gives no usable agent listing at final admission, every
  lane with no recorded outcome keeps its place under its project's
  `max_lanes`, `seat_caps` and `max_slots`. Before, a lane that had written
  `done`, `blocked` or `failed` stopped counting there, so dispatch could start
  a lane past the limit. `multiverse tasks <project> --reconcile` still frees
  such a lane while Herdr is down.
- Council: `council --yes` no longer holds the fleet lock while its agents
  start, which can take minutes per seat. It reserves every seat and opens
  every pane under one lock, then starts the agents, so other dispatches and
  queue drains no longer time out waiting for the lock.
- Dispatch: a failed-to-start pane that shows a vendor dialog waiting for a
  human (a usage-limit, login, trust or permission prompt), or whose agent is
  blocked, is no longer closed. The output names the dialog, and
  `tasks --reclaimable` lists the pane as `needs a human: <dialog>`, which
  `--yes` keeps. Dead launch panes are still closed.
- `scripts/check-private-names.sh`: when `MV_PRIVATE_NAMES` is set but the file
  is missing or has no entries, the check now exits 2, so the pre-push hook
  refuses the push. It used to print a notice and pass. An unset variable
  still skips.
- CLI: `doctor` reports a project blocked by a retired roster key and
  exits 1. `start` and `up` warn, skip that project's Nexus, and still
  start the rest of the requested set. Other roster errors still refuse
  the whole fleet config.
- Redaction no longer treats the first letter of a `--long-option` name as a
  single-letter flag, so ordinary values such as `--sort-key=name` and
  `--cache-key=v1` stay visible.
- Board: show an open AskUserQuestion picker, including approval-worded
  questions, as BLOCKED for dispatched tasks when Herdr reports idle or
  done. Mark idle/done Nexus panes with visible dialogs or menus as parked
  in NEXUS LAST PASS, including sessions without dispatch history. The
  board adds a visible read for each such Nexus; `status` keeps using the
  agent listing alone.
- Council admission keeps unrecorded terminal lanes under project lane, seat
  and slot limits when Herdr's listing fails or is unusable. A usable listing
  or a recorded outcome releases a settled lane.
- Re-convening the same council checks earlier seat runs before reserving any
  new seat. A live original refuses the retry; a dead original's pane must be
  confirmed gone before a retry starts, with its reason recorded in history.
- Council seat refusals name their actual causes instead of always blaming
  routing outside the configured chain.
- Dispatch: `dispatch.lock` no longer covers lane preparation. A dispatch
  creates its worktree, brief and lane trust entry first, and holds the lock
  only to recount admission, record itself and open its pane. If it is refused,
  the worktree, branch, task directory and trust entry are removed again.
  `--into`, queue drains and councils still prepare under the lock.
- Dispatch: waiters now get `dispatch.lock` in the order they asked for it. The
  30-second limit is unchanged.
- Dispatch: holding `dispatch.lock` for more than 10 seconds prints a warning
  that says how long each phase took.
- Tests: the account grant-reservation test and the signed-gate tests no
  longer fail when the host's wall clock steps back during a run.
- Correct the publishing checklist's cargo-deny CI installation instructions
  to describe the SHA-256-pinned prebuilt archive and coordinated version
  and checksum updates.
- Dispatch queue: a later-round `-N` retry of an original this drain already
  launched runs `settle_retry_originals` again. A live failed-to-start
  original is adopted and the retry is refused instead of starting beside it.
  Same-round siblings of a still-reserved original still skip that close.
- Dispatch queue: a drain no longer treats a `-N` ticket as a failover of an
  original it reserved in the same drain, so two queued tickets of the same
  prompt share one workspace and a status-file-gated reconcile still wakes
  once.
- Breaker: a stale primary quota window no longer hides a fresh exhausted
  weekly window when renewing an elapsed fence or classifying a Codex trip.
- CLI: a queued remote `heavy run` now re-reads `[heavy] remote_slots` on
  each admission poll, so slots added by raising the setting are used
  instead of sitting idle until the waiter times out.
- Dispatch: a second dispatch into a lane whose task directory already
  exists no longer removes that directory. The tentative-lane discard only
  tears down a worktree this prepare created.
- Refuse legacy config fallback when both `~/.config/multiverse/config.toml`
  and the default Herdr plugin config directory exist, naming both paths.
  Dispatch and council now supply `HERDR_PLUGIN_CONFIG_DIR` and
  `HERDR_PLUGIN_STATE_DIR` from resolved fleet paths on both launch routes.
- Sweep: a partial merge (linked card, no `--covers-card`) annotates the
  card with the lane's landed tip, clears the finished `task=`, and leaves
  it open so grant can select it for the next lane. A later commit on
  `main` no longer appends a second annotation.
- Grant: `--card` (and top-READY) notice text includes `--covers-card`, so
  following the recipe closes the card at merge.
- CLI: a remote `heavy run` load probe no longer overruns `--wait` or
  `--no-wait`. Each SSH read is bounded by the time left in the queue wait, and
  is skipped once that budget is zero, so a stalled host cannot make `--no-wait`
  sit for five seconds. `heavy suite` now applies `[heavy] remote_max_load` the
  same way as `heavy run --pool remote`.
- CLI: a remote `heavy run` no longer loses its place in the queue because the
  build host is overloaded. With the new `[heavy] remote_max_load` (a positive
  whole number such as `48`; unset/`off` by default), a run whose turn it is
  reads the build host's 5-minute load over a short `ssh` command before it
  takes the slot. Above the limit, or when the load cannot be read, it stays at
  the head of the queue without a slot and reads again every 15 seconds until
  the load drops or `--wait` expires. Set the limit no higher than the one your
  build script's own preflight uses.
- CLI: `pickers --focus` now runs `herdr agent focus <pane_id>`. Real
  Herdr's `pane focus` is directional (`--direction left|right|up|down`)
  and takes no positional pane id, so the previous argv would fail on
  every selection. Also dropped an unused `project_for_path` import in
  `pickers` and an orphaned `PICKER_FOOTER_MARKERS` doc comment in
  `sweep` that would fail `clippy -D warnings`.
- Breaker: an elapsed automatic fence persists the latest fresh exhausted
  quota window's reset, so the fence outlasts stale gauge readings and a
  secondary-window fence recovers only when its own window recovers.
- Config: a retired role key in a project's `.multiverse/roster.toml` no
  longer hides other errors in that file. An unknown table or role, an
  empty chain, or an unknown account still refuses the whole fleet config;
  only a retired key by itself blocks that project.
- CLI: rustdoc for drain retry settlement links
  `RealDispatchStore::settle_retry_originals`, so `cargo doc -D warnings`
  resolves the method.
- CLI: the pickers pane maps a numbered choice to the pane id from the
  list it just printed, so `--focus` cannot jump to a different pane if
  the live picker set changes while the prompt is open.
- Dispatch: `--wait-for-seat` keeps waiting when any allowed seat is at
  its open-agent cap or a quota ceiling, even if other seats in the chain
  are excluded or otherwise ineligible. It still gives up at once when no
  allowed seat can free, and `on_exhausted = "warn"` still disables the
  wait — the same seats the dispatch queue would wait for.
- Breaker: a Codex `codex_usage_limit_reached` trip takes its kind from
  the gauge (weekly when that window reads 0%), so a healthy 5-hour
  window cannot close a fence whose weekly quota is spent. A fresh 0%
  reading on any window also refuses to reopen.
- `scripts/release/install-local.sh` refuses to prune an old install whose
  `checkout` is a symlink to a folder outside that install. It could remove
  the folder that held every install, the new one included.
- `check` quotes the paths in the cleanup command it prints for stale `tmp.*`
  copies, and the command no longer matches the temp folder itself.
- `conformance/history/collect.sh` refuses a project path ending in `..`, which
  cleared a `multiverse-state` folder beside the corpus.
- Closing or annotating a backlog card for a pruned lane cites the commit that
  proved the landing: the recorded merged tip, the lane's merge, or the commit
  with its `Task:` line. It could cite the `HEAD` of the day, an unrelated
  later commit. When no commit is known, the card says `unknown commit`.
- The board no longer says `done but lane has uncommitted changes` for a lane
  git could not read. It says `done but git could not read the lane` and to
  check it for uncommitted work before pruning.
- Docs: the quota recovery link in `docs/cheat-sheet.md` goes to the section
  that covers it.
- CLI: `new` and the `sweep --tick` quota resume no longer launch a project
  blocked by a retired roster key. Both print the refusal and the migrate
  command. `new` exits 3; a quota-parked project stays parked and can resume
  on a later tick after the migration.
- An automatic prompt is no longer typed into, or submitted with, a line someone
  has half typed in an agent's input box. Heartbeats, nudges, grant notices, wrap
  prompts, re-seeds, first briefs and seeds now look at the input box right
  before the send, for idle and working agents. If it holds text, nothing is sent
  and the reason is printed; sweeps and ticks try again on the next pass, and no
  once-only nudge or grant notice attempt is used up. Repeating prompts are also
  held back when the input box is not recognised. Grey suggestions do not count
  as text. This needs a Herdr whose `pane read` accepts `--ansi`. A pane whose
  first brief was held back this way is left open, and no later clean-up closes
  it while the text is still there.
- `sweep` no longer presses Enter on text in a lane's input box that is not one
  of its own prompts. It only reports it as `unsubmitted composer: <id>`.
- Backlog: a card that was closed, reopened and asked again needs a new answer,
  even if the question reads the same. The board, `backlog list`, dispatch and
  the local page now agree on this, for answers from `backlog answer` as well.
  `backlog answer` records the same words again for such a card.
- CLI: a question or an option that holds one of the phrases that mark the hub's
  own messages, `HUMAN (verbatim, via hub)` or `ANSWERED ON THE LOCAL PAGE`,
  cannot be answered on the page of `multiverse web`. If such an option was
  recorded before, the answer does not count and `pickers --pass-on` sends
  nothing. Reseed running Nexuses to pick up the sentence that explains this.
- CLI: after a click on the page of `multiverse web`, the card's state no longer
  says that it waits for you while the card stays in its place.
- Dispatch queue: a drain creates a writer ticket's worktree before it takes
  the fleet's `dispatch.lock`, as a live dispatch does, so a slow checkout no
  longer holds up every other dispatch. A ticket that is then refused or
  cancelled leaves no worktree, branch or trust entry. One drain at a time
  prepares a lane; another ends with `queue: nothing started (...)`.
- `dispatch --into` gives its `git worktree list` 30 seconds instead of 15
  minutes while it holds `dispatch.lock`, and is refused when that runs out.
- CLI: a registered suite queued by `heavy suite-serve` now re-reads
  `[heavy] remote_slots` on each admission poll, as `heavy run` does, so
  slots added by raising the setting are used instead of sitting idle until
  the suite times out.
- A `-N` retry, and a `council` convened again, no longer hold the fleet's
  `dispatch.lock` for up to 15 minutes on one stuck `git`. Each check of the
  earlier run's lane for uncommitted changes or unrescued output now gets 30
  seconds per `git` call. One that runs out refuses the retry, names the lane
  and closes nothing.
- `worktrees` says a lane's `state could not be read`, and that it holds work,
  when its `git status` fails or times out. It used to say `clean`.
- `stop` and the lifecycle commands name the lane when a `git` call in their
  unrescued-output check times out, and keep the project open.
- `notify` says `sent` only when ntfy answered 2xx with a message id, and prints
  that id, its time and the HTTP status. Each accepted send is kept in
  `notify-sent.jsonl` in the state folder (newest 200, never the topic, token
  or body). A 2xx without a readable id prints `accepted, no id` and is not
  queued, so it cannot arrive twice.
- `notify` names why an alert was queued: daily or rate limit, refused, server
  error, timeout, no network, or no `curl`. It used to say `ntfy unreachable`
  for all of them. An HTTP redirect no longer counts as sent.
- `sweep --tick` now sends queued alerts, at most five per tick, under the same
  hourly cap and with one summary for those older than 24 hours. Before, they
  waited until someone ran `notify --flush`. Both stop at the first failure
  that the next alert would meet too.
- New read-only `notify --check` lists the messages ntfy holds for the topic
  and the number left today.
- `notify` without `--config` or `MULTIVERSE_CONFIG` no longer uses the old
  `~/.config/multiverse` folder, with its own topic, caps and queue, after its
  `config.toml` is gone. If the Herdr plugin config folder exists, it uses the
  plugin's config and state folders and says so.
- `dispatch --wait` says so when a writer lane's `git status` or commit lookup
  fails or times out, and no longer offers the command that discards the lane.
  It used to report such a lane as a clean one.
- `worktrees` says a lane's `ignored files could not be read`, and that it
  holds work, when its `git ls-files` fails or times out. It used to say `holds
  nothing`. `worktrees --prune` keeps a lane whose ignored files it cannot list
  just before removing it.
- `sweep` and `tasks --reconcile` no longer record `done` for a lane whose
  `git status` failed, and `tasks --close-stranded` no longer records a lane
  as `abandoned-empty-lane`, or as holding uncommitted work, when its `git
  status` failed or timed out. Each leaves the task unrecorded and says the
  lane could not be read, so a later pass can record it. A lane whose
  directory is gone is recorded as before.
- The board says so when it could not read a `done` lane's `git status`, and
  the board and `status` count that lane as blocked. It used to look like a
  clean one.
- `dispatch --wait` no longer offers a plain `git merge` when it could not
  check the lane for committed `.multiverse/` files. It says the check was not
  made and prints the command to make it. `worktrees` no longer says a lane
  `holds nothing` when its commits could not be read.
- `tasks --close-stranded` leaves a lane unrecorded as `lane-unreadable`
  when its branch, base ref, commit count, or landing history cannot be read.
  Each lookup has a deadline, reports its failure and a retry path, and
  lets the pass continue for other lanes. Merge evidence and automatic
  superseding also wait for readable history instead of guessing an outcome.
- Backlog: a page answer recorded after a lane was linked keeps the card
  `asked` when that lane merges, including with `--covers-card`. The finished
  task link is cleared and the recorded choice stays on the card.
- Activity asks alert the phone only when addressed to the hub, through the
  shared notification sender with caps, sender deduplication, redaction and
  offline queueing. Notices identify the sender and hub mail without the
  question body; warnings and held or queued outcomes leave ask delivery intact.
- Automatic prompts also reach a Codex agent whose footer has several lines,
  such as one with the end of the task title. When that footer cannot be told
  from the end of a draft, repeating prompts are held back and Enter is never
  pressed.
- Phone alerts that waited in the queue for more than 24 hours no longer reach
  the phone, not even as a summary. The next `notify --flush` or `sweep --tick`
  takes them out of the queue together, records each as `expired` in
  `notify-sent.jsonl`, and sends the hub one mail with their number, the oldest
  and newest time and the sending projects. If the record or the mail cannot be
  written they stay queued. An alert whose time cannot be read is now sent
  instead of being treated as old.
- `notify` no longer loses an alert when both the old
  `~/.config/multiverse/config.toml` and the Herdr plugin's config directory
  exist. Sending, `--flush` and `--check` all use the plugin's folders then, or
  the old folder while the plugin's has no `config.toml`.
- An alert that finds no usable ntfy topic is named and queued everywhere.
  `activity send --ask` to the hub used to drop it without a word, and `sweep`
  queued its own alerts without saying why they were not sent.

### Security

- `scripts/github-direct/install.sh` refuses a repository-local
  `core.hooksPath` that points outside the repository, also through a symlink
  or `..`. `scripts/hooks/install.sh` refuses one in the worktree's own config,
  which would override the path it sets. Pass `--allow-outside-hooks-path` to
  either script to allow it on purpose.
- Redaction now masks credential option values in JSON argv arrays and after
  shell continuations, lowercase credential keys after single-letter flags,
  punctuation-led quoted values, and quoted credential keys following an
  unclosed escaped value.
- Dispatch: `[projects.<name>] reader_sandbox = true` runs Critic and Scout
  lanes under macOS `sandbox-exec`, so a shell write to a computed path can no
  longer change the project. Only `.multiverse/`, the seat's own state and temp
  directories stay writable. Off by default. When it is on, a launch that
  cannot be sandboxed is refused, which includes Codex seats, projects on a
  case-sensitive volume and other systems.
- Dispatch now gives lanes a mode `0555` Herdr forwarding wrapper in fleet
  state instead of the installed binary's path in `HERDR_BIN_PATH`. Both
  launch routes and shell startup hooks preserve the proxy path, so an
  accidental test-stub redirect fails with a permission error.
- GitHub-direct hooks: `scripts/github-direct/install.sh` now resolves
  symlinks and checks every worktree of the repository before it installs
  into `core.hooksPath`. A tracked hooks directory reached through a symlink,
  or from another worktree, is refused with exit 2 instead of receiving the
  hook.
- Builder and Scout prompts now prohibit modifying the inherited Herdr binary
  or creating replacement binaries outside the lane's own `target/` directory,
  and require creating a new fake before exporting its path for a single run.

## [0.1.85] - 2026-12-26

### Added

- CLI: `sweep` now reads each running lane's pane once per pass, starting
  `liveness_check_after_minutes` (new top-level key, default 5) after launch,
  and mails the project's Nexus once per screen when the lane sits at a
  permission, tool-approval or trust prompt, a bare shell, an unfinished
  shell line (`quote>`, `>`) or an empty pane. The mail names the lane, the
  seat and the last three lines, redacted. Report only: nothing is typed,
  closed, retried or recorded.
- CLI: `workers` STATUS shows such a lane as `parked-on-prompt` or
  `dead-launch` instead of `stalled`. Seat and project counts are unchanged.
- CLI: `workers` prints a `dispatch health (last 24 h)` line: lanes recorded
  failed to start and lanes dispatched as `-N` retries, across every project,
  by seat. `workers --json` always carries the same counts as
  `dispatch_health`. The line is left out when nothing was dispatched in the
  last 24 hours.

### Changed

- Dispatch: a `dispatch --yes` that no seat can take because its seats are at
  their open-agent cap or quota ceiling is now queued (exit 0, `queued <task>
  position <N>`), as at a full fleet. `multiverse queue` shows each seat's
  cause under LAST SKIP, such as `grok at its cap 6/6; codex at its quota
  ceiling 93%; claude excluded by --exclude-vendor`, and the drain starts the
  ticket on its own chain and exclusions when a seat frees. `--no-queue`
  still refuses.
- Dispatch: Critic and Scout seats run read-only commands (`grep`, `rg`,
  `git grep`, `git show`, `git diff`, `git log`, `git status`,
  `git rev-parse`, `cat`, `head`, `tail`, `wc`, `ls`, and pipes of these)
  without waiting on a prompt. Grok gets allow rules for them; Claude and
  Codex need none. Other roles launch exactly as before.
- Heavy slots: `[heavy] local_slots`, `remote_slots`, `per_project_held` and
  `per_project_waiting`, and `heavy grant --slots`, now accept up to `8`
  instead of `4`. Defaults are unchanged.

### Fixed

- Dispatch: a refusal with no seat admitted now ends with one line naming each
  seat's real cause, such as `grok at its cap 6/6; codex at its quota ceiling
  93%; claude excluded by --exclude-vendor`. The "will not route to an account
  outside the chain" sentence prints only when a seat outside the chain would
  have had room. Exit codes are unchanged.
- Dispatch: `--wait-for-seat` prints one line on stderr before its first
  sleep, naming what is full. It used to wait in silence, so a caller that
  gave up early saw no output and nothing started.
- `dispatch`: Ctrl-C, SIGTERM or SIGHUP before the lane is recorded as started
  now closes the pane (or the workspace a queue drain opened), records the lane
  `failed-to-start` with `reason=dispatch interrupted`, and releases its seat.
  It used to leave an idle pane with no brief and a seat still counted as busy.
  A lane already recorded as started is left alone.
- Board: a card stamped slightly ahead of the host clock (the clock stepped
  back after the write) keeps its corner clock and shows a `0m` age, instead
  of dropping both from the card's top border.
- Release tooling: `scripts/release/install-local.sh` links the install whose
  binary reports the requested version instead of the one with the newest
  mtime, so rolling back to an older release works. Re-running after a rollback
  is a no-op, and no matching install fails without touching the link.

### Security

- Dispatch: Critic and Scout seats on Claude and Grok are now denied the
  forms of their read-only commands that write a file or run a program
  (`git diff --output`, `git grep -O`, `rg --pre`, `tee`, ...), and edits
  and redirects to project files outside `.multiverse/`. Two cases are not
  denied: a separate directory whose name differs from `.multiverse` only by
  case, on a case-sensitive disk, and on Claude a redirect target it cannot
  work out from the command text (`> $D.md`). `git grep -O` is also denied
  behind other short flags (`-inO<program>`): any number of them on Claude,
  up to three on Grok. The denies hold even where the vendor approves
  everything else.
- Redaction: credentials are now masked in four more log shapes: an option
  whose value follows a blank (`--password …`), an escaped-quoted value of a
  bare key (`password=\"…\"`), a quoted value cut off before its closing
  quote (masked to the end of the line), and a key right after an escaped
  newline or a `-D` flag (`\npassword=…`, `-Dpassword=…`). The word after
  such an option is masked even when it starts with a dash or reads as prose.

## [0.1.84] - 2026-12-26

### Fixed

- `tasks --reconcile` and `sweep`: many reconciles draining the dispatch queue
  at once no longer list and probe it again without end. Each used to start
  its round over whenever any queued ticket had changed; one reconcile ran for
  690 seconds, and finished lanes could not be recorded. A round now checks
  only the ticket it picked, and if that one is gone it decides once more under
  the locks. A drain that finds `dispatch.lock` held no longer waits for it: it
  ends with `dispatch.lock is held; the next reconcile continues`.

## [0.1.83] - 2026-12-25

### Changed

- `notify --flush` no longer pages a recovered backlog all at once. Records
  queued more than 24 hours ago, or with an unreadable `queued_at`, are sent as
  one default-priority summary and kept in `notify-digested.jsonl` in the state
  directory. Replayed deliveries now count against the fleet cap of 20 an hour;
  records over it stay queued, in order, for a later flush.

### Fixed

- `dispatch`: Ctrl-C or SIGTERM while `lane_setup` runs now ends the setup
  command and everything it started. It used to end only `multiverse` and leave
  the command running in the lane with no timeout.
- Notify: a slow push no longer holds the rate-limit lock. Several slow pushes
  in a row could keep another sender waiting past the lock timeout, and a
  quota alert from `sweep` was then lost without a message.
- Sweep: `composer-enter-memory.json` no longer keeps entries for tasks whose
  outcome is already recorded, so it stops growing with every follow-up.
- Tests: `heavy_suite` no longer depends on host speed for its exit codes. The
  fixtures' 1 s `default_wait` also bounded the supervisor's pickup, so a slow
  start turned an expected exit code into 1; it is now 30m except where expiry
  is measured. The max-runtime, planted-result, closed-port and `ETXTBSY` races
  use explicit synchronisation, and a failure names the calling line and prints
  the stdout and stderr of commands still running.
- Dispatch: the 24h Critic dispatch budget no longer reads as unused when the
  hub's mail directory cannot be resolved (a migration tombstone without
  `mail/`, or forked routing logs). `dispatch` now treats the budget as spent,
  and `review-policy` reports the error.
- Docs: the never-started retry in `docs/configuration.md` now says when the
  retry takes the fleet lock again and when `council` reuses the one it holds.
- Dispatch, board, status: a hung `git status` in a finished lane is now killed
  after 30 seconds. It used to hold `dispatch.lock` without limit, so every
  other dispatch failed to get the lock. An unanswered lane keeps its slot. The
  same limit covers the git calls that clear an unrecorded queue start.
- Breaker: two lanes fenced in the same second no longer share one evidence
  file, which lost the first lane's pane text. Evidence files are now named
  `.multiverse/evidence/<time>-<pool>+<task>+<n>.txt` and never replace an
  existing file. Files with the old `<time>-<pool>.txt` name are still read.
- Dispatch: `--wait` and council seats now accept a `done` task whose
  `result.md` was left in the nested copy of the task directory, as `sweep` and
  `tasks` already do. Before, `--wait` exited 1 and left the pane open.
- Dispatch: the short git queries made while `dispatch.lock` is held (does the
  branch exist, does it hold commits, what state is the tree in) are now
  stopped after 30 seconds. One that runs out of time counts as "could not
  tell", never as no branch, no commits or a clean tree, so nothing is deleted
  because of it.
- CI: a push to `main` no longer cancels the previous commit's `conformance`
  run. As in `ci.yml`, only a pull request's superseded runs are cancelled.
- CLI: `sweep --dry-run`, a halted sweep and a `MULTIVERSE_READ_ONLY=1` sweep
  no longer write `.multiverse/stuck-signal-memory.json` or count as one of
  the two passes that confirm a stuck lane. A preview could make the next real
  sweep send its resume prompt one pass early.
- `worktrees --rescue` and `--prune`: a regular file named like a cache, such
  as `tasks/<id>/target` or `notes.egg-info`, is now rescued. Rescue used to
  skip it by name, and `--prune --deep` later deleted the only copy. Only a
  real directory counts as a cache. A symlink with one of those names is now
  refused like any other symlink, so its lane is kept, and it is never
  followed.
- `tasks --reconcile` and `sweep`: the queued-dispatch drain no longer holds
  `dispatch.lock` while it lists agents and probes every queued ticket. With a
  slow Herdr it held the lock for 48 seconds, and waiting dispatches failed
  with a fleet lock timeout. The drain now takes the lock only to re-check the
  queue, record what it found, and admit and reserve one ticket, and releases
  it between tickets. If another drain changed the queue in the meantime, it
  lists and probes again, so no ticket is started or recorded twice.
- `worktrees --rescue` and `--prune`: a file or symlink that replaces a cache
  directory while its quarantine copy is being cleaned is no longer deleted,
  and a symlink that replaces a file while rescue is copying it is refused
  instead of being followed out of the lane.
- Release: `collect-changelog.sh` no longer moves `[Unreleased]` headings that
  are already there. A `### Fixed` placed above `### Added` used to be moved
  below it, which made an unexpected diff at release time. Only a new heading
  is now placed in Keep a Changelog order.

## [0.1.82] - 2026-12-25

### Changed

- `worktrees --prune`: removing a lane now drops the regenerable caches
  (`venv`, `.venv`, `__pycache__`, `node_modules`, `.pytest_cache`, `target`,
  `*.egg-info` under `tasks/<id>/`) from its `.multiverse/worktree-state/`
  copy at once, without `--deep` or `--yes`. Every other file is kept for
  the same 14 days as before. Symlinks are removed as links and never
  followed.

### Fixed

- Dispatch: a Codex or Grok lane no longer hangs at a shell `quote>` prompt
  with its brief undelivered. Herdr typed the whole vendor command line into
  the pane, and a permission table or deny list of several KB could be cut
  inside a quoted argument. When the arguments of a seat with no `command`
  are too long to type, or hold an apostrophe or control character, dispatch
  now writes the launch line to the task's `launch.sh` and types only a short
  line that sources it. The agent starts with the same arguments.
- Dispatch queue: a project at its `max_slots` ceiling no longer gets another
  lane while one of its lanes has written its status file but is still
  working, or is `done` with uncommitted changes. The project count now
  treats such a lane as the fleet count already did. A live dispatch and a
  council convene use the same count. Own queues (`max_lanes`) are unchanged.
- Worktrees, tasks, scratch and GitHub freshness: `git` calls, and the
  secrets scanners' own `git`, no longer follow a `GIT_DIR`, `GIT_WORK_TREE`
  or `GIT_INDEX_FILE` inherited from an enclosing hook or alias, which could
  point a merge or a branch delete at another repository.
- Worktrees and tasks: a `git` or secrets scan that never finishes is stopped
  and counts as failed instead of holding the worktree lock forever: 2
  minutes for an ordinary call, 15 for one whose cost grows with the project
  (a merge, a worktree checkout, `git cherry`, `diff`, `status` or
  `ls-files`), 30 for a scan. An unfinished scan never passes.
- Herdr, `lsof` and `git` calls: a timeout now also covers a leftover
  background process that keeps the finished command's output open.
- `heavy suite-serve`: once a suite's own process exits, a leftover process
  holding its output no longer blocks cancellation, signals and
  `remote_max_runtime`, and is stopped after 30 seconds so the remote slot is
  released.
- Usage and quota probes: a probe that prints a lot no longer blocks until its
  timeout, a timeout stops everything the probe started, and the Codex
  recovery probe runs in an unpredictable private temporary directory.
- Install: a downloaded release binary is run with `--version` before it is
  installed. One that cannot run on the host, for example because its glibc
  is too old, is no longer reported as installed; the Cargo source build is
  tried instead.
- Install: `bin/multiverse` is now replaced by a rename inside `bin/`, so an
  action started during an install never runs a partial file and a running
  binary is not overwritten.
- Release tooling: collecting changelog fragments no longer drops text above
  the first `[Unreleased]` heading, a line directly under a heading, or the
  earlier of two headings with the same name. `CHANGELOG.md` is replaced
  atomically before any fragment is deleted.
- Docs: the publishing checklist no longer says CI runs on `v*` tags.
- Dispatch queue: a Builder ticket whose start crashed before it was recorded
  is started again on the next drain. Its half-made lane used to read as
  "uncommitted changes" because of Multiverse's own files, so the ticket was
  skipped until someone removed the lane by hand. A lane with anything else
  in it is still kept.
- `timer install`: when a reinstall fails to load, the timer it replaced is put
  back and loaded again on macOS and Linux, instead of being deleted.
- `scripts/hooks/pre-push`: the private-names check reads the tree and message
  of every commit being pushed, and an annotated tag's message, instead of the
  checked-out files.
- Release tooling: `scripts/release/install-local.sh` keeps the install the link
  pointed at before the run. After a rolled-back install, the next successful
  one used to delete the last good install and keep the failed one.

### Security

- Usage providers: an `http-json` request over plain `http://` to a loopback
  host (127.0.0.0/8, `::1` or `localhost`) now bypasses any configured proxy.
  With `http_proxy` or `ALL_PROXY` set, `curl` sent the request, including its
  `auth_env` or `auth_file` token, to the proxy unencrypted. Requests over
  `https://` or to other hosts still use the proxy settings.
- Redaction: credentials are now masked in three more log shapes: a
  command-line option (`--password=…`, `--api-token=…`), JSON escaped inside a
  JSON string (`{\"password\":\"…\"}`), and the rest of a quoted value after an
  escaped quote. Options follow the same key rules as bare keys, so
  `--token-limit=5` is masked as `token-limit=5` already was.

## [0.1.81] - 2026-12-25

### Fixed

- Sweep: the stale-temp scan no longer stalls on a directory that was deleted
  or that `du` cannot read. Sizes already measured carry over to the next
  sweep, and a partial scan nobody continued for a day starts over.
- Sweep: the 30-minute grace before a runtime-capped lane is recorded `failed`
  now starts when the cap prompt is sent, and the recorded text gives the
  minutes since that prompt.
- Board: rendering no longer counts as one of the two passes that confirm a
  stuck lane, and no longer writes to the project's `.multiverse/`. The board
  shows `stuck:` once two sweeps have confirmed it.
- Dispatch: a review is refused, rather than sent with an empty diff, when
  `--commits` names an unknown commit or git cannot produce the diff. The
  user's own external diff tool and colour settings no longer apply, and a
  file name that looks like a pathspec is no longer left out.
- Dispatch: `--wait-for-seat` checks the `--prefer` seat and the reviewer
  inputs before it waits for capacity as well as after.
- Local seats: the health check tries every address the host resolves to, and
  its total time and response size are bounded.
- Host sleep: a log over 20,000 lines keeps its newest lines, and a sleep
  report that could not be queued is reported again by the next sweep.
- Dispatch queue: a ticket that cannot be removed is a warning, and an error
  after tickets were started no longer hides them from the drain's report.
- `projects rename` warns when the Herdr fleet cannot be listed, so its
  workspace and live agents keep their old names.
- Tasks: `tasks`, `sweep`, `board` and `status` no longer ignore a finished
  task's status file when the host clock stepped back by more than two
  seconds during the run, and `sweep` no longer records such a task as
  `failed`. Dispatch now writes a random `launch-id` file into each new task
  directory and records it as `launch_id=` on the `event=dispatch` line. A
  status beside a matching id counts whatever its timestamp. Tasks without an
  id are read as before.
- CLI: `new` on a registered project that already has commits no longer
  writes a `.gitignore` into it, and a dispatch started from the queue now
  warns when linking its backlog card fails, as a live dispatch does.
- Plugin: `bootstrap-plugin.sh` limits how long a download may hang, reports
  the download error instead of blaming the platform, and installs the binary
  cargo reports when a custom target directory is set. The reclaim preview
  continues past a failing project and exits nonzero at the end.
  `reconcile-event.sh` replaces a stale lock exactly once, and deletes stamps
  more than a day old.
- `scripts/github-direct/install.sh` refuses a `core.hooksPath` that comes
  from outside the repository's own config, where the hook would have blocked
  pushes from unrelated repositories.
- CI: runs on `main` are no longer cancelled by the next push, `cargo-deny` is
  a pinned, checksum-verified download, and it also checks the two lockfiles
  outside the workspace.
- Conformance: `run_all.py` runs the history runner's own tests and checks the
  `seed-check` lockfile, which was stale and is refreshed. Fixture
  repositories ignore the developer's git config.
- Dispatch: `dispatch --wait` no longer ignores the agent's status file when
  the host clock steps backwards during the run. Any status in the task
  directory the run created now counts as that run's, whatever its
  timestamp. If that directory has been replaced, an older status is still
  ignored.
- Tasks: listing tasks no longer counts a limit banner again each time it
  sees the same idle pane. Looking at `tasks` used to push the pool's reset
  back, climb the Codex retry ladder, undo a manual reset, and add another
  evidence file and `event=limit` line. A new banner, or a relaunched pane,
  still fences the pool.
- Breaker: every reader of a pool's state now takes its decision from one
  shared function, so a listing and dispatch cannot disagree about a fence.

## [0.1.80] - 2026-12-25

### Changed

- Config: `auth_env` or `auth_file` in an `[accounts.<name>.usage]` table is
  now refused at load (exit 3) when its `url` is plain `http://`, unless the
  host is a loopback address (`127.0.0.0/8`, `::1` or `localhost`). Switch
  the `url` to `https://`.
- Lane env files: `BASH_ENV`, `ENV`, `ZDOTDIR`, `NODE_OPTIONS`, `PYTHONPATH`
  and every `GIT_*` key are now reserved, so a `lane_env_file` that sets one
  is refused (exit 3). Remove those lines from the file.
- `worktrees --prune --deep` keeps every `.md` file in a finished task's
  folder, whatever its size. Other text files are still kept only up to 8192
  bytes.

### Fixed

- Dispatch: a `lane_setup` command can no longer hang a dispatch past its
  300 s timeout. The timeout now ends everything the command started, not
  just its shell, and a command that exits but leaves a background process
  holding its output is no longer waited on. The command also no longer
  reads the caller's stdin.
- Worktrees: `--prune` can now remove a lane whose task directory holds a
  virtualenv. The dry run already called it removable, but the real run
  refused it with "unsafe artifact during state snapshot".
- Worktrees: `--prune` no longer reads a lane's whole `.multiverse/`
  directory into memory, and skips regenerable caches when it checks for
  late writes.
- Worktrees: a crash or full disk during a rescue no longer leaves a
  truncated `result.md` or `status` in the project, which readers took as
  real and later prunes refused as a "rescue conflict".
- Worktrees: a branch left at `refs/multiverse/archive-pending/<task>` by a
  crash while archiving is now archived or put back by the next `--prune`,
  and `--restore` finds it.
- Herdr calls: an environment variable that is not valid Unicode no longer
  crashes every command that talks to Herdr, a value that starts with a dash
  is no longer read as an option by any Herdr command, and reading a very
  long transcript no longer slows down with its length.
- Notifications: queued alerts recovered from an interrupted flush stay on
  disk until they are delivered, and a corrupt `notify-state.json` is moved
  aside with a warning instead of stopping every later alert.
- Merge and dispatch gates: a renamed file now counts under its old name too,
  a file name with special or non-ASCII characters is matched as written, and
  a lane whose changed files cannot be listed is an error instead of a lane
  that touched nothing.
- Tasks: the landing of a lane whose branch was already pruned is found
  from the recorded merge or the `Merge lane` commit, on a trunk of any name.
- `projects rename` now carries over `[heavy.suites]`, `pairs` written as an
  inline table, and the project's own pool on queued tickets.
- Config: `min_slots` values that add up past the 32-bit limit are refused
  instead of wrapping around, and an unreadable `roster.toml` no longer makes
  merge and prune fall back to the default `regenerable` list.
- Routing log: one damaged line with an impossibly large sequence number no
  longer blocks every later append.
- Grants: revoking a grant works after the system clock has stepped back.
- `worktrees --prune --deep` keeps a finished task folder whose files were
  edited within the last two days.
- A named pipe in place of a small state file no longer hangs the reader.
- Handback: when the files changed by the lane or the trunk cannot be listed,
  the handback now warns about it instead of leaving out the overlap check.
- Dispatch: a slow Herdr no longer makes other dispatches fail with a fleet
  lock timeout. The reconcile and reclaim pass before admission, which lists
  agents once or more per configured project, now runs before `dispatch.lock`
  is taken. Under the lock, admission makes one listing and counts again, so
  two dispatches still cannot take the same last seat. Each idle pane is
  checked again right before it is closed, because two passes can now overlap.
- Dispatch: `--wait-for-seat-seconds N` now waits at most `N` seconds in
  total. The time spent waiting while planning was forgotten, so a dispatch
  could wait for up to twice the limit.
- Tasks: a `git status` that hangs in a lane is stopped after 30 s instead of
  hanging `dispatch`, `sweep` and `tasks --reconcile`. The lane is treated as
  having uncommitted changes, so its `done` is not recorded.

## [0.1.79] - 2026-12-24

### Added

- Release: `scripts/release/install-local.sh` installs a published tag in
  one idempotent command (wait for `sweep --tick`, `herdr plugin install`
  with fetch retries, verify `--version`, atomic `--link` symlink,
  `timer refresh`, keep two install directories). If `timer refresh` fails
  after the re-point, it rolls `--link` back to its previous target, prunes
  nothing, and exits 1.

### Changed

- Docs: configuration.md documents symlinked Codex/Grok trust stores
  (kept links, owner and file-type checks, locks, modes), the
  `config migrate` both-spellings refusal (exit 1), and that config locks
  leave an existing config directory's mode unchanged.

### Fixed

- Redaction: a signed JWT whose payload is empty (`{}`) or starts with
  whitespace is now masked too.
- Dispatch: a dispatch and a queue drain no longer hold the fleet lock while
  the agent starts, which can take minutes. They reserve the seat and open
  the pane under the lock, then start the agent, so other dispatches no
  longer time out waiting for the lock.
- Dispatch: a worker relaunched in a fresh pane after its first agent never
  started now gets its `lane_env_file` variables again.
- Redaction: a credential-named component of a path or URL
  (`path=/tmp/token:value`, `url=https://host/token:latest`) is no longer
  masked, and only a complete JWT is, not every dotted name starting with `eyJ`.
- State: `worktrees --prune`'s orphan sweep treats a skipped build-dir as
  the same directory through a symlink alias (`/var` vs `/private/var`),
  so a measure-only pass does not report those bytes a second time.
- CLI: `dispatch --wait` no longer ignores a status file the agent wrote
  just after the run started. Status freshness checks now allow two seconds
  for coarse filesystem timestamps and small clock skew. When a status file
  exists but cannot be used, the report says why (older than the run,
  unrecognized, or `done` without a `result.md`) instead of claiming that
  there is no status file.
- Redaction: a credential inside an ordinary key's value (`error: password=…`,
  `url=https://host/?token=…`) is now masked. So are private keys cut off
  before their END line, passwords in URLs, `Authorization: Basic`, JWTs, the
  `ghs_`, `ghu_`, `ghr_`, `xai-`, `AIza`, `npm_` and `xapp-` token prefixes,
  and quoted values that contain the other quote character.
- `worktrees --merge` scans and merges one pinned lane commit. It repeats its
  checks under the worktree lock after the scan, and refuses if the lane or
  HEAD moved meanwhile.
- `worktrees --merge` no longer aborts a merge someone else started in the
  main checkout while the lane was being scanned.
- `worktrees --merge` reads the gitleaks allowlist only from the commit being
  merged into, and ignores inline `gitleaks:allow` comments, so a lane can no
  longer relax its own secrets scan. A lane's allowlist edits apply once merged.
- Breaker: a rate-limit banner or outage report no longer replaces a manual
  fence that is still running, and a rolling or weekly trip no longer
  replaces a budget fence. A half-open pool can still be fenced again after
  a failed trial.
- Breaker: an automatic trip uses the reset time the vendor states ("Retry
  in 60s."), held between one minute and the usual cooldown, instead of
  always fencing the pool for five hours.
- Breaker: a healthy gauge no longer closes an automatic budget trip, and
  closes a weekly or rolling trip only when the reading is of that window.
- Breaker: a budget trip made on 29 February no longer expires at once.
- Breaker: a new half-open trial starts without the previous trial's pane
  and paths, a refused claim writes nothing, and a trial whose pane is still
  live is not taken over after its timeout.

## [0.1.78] - 2026-12-22

### Fixed

- Config migration and project rename preserve existing config directory
  permissions, including the target directory of a symlinked config. Their
  sidecar locks now share the parent-preserving helper used by `add` and `new`.
- Codex and Grok trust stores are opened and checked after locking, so a FIFO
  or a replaced symlink is refused without blocking a launch. Linked stores
  keep ordinary permission bits from the opened file and drop special mode
  bits on rewrite; seat-local stores remain private.

## [0.1.77] - 2026-12-22

### Fixed

- CLI: `add` and `new` preserve an existing config directory's permissions
  while creating missing config directories at mode `0700`.
- Config: migration conflicts distinguish role keys from `roles_allowed`
  array elements and explain how to resolve each without assuming which
  value the operator wants to keep.
- Codex and Grok trust updates preserve symlink target modes and leave their
  parent directory permissions unchanged. Non-regular or foreign-owned
  symlink targets are refused before reading or locking, and Grok holds both
  the seat and canonical target locks.

## [0.1.76] - 2026-12-22

### Fixed

- `config migrate` can rewrite incomplete configurations without resolving state
  directories or loading project rosters to validate the edited text.
- Codex and Grok trust writes preserve symlinked configuration stores, lock and
  update their targets at mode 0600, and refuse dangling links without replacing them.
- `config migrate` refuses conflicting retired and current role names with exit 1
  and names both entries. Each rewrite must parse as TOML with no retired role keys
  before publication; a validation failure restores earlier rewrites.
- `onboard` preserves existing configuration directory permissions and sets mode
  0700 only on a configuration parent it creates.

## [0.1.75] - 2026-12-22

### Fixed

- Queue telemetry now rotates before an append when the current file exceeds
  4 MiB, retaining one previous generation. Waiting tickets keep their archived
  skip reasons in queue listings and avoid duplicate unchanged-skip events after
  rotation. Damaged lines in either generation are skipped with a warning;
  historical wait and ETA samples use only the current file.
- Queue telemetry quarantines torn tails before rotation so archived events
  remain readable. A non-regular `telemetry.jsonl.1` is left untouched with a
  warning while events continue appending to the current file.

## [0.1.74] - 2026-12-22

### Changed

- Tests: share private, canonical fixture directories across heavy-suite and
  Codex rule tests so directory permissions do not depend on umask.

### Fixed

- Host disk reporting now uses the current user's Claude temp root on macOS
  and other platforms, and the stale-temp scan skips that user's directory.
- Scratch: retry temporary-name cleanup after hard-link publication and report
  leftover names without failing a published write. Recover matching temporary
  hard links under the scratch lock while continuing to refuse other hard links.
- Notify: refresh claim timestamps under the rate lock so an old outbox cannot
  be reclaimed while its new flush is starting.
- Host disk: scan `/tmp` on Linux and other non-macOS hosts for stale temporary
  files, using the same platform root as Claude temporary-directory reporting.
- Queue: record skip telemetry only when a ticket's reason changes, and
  group still-queued sweep output by project and reason on each tick.
  Removed-project waits share a reason with a `queue cancel <task-id>` remedy.

## [0.1.73] - 2026-12-22

### Changed

- CLI: the queue drain keeps tickets waiting when their project is missing
  from the config, with a skip reason explaining how to restore the project
  or cancel the ticket. Restored projects can start on the next drain.
- Docs: repoint stale source-line anchors in the architecture, cheat-sheet,
  install, and configuration docs, and describe the queue drain's checked
  start history, `queue cancel` for unconfigured projects, stale quota
  `passdown.state` writes, no-replace scratch and import publishing, and
  gauge update warnings.

### Fixed

- Atomic file creation falls back to hard-link publication when a filesystem
  rejects no-replace rename, preserving existing destinations and reporting a
  clear path-specific error if neither safe publication method is supported.
- Queue drains print each distinct damaged-history warning once per drain,
  including across tickets and rounds.
- Write store lock PIDs through the held descriptor and warn when advisory gauge
  updates fail, naming the gauge store and error.
- Use unique temporary files for heavy service definitions and Codex rules, and
  preserve existing notification claims when a PID is reused.

## [0.1.72] - 2026-12-22

### Fixed

- CLI: `queue cancel` removes tickets whose project is no longer configured,
  exits 0, and notes that its history was not checked because the drain would
  drop the ticket too. Configured projects still refuse cancellation when
  their history is unreadable or their path cannot be resolved.
- Queue drain uses checked routing history for start and collision checks,
  skips damaged records, and keeps tickets queued with a visible reason when
  the routing log cannot be read.
- Preserve newer fleet-down passdown state when a sweep quota decision becomes
  stale, and report the skipped write. Nexus wrap and bring-up prompts now request
  an atomic temporary-file replacement of `passdown.state`.
- Scratch pane records and new `import-python` destinations are published
  atomically without replacing existing files. Empty scratch records left by
  older versions are cleared under the project scratch lock so opening can retry.

## [0.1.71] - 2026-12-22

### Changed

- Docs: align state-reader policies and recovery with current routing,
  quota, admission, display, and lifecycle behavior, including sweep/check
  exit 1 cases and format compatibility rules.
- CLI: `check --help` now lists exit 1 for an unreadable admission store and
  states that the error reports the store's path.

### Fixed

- Dispatch refuses non-regular, non-UTF-8, or unknown `passdown.state`
  sidecars, including symlinks and torn quota values. The refusal names the
  path and explains how to recover. Nexus resume decisions share the checked
  reader and treat unreadable states as pending.
- Preserve unknown per-seat fields through locked seat-state rewrites and pruning.
  Keep admission stores as bare maps for rollback compatibility; breaking formats
  must use new filenames.
- Lifecycle manifest refusals name the full path and explain manual recovery,
  including the resume plan and halt ownership lost when moving it aside.
  Newer schema versions retain specific upgrade guidance.
- Routing-history, corrupt heavy-record, and lifecycle passdown refusals now
  include recovery steps; corrupt heavy-record errors name the full file path.
- Status reports symlinked passdown sidecars as unreadable, and quota ticks
  finish with exit 1 when an unreadable passdown sidecar holds a project.
- CLI: `queue cancel` skips damaged routing-history records and checks only the ticket project when ticket details are available; unreadable history still refuses cancellation.
- CLI: `upgrade-prep` refuses unreadable admission stores before halting;
  `tasks --reconcile` retains SEAT OUT reports when a breaker write is refused.
  Dry-run and read-only sweeps report damaged breaker state and exit 1, and
  status JSON marks unreadable seat caps with `cap_unknown: true`.
- Quota ticks now hold on unknown or empty `passdown.state` values, preserve the bytes, print the same recovery note as dispatch, and finish the tick with exit 1. An explicit `down` still replaces unknown values with `pending` and now reports the old value.
- Quota ticks keep holds on damaged or non-regular `quota-park.state`
  files, preserve the original bytes, and exit 1 after finishing the tick.
  Refusals explain recovery, and valid records retain unknown fields on rewrite.

## [0.1.70] - 2026-12-22

### Fixed

- CLI: `queue cancel` refuses cancellation when project paths or routing history cannot be read safely.
- CLI: lifecycle and quota sweeps keep projects on hold when passdown or quota park state is unreadable. Upgrade manifests retain the diagnostic in the existing failure field for rollback compatibility.
- Lifecycle: reject symlinked and other non-regular `passdown.state` files before reading; upgrade prep reports `FAILED (sidecar)` and leaves their targets untouched.
- CLI: escape untrusted names, paths and terminal controls in plain accounts, doctor, activity and check advisory output while preserving raw JSON values.
- CLI: sanitize remaining plain `check` names, paths, state diagnostics, and errors while preserving report line breaks.
- Admission now refuses unreadable or damaged breaker and seat-state stores, naming the file and explaining how to move it aside to reset. Locked writers preserve damaged bytes; board and account reports show degraded state. Sweep keeps parked Nexus state, completes other work, and exits 1 when breaker state is unreadable.
- Lifecycle manifests accept additive fields and unknown state strings within the supported schema version, allowing rollback readers to load newer manifests. Upgrade prep and resume keep projects untouched when a manifest or passdown state is unknown; newer schema versions remain refused.

## [0.1.69] - 2026-12-21

### Changed

- CI: a CI, Release, or conformance run whose only failures are jobs GitHub
  cancelled after about 15 minutes without assigning a runner (seen on
  `macos-latest`) now reruns its failed jobs automatically, up to two times,
  through the new dispatch-only `rerun-runnerless.yml` workflow. Runs with a
  real failure, a short manual or concurrency cancel, or a newer run on the
  same branch are never rerun. Fork and Dependabot pull requests are skipped
  (their token is read-only), and the rerun workflow runs only when
  dispatched on `main`, at that commit. See
  `docs/release/publishing-checklist.md`.

### Fixed

- Show unavailable project paths and unreadable capacity histories as a degraded board header with unknown worker and seat counts, without writing warnings over the watch screen.
- CI: the `runnerless-rerun` hook in CI, Release, and conformance now fires
  when a needed job fails or is cancelled. Its `if:` filter on
  `needs.*.result` evaluated false on a `main` run whose `release-tests` job
  GitHub cancelled without a runner, so no rerun was requested. The hook now
  runs after every run (about 10 s on `ubuntu-latest`) and
  `scripts/ci/rerun-runnerless.sh should-request` decides from
  `NEEDS_JSON`, logging each needed job's result. See
  `docs/release/publishing-checklist.md`.
- Dispatch: own queues on their pinned seat can start and drain queued work
  when another project's routing history is unreadable. Fleet queues,
  off-pin seats, and shared seat caps still refuse unknown fleet history.
- Dispatch and council: unreadable foreign history reports the dispatch
  context without labeling the dispatching project as the broken source.
- Refuse dispatch, queue, grant, reset, scratch, and task-correction decisions when their routing history cannot be read; report unreadable history in readiness and pane inspection output.
- Keep unavailable configured project paths in fleet and seat-cap admission checks as refusals, while preserving the on-pin own-queue exemption for foreign project failures.
- Dispatch and council refuse admission when project or fleet routing history cannot be read, including during seat waits. Lane reclaim, project rename, revise-brief loading, and result fallback also refuse unknown history. Health, Docker, and Nexus pane reports show a warning when skipping unreadable history.

## [0.1.68] - 2026-12-21

### Fixed

- CLI: a damaged `gauge-state.json` or dispatch-queue `telemetry.jsonl` no
  longer reads as an empty, healthy store. `status --json` adds
  `fleet.degraded` (`gauge_store`: `"unparseable"` / `"unreadable"`;
  `damaged_telemetry_lines`: the skipped count, or `null` when unreadable),
  absent when both are healthy. Plain `status` prints one `degraded:` line
  per damaged file naming it, and `board` shows the gauge-store line in its
  header instead of writing the warning to stderr under `--watch`.
- CLI: plain `status` sanitizes terminal controls in every untrusted field
  (project and seat names, the history error, borrowed Critic tasks, the
  GitHub label with its error or target, the retry stamp, the queue line,
  and project halt lines), showing embedded field newlines as visible `\n`
  escapes. `status --json` is unchanged.
- CLI: a `routing.log` that is not valid UTF-8 now reads as unknown mail
  (`status --json` `unread_mail: null`, board MAIL `mail unreadable`) instead
  of an empty inbox when the project has no mail cursor.
- CLI: Fleet worker counts and dispatch capacity checks now build worker and
  Nexus name indexes once per count, avoiding a full configuration scan for
  each live agent name or pane ID.
- Notify outbox rewrites preserve unknown fields from newer writers, including
  nested values, while keeping the existing format for records without extras.

## [0.1.67] - 2026-12-21

### Fixed

- Board: a terminal narrower than 10 columns or shorter than 3 rows now
  renders a single `terminal too small` line (clipped to the width, so empty
  at width 0) instead of border fragments, and the account, status and
  column renderers emit nothing at width 0. `board --watch` requests a fresh
  render immediately on resize and never repaints the old-size frame.
- Board and `workers`: large fleets no longer pay per-task scans of the live
  agent list or per-agent rescans of configured worker and Nexus names.
- CLI: an unreadable `routing.log` no longer reads as an empty history in
  `sweep`, `status` or dispatch's routing lookups. `sweep` prints
  `<project>: degraded: routing history unreadable: <path>: <reason>;
  reconcile skipped` for that project, skips its pass, keeps its queued
  tickets waiting, and sweeps the rest of the fleet. `status --json` gives
  the project an `error` string naming `.multiverse/routing.log` and nulls
  its history fields (`lanes`, `owed_replies`, `unread_mail`, `p1_open`,
  `seat_lanes`, `borrowed_critics`, `degraded.damaged_routing_lines`,
  `fleet.own_queues[].used`). Plain `status` prints it as a `degraded:`
  line. `--reviewing` lane resolution, the Critic author-vendor exclusion,
  and the reviewer budget refuse instead of reading the task as never
  dispatched.
- State: the routing-history check opens `routing.log` once with
  `O_NOFOLLOW` (non-blocking, so a FIFO cannot stall it), `fstat`s that
  descriptor, and reads the same descriptor. A path swapped in after the
  check is never followed.
- CLI: `sweep` reads Herdr's `agent list` through the strict listing parser
  that `board`, `status` and dispatch already use. A malformed reply (no
  `result.agents` array, or a record that is not an object or has no
  string `pane_id`) is a failed listing, not an empty roster. That tick
  makes no reconcile or queue-drain decision. It prints the reason on
  stderr and `queue: N waiting; drain skipped (herdr listing unavailable)`
  when tickets wait, and the next tick retries.
- Sweep and status now share one checked routing-history snapshot per project
  across task, mail, placement and degraded-state reads. Cleanup refuses
  symlink and FIFO history, unreadable dispatch lookups exit 1, and status
  emits `degraded.damaged_routing_lines: null` even without a retry marker.
- Sweep dry runs reuse their checked task and backlog snapshots even when
  reconciliation reports would-be writes, so a later log replacement
  cannot redirect backlog reads or block the preview on a FIFO.
- Plugin scripts: while the test guard `MV_TEST_FORBID_REAL_HERDR` is set,
  `scripts/open-dashboard.sh` refuses (exit 3) to fall back to a bare `herdr`
  on PATH, and the rehearsal scripts refuse a caller-supplied fake Herdr that
  does not resolve inside the checkout. A real install still finds Herdr
  through `HERDR_BIN_PATH` or PATH as before.
- `scripts/rehearsal/live_smoke.sh` now requires `MV_LIVE_SMOKE=1` plus
  `--confirm-real-herdr`, refuses under the test guard, and gives the seat a
  throwaway Claude config dir unless `--real-claude-config` is passed.
- Cutover and parity rehearsals keep a configured project path containing
  spaces as one project instead of splitting it; the parity scripts no longer
  rely on BSD-only `sed -i ''`, and no longer hide a failed report helper or
  setup step behind a pipeline.
- `scripts/reconcile-event.sh` serializes its per-task debounce stamp with an
  atomic lock, so concurrent events for one task reconcile once.
- Board: the scope header and message lines (such as `no active projects`)
  are now clipped to the terminal width like the rest of the board, each
  line of a multi-line header separately. Below 10 columns or 3 rows the
  board prints only the single `terminal too small` line, with no header
  above it.
- Heavy queue readers accept unknown fields in holder, ticket, and grant
  records so additive fields do not break binaries sharing a schema version.
  Unsupported ticket and holder schema versions and invalid known fields
  remain errors; readers leave foreign record contents unchanged.
- CLI: sanitize terminal controls in board messages and plain workers and tasks
  output, showing embedded field newlines as visible `\n` escapes while keeping
  ordinary output and JSON unchanged.

## [0.1.66] - 2026-12-21

### Fixed

- State: damaged singleton and queue-state files now follow a documented
  policy (`docs/architecture.md`, "Damaged-state reader policy"). Dispatch and
  heavy tickets, and heavy holders, still fail closed, but every error now
  names the file. A symlinked, directory, or unreadable dispatch ticket is
  refused instead of being followed or reported without a path. The gauge
  store and queue telemetry fail open, with a warning that names the file
  (telemetry also gives the skipped line numbers). The notification outbox
  copies damaged bytes aside before a rewrite, never dropping them. Mail
  event readers name each skipped line.
- State: an unterminated checksummed v1 routing record or complete telemetry
  JSON object is completed with a newline by the next append. Unterminated
  legacy routing and mail-event TSV tails are always quarantined because
  checksum-free prefixes cannot prove completeness. Quarantine publishes
  exact bytes atomically without replacement, syncs the sidecar and parent
  directory, then truncates and syncs the source. Publication failures leave
  the source unchanged.
- State: routing-log readers read a CRLF line as its LF equivalent. They skip
  a record from a newer schema (`v=2` and above) instead of treating it as
  fatal, and its sequence number is never reused. Index caches from the
  earlier CRLF parser are rebuilt before allocating another sequence.
- CLI: an unreadable `routing.log` (a directory, a symlink, mode 000) no
  longer reads as an empty history. `tasks`, `tasks --reconcile`,
  `backlog list` and backlog item lookup exit 1 naming the file. `tasks --reconcile`
  continues healthy projects during a fleet reconcile, skips unreadable
  projects and their queued starts, and exits 1 at the end. `board`
  shows a "routing history unreadable ... reconcile skipped" header line and
  skips reconcile for that project. `tasks` and `backlog list` name each
  skipped routing line on stderr, and the board counts newer-schema lines
  apart from damaged ones. Writers refuse a symlinked `routing.log`.
- Project rename now refuses malformed Herdr listing records with a diagnostic; Council capacity treats malformed records as unknown so capped seats cannot be under-counted. Both use the shared strict listing parser in `mv-herdr`.

## [0.1.65] - 2026-12-21

### Added

- Heavy: holder records now name their admission (`project`, `task_id`,
  `role`, `label`, wrapper `pid`, the wrapped command's `pgid`, and `cwd`),
  so an orphaned slot can be traced to its owner. `heavy status` text and
  JSON list each orphan under `orphans[]` with that attribution and a
  read-only `kill(-pgid, 0)` liveness probe; `status --json`'s
  `fleet.heavy_slots` adds the same `orphans[]` without pid, cwd or path.
  Older records with only `request_id` and `admitted_at` still read. The
  plugin still never signals an orphan; `docs/configuration.md` ("Slot
  lifetime") says how an operator finds and stops one.

### Fixed

- Config migration now renames retired role keys in inline tables and dotted
  keys, including project and roster chains, role settings, and account
  `roles_allowed` values, while preserving spacing, comments, and key order.

## [0.1.64] - 2026-12-21

### Changed

- CLI: `backlog add` and `backlog ask` now reject retired role names on
  write, printing an error such as `role: retired role "fixer"; use "builder" instead`
  to stderr and exiting with code 1. The error names the replacement role;
  reading old records is unchanged and still accepts retired role names.

### Fixed

- CLI: `board`, `status`, `workers` and queue-drain placement now reject a
  malformed Herdr `agent list`/`pane list` reply instead of reading it as an
  empty roster. A missing or non-array `agents`/`panes`, a record without a
  string `pane_id`, or (where the caller reads it) a record without a string
  `cwd` makes the board show "herdr unavailable" and skip reconciliation,
  `workers` show unknown counts, and a queued ticket stay queued as
  `placement-unknown` with the defect named on stderr, rather than opening a
  new workspace. Only an explicit empty array counts as no agents.
- CLI: `config migrate --backup` preflights changed config and roster files
  and backup paths, checks live identities and bytes under per-file locks,
  preserves modes, and attempts rollback after reported write errors,
  including errors after publication. Uncertain or failed restores retain
  recovery backups. Interruption between files can leave a partial migration;
  recovery from per-file backups is documented in `docs/configuration.md`.
- Config writers: `add`, `new`, `config migrate`, `onboard`'s merge, and
  `projects rename` share CRLF preservation and refuse mixed CRLF/LF input
  with exit code 3. Missing migration `--backup` keeps exit code 1 precedence.
  Migration preserves config and roster symlinks, including targets outside
  their named directory, requires regular targets owned by the current Unix
  user, and refuses duplicate canonical targets in a run.
- State: the fleet sweep lock no longer follows a symlink at
  `<state_dir>/sweep.lock`. It now opens through `mv_core::lock`'s opener,
  which refuses a symlink with `O_NOFOLLOW` (`ELOOP`) and fchmods the
  descriptor to 0600, so acquiring the lock can no longer truncate and
  overwrite the file a symlink points to.

## [0.1.63] - 2026-12-21

### Changed

- Prompts: the Builder and Scout role prompts now say where to put the fake
  Herdr binary for `HERDR_BIN_PATH` — inside the lane's own worktree (e.g.
  `"$PWD/target/fake-herdr/herdr"`, git-ignored), never under `/tmp` or
  another shared directory — and that `multiverse heavy run` itself does not
  reach Herdr and needs no fake.

### Fixed

- Dispatch: a plain `dispatch` that fails before its routing-log record
  rolls back its task directory and fresh writer lane, branch and base ref.
  Lane cleanup exempts only this attempt's exact, unchanged brief, input
  copies, cited-result copies and generated lane ignore marker. Any other
  tracked, staged, untracked or ignored file, including other `.multiverse/`
  state, keeps the lane with a warning. Commits, live panes, failed Git checks
  and unavailable pane listings also keep the lane. An unreadable routing log
  keeps all artifacts, including queued readers' and adopted lanes' task
  and input directories before or after a failed start, and retains the
  queue ticket with a reason. Recorded failed starts remain unchanged.
  Queue drain uses the same lane
  checks and retains earlier lanes whose files it cannot prove it owns.

## [0.1.62] - 2026-12-20

### Changed

- Docs: describe lane guard cleanup during worktree prune/archive and
  unrecorded dispatch cleanup, and list the Rust-only `heavy suite-service`
  install, uninstall and status commands in the parity inventory.

### Removed

- CLI: removed the unusable `heavy suite-serve --task` option. The installed
  host job scans all registered lanes and keeps its fairness cursor.

### Fixed

- Dispatch: restore the lane service-manager guard PATH prefix after zsh and
  noninteractive bash startup, including login shells, while chaining user
  startup files. Noninteractive `sh -lc` remains a documented gap.
- Lane guards preserve zsh logout hooks and correct macOS history defaults to
  the user's startup directory. Startup file permissions are explicit, and shell
  tests check guard priority after both profile and interactive startup.
- Lane guard regression tests verify that `systemctl --system show` reaches
  the recorder with its system scope unchanged.
- Release orchestration no longer schedules the retired export check, and
  architecture documentation no longer lists the retired release sync script
  in the fleet shutdown behavior.

## [0.1.61] - 2026-12-20

### Added

- CLI: `heavy suite-service install|uninstall|status` prints, installs or
  removes the fixed host job that runs `heavy suite-serve` every 60 seconds:
  a LaunchAgent plist under `~/Library/LaunchAgents` (macOS) or a user
  service and timer under `~/.config/systemd/user` (Linux). Nothing is written
  or loaded without `--yes`, and uninstall removes only generated files.
  `suite-serve` now also requires the service manager to report its own
  canonical executable, exact `--config … heavy suite-serve` argv and the
  operator's definition file (not a submitted job, lane plist or transient
  unit), and parses only the job's top-level `launchctl print` fields.
  `sweep --tick` and `tasks --reconcile` print the start command for a suite
  request left unclaimed for 90 seconds.
- Dispatch: lanes now get accidental-call protection for service-manager
  mistakes. Each launch writes POSIX sh wrappers for `launchctl`, `systemctl`
  and `launchd` under fleet state's `lane-guard/<project-key>/tasks/<task>/guard-bin/`
  and puts that directory first on the pane's `PATH`. Descriptor-relative,
  no-follow creation and inode checks refuse symlinks and directory swaps.
  Read-only queries reaching the wrappers pass through; state-changing,
  unknown or malformed calls reaching them exit 126. Claude rules deny both
  exact and argument-taking mutation pairs and the covered absolute binaries
  outright, including option-before-verb calls. The Grok list carries the
  same rules but is not yet supplied by dispatch. Codex gets no extra
  exec-policy rule. PATH reassignment, `env -i`, rc files, command wrappers,
  editing wrappers from unsandboxed same-user lanes and direct absolute calls
  for vendors without active deny rules can bypass this protection. See
  `docs/configuration.md#lane-service-manager-guard` for limits and retained
  fleet-state guard directories.

### Changed

- Docs: clarified that GitHub freshness `source_tag` is an opt-in
  compatibility mode for projects with separate source and GitHub histories;
  this repository releases by pushing `main` and version tags directly.
- CLI: `heavy suite` help now says the feature is off by default and opt-in
  only through a project's `heavy.suites` entry.
- Enable weekly Dependabot updates for the Cargo workspace, history runner,
  and GitHub Actions, grouping minor and patch updates per update entry with
  a limit of five open PRs. Keep CI, conformance, and release on GitHub-hosted runners.

### Removed

- Release: removed the retired public-clone export scripts and regression
  suite from hosted CI and the signed local gate. Releases push `main` and
  an annotated version tag directly to GitHub.

### Fixed

- CLI: suite-service definitions override dyld injection inputs on macOS and
  unset Linux loader controls before exec. Manager mutations reject arguments
  outside the fixed job allow-list before spawning.
- CLI: suite-service replacement and removal require an exact versioned header,
  an intact body checksum and the fixed job identity. Embedded markers, edited
  definitions and older unversioned files require operator migration.
- CLI: `heavy suite` now works from a sandboxed Codex lane. On macOS the
  caller check reads the process chain with the fixed `lsof` helper instead
  of `/bin/ps`, which the Codex seatbelt denies. The lane broker files a
  request in its own worktree, and the new one-shot `heavy suite-serve`
  runs it from outside the sandbox. The operator or Nexus runs that command;
  it re-validates the lane as a registered worktree, runs only the
  registered script through the remote queue, and returns sanitized output
  and the exit code to the lane. Still off unless a project has a
  `heavy.suites` entry.
- Dispatch and lane cleanup resolve the trusted fleet state directory before
  accessing lane guards, allowing symlinked state ancestors such as macOS
  temporary directories while still refusing symlinks at or below `lane-guard`.
- Workers report no GitHub target for projects outside a Git work tree when
  no GitHub table is configured. Doctor treats the home hub's missing Git
  repository as informational, while other non-repository projects still fail.
- Heavy suite: the supervisor's launchd identity check now requires
  `launchctl print` to describe the fixed `com.multiverse.heavy-suite-serve`
  job in a per-user `gui/<uid>` domain; output for any other label no longer
  matches, even when its program, argv and plist path do.
- Worktree prune and unrecorded dispatch cleanup remove the deleted lane’s fleet-state guard directory, preserve sibling guards, and warn on unsafe paths without failing prune.
- Dispatch: Grok seats now receive the Grok never list as repeated
  `--deny` rules on both launch routes, covering `git push`, `sudo`,
  `herdr`, `~/.ssh` and the state-changing service-manager calls.
  Grok readers also get `Bash(rm *)` and the project worktrees `Edit` deny.
  Before this fix, only the lane `PATH` guard applied to Grok lanes.
- CLI: status and dispatch capacity checks ignore a lane's own `.multiverse/`
  state when deciding whether a done writing lane has uncommitted work.

### Security

- CLI: sanitize all registered-suite output and result diagnostics, rotate supervisor selection using trusted fleet state, isolate lane publication failures, and refuse worker ancestry before supervisor config access.
- CLI: registered suite supervisors now require the fixed service-manager job's
  main PID; terminals and caller-set host markers grant no access. Failed result
  publication removes planted exit entries before unlocking, and brokers stop
  waiting on held claims after a bounded completion deadline.
- CLI: registered heavy suites replace planted result entries without hard
  links and wait for the supervisor lock before accepting completion. Supervisors
  require a terminal or a marked host service-manager job, redact probe IPs and
  bounded output, and recover from corrupt selection cursors.

## [0.1.60] - 2026-12-19

### Changed

- Releases now push this repository's `main` and annotated tags directly to
  GitHub through the cutover ancestry, gitleaks, and optional project gate
  hook. The separate public export flow is retired; its scripts remain for
  legacy CI and signed-gate regressions.

### Fixed

- CLI: the dispatch-queue drain's `dropped` and `still queued` lines now
  name each ticket's project (`queue: still queued <task> for <project>
  (<reason>)`), as `started` lines already did. The drain is fleet-wide, so
  a reason such as "project already has 2 agent(s) running" used to read as
  being about the project `tasks --reconcile` ran in. A reconcile scoped to
  one or more projects now folds other projects' still-queued tickets into
  one ``queue: N tickets for other projects still queued (see `multiverse
  queue`)`` line; `sweep` and the hub's widened reconcile still list every
  ticket.

## [0.1.59] - 2026-12-19

### Fixed

- CLI: `worktrees --prune` leads with the kept reason for refused lanes,
  so a clean lane with a live occupant no longer says it holds nothing.
- CLI: Doctor checks Herdr version and Multiverse plugin config-dir separately,
  with a plugin-registration fix when only config-dir fails.
- CLI: a done Builder or Artisan lane is no longer held unrecorded forever
  by its own `.multiverse/` audit files (brief, result, status) in a project
  whose `.gitignore` lacks `.multiverse/`. `tasks --reconcile`, the `tasks`
  note, sweep's reconcile leg and the board's dirty-lane detail now skip
  `.multiverse` and everything under it, the same exemption the merge gate
  already gives it; a modified tracked file or an untracked file elsewhere
  still blocks and is still named.
- CLI: `tasks` no longer tells an unrecorded `done` lane whose pane is gone
  that `--reconcile` "leaves it alone until the pane settles" — a gone pane
  never settles, and `--reconcile` never waited on it. A clean lane's note
  now says `--reconcile` records it; a writing-role lane with uncommitted
  changes names them (counts and up to three paths) and says to commit or
  remove them first, the one reason `--reconcile` refuses it.
- CLI: `tasks`' note for an unrecorded task and `tasks --reconcile`'s own
  gate now come from one function (`mv_state::tasks::tasks_reconcile_skip`),
  so the note says "`--reconcile` records it" only for a task the write leg
  will record. A task dispatched `--into` another task's lane is gated on its
  own status file and pane and its owner's worktree, and is recorded once
  that lane is clean.
- CLI: `tasks --reconcile` now prints `degraded: routing append failed; N
  outcomes not recorded (<ids>); retry pending` when its batched routing-log
  write fails, in sweep's wording, instead of only warning on stderr.
- CLI: `multiverse queue` labels its skip column `LAST SKIP`. The reason is
  the last one a drain round recorded for that ticket, and `queue list` never
  re-probes it, so after capacity changes the old header presented a stale
  "workers full" or "fairness" as the current blocker. `--json` keeps its
  `skip_reason` field unchanged.
- CLI: a local `heavy run` that times out after its slot was admitted, while
  only the `[heavy] host_lock` was held, now says "timed out after … waiting
  for the host lock" instead of blaming the local slot. The exit code is
  unchanged.

## [0.1.58] - 2026-12-19

### Changed

- Docs: cover CI scale budgets, the platform-gated test inventory, and real
  macOS release verification in the contributor and publishing guides;
  clarify compiler pinning for nested test builds and branch reclaim in
  the same prune pass that records a merged lane's result.

### Fixed

- Board: the MAIL card labels a project with no live Nexus pane
  `offline (no live Nexus)` instead of the retired
  `offline (no live orchestrator)`. Three more user-visible strings drop
  retired role names: the `sweep` note `critic over timeout: ...`
  (was `reviewer over timeout`), the dispatch skip reason
  `below critic's quota floor of N%` (was `below reviewer's ...`), and
  the Critic brief's "The nexus has already run the mutations ..." line
  (was "The orchestrator ...").
- State: rebuilding the routing-log sidecar index does less work per entry.
  Entries are written by a fixed-shape JSON writer into one output buffer
  sized up front, rather than through the serde serializer into a buffer
  that keeps regrowing, and the log is read into a buffer sized from its
  `fstat`. Index bytes are unchanged (golden fixture and a serde_json
  equivalence test pin them), and every fsync and the atomic replace stay.
- Briefs: every dispatched brief and result template now names its reader
  "the Nexus" instead of the retired role name "the orchestrator" (the
  commit-trailer sentence and the Findings / What I did not cover hints).
  The conformance prose translator now rewrites the oracle's wording in
  those sentences to the same capitalised "Nexus" instead of exempting them.

## [0.1.57] - 2026-12-19

### Added

- CI: Linux and macOS test summaries now name tests excluded by `target_os`
  gates, with counts and source locations. A checked source inventory and
  parser tests require deliberate updates when platform gates change.
- Tests: `MV_REQUIRE_CAPABILITIES` (a comma list of `process-inspection`,
  `non-utf8-names`, or `all`) turns a capability skip in the shared Rust
  test helpers into a panic, and a conformance `SKIP` into `FAIL`. CI sets
  it (`all` on ubuntu and the conformance replay, `process-inspection` on
  darwin), and the Nexus verify run should export it.

### Changed

- CI now runs the state history scale budgets in a dedicated release job and
  fails if required scale coverage is disabled.
- Release scale measurements now include history size and budget safety factor, and captured budget failures list every exceeded operation across both sizes. Budget values are unchanged.

### Fixed

- Tests: the mv-cli test support's nested `fake-herdr` build now sets
  `RUSTC` to the rustc beside `env!("CARGO")`. Previously, a test binary
  started without `RUSTUP_TOOLCHAIN` (for example, run directly) compiled
  registry crates with the rustup default toolchain and workspace crates
  with the pinned one. That poisoned the build-dir with E0514 for every
  later build, so every Sandbox CLI test failed.
- State: the routing-log sidecar index's append fast path no longer reads the
  whole `routing.log` on every append. It reads the 4 KiB fingerprint head
  and the bytes from the old 4 KiB tail sample to EOF, and falls back to the
  existing full read and rebuild whenever the log is not a clean extension
  (shrunk, replaced, a non-newline boundary, or a corrupt or mismatched
  cache). Index bytes, fingerprints and recovery outcomes are unchanged.
- Board watch tests prove quit completes before a blocked render is released and
  check terminal restoration with generous hang guards to tolerate host load.
- Tests: `heavy_suite` retries a spawn that fails with `ExecutableFileBusy`
  (Linux ETXTBSY) after copying or writing an executable, so parallel
  threads no longer flake when another fork inherits the copy's write fd.
- State: `worktrees --prune` reclaims the branch of a merged lane whose only
  outcome was its terminal status file, in the same pass that records that
  outcome. Since the prune pass began sharing one routing-log read, the
  lane was removed and its result recorded, but the branch was kept with
  "no recorded outcome for <task>", unlike what `--prune --dry-run`
  predicted. The pass now also sees an assessment outcome recorded earlier
  in the same pass when it decides whether a later lane may be archived.
- `worktrees --prune` real removal no longer decodes the whole routing log
  again after every outcome it records. When the log has only grown since
  the last read (same file, a complete last line, and unchanged 4 KiB
  head and tail samples), only the appended bytes are read and decoded. A
  truncation, rotation, replacement, same-size rewrite or torn tail still
  decodes the whole log. The Herdr observer now reads through the prune
  pass's shared memo instead of keeping a second one, so a pass decodes
  the log once. A new scale workload, `worktree_prune_recording_removal`,
  measures removal that has to record outcomes. Prune decisions, outputs,
  refusal texts and on-disk records are unchanged.
- `worktrees --prune` (dry-run included) no longer rescans the whole routing
  log several times per lane. One prune now decodes the log's task records,
  and the raw dispatch and pane lines it checks, once for the whole call.
  It decodes the raw lines again only after the log changes. This makes the
  status and archive-candidate scans linear in history size instead of
  O(lanes × log lines). Prune decisions, outputs and refusal texts are
  unchanged.
- Tests: mv-engine's in-crate `fake_binary()` helpers (in `runner` and
  `council`) now set `RUSTC` for their nested `fake-herdr` build to the
  rustc beside `env!("CARGO")`, as the mv-cli test support does. A test
  binary started without `RUSTUP_TOOLCHAIN` (for example, run directly)
  previously compiled registry crates with the rustup default toolchain,
  which poisoned the build-dir with E0514 for every later build.
- Tests: `heavy_suite` no longer trips its hang guard under load in the
  remote-queue FIFO test. Waiters that must stay queued now use a 30m
  `default_wait`, so a slow spawn can't let them expire mid-observation;
  default-wait expiry is checked on its own with a 1 s wait, and the
  per-project cap refusal is asserted by its message, not just exit 1.
- Release tests: the real source-build test now copies `config.example.toml`, which the
  CLI embeds, so the macOS release-tests CI job can build from source.
- `worktrees --prune` real removal and the orphan-branch sweep no longer
  rescan history once per lane or orphan. Recording a removed lane's
  outcome reads the pass's shared ledger instead of re-parsing every task
  record per occupant. After each removal, only the removed lane's own
  task names are re-resolved instead of re-walking every task directory.
  The orphan sweep answers every orphan's outcome and archive-authority
  checks from one ledger and one candidate listing. A new scale workload,
  `worktree_prune_orphans`, measures the sweep. Prune decisions, outputs,
  refusal texts and on-disk records are unchanged.
- State: the routing-log index rebuild and full scans no longer build a map of
  every field on every line, validate UTF-8 twice, or serialize each index
  entry into its own buffer. The index bytes are unchanged and pinned by a
  golden fixture. This gives `index_rebuild` headroom under its 2 s scale
  budget at 500k lines.
- Tests: Gate the lifecycle later-write test on two empty polls instead of a
  scheduler delay, and assert that polling observes the subsequent write.

## [0.1.56] - 2026-12-19

### Added

- CLI: `[heavy] remote_max_runtime` (same duration grammar as `default_wait`,
  unset/`off` by default) bounds an admitted remote `heavy run`. Past the
  bound the wrapper sends TERM to the process group it started, then KILL
  after a 5s grace, exits 1, and names the bound and elapsed time so a waiter
  can take the released slot. `[heavy] remote_probe = true` (default false)
  checks reachability before enqueueing: `ssh -G <alias>` prints SSH config
  without connecting, then a 3s TCP connect to the resolved host:port.
  Failure exits 1 with `build_host <alias> unreachable (<host>:<port>:
  <error>)` and takes no slot. `heavy status` shows each remote holder's age
  against the bound when it is set, and marks holders over it. Unset
  settings leave existing remote runs unchanged. The wrapper still does not
  open an SSH session.
- CLI: `[heavy] local_min_free` (a size such as `"20G"`, unset/`off` by
  default) holds local `heavy run` admission while the working directory's
  volume has less unprivileged free space than the floor, without taking a
  slot. Waiters keep their FIFO position and start once space returns;
  wait-timeout names the free space, the floor, and the measured path.
  Remote runs are unchanged. `heavy status` shows the floor and current
  free space when the setting is set.
- CLI: `dispatch` makes cited task results readable in the lane. When the
  goal names task ids of the same project, each cited task's `result.md`
  (main checkout first, then lane worktrees) is copied at actual launch to
  `.multiverse/tasks/<new-id>/cited/<cited-id>.result.md`, mode 0400, and
  listed in a new `Cited task results (read-only copies)` brief section that
  also names missing, truncated (over 256 KiB), skipped (past 8 files), and
  refused (resolving outside the project) ids. `--dry-run` previews the
  copies without writing them; queued and `--into` launches copy at launch.

### Changed

- Agent guidance: targeted Rust checks now include rustdoc with warnings denied
  for every touched crate, under the existing build resource caps.
- Config: document every `[heavy]` option in the commented example table,
  including free-space admission, remote runtime, and reachability checks.
- CI now builds and tests real macOS release archives and source fallback
  installation in a dedicated job, reports target coverage and skipped
  tests in its summary, and fails if any selected release test is skipped.
- Tests: `heavy_suite` integration fixtures can run from a private 0700 root
  named by `MV_HEAVY_SUITE_FIXTURE_ROOT`, so they pass the unchanged
  production broker location checks instead of silently skipping on shared
  build trees. `MV_REQUIRE_HEAVY_SUITE_INTEGRATION=1` turns any skip into a
  failure that names the reason. Each test prints a
  `heavy-suite integration: ran|skipped` line. CI's Linux test job runs in
  that required mode.
- Tests: visibly skip the remaining mv-state process-inspection and non-UTF-8
  filename tests when their required capability is unavailable. Unexpected
  filename-probe errors still fail, and probe temporary directories are cleaned up.

### Fixed

- Mail events and dispatch queue telemetry now recover torn tails into private sidecars before appending and roll back failed writes or syncs. Mail event appends take `events.lock` so recovery and rollback cannot truncate another writer’s records.
- CLI: `sweep --tick` now recovers a labelled Nexus pane with no listed
  agent, using the shared workspace and ambiguity checks. Recovery shares
  one scoped pane query per project; named Nexus lookups add no calls,
  and dry runs never rename or send.
- Accounts, dispatch, council, check and board account cards share routed worker
  cap counts, including startup grace and excluding Nexus and hand-started panes.
  Counts above the cap explicitly report that the cap is below the current count
  and new dispatch is refused, without inferring an unrecorded cause.
- CLI: `sweep`, `board` and `status` now label degraded state per project
  instead of showing an incomplete view as healthy. A sweep without a Herdr
  listing prints `degraded: herdr listing unavailable; reconcile skipped`.
  A failed routing-log append prints `degraded: routing append failed; N
  outcomes not recorded (<ids>); retry pending`, no longer counts those
  tasks as `recorded`, and writes
  `$HERDR_PLUGIN_STATE_DIR/routing-retry/<project>.json`. The next clean
  sweep records them and clears the marker. `board` adds header lines for
  a pending retry, its own failed reconcile append, and
  `N damaged routing lines skipped`. `status --json` adds
  `projects[].degraded` only when one of these applies, and plain `status`
  prints a matching `degraded:` line. Healthy output and exit codes are
  unchanged.
- State: routing-log appends roll back a failed write or sync to the
  pre-batch offset, and recover an existing torn tail by copying the
  fragment to `routing.log.torn-<unix-ts>` (mode 0600) before truncating
  so later appends can continue. If the sidecar cannot be written, the
  append is still refused and the log is left unchanged.
- Worker launch now refuses a missing, unreadable, or unsuccessfully sourced
  `lane_env_file` snapshot and reports an error in the pane before starting
  the agent. Launch text without a lane environment file is unchanged.
- Dispatch: a worker launch now sources a private per-launch snapshot of the
  exact `lane_env_file` bytes it validated, not the live file. The snapshot
  is 0600, created with `O_EXCL | O_NOFOLLOW` in a 0700 `lane-env/` directory
  under the fleet state dir. It is removed once the agent has started or the
  attempt fails, and stale leftovers are swept after an hour. Replacing the
  file after validation can no longer inject unvalidated content into a
  lane, including queued and `--into` launches. An unsafe snapshot directory
  refuses with exit 3 instead of falling back to the live path.
- Sweep reports failed auto-supersede and lease-expiry routing appends as
  degraded, names the records that were not written, and leaves a retry marker
  until a clean sweep records them. Failed writes no longer print superseded
  or expired success notes.
- CLI: `heavy suite` honours `[heavy] remote_probe` and `remote_max_runtime`
  with the same semantics, messages and exit codes as `heavy run --pool
  remote`. When `remote_probe` is true, the broker probes before enqueueing
  and refuses an unreachable host with exit 1 without taking a slot. When
  `remote_max_runtime` is set, an admitted suite past the bound is sent TERM,
  then KILL after a 5s grace, exits 1 naming the bound, and releases the
  slot so a waiter can be admitted. `heavy status` shows a suite holder's
  age against the bound. Unset settings leave existing suite behaviour
  unchanged.
- Tests: `heavy_suite` fixtures no longer depend on the host umask. The
  fixture tempdir and the broker-checked directories it creates (Codex rule
  directories, extra project, lane and shared-build roots) now get explicit
  0700 modes, so required mode passes under `umask 002` as well as `022`.

## [0.1.55] - 2026-12-18

### Added

- Dispatch: projects can set `lane_env_file` to a private environment file for
  worker lanes, including re-dispatch and queued launches. Validation refuses
  unsafe files before dispatch creates artifacts; launch previews and records
  contain only the path. `check` reports the path and key count or an error.

### Changed

- Docker recipes now use fleet-standard names, project owner and separate task
  labels, purpose and lifetime labels, and cleanup filtered by both owner and
  task. Reports accept current and legacy ownership, retain project-level temp
  attribution, recognize legacy `mvt-*` temps, and advise on missing purpose,
  missing or malformed lifetime, and workloads over lifetime without removals.
- Tests and the conformance harness skip process-inspection cases with an
  explicit `SKIP` when this process cannot run the system `ps` for its own
  pid, and count those skips separately. Production process-inspection
  guards still fail closed. Hosts where `ps` works keep the same harness
  summary line.

### Fixed

- CLI: `sweep --tick`, activity nudges, grant notices, reseeding, and lifecycle
  prompts recover an unnamed Nexus from its project claim or pane label,
  restore its current agent name, and refuse ambiguous or foreign panes.
  A labelled pane with no listed agent is still addressed by pane id.
  Sweep reports renames and previews them without writes under `--dry-run`.
- CLI: `down` on a strict subset of projects now writes project halt records
  without changing the fleet halt. Dispatch, Council, queued launches and
  sweep ticks respect those records; `up P` clears only P's down halt.
  Halt status, status JSON and the board list halted projects.
- Tests: the `mv-board` watch terminal-cleanup PTY regression now reads the
  restored terminal modes through the PTY master, so it runs on macOS, where
  the child session leader's exit revokes the old slave descriptor.
- `worktrees --prune` now honours the project's `[lane_setup] regenerable` list,
  matching merge and prune previews while retaining other ignored files.

## [0.1.54] - 2026-12-17

### Added

- Nexus sessions now carry a random project claim token. New launches retire old
  sessions, guarded writes refuse stale tokens with exit 2, reseed preserves the
  token, and successful stop/down closes remove only their captured claim.
- Activity mail records Nexus sender verification and shows it in inbox, show,
  replay and JSON output. Dispatch and Council panes unset Nexus tokens; scratch
  and board panes override them with an empty creation environment value.
- Nexus tokens now travel through the creation environment without appearing in
  typed launch text. Unverified activity keeps its legacy record bytes, and
  stop/down avoids creating start locks in projects without claims.

### Changed

- Nexus seeds accept timed verbatim human quotes only from verified, unrelayed
  hub messages, preserve seat gates, require honest source attribution, and
  route project questions to the human through the hub's pane.

### Fixed

- Prompt delivery now distinguishes a clear input box from an unreadable one.
  A new collapsed paste gets at most one guarded Enter; an existing placeholder
  or unreadable idle input refuses confirmation. Working agents with unreadable
  input keep polling and confirm at the end of the budget. Sweep leaves unknown
  placeholders alone.

## [0.1.53] - 2026-12-17

### Added

- Add opt-in `heavy suite` for registered main-checkout remote suites, with
  strict broker argv, no-follow file validation, an isolated child environment,
  and existing remote FIFO admission. Operators preview and explicitly install
  a validated Codex rule with `heavy suite-rule --install --yes`; dispatch only
  reads that rule and tells lanes when their suite remains owed.
- Bind suite queue state to explicit `[heavy] suite_state_dir`, execute opened
  scripts with an allowed fixed shell on macOS and Linux, replace generated
  Codex rules after upgrades, reject lane-writable broker/config paths, cap
  output across its final line, and reap the child group on broker errors.

### Fixed

- Heavy suite: allow standalone config files in the fleet state directory while
  refusing bindings under its heavy queue, recheck the full caller process chain,
  accept macOS command paths with spaces, and allow five seconds for error cleanup.
- Dispatch names `.multiverse/roster.toml` when it overrides a role's
  `config.toml` chain, in the card, routing reason, and exhausted-chain refusal.
  Explicit `--prefer` seats outside the effective chain now refuse with exit 2
  before launch or queue admission; fleet preferences and seat pins keep their
  existing behavior.
- Release exports retain private, complete stdout/stderr logs outside the export
  directory and repeat failed checks in the final summary, including during
  public sync and remote verification.
- Worker rendering tests use isolated temporary project paths instead of fixed
  `/tmp/a`, `/tmp/b`, and `/tmp/hub` paths.

### Security

- Bind registered heavy-suite admission to the calling Codex session's lane,
  reject broker/config bindings in lane-writable locations, and detect loader
  environment variables. Restrict shell options, strip Unicode format controls,
  allow bounded TERM cleanup on internal errors, and document safe local script
  inputs, review requirements and timeout handling.

## [0.1.52] - 2026-12-17

### Security

- Heavy-job queue operations now use verified directory descriptors and
  refuse symlinked directories and symlinked, hard-linked, or non-regular
  files, preventing hostile queue entries from redirecting filesystem access
  outside the queue. FIFO order, capacity rules, grants, and inherited slot
  locks keep their existing formats and behavior.
- Queue file validation also verifies the opened inode against its directory
  entry before chmod, locks, or writes, while tolerating concurrent removal
  and replacement. Queue records are limited to 64 KiB, ticket publication
  preserves existing names, and unrelated pool or grant directories no longer
  block operations. Every binary sharing a host queue must be upgraded for
  the filesystem hardening to protect that host.

## [0.1.51] - 2026-12-17

### Fixed

- The plugin board pane now prints once and leaves an interactive shell prompt,
  including after report failures, without leaking managed-action exports.
- Explicit `board --watch` responds to q, Esc and Ctrl-C during blocked refreshes
  and restores terminal modes, the primary screen and the cursor on termination
  signals before exiting with status 128 plus the signal number.

## [0.1.50] - 2026-12-12

### Changed

- Status, workers and board: the GitHub freshness line now names which side
  is behind. A mirror reads `GitHub 3 commits behind local (unpushed;
  origin/main, pushed 1d ago)` instead of `3 behind origin/main (pushed 1d
  ago)`, and an export reads `GitHub export 5 source commits behind local
  (exported 1d ago)`; a count of 1 uses the singular `commit`. The short
  `gh N↓` board chip is unchanged.

### Fixed

- Merge secrets scans now import repository global Gitleaks allowlists while
  retaining every built-in rule. The gate reads the lane tip first, reports
  lane policy changes and dropped custom rules, refuses malformed files, and
  removes its private temporary config after the scan.

## [0.1.49] - 2026-12-12

### Added

- Install: with a release public key configured
  (`MULTIVERSE_RELEASE_PUBLIC_KEY` or the checkout's
  `docs/release/keys/release-signing.pub`), `scripts/bootstrap-plugin.sh`
  verifies the minisign signatures on `RELEASE.json` and `SHA256SUMS`, the
  archive hash, and the manifest's version, tag and target before
  extracting, and falls back to the Cargo source build on any failure. The
  new `MULTIVERSE_RELEASE_ENDPOINT` selects an operator endpoint's
  `v<version>/` directory. Without a key the checksum-only install is
  unchanged.
- Release packaging now validates signed gate receipts, source tags and all four target archives, writes canonical metadata and checksums, and supports host-held minisign signing and offline release verification.

### Fixed

- Builder and Scout load watchdogs use a GNU Awk compatible variable name and
  stop the run if any watchdog comparison fails with an awk error.

## [0.1.48] - 2026-12-12

### Fixed

- Dispatch: overflow workers no longer pile into one row of the Nexus tab.
  Herdr splits one pane at a time, so a width split never makes a new
  full-height column; the old pick of the rightmost column's tallest pane
  kept choosing the pane the last width split made, narrowing that one row
  while the others kept their full width. Dispatch now picks across every
  worker pane: while any is at least 24 rows tall, the largest one splits
  down; otherwise the widest one splits right. Ties go to the tallest (down)
  or largest (right), then the rightmost, then the lowest pane. After a down
  split, rows are evened out within the new pane's column; after a right
  split, widths are evened out across the new pane's row.

## [0.1.47] - 2026-12-12

### Added

- Heavy commands now apply per-project held and waiting caps separately in each
  pool, with temporary `heavy grant` overrides, hub routing-log audit records,
  and per-project counts and grant expiry in `heavy status` and its JSON output.

### Changed

- Dispatch: workers never open a new tab. Once every worker column in
  the Nexus tab is too short to split down (each half must keep at least 12
  rows), dispatch adds a column to the right by splitting the tallest pane
  of the rightmost worker column by width. Rows are evened out within the new
  pane's column, then widths across the worker columns. The Nexus pane's
  own width is never changed. A width split that leaves panes under 40
  columns still happens, and dispatch prints one warning that the Nexus tab
  is crowded, naming the pane sizes. With several worker columns, the
  rightmost one takes new panes first while it has room.

## [0.1.46] - 2026-12-12

### Fixed

- CLI: `scratch open` and `start` no longer hold `routing.log.lock` across
  Herdr pane-split and workspace-create calls. Each command takes a sibling
  `scratch.lock` / `start.lock` for same-command exclusion instead, so
  ordinary log writers are not blocked behind those round trips.
- State: writers that used to drop a project-log lock timeout now retry
  twice and emit a warning naming the lock path when the line is still
  not recorded. `LogError::LockTimeout` display includes the waited
  duration.

## [0.1.45] - 2026-12-12

### Changed

- worktrees `--merge` writes the subject `Merge lane <task-id>` (never the
  `multiverse/` branch name), records the landed tip at
  `refs/multiverse/merged/<task-id>`, and honors per-project
  `merge = "ff"` to fast-forward a descendant lane (falling back to no-ff
  when HEAD has moved on). Git uses the repo's own identity; `--merge`
  does not set `user.name` / `user.email`.

### Fixed

- CLI: `projects rename` now also renames live Herdr agents whose names were
  derived from the old project slug (the Nexus and any lane panes), using the
  same naming helper as `start` and `dispatch`. A failed `agent rename` warns
  and does not roll back, matching workspace-rename failure handling.

## [0.1.44] - 2026-12-12

### Added

- Hooks: `scripts/hooks/pre-push` refuses a push when local git config
  `multiverse.requireEmail` is set and any author or committer email in
  the commits being pushed differs from that address (case-insensitive;
  no-op when the key is unset). The address is never hard-coded.

### Fixed

- State: `lanes_holding_unrescued_output` holds only the affected lane when
  a rescued destination is a symlink or otherwise unreadable, or when the
  source artifact cannot be compared, instead of aborting the project-wide
  scan.
- CLI: `heavy run` joins the FIFO queue from every role, including
  read-only lanes. Codex seats grant write on `<fleet state>/heavy/`
  only. A permission error on that directory names the path and says
  the lane lacks the heavy-queue grant, rather than a bare "Operation
  not permitted". `MULTIVERSE_READ_ONLY=1` no longer refuses `heavy run`.
- CLI: `dispatch` refuses an empty or whitespace-only brief as a usage
  error (exit 2) before claiming a seat, enqueueing, or creating a
  worktree, branch, routing-log dispatch, or pane. `council` refuses an
  empty question the same way.

## [0.1.43] - 2026-12-11

### Added

- Scripts: shared GitHub-direct pre-push hook and installer under
  `scripts/github-direct/`, refusing pushes that are not descended from
  `multiverse.cutoverRoot` and scanning the pushed range with gitleaks.
  `scripts/hooks/pre-push` applies the same root-descendant check when
  that config key is set.
- Heavy slots: `[heavy] local_slots` and `remote_slots` accept `0..=4`, with
  FIFO admission across N slots. Slot 0 keeps `<pool>.slot.lock` and
  `<pool>.holder.json`; further slots use `<pool>.slot-<k>.lock` and
  `<pool>.holder-<k>.json`. `heavy status` prints `held H/N` with one holder
  line per held slot.

## [0.1.42] - 2026-12-11

### Added

- Board, `workers`, and `status` show how far each project's GitHub remote
  lags local main. Optional `[projects.<name>.github]` selects mirror or
  export mode; the read-only probe is cached under
  `<state>/github-freshness/` and never pushes.

### Fixed

- Sweep: never send the finish nudge or the runtime-cap wrap-up to a lane
  queued in, or holding, a heavy slot. `heavy run` records the lane's task
  id from its worktree cwd when `--task` is omitted, so those tickets match
  the lane the sweep would otherwise finish.

## [0.1.41] - 2026-12-11

### Fixed

- State: `lanes_holding_unrescued_output` skips regenerable caches (`venv`,
  `__pycache__`, `node_modules`, …) anywhere under a lane's `.multiverse/`,
  and a leftover symlink or other non-regular entry holds only that lane
  instead of refusing redispatch for the whole project.

## [0.1.40] - 2026-12-11

### Changed

- CLI: dispatch plan, admission recheck, and council convene walk fleet
  task histories once per capacity count instead of twice.
- Tests: pin `status --json` `fleet.heavy_slots` bytes for the idle and orphaned-slot cases.
- State: routing-log reads share `LogSnapshot`/`FileKey` entry points;
  `records()` scans log bytes and no longer consults the sidecar index.
- CLI: `tasks` listing folds `routing.log` once per project after any
  pre-list write, and skips the Antigravity busy-pane fold when no row
  is stalled.
- Board: watch and one-shot frames reuse log-derived task, backlog, inbox,
  and owed-ask folds until `routing.log`'s stat key changes or one watch
  tick elapses, so an unchanged project is not re-read.

### Fixed

- Sweep: never send the finish nudge or the runtime-cap wrap-up to a lane
  whose pane is still busy with background work it started. Herdr reports
  those panes ready-for-input the same as a finished lane; skip before the
  dry-run list and the one-shot claim so a later sweep can still nudge once
  the job ends.
- Orchestration: remote `--remote` commit check resolves short SHAs and tags
  to full objects, coordinator ssh uses `-n`, and an unset `MV_ORCH_COMMIT`
  reports the checkout HEAD.
- CLI: `onboard` refuses with exit 3 when `config.toml` appears during a
  fresh run, instead of merging into the other writer's file and dropping
  the shipped example. Tests cover the matching-seat locked re-merge and
  the interactive-conflict refusal's onboard-only wording.

## [0.1.39] - 2026-12-11

### Fixed

- Dispatch: occupancy looks a pane-only task up by `task.pane` when
  `task.agent` is missing, matching reconcile's working-state join, and a
  `cached_lane_porcelain` `None` for an existing lane (unreadable git)
  holds the fleet slot. A missing worktree is still not dirty by omission.
  `sanitize_task_id` also drops Unicode format characters (bidi
  overrides/isolates, zero-width, U+061C, U+180E) so they cannot disguise
  a displayed task id.
- CLI tests: pane-only seat-cap assertions use HashMap `contains_key`
  instead of `.get(k).is_some()`, so clippy `-D warnings` stays clean
  (`clippy::unnecessary_get_then_check`).
- Tests: mv-state chmod-then-expect-denied fixtures skip when the process
  can still write after a restrictive chmod (uid 0 ignores mode bits),
  instead of asserting a silent lock skip or a failed delete that never
  happens.
- Tests: hub-mail fallback and chmod-then-expect-denied CLI tests skip when
  the process can still write after a restrictive chmod (uid 0 ignores mode
  bits), instead of asserting a permission warning that never fires.
- CLI: `workers` and `check` join a pane-only task by `task.pane` when
  `task.agent` is missing, matching dispatch/council seat occupancy, so a
  pane-only working pane appears on the workers seats line and is
  attributed to its project. `seatstate::nexus_agent_names` uses the same
  agent-then-pane key so a pane-only Nexus is excluded from worker splits.
- CLI: board, workers, and check share one live-Nexus predicate — the
  project name, plus the current and legacy Nexus agent names on the
  project's configured Nexus seat — so the dormant/parked
  label cannot disagree across those surfaces.
- Dispatch/council: seat-cap counts join a pane-only task by `task.pane`
  when `task.agent` is missing, matching fleet occupancy, so a cap-1 seat
  holding that pane refuses the next dispatch with the same text as a
  named task.
- Tests: hub-mail tombstone append-denied check skips when the process can
  still append after chmod 0o400 (uid 0 ignores mode bits), while tombstone
  length, mode, and the idempotent second migration still run.

## [0.1.38] - 2026-12-11

### Changed

- CI: GitHub Actions jobs run only on standard GitHub-hosted runners
  (`ubuntu-latest`, `macos-latest`) and only in the
  `BamBam4275-ORG/herdr-multiverse` repository (every job carries a
  repository guard). `cargo-deny` is pinned to 0.20.2 and installed
  directly instead of through the Docker action, and
  `.github/dependabot.yml` is removed. Workflow tests reject self-hosted
  runners, `pull_request_target`, and unguarded jobs.
- Prompts: Builder, Nexus, and the `remote-builds` skill teach
  `multiverse heavy run [--pool …] -- <command>` as the primary way to
  serialize a heavy job. The hand-rolled `flock` recipe remains as a
  labelled fallback when `multiverse` is not installed on the host.

### Fixed

- Hub mail: dispatch warnings after a failed `prepare_hub_mail_dir` name
  the remedy per branch (legacy-lock or mail-directory permissions, stop
  old binaries and reconcile a fork, or a remaining host-side migration).
  An empty leftover `<hub>/.multiverse/routing.log` beside
  `mail/routing.log` is treated as the tombstone and restored to mode
  `0400`. Hub-root lookup errors are no longer cached for the process
  lifetime, and a poisoned hub-root memo recovers.
- CLI: a queue drain that stops on a later round (Herdr unreachable after
  it already started tickets) now prints `queue: stopped (<reason>)`
  instead of `queue: nothing started (<reason>)` above its `started` lines.
- CLI: `dispatch --dry-run` no longer writes a breaker trial claim when
  the selected seat's pool is half-open. The preview still picks that seat
  when the trial is free, and skips it with the same reason a real dispatch
  would when another dispatch holds the claim.
- CLI: a project's ceiling (`max_slots`, or `max_concurrent` when unset)
  no longer counts a stranded unrecorded task whose pane a live `agent
  list` proves gone; the same fail-closed listing the fleet count already
  used (card `20261210-b-c2904d`).
- Dispatch queue: `queue cancel <id>` removes a ticket whose JSON does
  not parse. A snapshot error is a warning (no cancel telemetry) and no
  longer blocks the file-name removal, so one corrupt ticket cannot wedge
  `queue cancel` for itself or for a healthy sibling. Drain's corrupt-
  ticket warning names `multiverse queue cancel <id>` when the id is in
  the file name. The board and plain `status` show `queue: unreadable
  (corrupt ticket <file>); multiverse queue cancel <id>` instead of an
  empty queue; `status --json` still emits `fleet.dispatch_queue: null`
  for that case, which is distinct from `{ "waiting": 0, "by_project": [] }`.
- CLI: `projects rename --path` refuses while the project still has waiting
  dispatch-queue tickets, naming each id and asking the operator to
  `queue cancel` and re-dispatch after the move. A rename without `--path`
  still rewrites `ticket.project`. `--dry-run` prints the same refusal.
- CLI: queue drain takes one `list_agents_fresh` per round under
  `dispatch.lock` (shared by probe, fleet-capacity, and start occupancy)
  and ends the round as blocked (`herdr unreachable: <kind>`) when that
  listing fails, instead of retrying `agent list` per ticket. Admission
  still reads fresh at the moment it admits.
- CLI: `timer refresh` waits for launchd to drop each label after `bootout`
  (polling `launchctl print`), retries a racing `bootstrap`, and if it still
  fails names the label as UNLOADED, tells the operator to run `timer refresh`
  or `timer install` again, and continues with the remaining jobs (exit 1).
  A non-blocking `sweep.lock` hold covers the window the `pgrep` check left
  between that probe and bootout.
- CLI: a chain exhausted only by open breakers (or other runtime
  fences: a future `unavailable_until`, a failed local liveness probe,
  a claimed half-open trial) now gets the same "busy or out of quota,
  not misconfigured" hint as a cap/quota exhaustion. Operator-disabled
  and lent-off seats still print today's text. Skip reason strings and
  selector routing are unchanged.
- CLI: a drain round's `plan()` (probe and start) uses the round's
  memoized `list_agents_fresh` for occupancy and per-seat open counts
  instead of a fresh retrying `agent list` per Ready ticket when the
  conservative count would refuse (card `20261210-b-44e471`). Admission
  still reads fresh once, fail-closed.
- CLI: council admission uses the same live `agent list` for a project's
  ceiling (`max_slots`) that it already used for fleet occupancy, so a
  stranded unrecorded task whose pane is gone no longer blocks a convene
  (card `20261210-b-7777ca`). A failed listing still counts the task.
- CI: `verify-gate.sh` resolves the gate public key from the optional
  `PUBLIC_KEY` argument, then `MV_GATE_PUBLIC_KEY` (an absolute path), then
  `docs/release/keys/gate.pub`. A missing key exits 1 naming those three
  sources and the operator step of committing the default; pre-push and
  `sync-public.sh` inherit the env var. Committing the key remains an
  operator step.
- CLI: drop unused `open_task_count` (clippy `dead_code`). The
  conservative project-ceiling history count is `live_project_open` with
  `None` (card `20261210-b-7777ca`).
- CLI: `timer install` waits for launchd to drop each label after `bootout`
  (polling `launchctl print`) and retries a racing `bootstrap`, reusing the
  helpers `timer refresh` already used. A bootstrap that still fails rolls
  the plist back, names the label, says whether the plist was rolled back,
  and tells the operator to run `timer install` again. Success stdout is
  unchanged.

## [0.1.37] - 2026-12-10

### Fixed

- CLI: the Claude gateway pool no longer prints its availability fraction
  as "pool N% left". Human labels, `DRAINING`, and the weekly quota line
  now name it as pacing (`pacing: W/A seats with room before reset`) and
  add mean weekly remaining (`~R% weekly left`). `percent_left` and
  selector routing are unchanged.
- Tests: dispatch's unreadable open-agent-count warning now includes the
  last-attempt kind (`non-zero exit` / `missing agents array`).
  Conformance `dispatch-capacity-cap` scripts two failing `agent list`
  replies for the retry. `seat show` stays a single listing call so the
  Python-parity scenario is unchanged.
- CLI: dispatch admission under the fleet lock asks `herdr agent list`
  once. A failed attempt fails closed so a concurrent drain cannot start
  into a roster that omitted the other drain's new pane. `accounts` and
  per-seat counts still retry once after a short backoff.
- CLI: a chain-exhausted refusal whose every skip is an open-agent cap, a
  quota hard ceiling or floor, or a pacing / low-quota skip now adds one
  line that the seats are busy or out of quota, not misconfigured, and to
  retry later or add `--wait-for-seat`. The existing "route by path, never
  by quota" sentence still follows. Any configuration skip (excluded
  vendor, no model, marked unavailable) keeps today's text.
- CLI: a transient `herdr agent list` failure is retried once after a
  short backoff. If both attempts fail, `accounts` and dispatch name the
  last-attempt cause (`timeout after 10s`, `non-zero exit`, `protocol error`,
  `spawn error`, or `missing agents array`) after `Herdr unreachable`.
  Per-seat caps still fail open with a warning; a missing `agents` array
  still fails closed for the fleet count.

## [0.1.36] - 2026-12-10

### Added

- Conformance: five `dispatch-queue-*` scenarios pin the dispatch-queue CLI
  contract (enqueue at fleet cap, `--no-queue` refusal, empty `queue`,
  `queue --json` shape with no brief text, cancel of an unknown id).
- Board: queued dispatch tickets for the shown project(s) appear in IN
  PROGRESS as `queued, position N` with elapsed time from `enqueued_at`.
  An empty or missing queue leaves today's board output unchanged.
- CLI: `status --json` gained additive `fleet.dispatch_queue` (`waiting`,
  `by_project[]` with per-project wait p50/max from live tickets plus
  telemetry starts). `null` only when the store is unreadable;
  `schema_version` stays 1. Plain `status` prints `queue: N waiting
  (oldest 12m)` only when something is waiting.

### Changed

- Lifecycle: `upgrade-prep` snapshots waiting dispatch-queue tickets
  (metadata only, never the brief body) into
  `lifecycle/upgrade-resume.json`. Resume warns if a snapshotted ticket is
  gone and does not recreate it. `projects rename` rewrites `project` on
  waiting tickets and on those manifest entries, leaves
  `dispatch-queue/telemetry.jsonl` untouched, and prints the ticket
  rewrite count in the dry-run plan.
- README: clap parsing now counts 38 top-level subcommands (`queue` was
  added; nested `timer refresh` is not a top-level command).

### Fixed

- CLI: `timer refresh` re-bootstraps every installed host timer after an
  upgrade (launchd bootout plus bootstrap, then `kickstart` without `-k`;
  on Linux, `systemctl --user daemon-reload` and `start` of each timer)
  so a stale launch constraint (LWCR) cannot skip the sweep tick.
  `timer status` on macOS adds `timer: needs refresh after an upgrade
  (launchd LWCR stale); run multiverse timer refresh` when `launchctl
  print` shows `needs LWCR update` or `OS_REASON_CODESIGNING`; existing
  status lines stay byte-identical when that condition is absent. Docs:
  relink with `ln -s` plus `mv -f` in the same directory, never `cp` over
  a running binary, then `timer refresh`.

## [0.1.35] - 2026-12-10

### Added

- Dispatch queue store (slice 1 of the built-in dispatch queue): new
  `mv_state::queue_store` keeps a durable FIFO under
  `<HERDR_PLUGIN_STATE_DIR>/dispatch-queue/` (`queue.lock`, seq-named
  tickets, frozen briefs and requests, `telemetry.jsonl`; directories
  `0700`, files `0600`). Tickets outlive the enqueuing process, `snapshot`
  is lock-free and creates nothing, and a corrupt ticket is an error naming
  the file. Not yet wired into dispatch, sweep, the CLI, or the board.
- Dispatch queue: a new optional `[queue]` config table (`enabled`,
  `max_per_project`, `round_robin`, `tie_order`). With `enabled = true`, a
  real `dispatch --yes` refused at fleet, project, or own-queue cap parks a
  frozen ticket (minted task id, rendered brief, request copy) in the fleet
  state directory, prints `queued <task_id> position <N>`, and exits 0. It
  writes no routing-log line and creates no pane. `--no-queue`, `--dry-run`,
  `--wait-for-seat`, and council keep today's refusal. `enabled` defaults to
  `false` until queued work starts automatically. Any `tie_order` other than
  `"fifo"` is a config error (exit 3).
- CLI: `multiverse queue` (default `list`), `queue list`, and
  `queue cancel <task>` list and cancel fleet dispatch-queue tickets.
  `--json` emits schema 1 (`waiting[]`, `wait_seconds_by_project`) with no
  brief text. ETA is `?` until telemetry has three start events. Cancel
  requires an exact task id; already-started is exit 1, unknown is exit 3,
  and `MULTIVERSE_READ_ONLY=1` refuses the write.
- Dispatch queue: queued dispatches now start on their own. `multiverse
  sweep` (bare and `--tick`) and `multiverse tasks --reconcile` start the
  oldest eligible ticket from its frozen brief and request into each free
  slot. Each start opens beside the project's Nexus pane, else any pane in
  the project, else a new workspace. A ticket whose card is closed or whose
  project left the config is dropped. A ticket with no seat room, a Critic
  below the review floor (`critic-quota-floor`), or a project past
  `max_per_project` is skipped without blocking the tickets behind it. A
  halt, `MULTIVERSE_READ_ONLY=1`, or an unreachable Herdr starts nothing.
  `[queue] enabled` now defaults to `true`; set it to `false` or pass
  `dispatch --no-queue` to keep the refusal at cap. `multiverse check`
  warns when the queue is on and the sweep timer is not installed.
- Docs: add `docs/proposals/dispatch-queue.md`, the approved design for a
  built-in fleet dispatch queue (enqueue at cap, drain from reconcile, sweep
  and the host timer, seat-aware skip, per-project fairness, breaker
  auto-close), with the operator decisions recorded.

### Fixed

- Fleet capacity and live worker counts now include off-pin lanes of pinned
  own-queue projects (foreign council seats and borrowed Critics). Such a
  lane is admitted only when the fleet has room under `max_concurrent` and
  other projects' unmet `min_slots` floors still fit, at planning and at final
  admission. This fleet check ignores the project's own open count and
  `max_slots`; its `max_lanes` still applies. A pinned project's lane whose
  seat cannot be told also counts.
  On-pin lanes remain outside the fleet cap.
- Dispatch and sweep now persist recovered automatic seat breakers as closed,
  including bare sweeps and sweeps while halted. Sweeps also persist fresh
  gauge-exhausted trips for configured pools. Stale quota readings no longer
  re-trip expired fences. Manual fences and read-only previews stay unchanged.
- Dispatch queue drain: when a ticket's start fails before the dispatch is
  recorded, the drain removes what that start created under the ticket's id
  (writer lane and branch, task directory). Before each start, it also clears
  that id's leftovers when the routing log does not name the id and no live
  pane is in its lane. The next drain starts the ticket under the same id
  instead of refusing it as already in use on every pass.
- Dispatch queue drain: a workspace opened for a drained ticket now belongs to
  that dispatch from the moment it exists. If the reply has no root pane, or
  the start fails with nothing kept open for a human, the workspace is closed.
- Dispatch queue drain: if Herdr cannot list agents or panes, the ticket stays
  queued and the skip reason is `placement-unknown`. A drain no longer opens a
  new workspace beside a Nexus it could not see.
- Dispatch queue drain: if the ticket of a started dispatch cannot be removed,
  removal is retried once and the prompt is still delivered. Each drain now
  drops a ticket whose id the routing log already records as dispatched or
  started, with telemetry reason `already-started`.
- `scripts/rehearsal/live_smoke.sh` dispatches with `--no-queue`, so a
  dispatch at cap is refused instead of queued.
- Dispatch queue drain: each round's admission counts workers started
  earlier in the same drain, so one free slot starts exactly one ticket.
  A `has_commits` error while discarding unrecorded leftovers now fails
  closed: the start skips and the ticket stays queued.

## [0.1.34] - 2026-12-08

### Added

- Config/engine: add optional `[docker] context = "<name>"` so read-only Docker
  probes in `dockerreport` and `hostdisk` pass `--context <name>` as their
  first arguments instead of falling back to the default Docker context. When
  unset or empty, no `docker` process is spawned and probes report
  `docker: not configured ([docker] context unset)`. Cached host reports in
  `.multiverse/dockerreport-cache.json` require a matching `"context"` field and
  miss (re-probing) when the field is absent or names a different context.

### Fixed

- CLI: the `dispatch --dry-run` preview of a command-routed seat now prints
  the runner's own `launch.sh` line byte for byte (shell-aware quoting of
  the account `command`, so `WRAPPER='a b' tool --flag 'x y'` previews as it
  runs), shows the runner's `config error: invalid launch command` refusal
  instead of READY for malformed quoting, and exits non-zero with the same
  refusal failure as a real dispatch. The pane title now names the program
  after a quoted assignment (`ENV='a b' tool` → `tool`).
- CLI: `dispatch --dry-run` now names the pane after the seat command's
  program (the same rule as a real launch), falling back to the harness
  kind when the command is empty or whitespace-only.
- Release: `scripts/release/export-fresh.sh` in `MV_EXPORT_VERIFY=remote` mode
  now reuses a single fixed `<MV_EXPORT_VERIFY_DIR>/mv-export` workspace path
  so the build host's shared Cargo build-dir reuses one tree instead of
  orphaning a per-release tree, guarded by an atomic
  `<MV_EXPORT_VERIFY_DIR>/mv-export.lock` directory that refuses concurrent
  exports without waiting and prints the exact `rmdir` command for stale locks.
- State: open `routing.log.lock` inside verified project roots with an
  existing-file `openat` followed by `O_CREAT | O_EXCL` and a bounded retry on
  `EEXIST`, avoiding the macOS (XNU VFS) concurrent non-exclusive
  `openat(..., O_CREAT)` race that surfaced a spurious `Io(NotFound)` to a
  concurrent `activity reply` loser instead of `ActivityError::AskNotFound`.
- Tests: scrub `MV_TEST_PLUGIN_REQUIRE_CLI`, `MV_GATE_*`, and other
  orchestrator/shim environment variables from subprocess environments in
  `scripts/ci/test_orchestrate.py`, so parent-shell variables (such as
  `MV_TEST_PLUGIN_REQUIRE_CLI=1` or `MV_GATE_HOST_ROLE` in CI) do not leak
  into remote-role check or env logs.
- Worker mail to Home: moved only the hub project's mail files
  (`routing.log`, `routing.log.lock`, `routing.log.index`,
  `routing.log.index.fp`, and index temp files) into `<hub>/.multiverse/mail/`
  via a single resolver in `mv-state`, with idempotent, crash-safe one-time
  migration under the legacy lock and a `0400` empty tombstone at legacy
  `routing.log` to prevent split brain. Retargeted Codex and Antigravity
  sandbox grants to `<hub>/.multiverse/mail` only, with no write access on
  `<hub>/.multiverse` itself for lanes from other projects.
- Hub mail follow-up: reject forked legacy logs, propagate crash-recovery
  errors, warn once when dispatch cannot migrate the live mail directory,
  grant same-project hub mail access, cache config-derived hub detection,
  and preserve Antigravity lane trust when its mail policy is malformed.
- Upgrade operators: stop old Multiverse binaries and restart board watch,
  sweep loops, and hub panes after installing. Old binaries show the empty
  tombstone as a hub with no tasks or mail, and mixed versions no longer
  share the hub project lock for start, scratch, or backlog. Sandboxed reads
  can fall back to legacy history, but writes fail until a non-sandboxed
  caller migrates the hub. See the configuration guide's hub-mail migration
  steps.
- `council`: seating and convene-time admission now limit each seat the
  way dispatch does — the lower of `accounts limit` and
  `[seats.<seat>] max_lanes`, bound further by the project's `seat_caps`
  — so a seat at either limit is not seated. An own-queue project's
  council is admitted against its own `max_lanes` (refusing with
  `own queue <project> N/M`) instead of the fleet's `max_concurrent`. A
  pinned project may still convene a cross-vendor council; its foreign
  seats must also fit under `max_concurrent`.

## [0.1.33] - 2026-12-08

### Added

- Tests: dirty Critic, Scout, and Seer lanes must cause zero Git probes and
  remain unblocked in status JSON and board lane counts.
- Scripts: add a POSIX host coordinator (`scripts/ci/orchestrate.sh`) that
  maps each required check and release target to a capability role
  (`mac-runner`, `linux-build`, `windows-build`), skips roles with no
  assigned work, verifies the remote checkout commit and cleanliness, and
  runs active roles over ssh using operator-supplied hosts. Aggregation
  refuses a partial, mismatched, or missing host result. See
  `docs/release/orchestration.md`.

- Single-seat projects: `multiverse add <path> --seat <seat>` and
  `multiverse new <name> --seat <seat>` pin the new project by writing only
  `seat = "<seat>"` into its `[projects.<name>]` table. The edit goes through
  `toml_edit`, so comments are kept. An unknown seat exits 2 and writes
  nothing.
- Plain `multiverse status`, with neither `--json` nor `--write`, now prints
  a short text view instead of exiting 1. It shows each project's seat,
  queue, `single-vendor review` or `critic may borrow` flag, and borrowed
  Critics, and it never asks Herdr. The board adds a REVIEW status card for
  pinned projects and borrowed Critics.
- `docs/configuration.md` adds a single-seat project guide covering `seat`,
  `queue`, `max_lanes`, `seat_caps`, the `[seats.<seat>] max_lanes`
  ceiling, the effective cap (the lower of the ceiling and the quota-tuned
  `accounts limit`), and `borrow_critic`.
- Config/dispatch: single-seat projects, own queues, and per-project seat
  caps. `[projects.<name>]` takes `seat` (pin every role, Nexus and Critic
  included, to one seat with no fallback; `--prefer` and `accounts prefer`
  never move it), `queue = "own" | "fleet"` (default `own` once `seat` is
  set), `max_lanes` (own-queue ceiling, default 2), `seat_caps = { <seat> = N }`
  and `borrow_critic`; `[seats.<seat>] max_lanes` is an operator ceiling
  across every project. Own-queue lanes no longer count toward, or are
  refused by, `max_concurrent`. A pinned project whose seat is full refuses
  naming the seat and its cap (exit 1). A pinned Critic reviews on its own
  seat and is recorded `single_vendor_review=true`. Bad values are config
  errors (exit 3). `workers` (text and `--json`) and `status --json` show
  per-seat and per-project used/cap and an own-queue section.
- Own-queue lane limits remain binding with matching grants; status and
  board fleet usage exclude own queues, matching workers and dispatch.
  Explicitly borrowed Critics carry a recorded flag exposed by status JSON.
- `projects rename` carries `seat`, `queue`, `max_lanes`, `seat_caps`, and
  `borrow_critic` to the new project table unchanged, and a placement lookup
  by a `previous_names` alias resolves to the renamed project's placement.

- State: a heavy-job slot store (`mv_state::heavy_store`) under
  `<state>/heavy/`. A slot is an `flock` on `<pool>.slot.lock` that the
  wrapped child inherits, so the kernel frees it when the last process of the
  job exits; waiters queue FIFO through per-waiter locked ticket files, dead
  tickets are reaped, and a lock-free `snapshot` reports holders, waiters, and
  orphaned slots without creating files. No CLI yet.
- CLI: `workers --json` rows gained `last_activity`, the RFC 3339 UTC time
  of the lane's newest sign of life (last commit on `multiverse/<task>`,
  or the task `status`/`result.md` and lane worktree `HEAD`/`index`
  mtimes), or `null` when none is known. One `git log -1` per joined row,
  no extra Herdr call; the text table is unchanged.
- CLI: `heavy run -- <command>` serializes local heavy jobs, including targeted
  checks, in FIFO order; `--wait` defaults to 30 minutes and `--no-wait` exits 1
  when busy. Child exit codes pass through, with signal deaths mapped to 128+n.
  Inherited locks survive wrapper death until the last child exits; daemonized
  descendants keep holding the slot. Run long waits in the background and wait
  on that job's completion. `heavy status [--json]` reads holders and waiters
  without creating state and remains available under `MULTIVERSE_READ_ONLY=1`.
  `[heavy]` configures local capacity (0 or 1), default wait, and an optional
  host lock (off by default). Remote/auto selection is accepted but refuses
  remote work until the remote-pool slice is implemented.
- CI: `scripts/ci/gate.sh` fails closed on dirty or untracked trees, runs the
  required workspace, plugin, release-export, and private-names checks in
  canonical order, and writes a minisign-signed receipt with target, toolchain,
  expiry metadata, and optional artifact hashes; `scripts/ci/verify-gate.sh`
  verifies the signature, schema, ordering, artifacts, and max age.
  `scripts/ci/test_gate.py` is wired into `scripts/test_plugin.py`, and
  `scripts/hooks/pre-push` and `scripts/release/sync-public.sh` honor
  `MV_REQUIRE_GATE=1`.
- CLI: added `multiverse projects rename <old> <new> [--path <new-dir>] [--dry-run] [--wait <dur>]` to rename a registered project (and optionally move its repository directory with `git worktree repair`) while preserving history, open backlog cards, grants, directives, and the Herdr workspace label. Records `previous_names` under `[projects.<new>]` so append-only `routing.log` rows attach to `<new>` without rewriting history and old-name CLI lookups exit 3 with a clear `renamed to <new>` message; holds every rewritten store's own lock (lifecycle, config, fleet, breaker, hub episodes, notify, and on `--path` the project routing log) in one documented order from planning through backup, apply, and rollback; rewrites JSON state and the notify outbox without dropping unmodelled keys or untouched lines; refuses when running lanes cannot be verified (Herdr listing or heavy-slot state unavailable); keeps `--dry-run` free of side effects; records `previous_names` in upgrade-recovery snapshots so recovery reads pre-rename mail and asks; writes a timestamped backup under `<state_dir>/backups/`; and rolls back byte-identically on any file/directory failure, including a failed `git worktree repair`.
- Tests: `crates/mv-cli/tests/command_exit_codes.rs` pins the exact exit
  code (1 operational, 3 config/lookup) and stable message prefix for 42
  error branches of `start`, `stop`, `sweep`, `halt`, `inspect`, `result`
  and `status` that previously had no test of their own. No exit codes
  changed.
- CLI: `heavy run --pool remote` (and `--pool auto` when `[heavy] build_host`
  is configured) now admits against an independent `remote` slot pool
  (`[heavy] remote_slots`, default 1) and exports `MULTIVERSE_HEAVY_HOST` with
  the configured SSH alias to the wrapped child without invoking `ssh` itself;
  `--pool remote` without `build_host` (or with `remote_slots = 0`) exits 3 and
  never falls back to local execution. `heavy run` also forwards `SIGINT` and
  `SIGTERM` received by the wrapper to its tracked child and waits to reap it
  so Ctrl-C releases the slot cleanly.

- CLI: `timer install --status-interval-seconds N` (10–3600) adds an opt-in
  second host unit (`multiverse.status-write` on launchd,
  `multiverse-status-write.{service,timer}` on systemd) running
  `status --write --trigger timer` every N seconds, with the timer's
  environment and never `MULTIVERSE_READ_ONLY`. `timer status` reports
  both units and the snapshot's last write before the `backup tick:`
  verdict; `timer uninstall` removes both units and refuses an unmarked
  file. Without the flag, `install` is unchanged.

### Changed

- Release scripts: `scripts/release/export-fresh.sh` and
  `scripts/release/sync-public.sh` gained an opt-in remote verification mode
  (`MV_EXPORT_VERIFY=remote` with `MV_EXPORT_VERIFY_HOST` and
  `MV_EXPORT_VERIFY_DIR`) that streams the exported commit over `ssh` to run
  `cargo build --locked`, `cargo test --workspace --locked`, and
  `python3 conformance/run_all.py` on the remote host with `HERDR_*` unset,
  `CARGO_BUILD_JOBS=4`, and `RUST_TEST_THREADS=4`, leaves the remote host's
  own Cargo environment and config untouched unless optional
  `MV_EXPORT_VERIFY_CARGO_HOME` / `MV_EXPORT_VERIFY_TARGET_DIR` are set
  (never creating `<dir>/target`), removes the temporary remote export
  directory afterward (a failed removal is `FAIL: remote cleanup` and an
  overall `FAIL`), keeps light checks local, and skips the local build
  cache in `sync-public.sh`. Default (unset) behavior is unchanged.
- Release scripts: `scripts/release/export-fresh.sh` removed the Docker
  fallback for `gitleaks` (refusing with an install message naming the pinned
  minimum version whenever no eligible `gitleaks` binary is available, and
  never invoking `docker`); in remote mode `gitleaks` runs against the
  streamed tree on the remote host when an eligible binary is on the remote
  `PATH`, falling back to local `gitleaks` only when the `ssh` probe proved
  the remote binary missing or older (an `ssh` failure on the probe fails
  the scan rather than falling back).

- Docs: brought `README.md`, `CONTRIBUTING.md`, and `docs/` (architecture,
  cheat sheet, configuration, onboarding, parity, roles, publishing
  checklist) in line with main: the README now says `v0.1.32` is the latest
  published release and `0.1.33` is unreleased, and counts 37 top-level
  subcommands; plain `status` is documented as a text view rather than exit
  1; `heavy run` / `heavy status` gain command-table, parity, and cheat-sheet
  entries plus a new `[heavy]` section in `docs/configuration.md` (pools,
  `build_host`, `remote_slots`, `host_lock`, `default_wait`);
  `add --seat` / `new --seat`, `new` honoring global `--config`, `onboard`'s locked first-project
  write, and `projects rename` are covered; and `CONTRIBUTING.md` and the
  publishing checklist describe `scripts/ci/gate.sh` gate receipts,
  `MV_REQUIRE_GATE=1`, the CI `secrets` job, and `export-fresh.sh` failing
  rather than skipping when no gitleaks scanner is available.
- Reconcile: batched the `mv-state` reconcile write leg (`reconcile_project` /
  `reconcile_settled`) into a single `routing.log.lock` hold with one
  `index::records` fold (`recorded_among`) and one `ProjectLock::append_lines`
  call (per-line `write_all`, single `sync_all`, single sidecar index update),
  preserving idempotence, torn-tail/invalid-line rejection, and byte-identical
  output; added `current_pane_agents_from` to reuse an existing `SweepTask`
  snapshot without re-reading `routing.log`.
- Config & Lifecycle: `[projects.<name>].autostart = false` is now a full
  dormant/manual-start flag across `up`, `sweep`, `board`, `workers`, and
  `check` — bare `multiverse up` (and `up --dry-run`) excludes dormant
  projects from the start set, `would start:` line, and PASSDOWN wait while
  printing `  <name> skipped — autostart = false` (explicit `up <name>`
  still starts them); `multiverse sweep --tick` never starts, restarts,
  reseeds, or quota-resumes (onto any seat, including `quota_backup_accounts`)
  a dormant project with no live Nexus while preserving normal handling for
  an explicitly started live Nexus; and `board`, `workers`, and `check`
  render dormant projects with no live Nexus as `dormant (manual start)`
  while leaving `autostart = true` fleets byte-identical.
- Builder and Scout load-generation guidance now scales preflight and sustained
  5-minute load limits by CPU count, checks available RAM and responsiveness,
  and includes a macOS/Linux watchdog instead of 1-minute load cutoffs.

- State: `grant-state.json` readers are forward-compatible within schema
  version 1. Unknown fields on a grant or at the top level are now ignored
  rather than treated as corruption, so a file written by a newer binary
  still loads. An unrecognized `schema_version` is still refused. Unknown
  fields are not preserved: the next changed grant transaction rewrites the
  file from the known fields only. Older binaries keep their strict reader
  and fail grant transactions closed on a file they do not fully recognize:
  v0.1.31 and older reject any grant carrying `card` or `brief`, and
  v0.1.32–v0.1.33 reject any field added after them. Upgrade every binary
  that shares a fleet state directory before relying on newer grant fields.
- Docs: brought `README.md`, `docs/` (cheat sheet, onboarding, install,
  architecture, configuration, migration, parity, publishing checklist),
  `conformance/README.md`, `CONTRIBUTING.md`, and the
  `scripts/release/gitleaks-version.sh` header comment back in line with
  the shipped CLI: `status --write` refreshes configured usage providers
  and refuses under `MULTIVERSE_READ_ONLY=1`; the status timer job runs
  `--interval-seconds N`; only `sweep --tick` spawns `grok`; `add` writes
  through `mv-config::edit`; `start` has no remaining Python-parity scope
  cuts; `accounts usage --json` / `workers --json` document `grants`,
  `source`, and `last_error`; the parity reference covers `grant`,
  `activity show`, `import-python`, `dispatch --prefer`/`--from-revise`,
  `tasks --for-pane`, and `timer install --status-interval-seconds`; and
  the conformance README reports 181 scenarios with every handler wired.
- Status feed: `fleet.heavy_slots` is now emitted from the heavy-job queue
  (`heavy_store::snapshot`) instead of always `null`: one object per
  configured pool with `capacity`, `held`, `orphaned`, `external` (an
  outside holder of `[heavy] host_lock`, never reported as orphaned),
  `holders[]`, and `waiting[]`. No `heavy/` directory reads as an idle pool;
  an unreadable heavy store is `null`, never `held: 0`; Herdr being
  unreachable does not null it.

- Docs: sync `README.md`, `docs/cheat-sheet.md`, `docs/ONBOARDING.md`,
  `docs/install.md`, and `docs/architecture.md` with `main` for `status --json`
  (`fleet.grants`, `blocked[]`), `status --write` and its snapshot writers
  (reconcile hook, `sweep --tick`, optional timer job), configured
  `[accounts.<name>.usage]` providers (`file`/`command`/`http-json` with
  `auth_env`/`auth_file` and curl-stdin auth, noting CLI refresh wiring is
  pending), `grant --card`/`--brief` and notice forms, `timer install
  --status-interval-seconds`, and `.multiverse/worktrees.lock` PID clearing
  on clean release, while fixing stale scope-cut and lock-timeout notes.
- Seat usage: converged `accounts`, `accounts usage`, `board`, and `dispatch`
  onto one read-only normalized gauge view so read commands (`accounts`,
  `board`, `board --watch`, `status --json`, `workers`, `dispatch --dry-run`)
  never spawn usage providers, `curl`, or `grok`, and never write
  `gauge-state.json`; wired configured `[accounts.<name>.usage]` provider
  refreshes exclusively into `status --write`, `sweep --tick`, and non-dry-run
  `dispatch` seat selection (throttled by `min_interval_s`, preserving prior
  values on failure), and surfaced `usage.source` and `usage.last_error` in
  `status --json`.
- Docs: README, onboarding and the cheat sheet now describe the shipped
  usage-provider refresh points (`status --write`, `sweep --tick`,
  non-dry-run `dispatch`) and the `seats[].usage` `source`/`last_error`
  values, replacing "not wired yet" notes made stale by slice 5c.
- Docs: the architecture inventory and status-feed proposal no longer say
  `status` never runs usage providers or that refresh call sites are
  unwired; `status --write` refreshes configured providers, `--json` alone
  never does, and `seats[].usage.source` names the configured provider kind.

### Fixed

- Tests: anchor `after_tick` in
  `watch_mode_caches_tokens_24h_per_tick_without_caching_herdr_state`
  (`crates/mv-cli/src/commands/board_data.rs`) to the post-snapshot
  `tokens_24h_cache` `computed_at` timestamp and real clock instead of the
  pre-setup `now`, preventing >5s host stalls from landing inside the 300s
  watch tick and flaking on `token_24h_read_count() == 2`.

- CLI: `multiverse heavy status` now shares `mv_state::heavy_store::project_pools`
  with `multiverse status --json`, reporting an outside `[heavy] host_lock`
  holder as `external: true` and `orphaned: false` (`; external (outside holder)`
  in text output) rather than `; orphaned`.
- CLI: `onboard`'s no-chain first-project write now previews the same
  `toml_edit` bytes it commits, re-parses through `mv_config::load` before
  replacing the file, takes `add`'s `config.toml` lock, and no longer
  emits an empty `[projects]` header.
- Engine: an Antigravity prompt sent to a pane that was already working (or
  whose pre-send state could not be read) is no longer reported delivered
  when that pane merely finishes its previous turn; a sequence move into
  idle/done now needs a later `Working` past it, or the prompt on screen,
  before a wrap, reseed, or nudge counts as delivered.
- Status feed: prevent concurrent `status --write` and `sweep --tick` snapshot
  writers from overwriting a newer published snapshot with an older collection
  by ordering publishes with a monotonic collection-start generation sidecar
  (`status/status.generation`). Sample each collection's timestamp under the
  dedicated status-writer lock (`status/status.lock`) when allocating its
  generation, and advance the published sidecar before replacing the snapshot
  so a crash between writes still blocks older writers. Collection runs outside
  the lock.
- Tests: `mv-engine` gained a `test-support`-only `MULTIVERSE_TEST_GROK_TIMEOUT_MS`
  override for the default `grok usage --json` probe (enabled only from `mv-cli`
  dev-dependencies; release builds keep the fixed 2s production timeout), so
  `status_writes_nothing_and_never_spawns_grok`'s `sweep --tick` positive control
  no longer races the 2s kill deadline under host load.
- CLI & conformance: replace remaining occurrences of an individual operator's
  personal name across `crates/` and `conformance/` with role-based wording,
  updating `multiverse presence` plain-text output to `Operator HID idle: ...`
  (and `conformance/scenarios/presence-json-shape.json`), aligning
  `SWEEP_TICK_PROMPT` with the `(hub nudge, not the human)` marker in
  `prompts/role-nexus.md`, and renaming internal operator-idle identifiers and
  test fixtures.
- Dispatch: a `max_concurrent` refusal now appends a bounded second line
  (`counted: ...`, up to 8 brief task ids and 256 bytes, with `+M more` /
  `+U untagged` counts and never pane text or agent names) while leaving
  the exit code and first line unchanged, so a later mismatch with
  `multiverse workers` or `status --json` is diagnosable. Admission already
  uses the same `fleet_worker_count_from_tagged` counter those surfaces
  print: idle and done-unrecorded live panes still occupy a slot; Nexus
  sessions and own-queue lanes still do not.
- CLI: `new --path` now recognizes an already-registered project named by a
  relative path, a path with `..`, or a symlink (it compares canonical
  paths, falling back to lexical normalization for a path that does not
  exist yet), instead of refusing it as "not empty and is not registered".
- CLI: `workers`, `status --json`, and dispatch admission now exclude terminal,
  non-working lanes without dirty `done` work from the same fleet count, even
  before their outcomes are recorded. Dispatch still records only its own
  project's outcomes.
- Dispatch briefs and sweep finish, resume, runtime-cap, and wake nudges now
  name absolute result and status paths in the task's lane. Task readers also
  recover files written under a repeated nested task path when the canonical
  file is missing, without moving files or overriding canonical evidence.
- Tests: regression coverage for the pinned-project Nexus seat on the two
  paths `tests/pinned_nexus.rs` did not reach — `new --seat <seat> --yes`
  (via `start_one_by_path`) launches the Nexus on the pin, and in a fleet
  with both a pinned and an unpinned quota park, `sweep --tick` keeps the
  pinned project off the backup seat while the unpinned one still resumes
  there (`crates/mv-cli/tests/nexus_seat_pin.rs`).
- CLI: `multiverse --config <path> new ... --yes` now starts the newly
  registered project from that same resolved config file instead of falling
  back to the default config, leaving the default config untouched.
- CLI: `onboard`'s main `config.toml` write now acquires `add`/`new`'s
  `<canonical config>.lock` sidecar for the final read/merge/revalidate/write
  transaction (and holds that single acquisition through first-project
  registration), re-reading and re-merging under the lock so concurrent
  `add`/`new` registrations are preserved while prompts and network probes
  stay outside the lock, and refusing before backup or write if a concurrent
  writer introduces a conflicting account under a planned seat key or a
  conflicting `interactive = true` Nexus seat.
- Dispatch: preserve shell-quoted spaces, escapes, and embedded quotes in
  configured launch commands while retaining leading environment assignments.
  Malformed quoting is reported as a configuration error before pane creation.
- Release gate: `scripts/ci/verify-gate.sh` now refuses a receipt whose
  `started_at` precedes `finished_at` by more than `MV_GATE_MAX_RUN_HOURS`
  (default 24) and applies the same max-age check to `started_at` as to
  `created_at`, so a validly signed receipt can no longer carry an
  arbitrarily old start time.
- CLI: `board` and `board --watch` now key Claude's 24h token scan cache per
  `config_dir` (`claude-token-scan-cache-<hash>.tsv`) instead of overwriting a
  single shared file across accounts, load `gauge-state.json` once per poll
  instead of once per account, deduplicate `(kind, config_dir)` 24h token
  scans within each poll, and cache 24h token totals per watch tick in
  `LiveSource` while keeping live Herdr state uncached and board output
  unchanged.
- CLI: `multiverse projects` now aligns its path column by terminal cell
  width, so project names with wide (CJK) characters or combining marks no
  longer shift the path column; ASCII-only output is unchanged.

- `start`: an Antigravity seat with no `command` now opens its Nexus by
  running `agy --mode auto --dangerously-skip-permissions` with the Nexus
  model and effort. Before, `start` typed the config kind `antigravity`,
  which is not a binary. Seeding waits until agy's TUI shows its idle prompt,
  so the seed is not typed into a starting screen. A command-less seat of
  another kind now gets `env <config_dir_var>=<config_dir>` at the front of
  its Nexus launch line, so it runs under its own login.
- Engine: `deliver_prompt_to` sends an Antigravity prompt through the agy
  delivery check. That covers reseed, nudge, grant, and wrap prompts. A
  prompt that never lands now fails as `needs-attention: brief-not-delivered`.
  Before, it returned success.
  The check measures against the agent's state and sequence just before the
  send. An old sequence or an agent that was already working no longer
  counts as delivery, and sweep's trust-dialog re-delivery passes the
  agent's current sequence instead of zero.
- CLI: `dispatch_quota_snapshot` now keeps the most constraining (and on ties,
  freshest) active gauge per shared quota pool regardless of account declaration
  order, instead of overwriting earlier seats with whichever account sorted last.
- CLI: `new --yes` now holds the same `<config>.lock` sidecar `add` and
  `config migrate --backup` take across their config write, so a concurrent
  `add` and `new` no longer validate against a stale load or lose a project
  block. `--dry-run` still does not take the lock.
- Docs: replace an individual operator's personal name in `docs/parity.md`
  with role-based wording (`the operator's kill rule`).
- Single-seat projects: a pinned project's Nexus now runs on its `seat`,
  even a non-interactive one, instead of always on the interactive account.
  `start`, `up`, `new`, `start --reseed`, `down` and upgrade wrap prompts,
  `activity nudge`, grant notices, `sweep --tick`, `status`, the board,
  `workers`, and `check` resolve it through one `Config::nexus_account`
  (pin first, else the interactive seat; a `previous_names` alias resolves
  the same seat). A quota-parked pinned project never resumes on a
  `quota_backup_accounts` seat: it waits for its own seat's reset, and its
  own seat needs no `nexus_slots` to host it.
- CLI: `heavy` now uses the same fleet state directory resolver as `status`,
  honoring `MULTIVERSE_STATE_DIR` or the config directory's parent so held slots
  appear consistently in `status --json`.

- CLI: `accounts` now fetches Herdr's `agent list` at most once per
  invocation and shares the snapshot across every capped seat and
  same-vendor sibling row instead of querying Herdr per row (previously
  up to C^2 calls for C capped seats of one vendor), while keeping
  unreachable-Herdr counts as unknown rather than 0.
- `timer install` on macOS now rolls back every job it loaded when a later
  one fails: with `--status-interval-seconds`, a failed status-job bootstrap
  boots out the sweep tick and removes both marker-carrying plists instead of
  leaving the sweep tick installed behind the error. A job whose rollback
  bootout fails keeps its plist (so `timer uninstall` can still remove it)
  and is named in the error instead of being reported as rolled back.
- `grant --brief` now refuses every C0 control character and DEL (TAB, ESC,
  ...), matching its "without control characters" message; previously only
  NUL, CR, and LF were refused.
- CLI: `check` and `accounts` now key per-seat normalized gauge views by
  account name rather than pool name so sibling accounts sharing a pool keep
  independent provider and builtin readings regardless of account order.
- Lifecycle, directives, and Nexus seeds: switched `.multiverse/passdown.state`,
  `.multiverse/PASSDOWN.md`, `.multiverse/quota-park.state`,
  `directives/<project>.md`, and `.multiverse/nexus.md` writers from in-place
  `truncate(true)` to atomic same-directory temp-file + rename
  (`mv_core::atomic::write_atomic`) serialized under per-file advisory locks
  (`mv_core::lock::acquire_default`), preventing concurrent readers from
  observing empty/partial control files or rewinding `wrapped` back to `pending`
  while preserving `0700`/`0600` modes and symlink refusals.
- Release gate: `scripts/ci/verify-gate.sh` now requires a receipt's
  `created_at` to equal its `finished_at` (as `gate.sh` writes them) and
  applies the future-skew allowance to `started_at` and `finished_at` as well
  as `created_at`, so a validly signed receipt with a fresh `created_at` can
  no longer carry an arbitrarily old or far-future run window.
- CLI: `workers` now folds each configured project's task history once per
  invocation and reuses that snapshot across auto-reconcile
  (`reconcile_project_with_tasks` updating recorded tasks in place), report
  construction, the fleet-cap count (`fleet_worker_count_from_tasks`), and the
  plain-text unrecorded-outcomes note, while keeping plain-text and `--json`
  (including `last_activity`) outputs byte-identical and indexing live agent
  joins in linear time.
- Testing: `fake-herdr` now answers `pane layout`, `pane resize`, `tab create`,
  `plugin pane open`, and `agent wait` with the JSON shapes `mv-herdr` callers
  parse (`result.layout.panes[].rect`, `result.resize.{changed,layout}`,
  `result.root_pane`, `result.pane`, `result.agent`). `pane_layout` and
  `pane_resize` set `expects_json`, so a zero-exit non-JSON reply is a
  protocol error rather than a silent skip of placement, equalization, and
  overflow-tab creation.
- Tests: `accounts` now has a test with two capped same-vendor seats in
  different stored gauge states (one DRAINING, one healthy), checked in both
  name orders. It pins each main row and each same-vendor sibling row to its
  own seat's gauge, so a sibling row that reads the main seat's gauge fails.
- Conformance: eight scenarios whose `expect` blocks passed even when the
  feature they cover regressed now pin exact lines, excluded output, and exit
  codes (`board --status`/`--limit`/`--cards-per-row`, `tasks` auto-reconcile
  and failed-`agent list` rows, mixed old/new role history, named-project
  scope, `review-policy --lane` scope, `presence`). `backlog-configured-prefix`
  now really runs its nested-directory steps from `src/deep` and checks which
  root's routing log is written. Scenario steps gained `"exit_in"` for
  host-dependent exit codes.
- CLI: `status --json` now counts each project's running/blocked/awaiting
  lanes on a counts-only path instead of building full board task snapshots,
  so it no longer reads `brief.md` titles or formats card corners, elapsed
  text or state notes. Counts stay identical to the board. A confirmed-gone
  pane is checked before any `git` probe, and the dirty-lane
  `git --no-optional-locks status --porcelain` runs only for an unrecorded
  `done` writing lane whose pane is neither working nor gone, once per
  distinct lane.
- CLI: `activity reply <Project>#<SEQ>` now exits 3, not 1, when the
  ask's sender has no `[activity.pairs]` entry to relay into the holder's
  log. This matches the needs-config exit that the matching refusals in
  `activity send` and `activity close` already return. Unit and CLI tests
  now pin the exact exit code and leading message for each refusal branch
  in `activity`, `tasks --supersede`/`--acknowledge`, and
  `accounts statusline`.
- CLI: `config migrate --backup` now holds the same `<config>.lock` sidecar
  `add` takes for its whole read/migrate/backup/replace transaction, so a
  concurrent `add` is no longer lost under the migrated rewrite.
- State: `halt on` and `halt off` serialize on one `halt.lock` sidecar in the
  fleet state dir, so an `on` racing an `off` can no longer land between the
  canonical and legacy marker removals.
- State/engine: `.multiverse/.gitignore` (existing mode kept),
  `.multiverse/evidence/*.txt` (breaker and secrets-scan evidence),
  `brief.md` rewrites and `launch.sh` (kept `0700`) are replaced by atomic
  rename instead of being truncated in place, so a concurrent reader never
  sees an empty or half-written file and a symlink planted at a breaker
  evidence path is replaced, never written through.
- `scripts/test_plugin.py` passes `top_level_dir` to every test discovery, so the plugin suite runs on Python 3.12 (it stopped with "Start directory is not importable"); a `workers` doc link points at the production report builder, so `cargo doc -D warnings` passes again.

- CLI: a configured `[accounts.<name>.usage]` provider's stored failure
  (`timeout`, `http_status`, `parse`, `auth_missing`, `spawn`) is no longer
  visible only in `status --json`. `accounts usage` appends
  `· provider error: <kind>` to the seat's row, `accounts usage --json`
  gains per-row `source` (`builtin:<vendor>` / `provider:<kind>`) and
  `last_error` keys, and the board's seat card adds a
  `provider error: <kind>` line. All three read the stored gauge through
  `accounts::read_seat_gauge` and never spawn a provider or write state.
- Tests: the council fleet-lock test no longer orders its foreign lock probe
  with a fixed sleep, which flaked on a slow CI runner. Each seat's store now
  hands the probe a checkpoint and waits for its attempt, including at the
  second seat's own fleet-lock acquire, so the test also fails if convene
  takes the fleet lock per seat instead of once for the batch (the old
  version passed either way).
- CLI: `status --write` is now refused (exit 1) under `MULTIVERSE_READ_ONLY=1`
  before any configured usage provider runs or `gauge-state.json` or
  `status/status.json` is written; `status --json` alone stays allowed. The
  `timer install --status-interval-seconds N` job now runs
  `status --write --trigger timer --interval-seconds N`, so its snapshot's
  `producer.interval_s` is `N` instead of always `null`.
- CI/Tests: `scripts/test_plugin.py` now resolves the `multiverse` CLI through a
  shared helper (`MULTIVERSE_TEST_BIN`, then `${CARGO_TARGET_DIR:-REPO/target}/debug`,
  then `/release`, then `REPO/bin/multiverse`) and fails instead of skipping when
  `CI` or `MV_TEST_PLUGIN_REQUIRE_CLI=1` is set and no binary is found; the CI
  plugin boundary step now sets `MV_TEST_PLUGIN_REQUIRE_CLI=1` and
  `MULTIVERSE_TEST_BIN=target/release/multiverse` so all four real-CLI plugin
  tests run instead of silently skipping.
- Worktrees: clear the diagnostic PID from `.multiverse/worktrees.lock` on
  clean lock release while still holding the `flock`, leaving the lock file
  inode in place so concurrent acquirers stay serialized without leaving a
  stale PID behind after `multiverse worktrees --prune`.
- Usage providers: cap `[accounts.<name>.usage]` `timeout_ms` at `20000`
  with a field-naming config error that never echoes values, and execute
  provider fetches outside `gauge-state.lock` while re-checking
  `min_interval_s` under the lock.
- Gauge store: a locked writer that finds an unparseable `gauge-state.json`
  now renames it to `gauge-state.json.corrupt-<UTC YYYYMMDDTHHMMSSZ>` (a
  `-<n>` suffix keeps same-second quarantines distinct; bytes are never
  deleted), prints one stderr warning naming the quarantined path, and
  proceeds from an empty map, so one corrupt file no longer freezes later
  gauge updates. Readers still fail open to an empty map.
- CLI: `check` now reads seat gauges through `accounts::read_seat_gauge` (and
  `fresh_window_percents`) instead of calling `antigravity_gauge` directly, so
  seats with a configured `[accounts.<name>.usage]` provider agree across
  `check`, `accounts`, `board`, and `dispatch` without spawning providers or
  writing `gauge-state.json`.
- CLI: `check` and `doctor` now report read-only diagnostics for configured
  `[accounts.<name>.usage]` providers (`kind`, `curl` on `PATH`, `auth_env`
  presence, `auth_file` owner-only permissions, `argv[0]` resolvability, `path`
  readability, and stored `last_error` kind) without printing token values or
  file contents.
- CLI: `add`, `new` and `onboard`'s project step write the new
  `[projects.<name>]` table through `toml_edit` instead of appending
  hand-escaped text. Comments and formatting are kept, and the new table
  joins an existing `projects` table, including one written as dotted
  `projects.<x>.path` keys. An inline `projects = { ... }` table is
  refused with a `config error:` line and exit 3 rather than turned into
  an unparseable file. The edited text must load back with the new project
  at its path before the atomic write, and any refusal leaves `config.toml`
  byte-identical. The new table now goes before a trailing comment at the
  end of the file instead of after it.

### Security

- Dependencies: updated `serde_json` in `Cargo.lock` from `1.0.154` to
  `1.0.157` to resolve `RUSTSEC-2026-0649` and `RUSTSEC-2026-0650`.

- Locks: the lifecycle lock now records its holder PID through the held,
  `O_NOFOLLOW`-opened lock descriptor and no longer chmods the lock file by
  path, so a lock path swapped for a symlink while held can no longer
  redirect that write or mode change onto another file. `mv_core::lock`'s
  `LockGuard` gained `file()`, exposing the outermost guard's open lock file.
- Locks: `mv_core::lock` now opens a lock file with `O_NOFOLLOW` on unix and
  sets its `0600` mode on the opened descriptor (`fchmod`) instead of by path,
  so a symlink swapped in after a caller's own symlink check can no longer
  redirect the lock, or its mode change, onto another file. The lifecycle
  sidecar, directives, and Nexus-seed writers drop their follow-up
  chmod-by-path of the lock file.

## [0.1.32] - 2026-12-06

### Added

- CLI: `status --json` now emits `fleet.grants` (status-feed §4a): the
  reserved lane count and one entry per unfinished grant, with due grants
  awaiting sweep shown as `expired`. A missing grant store is an empty
  object; unreadable state or a fleet lock busy past 500 ms is `null`,
  never zero reservations. A new sweep test pins that `--dry-run` reports
  a grant expiring exactly now.
- CLI: `multiverse status --json` now emits `blocked[]` (status feed slice 2):
  for each agent Herdr reports `blocked`, it performs one visible pane read,
  classifies the dialog to `dialog_kind` (`money`, `permission`, `update`,
  `trust`, or `other`) using the shared vendor-aware classifiers, and discards
  pane text in memory without emitting it. Blocked Nexus panes emit `task: null`,
  and an unreachable Herdr emits `"blocked": null` rather than `[]`.
- Usage providers: fetch `http-json` with bounded system curl, bearer auth on
  stdin from an environment variable or an owner-only file, normalized gauges,
  refresh throttling, and preservation of prior observations on failure.
- Status feed: `status --write` atomically replaces `<state>/status/status.json`
  at mode `0600`; `--json --write` also prints the exact snapshot bytes. Pane
  event reconciliation refreshes it under the existing debounce with trigger
  `event`, and `sweep --tick` refreshes it with trigger `tick` (including while
  halted, excluding dry-run and read-only ticks). Plain `status --json` remains
  read-only; neither status mode runs usage providers.
- Seat usage: parse and validate `[accounts.<name>.usage]` with RFC 6901
  mappings, unit/percent scales, row aggregation, and refresh intervals.
  File and direct-argv command providers can normalize into the existing
  atomic gauge store through an explicit refresh API; failures keep the
  previous observation. HTTP configuration is accepted for the next slice,
  without fetching credentials or making requests. Builtin readers and
  `usage_file` retain their behavior; reader/write-path wiring is a later slice.

### Changed

- Docs: updated `docs/proposals/status-feed.md`, `docs/ONBOARDING.md`, and
  `docs/architecture.md` to document shipped operator lane-grant dispatch
  admission (slice 3) and board display (slice 6) in present tense, including
  effective-open reservation math, capacity-only override limits, no
  consumption on failed safety checks, and the unreadable grant-state warning
  and ordinary-cap fallback.

### Fixed

- Release: `scripts/release/sync-public.sh` now pins `CARGO_BUILD_BUILD_DIR`
  and `CARGO_TARGET_DIR` to a stable cache path under
  `${XDG_CACHE_HOME:-$HOME/.cache}/multiverse/sync-public/<hash>` keyed by
  the canonical public-clone path, so repeated releases reuse one Cargo cache
  instead of minting an orphaned `~/.cargo/shared-build/<hash>` directory per
  temporary export.
- CLI: `status --json` and `status --write` read grant snapshots without
  waiting on or creating `dispatch.lock`; unreadable grant state remains `null`.
- CLI: `workers`, `accounts`, and every `board` frame (including `--watch`)
  now read grant reservations from a lock-free snapshot
  (`grant_store::load_snapshot`) instead of taking the fleet `dispatch.lock`,
  so they no longer stall up to 30 s behind a running dispatch and never
  create `dispatch.lock`. Corrupt or unsupported grant state is still an
  error, never zero reservations; grant mutations and dispatch admission
  still hold the lock.
- CLI: `worktrees <path> --merge` now refuses with exit code 3 and an install
  hint when `[secrets_scan] required = true` and `trufflehog` is explicitly
  configured but missing or non-executable, matching missing `gitleaks`
  behavior; when `required = false`, it emits a `WARNING` and proceeds, and
  when `trufflehog` is unconfigured, behavior is unchanged.
- CLI: `multiverse grant` gained optional `--card <card-id>` (validated
  against the project's open backlog cards) and `--brief <path>` flags,
  stored backward-compatibly on `grant-state.json` and shown by
  `grant --list`. Grant mail and Nexus nudges now name the requested
  card/brief, quote a non-default `--reason` without auto-suggesting a
  backlog card, and only fall back to the project's top READY card when
  none of `--card`, `--brief`, or a custom `--reason` is given.
- Tests: stabilize `status_p95_stays_under_budget_on_many_projects` under host
  load with same-run calibration and best-of-3 batches, and disable Git
  auto-maintenance/auto-gc in `mv-cli` test sandboxes so detached maintenance
  cannot race `result_reads_completed_legacy_role_artifact_without_rewriting_it`.
- Test-only: the HTTP usage-provider timeout test checks that curl exited
  with `ps -p`, not a raw `kill`, so the mv-core guard against kill call
  sites passes. The three non-dry-run `sweep --tick` conformance
  scenarios now script the extra `agent list` read made by the status
  snapshot refresh, listed as an intentional divergence from the Python
  oracle.

## [0.1.31] - 2026-12-06

### Added

- CLI: `multiverse grant <project> [--lanes N] [--seat S] [--for 2h]
  [--role R] [--reason TEXT]` reserves fleet lanes for one project in the
  fleet grant store, then mails the project and nudges its live Nexus with
  `You have a granted lane: dispatch <top READY card> now`. A Nexus pane
  showing a dialog, menu, or trust prompt (or reported blocked) is never
  typed into. `grant --list [PROJECT]` shows grants without changing them,
  `grant --revoke ID` releases unused lanes without stopping running
  workers, and `grant --notify ID` sends notices still pending (no READY
  card yet, or the fleet was halted) or retries a failed one once. A
  delivered or possibly-landed notice is never resent. Dispatch does not
  consume grants yet; that comes in a later slice.
- Dispatch: enforced active operator lane grant reservations in fleet/project
  capacity math (`effective_open = live_open + other_project_remaining`),
  preserving other projects' floor gaps after subtracting granted reservations,
  allowing matching granted dispatches to bypass `max_concurrent` and project
  ceilings (and `roles_allowed` only on explicit role/seat grant matches),
  preserving all seat-health, per-seat cap, quota, breaker, halt, and Herdr
  safety refusals, and consuming granted lanes atomically under `dispatch.lock`
  without burning a lane on failed safety checks or launch preparation.
- CLI: `sweep` now expires operator lane grants once per pass (bare and
  `--tick`), releasing only unused lanes and printing one
  `grant <id> expired (<project>): released <n> unused, <m> used` line per
  due grant; `--dry-run` prints the `would expire` form without rewriting
  `grant-state.json`, and an unreadable grant state is reported rather than
  treated as no grants.
- Board: operator lane grants now show on the board. A GRANTS status card
  lists each active grant's project, remaining and used lanes, expiry,
  seat and role, and account cards list grants targeted at that seat. The
  data comes from the same grant projection `workers` and `accounts` use.
  An unreadable grant store renders `?` and is never shown as zero. With no
  active grants the STATUS row is unchanged, and an absent store is not
  locked or created.
- CLI: `workers` text and JSON now report active grant reservations separately
  from live worker counts and configured caps. Account listings and usage show
  seat-targeted grants; untargeted grants appear separately in the account listing.

### Changed

- Lifecycle: production stays running by default; upgrade prep accepts per-project opt-in, requires a current verified backup/stop receipt before readiness, and resumes only stacks recorded as stopped.
- Dispatch: when `grant-state.json` is unreadable or corrupt, emit one stderr
  warning (`warning: grant state unreadable (<err>); grants ignored, ordinary
  caps enforced`), treat grants as absent for admission (no reservation, no
  bypass, nothing consumed), and continue under ordinary fleet/seat/project
  caps; grant consumption paths still refuse on unreadable grant state.
- Docs: the status-feed proposal now records that `status --json` slice 1 is
  built and specifies the planned `fleet.grants` field (shape, unknown vs
  empty, staleness, reservation math, expiry, and the capacity-only operator
  override that never answers a prompt). `ONBOARDING.md` gains an
  "Operator lane grants (planned)" section; no `grant` command exists yet.

### Fixed

- `worktrees --prune`/`rescue`: a lane's own `.multiverse/*.lock` files
  (`worktrees.lock`, `dispatch.lock`, `routing.log.lock`, …), left by a
  prune, merge or dispatch that ran inside the lane, are no longer rescued.
  Their stale pid conflicted with the project's own `worktrees.lock` that
  the running prune holds, so every artifact-holding lane was kept as a
  rescue conflict. `*.lock` files under `tasks/<task>/` are still rescued.
- Engine: menu classification (`attention_reason_for`, `dialog_or_menu_reason`,
  `visible`, `deliver_heartbeat`, `deliver_prompt_to`, sweep nudges, and health)
  is now vendor-aware for Antigravity so its generating footer (`esc to cancel`
  alongside a live spinner / `Generating...` status line or session telemetry
  row) is no longer misclassified as an interactive `menu`. Real Antigravity
  menus/dialogs and other vendors' `esc to cancel` menus remain classified as
  `menu`.
- Docs: sync `README.md`, `docs/parity.md`, `docs/configuration.md`, `docs/architecture.md`, and `docs/proposals/status-feed.md` with the current 35-subcommand CLI surface (including `status --json` slice 1), config loader keys, Codex `packed-refs`/`shared-build` grants, `mv-state::grant_store`, `--into` failed-start id rebinding, Council authorization ordering, plugin-action inventory, and read-only usage/cache behavior.

## [0.1.30] - 2026-12-06

### Added

- CLI: `multiverse status --json` prints the read-only, versioned fleet
  status feed (schema v1 core: `fleet`, `halt`, `seats` from the stored
  gauge, and `projects`). It never writes state, runs usage providers,
  spawns `grok`, or emits paths or secrets. When Herdr is unreachable, its
  fields are `null`, not `0`. The board's owed-reply, mail, last-cycle,
  Nexus and seat-count helpers now live in a shared writer-free module.
- State: add authoritative fleet grant transactions under `dispatch.lock`,
  with atomic owner-only persistence, lane consumption, expiry/revoke history,
  and idempotent notice progress. CLI and admission integration follow separately.

### Changed

- Lifecycle: added a combined regression for hub-first upgrade resume across a
  partial failure and replacement operator halt, and documented the existing
  manifest-aware `up` path in the architecture command map.

### Fixed

- CLI: a re-dispatch (`--into` / `--from-revise`) whose derived task id
  already has a failed-to-start leftover now mints a `-N` collision suffix
  instead of reusing the id and dying with `File exists (os error 17)`.
  Rescue copies of diagnostic captures (`failed-start-pane.txt` and evidence
  files) write a non-clobbering suffixed name when the destination already
  exists, so `worktrees --prune` can proceed without overwriting the original.
- Engine: an Antigravity dispatch no longer records `failed-to-start
  reason=needs-attention` when the screen right after the brief reads as a
  `menu` (Antigravity's generating footer shows `esc to cancel`). The
  delivery check now re-reads a non-trust needs-attention screen up to four
  more times, one poll apart, and records `started` when Herdr reports the
  agent working or the brief is visible as accepted; a menu that persists
  throughout is still `needs-attention`, and a trust dialog still fails fast.
- Herdr: preserve `HERDR_SOCKET_PATH` when running Herdr subprocesses through
  `mv-herdr` (including `live_seat_open_counts` and `live_open_count`), while
  continuing to strip pane, tab, workspace, and other ambient `HERDR_*`
  variables (`20261205-b-ea3454`).
- Codex lanes can write the shared `packed-refs` transaction files needed by
  Git rebase while other branches' loose refs and common Git metadata stay
  read-only. The packed-ref database is shared across branches.
- Codex permission profiles grant Cargo's shared build cache under
  `CARGO_HOME/shared-build` (or `~/.cargo/shared-build` when unset), without
  granting the rest of Cargo home.

## [0.1.29] - 2026-12-06

### Changed

- Lifecycle: bare `up` resumes the upgrade manifest's previously open,
  autostart-enabled projects hub-first, requires explicit bring-up confirmations,
  retains failed attempts for retry, and clears only the original prep-owned halt.

### Fixed

- Seats: an unreadable Herdr open-agent count now shows `open: unknown` in
  `accounts`; dispatch warns and allows selection and admission instead of
  treating the seat as at cap, while retaining fleet-wide `max_concurrent`.
- Dispatch: recognize Antigravity CLI 1.5.25's `> Auto mode:` idle composer
  so ready agents receive their brief without a not-ready timeout, while
  continuing to refuse trust and permission dialogs.
- Antigravity readiness recognizes the single-line `> Auto mode` idle composer,
  including a trailing hint, while preserving dialog checks and the one-retry
  brief delivery limit.
- Conformance: `dispatch-capacity-cap` now expects dispatch to select a
  capped seat with an unreadable open-agent count, with a stderr warning,
  matching the fail-open behavior from 772d42c. `conformance/README.md`
  records it as an intentional divergence from the frozen Python oracle.

## [0.1.28] - 2026-12-05

### Added

- CLI/state: `multiverse backlog retitle <id> <title...>` updates a non-`done`
  backlog card's title and appends a `retitled from: <old>` annotation under the
  same project lock using existing `event=backlog` and `event=annotation`
  routing-log records so older readers keep working (`20261204-b-ed95d8`).

### Changed

- CLI & State: `multiverse upgrade-prep` / `down --for-upgrade` now rescues
  lane `.multiverse/` artifacts via `Worktrees::rescue` before checking
  unrescued output and closing each wrapped project, persisting per-lane
  `rescue_reports` and `rescue_conflicts` into the upgrade-resume manifest.
  Conflicting bytes keep the lane and workspace open without overwriting
  existing files, identical artifacts are idempotent, regenerable task caches
  stay skipped across both rescue and `lanes_holding_unrescued_output`, and
  busy agents continue to prevent close.
- Accounts & dispatch quota pacing: extended the Claude `seat-usage/claude.json`
  reader and quota selector for provider schema v1 — checking the `version` major
  number (unknown major versions report `unknown`, never a misparse), preferring
  `observed_at` over `checked_utc` for staleness, slowing pools whose
  `projected_threshold_at` falls before `resets_at` to `at_ceiling_limit` with a
  logged reason, and skipping seats whose `rate_limited_until` is in the future
  like the hard ceiling until expiry.
- Lifecycle: upgrade prep now wakes idle Nexus panes directly while halted,
  refuses blocked and dialog panes, captures card restart notes and original
  ask/mail references, and replays those references in pending resume seeds
  without duplicating asks or advancing inbox cursors.

### Fixed

- Tests: make mixed lifecycle wrap/timeout coverage deterministic and keep
  fixture Git maintenance from racing the legacy-result read-only snapshot.
- Conformance: refreshed `conformance/history/runner/Cargo.lock` so its
  workspace crates (`mv-core`, `mv-config`, `mv-herdr`, `mv-state`) match the
  workspace version (`0.1.27`) and documented `--locked` runner test/clippy
  commands pass; added a workspace-version parity check to
  `conformance/run_all.py` so future release version bumps fail CI and release
  exports if the history runner lockfile drifts.
- CLI: backlog `--source` accepts references such as `proj#6000`, preserving
  them through routing-log history reads.
- CLI: read-only dispatch roles accept `--input` as absolute read-in-place
  pointers in the brief; writing roles keep copying inputs into their lane.
- Claude gateway pool usage now requires an explicit per-account `usage_file`,
  keeping independent subscriptions on their own statusLine gauges. Pool
  availability drives quota pacing; the worst account is shown separately.
- Dispatch: recognise Antigravity's `? for shortcuts` / `Auto mode` idle
  footer during startup so the first brief can be delivered even without a
  lone `>` prompt. Delivery still retries once before reporting a missed
  brief, and trust dialogs remain unanswered.
- Tests: serialize Grok account file and stored-gauge checks with tests that
  override the process-wide Grok probe and read-only environment.

## [0.1.27] - 2026-12-05

### Added

- CLI: added `multiverse upgrade-prep` and its alias `multiverse down --for-upgrade`, consuming `mv-state`'s durable lifecycle manifest (`<fleet state dir>/lifecycle/upgrade-resume.json`) to halt dispatch first with recorded halt ownership, wrap and close open Nexus workspaces deterministically (hub last) with a live per-project progress view, persist retryable `failed` state while continuing independent projects on errors/timeouts, and print `Safe to shut down / upgrade now` only when every selected project completes.
- Dispatch: added repeatable, ordered `--prefer <seat>` on `multiverse dispatch`
  and multi-seat `multiverse accounts prefer <seat>...` / `--clear` stored in
  fleet runtime state (`$HERDR_PLUGIN_STATE_DIR/fleet-prefer.json`). `--prefer`
  overrides the fleet default; both move eligible preferred seats to the front
  of the role's chain while still honoring eligibility checks, quota soft
  ceiling caps, and quota hard ceiling skips, and log the active preference in
  `ACCOUNT SELECTION` (`prefer`, `outcome`, `reason`) and `routing.log`.
- Docs: add the fleet status feed proposal and confirmed status widget requirements;
  it awaits maintainer approval and implements no behavior.

### Changed

- CLI / Board: `multiverse start` on the `multiverse` hub now opens an unfocused
  `board` tab whose pane is also named `board` and runs `board --all --read-only`
  once by default (no `--watch`), opting into `--watch` only when explicitly
  requested via `start --dashboard` or `[board].dashboard_tab` (`true` or
  including `"multiverse"`). Because the hub board runs inside a shell-backed
  tab rather than a standalone plugin pane, quitting `--watch` with `q` returns
  to the shell instead of closing the pane/tab, and stale tab records whose
  pane is missing from `pane list` (or with `pane_count = 0`) are detected and
  reopened. One-shot `multiverse board` on a TTY now clears the screen before
  drawing and derives `--limit auto` height from the live window rows
  (`TIOCGWINSZ`) on every run without overflowing narrow stacked layouts.

### Fixed

- Dispatch: capture redacted visible pane text into
  `<task_dir>/failed-start-pane.txt` (mode `0600`) before closing the pane on
  failed-to-start dispatches (including `not-ready-timeout`) across every
  vendor, so startup/readiness failures leave pane evidence inside the task
  directory even when the pane is closed.
- CLI: `board --read-only` (and `MULTIVERSE_READ_ONLY=1`) no longer writes
  `claude-token-scan-cache.tsv` or records Codex gauges into the fleet state
  dir, reading existing caches passively instead.
- CLI: read paths (`board`, `accounts`, `accounts usage --json`, and
  `MULTIVERSE_READ_ONLY=1 accounts usage`) no longer spawn `grok usage --json`;
  they read passively from `gauge-state.json` and the Grok seat-usage file,
  leaving live Grok probes to write paths (`sweep --tick` and plain `accounts
  usage` without `MULTIVERSE_READ_ONLY=1`).
- Dispatch: `multiverse dispatch --reviewing <task>` now resolves fix-round
  tasks dispatched with `--into` or `--from-revise` (including multi-round
  chains) through `.multiverse/routing.log` to their owning lane before
  diffing, resolving author vendor exclusions, and recording review markers,
  and names the owning lane task in the error when that lane truly has no
  branch to diff against.
- Conformance: hub start now checks the default unfocused `board` tab and
  `board` pane running once, replacing the obsolete live plugin-pane transcript.

## [0.1.26] - 2026-12-04

### Added

- Dispatch quota pacing orders fresh seat gauges by window headroom,
  limits seats at 88% used to one concurrent lane, and skips seats at 93%
  with fallthrough. Configure `[dispatch_quota]`; dispatch selection
  reasons explain pacing and ceilings. Nexus checks usage headroom before
  dispatching.
- State (`mv-state`): added the schema-versioned fleet lifecycle manifest
  model and storage (`lifecycle/upgrade-resume.json`) under the fleet state
  dir, with a sibling advisory lock (`upgrade-resume.lock`), atomic
  owner-only (`0600`) persistence, explicit lifecycle states
  (`preparing`/`ready`/`resuming`/`failed`/`consumed`), and fail-closed
  validation for unknown schema versions, mismatched state-dir/project
  paths, and project/ask/mail/queue references.
- Accounts/Board: Claude seats now read Home's seat-usage JSON at
  `<fleet state dir>/home/.multiverse/seat-usage/claude.json` (or per-account
  `usage_file`), normalizing accounts with room/total, worst weekly usage
  relative to threshold, next weekly reset, and `checked_utc` staleness into
  `multiverse accounts`, `multiverse accounts usage` (text and `--json`), the
  board ACCOUNTS card, and `gauge-state.json` while never exposing `source`.
- Plugin: added `[[events]]` hooks in `herdr-plugin.toml` for
  `pane.agent_status_changed` and `pane.exited` (`scripts/reconcile-event.sh`)
  to wake a debounced, status-file-gated `multiverse tasks --reconcile` for
  the pane's project without inferring completion from Herdr's agent label.

### Changed

- CLI: bare `multiverse start` now resolves the registered project for the
  current working directory (including the `multiverse` hub when run from its
  home directory), focusing its open Nexus pane if already running or starting
  it as `multiverse start <project>` otherwise; outside any registered project,
  it keeps the configured-projects listing and adds a one-line hint.
- Agent prompts: Builder lanes run targeted checks defined by each project's
  guidance, with capped Rust, Python, and Go commands as examples; the project's
  Nexus owns the single full-suite run per merge or release, with shared-host
  caps and one-heavy-job rules preserved.

### Fixed

- Dispatch pre-trusts only its own Antigravity task worktree when its project
  root is already trusted, preserving existing settings with an atomic write.
  Other cases retain the unanswered `needs-attention:trust-dialog` behavior.
- Configuration docs explain Antigravity's conditional folder trust and the
  Codex `--no-daemon` flag that makes pre-written trust visible at launch.
- Tests: resolve `CARGO_MANIFEST_DIR` at runtime through a shared test helper
  (`tests/support/manifest_dir.rs`, falling back to `env!("CARGO_MANIFEST_DIR")`
  when unset) across all Rust test sites so test binaries reused across
  worktrees through a shared Cargo build-dir read the active checkout rather
  than a stale or pruned compile-time path.

## [0.1.25] - 2026-12-04

### Added

- Plugin: add a pane-context task inspector and a global reclaim preview.
  Both report through Herdr's plugin command log and never close panes or
  reconcile outcomes. `tasks --for-pane` reads task details by pane ID or
  exact agent name; `tasks --read-only --reclaimable` now prints the preview.

### Changed

- Docs: `config.example.toml` and `docs/configuration.md` now show that
  every role whose chain names an antigravity account needs
  `antigravity = "<model id>"` under `[roles.<key>.models]`, list the
  `agy models` ids (`gemini-4-neon|carbon|hydrogen-{low,medium,high,xhigh}`),
  and say a missing line fails the whole config at load.

### Fixed

- Dispatch: an Antigravity (`agy`) pane is not prompted until its idle
  `>` composer is on screen, and the brief is confirmed delivered (the
  pane leaves idle for working, or the screen shows the prompt). One
  retry; a second miss is `needs-attention:brief-not-delivered` naming
  the pane and worktree. A trust dialog is still reported and never
  answered.
- Protect Antigravity panes with running background tasks from dispatch and
  `tasks --reclaimable` cleanup, and show them as working in `workers` even
  when Herdr reports idle/done. Unreadable Antigravity panes stay open.
- Codex: interactive launches now pass `--no-daemon` so the TUI reads the
  seat's pre-written folder-trust entry from `$CODEX_HOME/config.toml`
  instead of a shared app-server daemon that would not reload it. A
  still-parked trust dialog warning also names the worktree next to the
  task and pane.
- CLI: `tasks` and the board treat an Antigravity (`agy`) pane whose
  screen shows a running background task (`N task(s)` in the footer, or a
  `● [HH:MM:SS] … running` line) as running (`waiting-on-task`) rather
  than stalled / possibly frozen, even when Herdr reports the agent
  idle/done with no status file.
- CLI: `multiverse accounts` quota lines show each window label once
  (`weekly limit: 45% left · resets …`) instead of repeating the same
  string after the reset clock. A Claude seat still lists session and
  weekly as two lines.
- CI is green again: the `--from-revise` live-dispatch test supplies its own
  `HERDR_PANE_ID` instead of inheriting the developer's Herdr pane, and the
  Linux-only unused `timed_out` helper no longer fails `clippy -D warnings`.

## [0.1.24] - 2026-12-04

### Added

- CLI: `dispatch <path> --from-revise <task-id>` re-dispatches a
  scope-blocked task from its original `brief.md` plus a
  `"Scope widened from the revise sidecar of <task-id>:"` section quoting
  its `revise` sidecar, reusing the existing lane via `--into` when the
  worktree still exists or carving a fresh lane otherwise (`--dry-run`
  previews the merged brief and target lane without writing).
- Accounts/Board/Sweep: Grok seats now read weekly quota usage from
  `grok usage --json` (preferred, bounded timeout) with fallback to
  `<fleet state dir>/home/.multiverse/seat-usage/grok.json` (overridable
  via `[accounts.<name>].usage_file` or `MULTIVERSE_GROK_USAGE`), convert
  local reset clocks to UTC, honor six-hour and past-reset staleness, and
  feed `multiverse accounts`, the board, and `sweep`'s weekly quota park.
- CLI: `multiverse accounts usage --json` now includes each account's
  `pool` and structured `gauge` (`percent_left`, `label`, `resets_at`,
  `observed_at`, `stale`) on a single JSON line for StatusWidget.

### Changed

- CLI: `start multiverse` opens the live plugin dashboard pane
  (`board --all --watch --read-only`) on the hub without stealing focus,
  and leaves an existing `Multiverse Dashboard` pane in that workspace
  alone. The one-shot `board` tab is only a fallback when that open fails.

### Fixed

- CLI: `dispatch --into <lane>` now reclaims the lane's own idle/done pane
  when its task has a terminal status, without requiring `--force`. It uses
  the existing reclaim identity and lane checks and refuses working panes.
- Quota gauges age each window independently after a Claude banner update,
  so old session readings cannot become fresh DRAINING evidence. Session
  banners preserve a stored weekly headline and reset clock; legacy gauge
  files continue to use their shared observation time.

## [0.1.23] - 2026-12-04

### Added

- Plugin: `multiverse-dashboard` action ("Multiverse: Open live board")
  focuses an already-open live board pane in the current workspace or
  session, or opens the `dashboard` pane if none is open. Example
  keybinding is in `docs/install.md`.

### Changed

- CI and packaging: added explicit `timeout-minutes` to every job in
  `.github/workflows/ci.yml`, `conformance.yml`, and `release.yml`, and
  repointed tracked repository references to
  `BamBam4275-ORG/herdr-multiverse` (including `Cargo.toml`'s `repository`
  field and `scripts/bootstrap-plugin.sh`).
- Prompts: new `remote-builds` skill for capped cargo/test runs on a
  shared build host; Builder points at it from the suite section. Nexus
  reads every live lane before answering an incident, and names producer
  plus consumer (or files plus direct call sites) on a data-path brief.

### Fixed

- Codex: a `dispatch --into` round's fleet permission profile grants the
  target lane's private gitdir and checked-out `refs/heads/multiverse/<lane>`
  ref, rather than a ref named after the new task id, so Codex can commit
  on a fix round.

## [0.1.22] - 2026-12-04

### Added

- Accounts: Antigravity is a seat kind (`kind = "antigravity"`, Herdr
  `--kind agy`) with `--mode auto --dangerously-skip-permissions`, optional
  `--model`/`--effort`, and Home's `antigravity.json` as the "model quota"
  gauge (lowest model `left_pct`; missing or stale is no gauge).

### Removed

- CLI: `--reap` on `worktrees --prune` and `tasks --reclaimable` is gone.
  Lingering lane processes are reported (pid, command, cwd) and the
  operator ends them by hand. `--merge` names leftover holders the same
  way and never signals them.

### Fixed

- Kill only a process group this process created for a child it still
  holds (`mv_core::proc::kill_own_group`). Tests no longer call `pkill`
  or `/bin/kill` on a pid found by `ps` or a cwd scan.
- CLI: `timer install --dry-run` on Linux without `systemd --user` is
  accepted by the integration test against the crontab-fallback phrasing
  (`nothing was written`).

## [0.1.21] - 2026-12-04

### Added

- CLI: `dispatch` refuses a project whose `.multiverse/passdown.state` is
  `quota-pending` or `quota-wrapped` (card `20261130-b-f39dae`, slice 6).
  Exit 1 names that the project is quota-parked, the weekly reset clock
  when the park record or `PASSDOWN.md` has one, and how to resume (a
  backup seat from `quota_backup_accounts` immediately, else the same
  seat at that reset; `sweep --tick` / `multiverse timer` drive it).
  `--dry-run` reports the same refusal. `--force` overrides and prints
  the overridden reason. Fleet `pending`/`wrapped`/`up` do not refuse.
- CLI: `multiverse timer install|uninstall|status` installs an opt-in host
  clock for the Nexus quota park. It runs `sweep --tick` every
  `--interval-minutes` (default 60) outside any Nexus, through a macOS user
  LaunchAgent (`multiverse.sweep-tick`) or a Linux `systemd --user` timer,
  or prints a crontab line when systemd is absent. The job runs
  `MULTIVERSE_INVOCATION` when set, else the binary's path as invoked,
  never resolved, so a relinked `PATH` symlink carries it across upgrades.
  It gets absolute `MULTIVERSE_CONFIG`/`MULTIVERSE_STATE_DIR`, a minimal
  `PATH` (the binary's and `herdr`'s directories, then the system ones), and
  logs to `<state dir>/sweep-tick.log`. `--dry-run` writes nothing, and
  `uninstall` removes only the files `install` wrote. `status` ends with a
  `backup tick: needed|not needed` verdict, and the home Nexus seed runs its
  backup `sweep --tick` once per cycle unless that verdict is `not needed`.
- `sweep --tick` parks Nexus projects on a nearly spent weekly quota
  (slice 3 of card `20261130-b-f39dae`). New top-level knob
  `quota_wrap_percent_used` (default 90). When the interactive seat's
  pool has a fresh weekly reading at or above it, every project with a
  live Nexus on that pool, Home included, gets `quota-pending` and the
  quota wrap prompt with the reset clock, plus one urgent notify per pool
  (`quota-wrap:<pool>`). A session window at the threshold only notifies.
  Later ticks close a `quota-wrapped` project once its agents are idle,
  and write a stub `PASSDOWN.md` plus `quota-wrapped` for a project still
  pending after 30 minutes. A halted fleet, `MULTIVERSE_READ_ONLY=1`, or a
  missing or stale gauge parks nothing; `--dry-run` writes nothing.
  Resume is not automatic yet.
- `sweep --tick` folds each `kind = "claude"` pool's statusLine sidecar
  into the gauge store every tick, so DRAINING and dispatch selection no
  longer wait for someone to run `accounts` (card `20261203-b-dca169`).
- Nexus seeds: project and home Nexus prompts gained a "Quota park"
  section next to "Fleet down / Fleet up", and `passdown.state` now
  recognizes `quota-pending`/`quota-wrapped` alongside `pending`/`wrapped`/`up`
  (groundwork for the hub's weekly-quota park; the hub side lands in a later
  release). `down`/`up` still treat only `wrapped` as a finished fleet wrap.
  Existing seeds read as a stale role prompt in `check` until reseeded.
- `sweep --tick` resumes a quota-parked Nexus (card `20261130-b-f39dae`,
  slice 4): a `quota-wrapped` project whose workspace is closed starts
  through `start`'s launch path on its own seat once the park's reset has
  passed, or immediately on the first healthy seat in the new
  `quota_backup_accounts` config list (default: the interactive seat's
  other same-kind accounts). A resumed pool is not re-parked on a reading
  taken before the park's reset (60 minutes when the clock was unknown),
  a Nexus on a backup seat is judged by that seat's pool, and the tick
  sends `quota-resume:<pool>` and `quota-fallback-low:<pool>` notifies.

### Fixed

- `down` reports a closed, quota-parked project (`quota-wrapped` with a
  non-empty `PASSDOWN.md`) as `already parked (quota)` instead of
  `SKIPPED` with a non-zero exit.

## [0.1.20] - 2026-12-03

### Added

- CLI: a `kind = "claude"` seat can now show a usage gauge in `accounts` and
  `accounts usage` without a live pane. The data comes from Claude Code's
  statusLine. `multiverse accounts statusline --install <account>` sets only
  the `statusLine` key in that seat's `<config_dir>/settings.json` and keeps
  every other key byte for byte. `--dry-run` prints the diff and writes
  nothing, and `--uninstall` removes the key. Both refuse to replace or
  remove a statusLine that Multiverse did not write unless you pass
  `--force`. The installed command reads the statusLine stdin JSON
  (`rate_limits.seven_day` and `rate_limits.five_hour`) and keeps only
  those two windows in a per-pool sidecar under the state dir
  (`claude-usage/<pool>.json`). It prints one short line such as
  `wk 42% · resets Thu 17:00 · 5h 12%`, and on any error it prints
  `usage n/a` and exits 0. `accounts` records the sidecar in the pool's
  stored gauge (unless `MULTIVERSE_READ_ONLY=1`) with the weekly window as
  the primary `% used` and its reset clock in UTC. A newer pane-banner
  reading still wins, and the six-hour staleness rule ages the reading from
  when the statusLine ran. Claude banner reset clocks now also resolve
  `PT`/`PST`/`PDT` and `ET`/`EST`/`EDT`.

### Changed

- Docs: the newer-release warning `multiverse check` prints is documented
  where operators look: `docs/install.md`'s "Upgrade to the latest
  release" (what it says, the unchanged exit code, the 3-second
  `git ls-remote` lookup that stays quiet offline or without `git`), the
  `release-check` cache in `docs/configuration.md`'s state directory
  description (24 hours; 1 hour after a failed lookup), the
  `MULTIVERSE_READ_ONLY` and new `MULTIVERSE_ALLOW_TEMP_PROJECTS` rows of
  its environment-variable table, and a row in `docs/ONBOARDING.md`'s
  "Reading check output".

### Fixed

- `worktrees --prune`: a registered lane whose own `.git` file is missing is
  now kept with a reason naming that path instead of being judged clean or
  dirty by the parent project repository, and a lane whose removal fails is
  kept with that failure as its reason instead of aborting the whole pass,
  so every later lane is still pruned.

## [0.1.19] - 2026-12-01

### Added

- CLI: `multiverse check` warns when a newer release tag exists than the
  running version, pointing at `docs/install.md#upgrade-to-the-latest-release`.
  It is a warning only (the exit code is unchanged), looks the tag up with a
  3-second `git ls-remote`, stays quiet when offline, timed out, or without
  `git`, and caches the answer in the fleet state directory's `release-check`
  file (24 hours; a failed lookup, 1 hour). The lookup is skipped under
  `MULTIVERSE_READ_ONLY=1` (so every plugin action but `start`) and under
  `MULTIVERSE_ALLOW_TEMP_PROJECTS=1` test and rehearsal sandboxes.

### Changed

- Docs: `docs/install.md` gained an "Upgrade to the latest release" section
  with copy-paste POSIX sh steps: look up the newest tag (with `gh` or
  `git ls-remote`), rerun `herdr plugin install --ref <tag> --yes`, confirm
  with `multiverse --version`, and re-point a stale `PATH` symlink at the
  new install's `bin/multiverse`. The README's install section links to it,
  since `herdr plugin update` keeps re-fetching the tag already installed.

### Fixed

- `worktrees --prune`/`--merge` and `dispatch --into` no longer refuse on
  macOS with "ps listed an unreadable row" when a host process runs as
  `nobody` (uid -2, e.g. `distnoted`): the cwd probe reads the uid as
  signed and skips other users' rows; a non-numeric pid or uid still
  fails closed.
- CLI: `worktrees --prune` no longer keeps a clean, failed-to-start lane on a
  bare "No such file or directory (os error 2)" when its `done` status has no
  `result.md` (even with `--force` after `--rescue`). A missing `result.md` is
  now treated as absent, like a missing status file: `--force` or a terminal
  outcome already in the routing log lets prune remove the lane. Otherwise
  prune keeps the lane and names the missing file. Dirty and unmerged lanes
  are still refused, and guarded file-read errors now name their path.

## [0.1.18] - 2026-11-24

### Changed

- CLI: `multiverse add` and `multiverse new` now write the same
  recommended chain set as `onboard`, replacing the Python CLI's
  vendor-family order: Artisan leads off Builder's vendor, Scout and
  Archivist lead on the cheap seat, local seats appear only last in Scout
  and Archivist, `roles_allowed` and `lend_interactive_to_workers` are
  honoured, and Seer is no longer moved off Critic's lead. This is an
  intentional break from Python parity: chains written by `add`/`new`
  differ from what the Python CLI wrote for the same seats.
  `docs/ONBOARDING.md` now says that `add`, `new` and `onboard` write
  identical chains.
- CLI: `multiverse check` now links its missing-gitleaks note and its
  "NOT inside a Herdr pane" warning to `docs/ONBOARDING.md#gitleaks` and
  `#outside-a-herdr-pane`, like its other notes and warnings.
- CLI: every fleet-cap refusal now leads with the `workers N/CAP` count
  `multiverse workers` prints — `council`'s own refusal and the
  `--wait-for-seat` "waiting for fleet capacity:" progress line as well as
  `dispatch`, which already did. All three now share one message, so they
  cannot drift apart again.
- Docs: `docs/architecture.md`'s commands table no longer lists ported
  features as missing. `start` names the concurrency lock, Claude deny-list
  launch wrapper, dashboard tab, seed dispatch-availability table and
  agent-naming budget as ported; `dispatch`, `council`, `tasks`, `board`,
  `presence` and `new` rows now match their command modules.

### Fixed

- CLI: `tasks --reconcile` and `sweep` now re-deliver a dispatch brief
  that never landed because the pane was still on a folder-trust dialog
  when readiness ran out. Once a later pass finds that AWAITING task's
  pane idle at a composer (evidence still `needs-attention:trust-dialog`,
  no `event=started`), the brief is sent once and `event=started` is
  appended. A read-only / `--dry-run` pass reports `would re-deliver` and
  sends nothing.
- CLI: `worktrees --prune` now treats an existing
  `refs/multiverse/archive/<task>` that already holds exactly the branch
  tip as archive authority, alongside patch-id and a Scout/Seer `retire`
  sidecar: the lane is removed and its branch retired, reported
  "archived at <sha>", with the ref kept. An archive ref at any other
  commit keeps the lane, naming both commits. A lane whose branch was
  already deleted no longer fails with git's "Needed a single
  revision": after the usual checks against the checkout's own last
  commit (which must still be on some ref) its state is rescued, the
  worktree removed, and the branch reported "branch already retired",
  without `--force`.
- `council --yes` no longer seats councillors past `max_concurrent` while
  `multiverse workers` reads the fleet as full. Convene admission now asks
  Herdr for a fresh listing under the fleet lock every time, as dispatch
  admission does, so a live worker pane with no task history holds its
  slot. Before, admission skipped the listing whenever its cheaper count
  from task history had room. If Herdr cannot be asked, every unrecorded
  worker lane still counts.
- Codex lanes: the `fleet` permission profile isolates a lane more
  tightly.
  - Each level beside the worktree is now denied with complement globs
    instead of a list of the entries that existed at launch, so a later
    lane's worktree, a new sibling project, or a new file under the
    project's `.multiverse` is denied too. A level whose path or kept
    names fall outside `[A-Za-z0-9._-]` still uses the launch-time list.
  - A writer lane's `<common>/.git/worktrees` is narrowed to `read`, so a
    later lane's gitdir is not writable.
  - A lane can no longer write what git reads as configuration: the
    common gitdir's `config`, `config.worktree`, `info` and `modules`, and
    the lane gitdir's `config.worktree`, are now `read` beneath the
    gitdir's `write`. Before this, a lane could set `core.hooksPath` or
    `core.fsmonitor` and have it run unsandboxed later in the main
    checkout. Lane commit, rebase and fetch still work; which refs a
    lane may write is narrowed further below.
  - Exact `deny` keys whose path contains `*`, `?`, `[` or `]` are now
    backslash-escaped, because Codex reads such keys as globs and left
    them readable. A `read` or `write` grant on such a path cannot be
    expressed to Codex at all, so the launch is now refused with a clear
    error instead.
  - Lanes can now read the project's `roster.toml` and `.venv`, keep
    `.tmp*` sidecar temp files, and keep `~/.config`/`~/.local` when the
    project sits directly in `$HOME`. An unreadable `roster.toml` is
    treated as absent, so a denied sibling project's roster no longer
    breaks every lane-side `multiverse` call.
- Worktrees: on macOS, the live-cwd check behind `worktrees --prune`,
  `--merge`, `adopt` and every other lane removal is more careful.
  One host-wide `lsof` pass that lists nothing is no longer taken as proof
  that no process is using the lane: when that pass names no holder, a
  second pass rechecks every pid `ps` lists, and the lane is removed only
  when both passes agree. An `lsof` warning on stderr, partial output (a
  process with no cwd, a cut-off line, or a pass that misses this process
  itself), or a holder found only by the recheck now keeps the lane and
  gives the reason. Each `lsof`/`ps` call is also bounded by a
  deadline; a hung probe is killed and treated as unknown, so the command
  refuses or keeps the lane with a timeout reason instead of holding the
  fleet and project locks forever. A loaded host had seen `--prune`
  remove a lane while a live process was still using it as its cwd.
- Worktrees: on macOS, the per-pid `lsof` recheck of a lane's live-process
  cwd now covers only this user's own pids, skips host/port/login lookups,
  and gets a deadline that scales with its pid count (30ms each, 10–20s)
  instead of a flat 10s, so a loaded host no longer refuses with "per-pid
  lsof recheck timed out". Fail-closed rules are unchanged.
- `onboard`: a `CLAUDE_CONFIG_DIR` / `CODEX_HOME` / `GROK_HOME` answer
  starting with `~` or `~/` is now expanded against `HOME` (`~user` is
  not), and an answer that is still not absolute is asked again, up to
  three tries, instead of ending the run with exit 3 and discarding every
  earlier answer. After the third unusable answer onboard still stops with
  exit 3 and writes nothing.
- Dispatch: if a pane's agent never starts — no `agent list` entry, a
  blank pane for the whole readiness wait, or (for a command-routed seat)
  `Herdr never detected an agent` — the dispatch closes that pane and
  retries once in a fresh one. A second miss is recorded
  `failed-to-start` with the new `reason=never-started`. A trust dialog, a
  busy agent, a brief that never submitted, a bad command or a spawn
  failure is still not retried. Readiness and prompt budgets for
  `dispatch` and `council` now stretch with the host's 1-minute load per
  CPU, up to 3x.
- Codex fleet permissions keep the common Git directory read-only and grant
  writers only shared objects, their private worktree metadata, and their own
  `multiverse/<task>` branch ref, reflog, and lock files. Other branches, tags,
  remote-tracking refs, `packed-refs`, and the main checkout's metadata cannot
  be rewritten, including refs created after launch. A reader, detached lane,
  or lane on a different branch gets no shared ref writes. Nested refs cannot
  be created through the task ref's file grant. Updating a packed task ref
  writes a loose ref; packing/deleting packed refs remains an outside-lane
  operation. Fetch with `--no-tags --refmap= <remote> <branch>` writes only
  objects and the private `FETCH_HEAD`.
- State: on macOS the host-wide `lsof` cwd pass behind `prune`/`merge`/`adopt`
  now reads only this user's processes (`lsof -u <uid>`, still with no
  name/port/login lookups) and shares the per-pid recheck's pid-scaled
  deadline (30ms per same-uid pid, clamped to 10–20s) instead of a flat 10s,
  so it no longer fails closed with "host-wide lsof timed out" on an ordinary
  busy host. `ps` now runs first so its pid count sizes both passes;
  fail-closed behavior is unchanged.
- CLI: `worktrees --merge` now ends a lane's leftover ssh ControlMaster
  mux master (`-M`, `ControlMaster=yes|auto` with a ControlPath, or the
  `[mux]` title) and `ssh -W host:port` proxy, the processes a
  `docker --context` over ssh leaves in the lane cwd, whether or not they
  are orphaned or the pane is gone. Before, the merge refused "lane has a
  live process cwd" for the whole `ControlPersist` window. A master gets
  `ssh -O exit -S <socket>` and then SIGTERM; a proxy gets SIGTERM.
  `tasks --reclaimable` reap uses the same ssh classifier and ender: it
  ends a master or proxy in a dead lane, and it now names an interactive
  ssh or a plain remote command there and never signals it.
- CLI: `worktrees --prune --reap` now leaves interactive and plain-command SSH
  sessions alone, naming their pid and command as kept holders. Prune and
  `tasks --reclaimable` share the same reaper, which still ends SSH mux masters
  and `-W` proxies in dead lanes.
- Dispatch: a command-routed seat no longer types its multi-KB launch line
  (the Codex fleet permission table included) into the pane, which Herdr
  refused once the terminal was in canonical mode with a 1024-byte line
  limit. The line is written byte-for-byte to the task's `launch.sh`
  (mode 0700) and `pane run` sources it with a short `cd … && . …` line.
  Every `pane run` caller now refuses a line of 1024 bytes or more with a
  clear error instead of relaying Herdr's retry advice.
- Board: `board --color auto` now colors inside a Herdr pane when the
  pane's `TERM`/`COLORTERM` confirm a color terminal, instead of always
  staying off there. `NO_COLOR` and `--no-color` still win.
- Board: `board --watch` turns the board's SGR color codes into ratatui
  cell styles instead of drawing them as literal `[92m` / `[0m` text.

## [0.1.17] - 2026-11-23

### Added

- Sweep: a Claude lane whose own background job finished without waking it
  now gets one stall wake ("wake: your background job has finished — check
  its output, continue, then write result.md and status"). It fires only
  for an idle lane with no result whose finish nudge is already spent,
  whose pane shows `⏺ Background command "…" completed (exit code N)` after
  its last turn-end line with only an empty composer below, and whose pane
  text has not changed for 15 minutes (host sleep discounted). Each lane is
  woken at most once (`.multiverse/stall-wake-memory.json`; unchanged-pane
  timing in `.multiverse/idle-pane-memory.json`). Sweep prints
  `woke stalled: <ids>`. Under `--dry-run`, a halt, or
  `MULTIVERSE_READ_ONLY=1` it prints `would wake stalled: <ids>` and writes
  neither file, so the preview only appears once a real sweep has already
  started the 15-minute clock. Codex lanes are not woken yet.
- Docs: `docs/ONBOARDING.md` covers setup for each vendor (Claude, Codex,
  Grok, local), the nine roles, chains and a recommended default set, model
  tier choice, a day-one command cheat sheet, and a legend for every status
  word the board and `workers` print. Setup starts from
  `multiverse onboard` and explains the built-in `multiverse` home hub.
  The README links it from a new Documentation section.
- CLI: most `check` notes and warnings now end with
  `see docs/ONBOARDING.md#<section>`, pointing to the section that explains
  them.
- CLI: `multiverse onboard` walks first-run setup. It asks for your first
  project, which vendor seats to include, which of them is your
  interactive Nexus seat, and exact model ids (or leaves a tier
  placeholder that `check` lists), then writes the recommended chain set
  from `docs/ONBOARDING.md` for the seats you chose. A seat whose config
  directory shows no login is listed as `not logged in` or
  `login unknown`, with its sign-in command. Every answer is checked
  before anything is written: a project path that is not a git repository
  or an answer that is not y/yes/n/no is asked again (up to three tries),
  and declining model tiers so that no role can run is refused (exit 3).
  On an existing config, onboard never replaces the file. It first copies
  it to `config.toml.bak-<UTC stamp>`, then merges the new seats in with
  targeted edits, keeping projects, accounts, comments and hand-set
  models. A file that is not valid TOML is refused. `--non-interactive`
  applies the defaults, `--yes` skips the confirmations, and `--dry-run`
  prints the plan without writing. With `--start`, a failed start exits
  with `start`'s own code.
- CLI: `multiverse workers` now records any finished outcomes that have
  not been recorded yet before it prints, unless `--read-only`.
- Dispatch: Codex lanes now have a real read boundary. Every dispatched
  and council Codex seat starts with a `fleet` permission profile
  (`-c default_permissions="fleet"`, always defined on the same command
  line) that extends `:workspace` and denies everything beside the path
  from the project's parent down to the worktree: sibling projects, the
  main checkout and other lanes, including other lanes' git directories
  under `.git/worktrees/` and `.git/hooks`. The lane's worktree and gitdir
  stay writable. A lane can still use `multiverse activity update`,
  `activity inbox --peek` and `scratch`, and write its own `result.md` and
  `status`; other tasks, briefs, inputs, evidence and `PASSDOWN.md` stay
  denied. A project that sits directly in your home directory also denies
  its home-level siblings, except the toolchain directories builds need.
  See "Codex lane isolation" in `docs/configuration.md`.
- Board: colour is now off unless the terminal confirms it supports it:
  stdout is a terminal, `TERM` is not `dumb`, and `COLORTERM` is set or
  `TERM` contains `color`, `256` or `xterm`. Inside a Herdr pane
  (`HERDR_ENV=1` or `HERDR_PANE_ID` set) colour stays off, so a board tab
  no longer shows stray `[92m` text. `board --color {always,auto,never}`
  (default `auto`) and `[board].color = true` turn colour on anyway,
  including inside a Herdr pane or when piped. `--no-color` and a
  non-empty `NO_COLOR` always win.

### Changed

- Docs: the README, `docs/architecture.md`, `docs/configuration.md` and
  `docs/parity.md` now match current behaviour, covering prompt delivery,
  the `activity`, `onboard` and `workers` commands, the idle-pane and
  stall-wake memory files, failed-to-start evidence and `reason=` tags,
  Go cache paths, orphan-prune `kept build-dir` lines, `board --color`,
  and `--reap` / `--prune` output.
- Docs: the Chains section of `docs/ONBOARDING.md` no longer claims the
  recommended chain set keeps Seer and Critic on different vendors. In
  the set `multiverse onboard` writes, both start on the Codex (ChatGPT)
  seat. The section now says so, and notes that `multiverse add` and
  `multiverse new` do move Seer's first seat off Critic's vendor.

### Fixed

- Sweep: a Claude lane parked on `Waiting for API response · will retry in
  … · check your network` now gets the stuck-lane resume prompt. The resume
  sweep's connection-loss vocabulary did not include this line, so such a
  lane never received a resume prompt.
- Dispatch: Grok's first-run "Do you trust the contents of this
  directory? y/n" dialog no longer loses the lane. A dispatch now writes
  Grok's folder trust (`$GROK_HOME/trusted_folders.toml`) for the project
  root and lane worktree before the seat starts, as it already did for
  Codex. Any trust dialog that still appears is never answered: the
  dispatch waits for it to clear, then delivers the brief, sending it
  again once if the dialog swallowed it. A pane still at the dialog is
  kept, gets an evidence file tagged `needs-attention:trust-dialog`, and
  is not recorded `failed-to-start`.
- Dispatch: every failed-to-start that got as far as opening a pane now
  writes `.multiverse/evidence/<task>-failed-to-start.txt`, not only a
  not-ready timeout. That covers `start-error`, `needs-attention` and
  `unreadable-pane`. The exception is a tripped circuit breaker, which
  already saves its own pane capture. A pane that goes blank after the
  brief was typed is now logged as `reason=blank-after-prompt` instead of
  the generic `start-error`.
- `worktrees --merge` now judges a lane by its newest recorded outcome in
  the routing log, not by the original task's status file: a lane redone
  with `dispatch --into` merges once the newest round is `done`, and a
  blocked record corrected with `tasks --supersede --status done` merges
  too. The status file is only consulted while the newest round has no
  recorded outcome yet.
- `worktrees --merge <task>` accepts an adopted (`dispatch --into`) task id
  and lands the branch of the lane it adopted, instead of failing with
  "No such file or directory". It prints the branch that actually landed.
- `tasks --supersede --status done --yes` also rewrites the task's status
  file inside the worktree it ran in, when that worktree still exists.
- `worktrees --merge` no longer refuses regenerable gitignored files. The
  built-in list now also covers `prisma/generated/` and `*.egg-info/`
  directories, and a project can declare its own `lane_setup` outputs with
  `[lane_setup] regenerable = [...]` in `.multiverse/roster.toml`. The
  refusal for any other ignored file names the path and says how to
  declare it.
- Dispatch and nudges: a prompt is no longer treated as delivered just
  because the agent reports `Working` while the prompt still sits in its
  composer. That happened under load with Claude and Grok, and the lane
  then sat idle with an unsent brief recorded as `started`. Dispatch now
  keeps re-reading the pane for up to half the prompt time budget. If the
  agent goes idle with the prompt still in its composer, it presses Enter
  once. If the budget runs out with the prompt still unsent, the dispatch
  fails with a clear error.
- `worktrees --rescue` skips regenerable caches (`venv`, `.venv`,
  `__pycache__`, `node_modules`, `*.egg-info`, `.pytest_cache`, `target`)
  inside a lane's `.multiverse/tasks/<task>/` instead of refusing the
  whole lane as "unsafe state artifact" on the symlinks they contain, and
  prints `skipped (regenerable)` for each. Remaining symlink refusals
  name the path and the rule (`symlink at <path>; refuses to follow
  symlinks out of the lane`). After that skip, `--prune` can remove the
  lane. `--merge` already treats a gitignored `*.egg-info/` directory as
  regenerable.
- Dispatch: the `max_concurrent` limit now counts exactly what
  `multiverse workers` shows as `workers N/CAP`. Both use one count, and
  dispatch re-reads Herdr's live listing under the fleet lock before
  admitting a lane. Every worker task without a recorded outcome whose
  agent is still running holds a fleet slot: working, `waiting-on-shell`,
  `outcome=running`, and a finished lane until its outcome is recorded.
  Before, a finished but unrecorded lane freed its slot early, and a live
  worker pane with no task history, or one on a since-renamed seat, held a
  `workers` slot but not a dispatch slot. Per-project limits are
  unchanged. Several tasks under one reused agent name count once. A
  refusal now leads with the same count, for example `workers 6/6: 6
  agent(s) already running and max_concurrent is 6; nothing was started`.
- `tasks --reclaimable` and the cleanup before every dispatch no longer
  close a Claude lane's pane while its footer still shows a running
  background shell (`kept … waiting-on-shell`), or while its text cannot
  be read.
- CLI: `dispatch --wait-for-seat` now keeps waiting when the final
  admission check finds the fleet full or the chosen seat at its
  open-agent cap, including a fleet already over a lowered
  `max_concurrent` and a single-seat chain. Before, if another dispatch
  took the freed slot first, it exited 1 at once. Each poll re-reads live
  counts, so a seat that frees during the wait is picked up. One
  `--wait-for-seat-seconds` budget covers the whole wait. A wait that
  times out ends with `(gave up after waiting Ns with --wait-for-seat)`.
- CLI/docs: clearer first-run output. `onboard` says `Would write` only
  before asking for confirmation or under `--dry-run`, and `Writing` /
  `Wrote` when it actually writes. Leftover references to spec section
  numbers are gone from `onboard`, `check` and the generated chain
  comments. `check` and `workers` label the built-in `multiverse` hub.
  The board legend now explains every marker it prints, and a Claude
  seat with no usage data reads `no usage gauge`. `TERM=dumb`,
  `NO_COLOR` and `board --no-color` draw plain ASCII boxes. `start` no
  longer prints literal `**Nexus**` markdown. Day-one commands and the
  board markers are listed in `docs/cheat-sheet.md`.
- CLI: `worktrees --prune --reap` now ends processes left behind in a dead
  lane, whatever the lane's keep-reason. A dead lane is one whose pane is
  gone and that has a recorded pane or outcome. Leftovers include
  `tail -f`, a `zsh -c`, `ugrep` and ssh ControlMaster processes reparented
  to pid 1. Before, only the lane's own non-shell process was considered,
  so a done, unmerged lane listed nothing. An ssh master gets
  `ssh -O exit` before SIGTERM. `worktrees --merge`'s "live process cwd"
  refusal now names each holder's pid, command and cwd, and the reap
  command. `tasks --reclaimable --yes` reaps a lane's leftovers after
  closing its pane, and `--reclaimable --reap` covers stale entries whose
  pane was already gone.
- Redaction no longer panics on large text, such as the brief from a
  multi-lane `dispatch --dry-run --reviewing`. The credential patterns
  now run on a linear-time regex engine instead of a backtracking one
  that gave up past a million backtracks. Secrets are still masked,
  including two AWS keys or Bearer tokens separated by a single
  character.
- Dialog detection for nudge, board, and sweep now reads only the pane
  region below the last turn-end line or composer marker, and only a
  dialog shape (question plus y/n or numbered options, or a known vendor
  frame), never a substring of scrollback. A report that mentions a trust
  dialog or "Update available" above an idle composer classifies idle.
- Board: a Codex lane whose report quotes the folder-trust dialog's
  "Trust and continue" above its idle composer no longer shows as blocked
  on a prompt. The board's Codex trust check now reads only the pane's
  dialog region, as the nudge and sweep classifiers already do; a live
  trust dialog is still reported as `codex_directory_trust_prompt`.
- `worktrees --prune --yes` now frees every orphaned cargo shared-build
  directory that its `--dry-run` lists, in a single run. Deleting a large
  directory no longer uses up the scan's time limit, and each directory
  gets its own time allowance, so a slow scan of one live directory can
  no longer cause later ones to be skipped silently. A directory still
  cut off by the time limit is printed as `kept build-dir` with the
  reason, in both the dry run and the real run.
- `check --verbose` no longer calls a Nexus seed stale only because
  `.multiverse/passdown.state` flipped from `pending` to `up`, a handoff
  card changed, or standing directives changed. Seeds now record per-part
  digests (dispatch table, role prompt, review policy, fleet rules), and
  the note names whichever part differs. A seed written before this
  change reads as stale once, saying it predates per-part digests.
  `start --reseed` still rewrites on any body change.
- Sweep: a short follow-up message left unsent in a Claude lane's
  composer below its finished banner is now submitted with a single Enter
  after two sweeps find the pane idle and unchanged. Each message is
  submitted at most once, even if dispatch already used its own Enter
  retry. Dialogs, changing panes and busy agents are never touched, and
  `--dry-run` changes nothing.
- Dispatch: when the chosen seat fills up between selection and the final
  admission check, dispatch now tries the next seat in the role's chain,
  as the role's `on_exhausted` policy allows, at most once per seat,
  instead of refusing with "seat … is now at its open-agent cap". If every
  seat it tries is full, the refusal lists each one (exit 1, as before). A
  single-seat chain keeps its original refusal, and a fleet-wide
  `max_concurrent` or per-project limit still refuses at once.
- `workers` and the board now show a Claude lane that is sitting at its
  prompt while a background shell it started is still running as
  `waiting-on-shell` instead of `done` or `stalled`. The lane's footer
  shows `N shell(s)` or `N monitor`. Sweep's stall wake never wakes such
  a lane.
- CLI: `worktrees --merge` no longer refuses a lane that is held only by
  known-benign leftovers. These are a `caffeinate` or ssh ControlMaster
  that is orphaned or whose pane is gone, an orphaned `tail`, `ugrep` or
  `grep`, and a shell whose pane is gone. `--merge` ends each one, prints
  what it ended and retries the merge once. Any other holder still refuses
  the merge, and nothing is ended. The refusal now names every holder's
  pid, full command, cwd and why it is not a known leftover, for lanes
  whose pane is still open too. Ending a leftover ssh master now reads its
  full command line, so `ssh -O exit` also runs on macOS, where the process
  snapshot shows only `ssh`.
- CLI: `worktrees --merge` now honours a `tasks --supersede` correction of a
  lane's newest recorded outcome even when a later `dispatch --into` round
  never recorded one of its own, so an abandoned lane corrected to `done`
  merges without hand-writing a status file or `result.md`. A `done`
  recorded in the routing log no longer needs a `result.md` on disk, and
  every refusal over a missing status file or a missing or empty
  `result.md` names the exact path instead of a bare
  "No such file or directory (os error 2)".

## [0.1.16] - 2026-11-19

### Added

- Docs: `docs/parity.md`'s `worktrees --prune` row and a new "Shared cargo
  build-dir" section in `docs/configuration.md` describe the Rust-only
  shared-build reclaim: the `{workspace-path-hash}` build-dir template,
  per-lane reclaim by computed hash, the orphan sweep's keep rule, the
  `--yes` requirement and its output lines. `stop` gained a Linux-only test
  that its `workspace list` call survives a transient `ETXTBSY` on the
  Herdr binary.

### Fixed

- `sweep` disk notice: the Critical "cargo shared-build orphaned" line now
  counts only the hash dirs that project's own `worktrees --prune --yes`
  would free, read from prune's own dry-run sweep. It no longer counts
  another configured project's live builds (the shared-build root is
  global), nor a current lane whose build-dir a bounded scan could not
  resolve, and a dir two projects would both free is counted once. The
  line's format is unchanged.
- `worktrees --prune`: a lane's computed shared-build hash dir is now read
  in full (no 500-file cap; a 30 s deadline per dir) by both the per-lane
  lookup and the vanished-lane sweep, so a lane that ran the full check
  suite (866 `.d` files) is found and freed instead of kept forever. A read
  of that dir that still runs out of time prints `build-dir unresolved —
  scan budget ran out …` instead of the false "does not name this lane",
  and no longer makes the same run's sweep skip the dir. The orphan sweep
  prints `kept build-dir — removing its hash dir failed: …` for a dir it
  could not delete, instead of reporting those bytes as freed.

## [0.1.15] - 2026-11-19

### Fixed

- `worktrees --prune`: a lane's shared-build hash dir is now found by
  computing cargo's own `{workspace-path-hash}` for the lane's path, proven
  by that one dir's dep-info naming the lane, before falling back to the
  bounded scan — so a loaded host no longer keeps a removed lane's build-dir
  with "scan budget ran out". The orphan sweep also frees the computed hash
  dir of a lane an earlier run removed (a task in the routing log whose
  worktree is gone) once its dep-info names only that vanished lane; a dir
  that also names any existing workspace is still kept. Adds a pinned
  `rustc-stable-hash` dependency (MIT OR Apache-2.0, the hasher cargo uses).

## [0.1.14] - 2026-11-19

### Fixed

- `board`: Herdr `agent list`, `workspace list`, `agent read`, and
  `pane close` now run through the shared Herdr runner, so a transient
  spawn failure (Linux `ETXTBSY` on a binary still open for writing, as
  during an upgrade or a concurrent test's fake Herdr) is retried instead
  of rendering the fleet as "herdr unavailable". These calls also get the
  runner's 30s default timeout and its scrubbed `HERDR_*` child
  environment, which they skipped before.
- `workers` and `doctor`: Herdr `agent list` and the stall watch's
  `pane read` (`workers`), and the `--version` / `plugin config-dir`
  probes (`doctor`), now run through the shared Herdr runner like
  `board`'s calls, so a transient spawn failure (Linux `ETXTBSY` on a
  binary still open for writing) is retried instead of reading as an
  unreachable or missing Herdr. These calls also get the runner's 30s
  default timeout and its scrubbed `HERDR_*` child environment.
- CLI: `stop`'s own Herdr `<noun> list` calls now go through the same
  retrying runner as every other Herdr call in the CLI, so a Linux
  `ETXTBSY` on the Herdr binary is retried instead of being read as
  "no trustworthy reply".

## [0.1.13] - 2026-11-19

### Fixed

- `worktrees --prune --yes` could delete a live workspace's shared-build
  hash dir. Cargo names a workspace's member sources relative to its root
  and keeps absolute paths only for inputs such as an `include_str!` file;
  the orphan sweep read only the absolute ones, so renaming or deleting
  that one file made a live workspace look gone. The sweep now counts
  relative sources: a hash dir is freed only when no still-existing
  ancestor of its vanished paths holds a `Cargo.toml` or any of those
  sources. The per-lane lookup now matches whole dep-info paths with the
  sweep's own filters, never a line that merely mentions the lane, and
  skips `#` comment lines. A lane whose hash dir was not found now prints
  `build-dir unresolved — <reason>` instead of `kept build-dir`, since the
  sweep may still free a dir it proves orphaned on its own; neither line
  names the shared build root's path any more.

## [0.1.12] - 2026-11-19

### Fixed

- CLI: `worktrees --prune` without `--yes` no longer reports a just-removed
  lane's shared-cache build-dir twice — once for the lane, then again from
  the orphaned shared-build sweep in the same run. Each hash dir is now
  reported at most once per run; `--yes` and `--dry-run` output is
  unchanged.

## [0.1.11] - 2026-11-19

### Fixed

- CLI: `worktrees <path> --prune` without `--yes` (or `--force`) no longer
  deletes any Rust-only build cache: a lane's `target/` and shared-cache
  build-dir, the orphaned shared-build sweep, and `--deep`'s
  `.multiverse/worktree-state/` quarantine removals are now each reported
  exactly as `--dry-run` reports them ("would free ..." / "would remove")
  and deleted only with `--yes`. Lane removal, archiving, branch reclaim
  and `--deep`'s task/scratch sweep keep their Python-parity behavior
  (card `20261119-b-73759c`).
- CLI: the `sweep` disk warning for lane `target/` bytes now suggests
  `multiverse worktrees <root> --prune --yes`; since prune frees lane
  `target/` and shared-build caches only under `--yes`, the old
  `--prune` hint reported "would free" and freed nothing.
- `worktrees --prune` now frees a just-removed lane's per-worktree cargo
  build-dir again (card `20261116-b-891676`, seen on 0.1.9). A real
  build-dir holds over a thousand `.fingerprint/` files that sort ahead of
  `deps/`, and none of them name an absolute path, but the scan counted
  them as evidence. They used up its 500-file per-dir budget before it
  reached the one dep-info file naming the lane, so both the per-lane
  reclaim and the orphan sweep kept the dir without saying so. The scan now
  reads only `.d` dep-info. When `--prune` still keeps a lane's build-dir,
  it prints one `kept build-dir — <reason>` line: no hash dir names the
  lane, the scan ran out of budget, a delete guard refused, or the delete
  failed.

## [0.1.10] - 2026-11-19

### Added

- CLI: `workers` and `accounts usage` gained `--json`, emitting one line
  of machine-readable JSON instead of the text table(s) — alphabetical
  keys, `null` where the text shows "unknown"/`\u{2014}`, and no change to
  the existing plain-text output. See `docs/parity.md`'s `workers`/
  `accounts usage` sections for the exact shapes.
- Config: `[projects.<name>]` gained a read-only `autostart` boolean
  (default `true`, no writer sets it). `multiverse start --all` now skips
  a project with `autostart = false`, printing one line naming the
  project it skipped; `multiverse start <name>` still starts that project
  when named explicitly. A non-boolean value is a load-time configuration
  error (exit code 3).
- CLI/board: a STALLED task (`tasks`'s listing and the board's cards) —
  Herdr reports the agent idle/done (ready for input, not working) while
  no terminal status file exists, the host-sleep shape of an idle prompt
  with no status, hours old — past the shared 30-minute
  `mv_board::layout::STALE_AFTER_MINUTES` stall threshold is now noted
  "possibly frozen", naming the signal and `herdr agent prompt <agent>`/
  `dispatch --into <task>` as the next step. A healthy RUNNING task
  (agent reported `working`) is never flagged on age alone, however long
  it runs; an earlier version of this change gated on age alone and
  flagged nearly every long-running, healthy lane — reworked to require
  this real signal instead. Nothing is sent or acted on automatically,
  and `blocked`/`unknown` keep their existing plain "stalled" note
  unconditionally.
- Release: `changelog.d/` now holds one `CHANGELOG.md` fragment per lane
  (`<task-or-slug>.<section>.md`, matching the Keep a Changelog headings
  already used in `[Unreleased]`) instead of every lane hand-editing
  `CHANGELOG.md`'s `[Unreleased]` section directly, which conflicted on
  32 of the last 48 non-merge commits. `scripts/release/collect-changelog.sh`
  (`--dry-run` prints the would-be section) merges fragments into the
  existing `[Unreleased]` text in stable, filename order and deletes the
  fragments it consumes; an unrecognized section name is refused naming
  the accepted set. See `changelog.d/README.md`.
- CLI: `tasks --reconcile` now reports a live Herdr agent whose name
  matches the current project's own lane naming but whose pane has no
  record in that project's routing log — `orphan pane <pane> (agent
  <name>): no task record — close it in Herdr if it is not yours`.
  Report-only: nothing is closed, prompted, or written, and the line is
  printed only when such an agent exists, so every existing scenario's
  output is unaffected.
- CLI: `accounts` now surfaces sweep's own cap/resume escalation evidence
  under a pool with any from the last 7 days — `⚠ N sweep escalation(s)
  since <TIMESTAMP>, latest: <path>` — read-only, printed only when `N > 0`
  so every existing `accounts` listing stays byte-identical. No automatic
  breaker trip; an operator still decides by hand.

### Changed

- Release: `scripts/release/export-fresh.sh` now records the exported
  tree's committed-file status and tree hash right after its one commit,
  and compares both again after the build/test/conformance/scan phase,
  refusing the export (and, through it, `sync-public.sh`) if any of that
  phase modified an already-committed file rather than only producing new,
  disposable build output. The `gitleaks`/`check-private-names.sh` test
  fixtures in `scripts/release/test_export.py` now also log the cwd/
  arguments they were invoked with, so a regression that scans the wrong
  directory or drops `--config` fails the suite instead of passing quietly.
- State: a routing-log append's index update no longer rescans the whole
  log to decide whether its fast path is safe. It now trusts the sidecar
  index file's own identity (size and modification time) instead of
  re-decoding or re-scanning it, so the cost stays flat as history grows
  instead of scaling with the log's current size. Measured on a 250k/500k-
  record fixture: about 601/985 ms per append before this change versus
  about 15/20 ms per append after.
- State: `append_versioned`'s own sequence-number assignment no longer
  scans the whole routing log on every call to find the current high-water
  seq. It now reuses the sidecar index's cached high-water mark through the
  same cheap, identity-validated read, falling back to the full scan only
  when that trust can't be established (a missing/stale index, a torn
  tail). Measured on a 250k/500k-record fixture: about 342/698 ms per
  `append_versioned` call before this change versus about 16/20 ms after.
- CLI: `worktrees <path> --prune` no longer re-reads and re-validates the
  whole routing log, nor re-walks every task directory, once per lane it
  considers. Both the ledger scan behind a missing status file and the
  project-wide retirement-candidate listing behind an unmerged branch's
  archive-authority check are now fetched once per `--prune` run and
  shared across every lane, instead of once per lane. Decisions are
  unchanged; only the repeated work is gone, so the cost no longer grows
  with lanes times history length.
- State: a real (non-dry-run) `--prune`'s removal path no longer re-scans
  the routing ledger once per occupant task to decide whether its outcome
  is already recorded; it now reuses the same ledger records the rest of
  the prune call already fetched once. Recorded outcomes are unchanged.
  Measured on a 16-lane/250k-record fixture: about 34,823 ms per real
  prune before this change versus about 24,656 ms after.
- CI: the required `cargo test` command (`AGENTS.md` and `.github/workflows/ci.yml`'s
  `test` job) now runs with `--no-fail-fast`, so one failing test binary no
  longer silently drops every binary scheduled after it.
- `scripts/test_plugin.py` now discovers and runs `scripts/release/test_collect_changelog.py`,
  so the `CHANGELOG.md` fragment collector is covered by a required check.
- Docs: `docs/migrating-from-python.md` Step 4 now covers the rest of
  `mv-config`'s load-time checks, not just the retired-role-key refusal —
  `kind`/`write_scope` and an explicitly written account `vendor` must be
  in a fixed set (exit code 3; a `pool`-derived vendor is not checked),
  an unrecognized `effort`/`review_effort` is a load-time warning rather
  than a refusal, and `[activity]`/`[mail]` now warn on an unknown key.
  Each gets the exact message shape, the accepted values, and the fix.

### Fixed

- CLI: `backlog show`/`backlog answer` no longer panic if another process
  (a sweep tick, another seat's `done`/`reopen`) mutates the backlog
  between resolving a token to its item id and re-reading the item by that
  id — the two reads used to be independent, and an ordinary concurrent
  write in between could make the second one come up empty, hitting a raw
  `.expect()` panic. Both commands now resolve the token and fetch the
  item from a single read, and the few lines that could still disagree on
  reuse fail with a clean, retryable error instead of panicking.
- `mv-config`: `[activity]` and `[mail]` now warn on an unknown key (a
  typo'd `piars` for `pairs`, say) the same way every other section
  does — they previously had no unknown-key checking at all, so a typo
  loaded silently with that section's pairs left empty and no warning.
  An explicitly written account `vendor` is now validated against the
  same closed set (`claude`, `codex`, `grok`, `chatgpt`, `local`) `kind`
  already was, naming the bad value and suggesting the closest accepted
  one on a mismatch (exit code 3) instead of letting a typo or mis-cased
  value (`vendor = "Grok"`) silently miss every vendor-gated check
  downstream (Critic's same-vendor exclusion, quota gating, `accounts`
  usage detail). `vendor`'s default, derived from `pool`'s prefix, is
  left unchecked, since `pool` is free-form grouping that need not
  resemble a vendor name.
- `mv-engine`/CLI: `multiverse sweep` now discounts the same host-sleep
  total it already subtracts for `expire_awaiting` when it decides whether
  a RUNNING lane's pane looks stuck, is past its `max_runtime_minutes`
  cap, or is still inside its startup grace — `sweep_nudges::run` never
  received `sleep_minutes` before, so a lane the Mac slept through for
  more than `STUCK_AFTER_MINUTES` (30) or its account's runtime cap used
  to get a false `STUCK_RESUME_PROMPT`/`RUNTIME_CAP_PROMPT` on wake, and a
  lane still showing the same connection-loss banner after that false
  resume could be recorded `failed` even though it was healthy and only
  long-asleep. `sweep_nudges::run`/`nudge_idle_lanes_to_finish`/
  `resume_stuck_lanes`/`cap_long_running_lanes`/`stuck_notes`/
  `submit_unsubmitted_composers` all now take `sleep_minutes: i64`,
  subtracted from the raw wall-clock gap and floored at zero before any
  comparison, the same way `expire_awaiting` already floors its own
  lease-vs-sleep subtraction; `commands::sweep` passes its own host-wide
  `hostsleep::report()` total through, and the one other caller
  (`board_data`'s read-only `stuck_notes` display) passes `0`, unchanged
  from before this parameter existed.
- `mv-state`: `prune_quarantine` no longer deletes a `worktree-state/`
  quarantine copy of a lane's `.multiverse` just because it is past the
  retention window — it now rescues the copy into the project's own live
  `.multiverse/` first (refusing only on a genuine byte conflict, which
  keeps the copy instead). This closes the window where `remove_lane`'s
  own rename-into-quarantine, followed by its redirect symlink, is not
  atomic: a crash between those two steps used to leave a copy that had
  never been rescued anywhere, which the next `--prune --deep` could then
  silently and permanently delete once `WORKTREE_STATE_RETENTION` (14
  days) passed.
- CLI/state: `tasks --reconcile` (and the same implicit reconcile a plain
  `tasks` listing already runs) used to silently refuse a `done` status
  file with no usable `result.md` behind it — empty, or never written at
  all — leaving the task `unrecorded` and flagged "need a look" forever,
  with no command able to clear it short of hand-editing the task
  directory, even though the listing's own note claimed `--reconcile`
  would fix it. `is_tasks_reconcile_candidate` now treats that case as a
  candidate too; `reconcile_project` records it with `status=done` (the
  status file's own literal claim, same as every other reconciliation)
  tagged `state=done-without-result` instead of the ordinary `reconciled`,
  so the missing-evidence fact stays visible in `routing.log` while the
  task itself becomes clearable. Sweep's own unattended automatic
  reconcile leg is unchanged and still skips this case outright.
- `mv-board`: the project-name header line (`render`/`render_by_project`)
  is now clipped to the configured width, the same way every card,
  column, and account line already is. A project name longer than the
  terminal, or one made of wide/CJK/emoji characters whose summed cell
  width exceeds it, used to print that one line wider than everything
  else on the board; it now truncates with `"…"` like the rest of the
  renderer.
- `mv-state`: `notify::flush` no longer re-delivers a record it already
  pushed earlier in the same batch. The claim file a flush renames the
  outbox to used to keep every record of the batch on disk, unchanged,
  until the whole replay finished; if a later record's own re-enqueue then
  failed and `flush` returned early, the claim was left behind (as
  designed, for stale-claim recovery) still holding the already-delivered
  record, so a subsequent stale-claim reclaim handed it back to be pushed
  a second time. The claim is now rewritten to drop each record's own copy
  the moment that record is settled (delivered, re-queued into the
  outbox, or dropped as stale/unknown), so only what is still genuinely
  outstanding remains in a claim an error leaves behind.
- CLI: `backlog list` now resolves `.` and relative/absolute project paths
  the same way `dispatch`'s own project argument does, instead of only
  matching a literal `[projects.<name>]` key. `backlog list .` used to
  fail with "unknown project(s): ." even from inside a configured
  project's own directory; it, a relative path, and an absolute path all
  now resolve to that project, falling back to the existing "unknown
  project(s)" message (unchanged text and exit code) only when neither a
  literal name nor a path resolves.
- CLI: `activity nudge` and `tasks`'s own `--projects`/positional project
  arguments now resolve `.` and relative/absolute paths the same way,
  reusing `backlog list`'s own resolver instead of a bare
  `[projects.<name>]` key check. Each used to refuse `.` and paths with
  "no such project: ..."; an unknown name still gets that same message
  and exit code, unchanged.
- `mv-state`: `activity reply` and `activity close` no longer have a
  window where two concurrent calls against the same open ask could both
  succeed. `reply` previously checked whether the ask was still open with
  no lock held at all, so two racing replies could both see it as open and
  both send an answer into the asker's log; `close_ask` locked only its
  own append and never re-checked for an existing close record first, so
  two racing closes (or a close racing a reply) could both append one.
  `reply` now holds both the holder's and the asker's project lock for the
  whole check-then-send-then-close span — acquired in the fleet's
  established hub-first-then-alphabetical order so two projects replying
  to each other's asks at once can't deadlock on opposite lock orders —
  and `close_ask` now re-checks for an existing close record inside its
  own lock before appending. A second call against an already-resolved
  ask now gets the existing "ask not open" refusal instead of landing a
  duplicate answer or close.
- `mv-herdr`: a `HerdrCommand` now carries whether it is a Herdr call
  (`is_herdr`) as a flag set once at construction by every builder,
  instead of `run()` re-deriving it by comparing `argv[0]` against the
  *current* `HERDR_BIN_PATH` resolution. A command built normally and
  then pinned to an explicit binary afterward (`mv-state::worktrees::
  agent_list_snapshot`, used by `HerdrLaneObserver::with_herdr_binary`)
  used to lose the mark the moment that pinned binary didn't match
  `HERDR_BIN_PATH`, which silently dropped the bounded default subprocess
  timeout entirely — a hung Herdr reached this way could block forever
  instead of surfacing a typed timeout error. `accounts`/`board`/
  `backlog`'s own `agent list` probes (`accounts::snapshot_stranded_panes`,
  `backlog::dispatched_caller_name`, `seatstate::live_open_count`,
  `seatstate::live_seat_open_counts`) also no longer inherit the 30s
  Herdr default for what is normally a millisecond-scale listing call:
  each now passes an explicit 10s timeout (the new `mv_herdr::argv::
  LISTING_TIMEOUT_SECONDS`, matching the bound `dispatch.rs`'s
  `live_agent_statuses` already used for the same call).
- CLI: an unresolvable config path (the config-path-resolution step, not
  the file-missing/malformed-content step, which already needed this
  exit code) now exits 3 (`NEEDS_CONFIG`) instead of 1, matching the
  documented exit-code contract and `config migrate`/`review-policy`'s
  existing behavior for the identical failure. Affects every command
  that shares `commands::load_config` (`projects`, `workers`, `inspect`,
  `directives`, `start`, `stop`, `add`, `check`, `lifecycle`, `new`,
  `result`, `backlog`, `activity`, `tasks`, and others), `doctor`/`halt`
  (via `resolve_config_path`), `board` (via `LiveSource::load`), and
  `seat show` (via `show_with_count`). `accounts limit`/`lend`/`prefer`
  against an unknown seat now also exits 3 instead of 1, matching
  `accounts usage --detail`'s identical "name not in config" lookup in
  the same file.
- CLI: `add`/`new --yes` now write `config.toml`'s new `[projects.<name>]`
  block through the same temp-file-plus-rename, fsync-before-rename write
  `mv-config`'s migrator already uses for the live config, instead of a
  plain in-place append. A crash partway through used to be able to leave
  `config.toml` holding a truncated, unparseable block; now the live file
  is always either the untouched original or the fully appended result.
  The file's own permission mode is preserved across the rewrite, and
  a `config.toml` that is a symlink stays a symlink, with the new block
  written into its target.
- CLI/Engine: a dispatched Codex lane now launches with `-C <worktree>`,
  pinning its working root to the lane `prepare` already created instead
  of relying solely on the pane's shell `cd`. Codex has no flag that
  restricts what it can *read* — only this root-pin and an explicit
  "stay inside your worktree" constraint in the dispatched brief, added
  for every Codex-kind seat — so this narrows deliberate re-rooting
  rather than enforcing a read boundary.
- `mv-config`: `[accounts.<name>]`'s `kind` and `[roles.<key>]`'s
  `write_scope` are now validated against the values the rest of the
  codebase actually compares them to (`kind`: `claude`, `codex`, `grok`,
  `local`; `write_scope`: `none`, `declared`) instead of accepting any
  string. A typo'd or mis-cased value used to load cleanly and then
  silently take the wrong branch downstream — `write_scope = "None"`
  skipped the write-deny rules a reader role relies on, and a mis-cased
  `kind` skipped its vendor-specific safety checks — with no warning
  that anything was wrong. Both are now a load-time config error (exit
  code 3) naming the bad value, the accepted set, and a "did you mean"
  suggestion when the value is a close typo; neither is silently
  corrected. **This can reject a config that loaded (silently wrong)
  before.**
- CLI: `council`'s per-seat report no longer drops a councillor that the
  convene-time recheck (a cap or availability check run again under the
  fleet lock immediately before starting) newly skips after it was
  already printed in the roster. That seat now prints with its skip
  reason. As with a seat skipped while seating, the council still
  proceeds when the remaining seats are quorate, and refuses (exit 1)
  only below quorum.
- `worktrees --merge` now refuses outright, before touching anything,
  when the project checkout is already mid-merge — `MERGE_HEAD` present
  or unmerged paths left over from an earlier crashed or conflicted
  `git merge --no-ff`, which nothing previously detected — naming the
  stuck state and a `git` command to inspect it (exit 1). And when its
  own merge attempt conflicts, it now runs `git merge --abort` and
  reports the conflicting paths instead of leaving the checkout
  mid-merge for the next `--merge` to trip over with an opaque
  passthrough error.
- Engine: `resume_stuck_lanes` no longer spends a stuck lane's one-shot
  resume claim when the resume send itself fails (the pane's own agent
  was no longer there to receive it, or the fresh re-check otherwise came
  back false). The claim used to be written to disk before the send was
  attempted and left that way regardless of outcome, so a failed send
  permanently stuck the task with a claim that could never record a
  pane/fingerprint — excluding it forever from both a retried resume and
  the escalate-to-`failed` safety net this mechanism exists to guarantee.
  A failed send now releases the claim so a later pass can retry it;
  a successful send still spends it exactly as before.
- Engine: `cap_long_running_lanes` now has the same escalation follow-up
  `resume_stuck_lanes` already has: a lane still running
  `STUCK_AFTER_MINUTES` (30) past its own `max_runtime_minutes` cap, after
  its one-shot cap prompt was already sent, is now recorded `failed`
  through the same `mv_state::tasks::record_stranded_closure`/breaker-
  evidence pair the stuck-resume escalation uses, instead of getting one
  spent, unconsumed prompt and zero further automated signal ever again.
  A cap-prompt send that never actually goes out (the pane's own agent
  was no longer there to receive it) also no longer spends the one-shot
  claim — it releases the same way the stuck-resume claim does, so a
  later pass can still claim and retry it. Time past the cap plus grace is
  never enough on its own, though: real configs set caps as low as 40
  minutes, and healthy agents routinely run longer, so a lane still
  `Working` escalates only once its pane also shows the same
  connection-loss banner `resume_stuck_lanes`'s own stuck detection
  requires in that state; one no longer `Working` at all (idle/done, no
  terminal status file) needs no further pane-text match. Breaker evidence
  is written, and linked into the recorded outcome, only when that same
  pane text also classifies as a vendor/account error the breaker already
  recognises — never for a plain timeout, which proves nothing about the
  account and must not feed its breaker or risk stopping dispatch to a
  healthy one.
- `mv-state`: `worktrees <path> --prune` (and `--prune-orphans`) no longer
  keep a lane forever when its branch was created but no brief was ever
  written for it — a host dying between `Worktrees::create` returning and
  `write_brief` starting, still under the single project lock. Every
  occupant task's own name is always checked against a terminal status,
  including the lane's own, so this empty lane previously needed `--force`
  with no automatic reclaim path, regardless of age. Once such a lane (no
  brief, no commit past its recorded cut point) is older than the
  existing 14-day retention this module already waits out before
  reclaiming other abandoned state, `prune` now removes the lane and its
  branch on its own; a fresh one, or one with any real work, still needs
  `force` exactly as before.
- `mv-state`/CLI: a status file holding a garbled, unrecognized token (a
  truncated or otherwise corrupted write, e.g. `donedone`) used to read
  exactly like a never-written one — `read_status`'s `None` collapses
  both — so a task whose pane Herdr still reported live under its own
  dispatched agent name was excluded from both `tasks --reconcile`
  (needs a recognized status) and `tasks --close-stranded` (the pane
  still reads as occupied), with nothing able to ever force a terminal
  recording for it. `tasks` now shows such a task as `garbled`, flagged
  and naming the (sanitized) bad token, instead of `running`; and
  `tasks --close-stranded --yes` can now record a `blocked` outcome for
  it (state `unrecognized-status-token`), independent of what the live
  pane reports, since a garbled write is itself the evidence something
  went wrong.
- `mv-config`: `roles.<key>.effort` and `review_policy.review_effort`
  outside `minimal`, `low`, `medium`, `high`, `xhigh`, `max` — the values
  multiverse has seen accepted; the vendor CLI is the authority — now get
  a load-time warning naming the bad value, the `models` kind(s) using
  it, and the known values; the config still loads and the value is
  still passed through verbatim to whichever vendor CLI (`claude`,
  `codex`, `grok`) a seat runs. An empty string remains a load-time error
  (exit code 3). A typo'd value used to load cleanly and only fail later
  as a live seat-launch error; it was briefly a load-time error of its
  own, but the vendors accept different sets this repo cannot state as
  one closed list (Claude Code and codex accept `xhigh`; codex also
  accepts `minimal` but not `max`), so a hard error would have broken a
  working config on a vendor-CLI upgrade.
- `mv-engine`: `sweep`'s nudge/resume/cap pass now discounts each lane's
  own host-sleep overlap individually, instead of computing one flat
  discount per pass from the oldest running candidate and applying it to
  every lane. A lane dispatched after a host sleep had already ended could
  previously have its own, much smaller elapsed time wrongly zeroed out by
  an older lane's whole sleep gap, delaying a legitimate stuck/cap
  detection for it by however long the older lane's sleep lasted.
- `board`: a task whose status file holds an unrecognized token (e.g. a
  truncated `donedone`) now shows as `garbled`, needing a human look,
  instead of plain RUNNING — matching `tasks`'s own `garbled` row. The
  board reads the status file through `read_writer_status_verbose` the
  same way `tasks` already does, instead of the terminal-only reader that
  collapsed a corrupted write to the same `None` a never-written file
  reads as.
- Release: `export-fresh.sh` now refuses to export if `changelog.d/` still
  holds an uncollected fragment, and the publishing checklist's version-bump
  step now runs `collect-changelog.sh` before moving `[Unreleased]`.
- `mv-state`: `finish-nudge-memory.json`, `runtime-cap-memory.json`, and
  `stuck-resume-memory.json` now prune a claim on every read once its task
  has a recorded terminal outcome in the project's routing log, or once the
  claim has sat unrecorded for 14 days (the same retention
  `WORKTREE_STATE_RETENTION` already gives an abandoned worktree-state
  copy), so these claim files no longer grow by one entry per dispatched
  task for a project's lifetime without re-arming a still-running lane's
  one-shot nudge/resume/cap prompt, or dropping a stuck-resume claim's
  recorded pane/fingerprint, the moment that lane runs past a day.
- `mv-engine`/`mv-cli`: `sweep`'s nudge/resume/cap pass no longer mistreats
  a healthy lane the host slept through, and no longer leaves a frozen
  lane with no further signal. The host-sleep discount now accumulates
  across sweep passes (from the durable pending-sleep record, not only
  the pass that first discovered it), so a lane is never capped on the
  pass right after a hostsleep watermark advances past the interval that
  covered it. `resume_stuck_lanes` and `cap_long_running_lanes` now see
  each other's claims within one `sweep` pass, so a lane can get at most
  one canned prompt per pass. A successful resume send now arms the
  escalate-to-`failed` safety net for an idle/done pane the same as it
  already did for a still-`Working` one. A resume or cap send that keeps
  failing (a Herdr outage) now stops retrying after a bounded number of
  consecutive failures and lets the existing escalation path run instead
  of retrying forever.
- Dispatch's at-cap selection reason (distinct from `accounts`'s
  Python-pinned STATE column) now names its clearing lever
  (`accounts limit <seat> <n>` / `accounts limit <seat> --off`), matching
  the adjacent "lent off" reason's own inline convention.
- `accounts usage`'s FENCED suffix for a manually-fenced Grok seat with no
  automatic reset now names the pool and gives the same `accounts reset` fix
  instruction `accounts`'s plain listing already gives for the identical
  case, instead of a generic message that omitted both.
- `tasks`/board: a crash-window lane recorded only as `event=pane` (no
  `event=started` yet) now classifies RUNNING/STALLED like any other live
  pane, instead of a lying AWAITING.
- `tasks --reconcile`'s orphan-pane report now keys on (pane, agent name)
  as the routing log's *current* record, not raw pane-id membership — a
  pane Herdr recycles for a different, never-dispatched agent after the
  one that was recorded for it is now reported as an orphan, and the
  check's own lane-name enumeration now shares its instance budget with
  `naming::unique_agent_name` instead of a hand-copied, truncated range.
- `accounts`'s sweep-escalation evidence count no longer follows a
  symlinked `.multiverse/evidence` directory or a symlinked file inside
  one.
- `sweep`: a runtime-cap escalation's `record_stranded_closure` write (like
  the stuck-resume escalation's before it) now also forces this pass's
  `tasks_snapshot` to re-read the routing log, so a cap escalation's own
  just-recorded failure is never acted on through a stale in-memory snapshot.
- `sweep`'s nudge-eligibility gate (`base_running_candidate` in
  `crates/mv-engine/src/sweep_nudges.rs`) now also refuses a task whose
  status file holds an unrecognized/garbled token, so a garbled-status
  lane is never finish-nudged, stuck-probed, resumed, or runtime-capped —
  it is left for `tasks --close-stranded`'s own human-reviewed reconcile,
  the same way it already was for a readable terminal status file.
- Dispatch: a hard kill between pane creation and the prompt landing no
  longer leaves `close_stranded` free to fabricate a terminal status onto a
  pane Herdr still reports live — the pane id is now appended to the
  routing log (`event=pane`) the instant it exists. A hard kill between
  writing a task's brief and logging its dispatch no longer blocks `prune`
  from reclaiming the lane without `--force` once it is old enough.
- `tasks`/board: a crash-window lane recorded only as `event=pane` (no
  `event=started` yet) now gets the "possibly frozen" stalled note and the
  blocking-prompt probe too, not just the RUNNING/STALLED row state — both
  used to read `started_pane` directly and silently no-op for that lane.
  Every such read in `tasks.rs` and `board_data.rs` now goes through one
  `effective_pane` helper so the fallback cannot drift between call sites
  again.

### Security

- `bootstrap-plugin.sh`'s release-archive install path now clamps the
  extracted `multiverse` binary to mode `0755` instead of only adding
  the execute bit, so a release archive whose packed member carries
  group- or other-write stays writable only by its owner after install.
- Dispatch writes each task's `brief.md` mode 0o600 instead of 0o644,
  matching every other state file. Its directory was already owner-only,
  so this is defense in depth rather than a fix for a reachable leak.
- CLI: `scratch read` now redacts credential-shaped text in the printed
  pane output, after the existing control-sequence sanitizing pass,
  matching every other pane-text-derived consumer (dispatched subprocess
  logs, an agent's own report text). A scratch pane is a live agent
  terminal and can echo a secret.

## [0.1.9] - 2026-11-17

### Fixed

- CLI: `worktrees <path> --prune` now reliably frees a vanished lane's
  shared-build hash dir in the same run that removes it, instead of
  needing several follow-up runs (or sometimes none at all). The sweep
  used to share one whole-root scan budget (2s, 4000 files total) across
  every hash dir it considered, so two big dirs sorted early — the main
  checkout, another live lane — could exhaust it before smaller vanished
  dirs sorted after them were ever read, and a dir the scan never
  finished reading is always kept, never reclaimed. Each hash dir now
  gets its own 500-file cap, decided independently; the whole-run budget
  is wall-clock time only, scaled to the number of hash dirs found, so a
  normal shared root (about a dozen hash dirs, 0.4-4 GB each) is fully
  decided in one pass.
- CLI: `workers`' `workers N/CAP` line now counts the same slots
  `dispatch` enforces. A finished lane whose pane Herdr still lists no
  longer inflates `N`, so `workers` and a `dispatch` refusal at the cap
  report the same number.
- CLI: a worker whose pane is gone no longer holds a fleet slot until
  the next reconcile. When `dispatch` is near its cap, it asks Herdr
  which workers are still live: a task counts only while its agent is
  working or blocked, or while it is still inside its account's startup
  grace. If Herdr can't be asked, or answers without a usable `agents`
  list, every open task still counts, so an unknown never frees a slot.
- Docs: `docs/parity.md` now documents `worktrees --merge`. The install
  and parity docs no longer quote test and scenario counts that went
  stale.
- Tests: the `dockerreport` reaper tests now drive the Linux
  `/proc/<pid>/cwd` lookup through an injectable seam, so they pass on
  Linux CI as well as macOS.
- Tests: added conformance scenarios for `multiverse new` (the `--yes`
  gate, a non-empty unregistered target, an already-registered dry run,
  and a real create and register with a failed start) and for the "no config
  file found" refusal on every command that reports it.

## [0.1.8] - 2026-11-16

First release since v0.1.6; v0.1.7 was prepared but never published.

### Added

- CLI: `activity reply Holder#SEQ`, run by the ask's own sender rather than
  its holder, still posts the answer as the holder — but the stored
  message and every place it's printed (`inbox`, `show`, `replay`) now
  mark it relayed (`relayed_by=` on disk, `(relayed by <sender>)` wherever
  it's shown), so nobody reading the log mistakes it for the holder's own
  words. A reply the holder posts itself is unaffected: the field is
  omitted and the line is byte-identical to before. Relaying a reply also
  re-checks the sender's own `[activity.pairs]` permission into the
  holder at reply time, the same re-check `close` already applies before
  closing a remote ask — being that ask's own sender authorizes acting on
  it, not writing into the holder's log regardless of pairing.
- CLI: `worktrees --prune --reap` and `tasks --reclaimable --reap` can now
  end a lane's own lingering host process (SIGTERM, a grace window, a
  re-confirmed identity check, then SIGKILL) once the lane's pane is
  otherwise clear — report-only by default, exactly as before. `--reap`
  is never folded into a plain `--prune`/`--reclaimable --yes`, never
  runs under `--force`, and `--dry-run` (or `--reap` without `--yes` on
  `--reclaimable`) previews "would reap" and signals nothing. `sweep`
  itself is unchanged: it still only ever reports this class of leftover
  process, never signals it. A shell, Herdr itself, pid 1, or any
  ancestor of the running `multiverse` process is never a reap target.
- CLI: `worktrees <path> --prune` (including `--dry-run`) now also frees a
  removed, archived, or eligible kept lane's own per-worktree cargo
  build-dir under the shared build cache `.cargo/config.toml` configures,
  reporting the bytes freed the same way it already reports a reclaimed
  `target/`. The lane's build-dir is found read-only by scanning the
  shared build root's own dep-info/fingerprint files for evidence naming
  the lane's path — never by invoking `cargo` or `rustup` — and is deleted
  only when it resolves strictly under the configured shared root and
  differs from the main checkout's own. Only a full two-level cargo hash
  directory (e.g. `shared-build/2a/45625e58230a70/`) is ever a candidate,
  never a bucket or a legacy un-namespaced tree such as `debug/`. Sweep's
  disk-critical notice also names cargo shared-build bytes orphaned under that same root. (A first
  attempt resolved the build-dir via `cargo metadata`, which made `--prune`
  — including `--dry-run` — invoke rustup inside every lane; reverted,
  redone here with no cargo/rustup subprocess at all.)
- CLI: the shared build-dir cache `worktrees <path> --prune` scans for a
  lane's cargo build-dir now honours `CARGO_BUILD_BUILD_DIR` ahead of
  `.cargo/config.toml`'s `build-dir`, the same precedence cargo itself
  gives the env var, resolving a relative override against the current
  working directory the way cargo does.
- CLI: `worktrees <path> --prune` (including `--dry-run`) now also
  reclaims every *other* full workspace hash dir under the shared build
  root whose own build evidence names only workspace roots gone from
  disk — not just this project's own lanes, so a worktree removed outside
  `--prune` entirely, or one this project never tracked, is reclaimed the
  same way, reporting the bytes freed the same way a lane's own build-dir
  already is. A build-evidence line's own named path is live iff it still
  exists on disk — never an ancestor directory holding a `Cargo.toml`,
  which a lane nested under its own live main checkout
  (`<project>/.multiverse/worktrees/<task>/`) always has further up,
  making its hash dir unreclaimable. A hash dir naming a still-existing
  workspace, the main checkout among them, or with no readable evidence at
  all, is always kept; a cargo registry/git-checkout dependency source
  under `CARGO_HOME`, or a path under the shared build root itself, never
  counts as either live or dead workspace evidence. A scan the shared
  sweep budget cut short before finishing is never read as orphaned,
  regardless of what it saw before running out. No `cargo`/`rustup`
  subprocess, same as the per-lane scan.
- CLI: add `multiverse down`/`multiverse up`, two fleet-wide commands built
  as thin orchestration over existing primitives — never `docker`/
  `compose`/`sync-public`, never a `git` write, never `stop --force`.
  `down` halts dispatch with a `fleet down: ` reason, asks each open
  project's live Nexus to wrap (the fixed wrap prompt the seed hook below
  defines), waits for `.multiverse/passdown.state` to read `wrapped`
  behind a non-empty `.multiverse/PASSDOWN.md`, then closes the
  workspace once every live agent in it — not only the Nexus — is idle
  or done; a project with no open Nexus is skipped with a warning rather
  than started. `up` starts every targeted project in-process through
  the same path `start` uses (so a pending PASSDOWN resumes through the
  seed hook below), waits on whichever projects were pending or wrapped
  before the call, and clears the halt only when its reason still
  carries the `fleet down: ` prefix `down` wrote. Both take
  `--timeout SECONDS` (`0` means forever; default `1800`) and
  `--dry-run`.
- Nexus: a project's `.multiverse/passdown.state` sidecar — never
  `.multiverse/PASSDOWN.md`'s mere existence — now gates a resume hook in
  every seed: a `pending` or `wrapped` sidecar prepends a PASSDOWN resume
  block naming the absolute path and BRING-UP to the seed body and first
  prompt (and their home equivalents), ahead of the existing handoff
  sentence, and marks the seed stale so an ordinary `start`/`--reseed`
  re-points onto it — the hook `up` above relies on. Both Nexus role
  prompts gained matching "Fleet down / Fleet up" sections.
- CLI: `activity broadcast` takes `--ask`, giving each recipient the same
  per-recipient ask semantics `activity send --ask` already has — every
  project gets its own open ask, any one reply resolves it, and an
  unanswered recipient stays open.
- CLI: `activity reply <Project>#<SEQ>` now resolves cross-project (the
  same qualified syntax `close` already accepts), authorized when the
  caller is that project or the ask's own sender, so a reply to a
  hub-sent ask lands where the asker reads it. Added
  `activity show <SEQ>` / `show <Project>#<SEQ>`, which prints one
  message in full, read-only, with no ack. `activity inbox --as-nexus`
  no longer conflicts with `--replay-since`/`--replay-last` at parse
  time.
- CLI: `workers` now flags a pane stalled by its own unchanged content,
  not an unchanged Herdr revision — a revision can repeat under load
  without the pane actually being stuck.
- CLI: `seat show <account>` now renders the same
  `workers N/<cap>, nexus M/<nexus_slots>` split `accounts` already
  shows once a seat's `nexus_slots` is set, in both human and `--json`
  output.
- CLI: `activity inbox` now prints a footer listing every still-open ask
  this project holds, oldest first (`<holder> owes <sender> #<seq>
  <age>`), sourced from the project's own ask history; `--peek` and both
  replay flags show the same footer, and nothing prints when there are
  no open asks.
- Sweep: the disk-critical notice now also names each configured
  project's `.multiverse/worktrees/*/target` lane build caches —
  total size, the three largest lanes, and the prune command that
  frees them — alongside the existing Docker and Go build cache
  totals.
- CLI: `worktrees <path> --merge <task>` merges a finished lane's
  branch only after its own commits pass a `[secrets_scan]` gate
  (gitleaks, and trufflehog when configured and present), alongside
  the existing checks that the task holds a terminal `done` status
  and a clean lane. A finding writes redacted evidence to
  `.multiverse/evidence/<task>-secrets.txt` and refuses without
  merging; a missing required scanner refuses (exit 3) with an
  install hint, `required = false` warns and merges unscanned, and a
  clean scan merges with `git merge --no-ff --no-edit`. `check` now
  reports when `[secrets_scan]` is required and no scanner can be
  found.
- Cargo: the shared build-dir cache is now namespaced per worktree
  (`build.build-dir` in `.cargo/config.toml` adds the
  `{workspace-path-hash}` template variable), closing a freshness-check
  gap where one lane could silently reuse another lane's stale
  compiled crate; the cost is that a fresh lane's first
  `cargo build --workspace --locked` pays a full cold compile instead
  of reusing a warm shared cache.
- Sweep: a RUNNING lane whose own dispatch brief is still sitting
  unsubmitted in its `claude`/`codex`/local composer now gets one
  send-keys Enter before the finish/resume/cap nudges act, instead of
  risking a canned prompt typed over an unsubmitted brief; unknown
  non-empty composer text instead reports "unsubmitted composer:
  <id>" and holds the lane out of those three senders without acting.
- Dispatch: a failed-to-start result now carries a classified
  `reason=` (`not-ready-timeout`, `needs-attention`,
  `unreadable-pane`, `start-error`) in the routing log instead of
  naming only the pane; a not-ready timeout also saves the last
  matching agent-list entry plus a visible and a recent pane read to
  `.multiverse/evidence/<task>-failed-to-start.txt`.
- Config/Dispatch: an account's open-agent cap and the fleet-wide
  `max_concurrent` check now count worker panes only, across
  `dispatch`, `council`, `check`, `accounts`, and `review_policy` —
  a busy Nexus pane dispatched to the same seat or project no longer
  eats a worker's capacity. A new per-account `nexus_slots` (default
  0) declares a seat's Nexus capacity explicitly, and `accounts` shows
  "workers N/<cap>, nexus M/<nexus_slots>" for a seat with
  `nexus_slots` set, instead of the old merged "open: N/cap" line.
- Board: every project's BLOCKED/IN PROGRESS/BACKLOG card boxes are
  now colored by a stable per-project hash on the single-project
  board and the `--by-project` view, not only the merged fleet view;
  color is still suppressed by `--no-color`/`NO_COLOR`, and now also
  for `TERM=dumb` and a non-terminal stdout.
- Conformance: `run_all.py` now also runs `test_diff_fuzz.py`'s own
  unit tests in-process before the scenario matrix, printing a pass
  count and failing if any unit test fails; previously they only ran
  by hand.
- Tests: added regression coverage pinning already-correct behavior:
  `stop --force`'s workspace close across busy/roster/pane/lane shapes,
  `dispatch` dropping its routing-log lock before pane creation, a
  fake-Herdr pane-label round trip, and a worktree rescue quarantine
  copy that differs from the rescued file being kept.
- Internal: added missing docstrings across `conformance/*.py` and
  `scripts/**`, and strengthened or added tests covering the stalled-
  pane probe-determinism findings, a flaky dispatch-lock-ordering
  proof, and three mutation-weak stop/lifecycle assertions;
  comment/test-only, no behavior change.
- Added `docs/release/publishing-checklist.md`, documenting the full
  private-to-public release flow (`export-fresh.sh`, `sync-public.sh`,
  `check-private-names.sh`, gitleaks, CI/release workflows, required
  root files, GitHub settings) plus gotchas, for other projects
  preparing their own first publish.
- `docs/configuration.md` now documents who sets a dispatched pane's
  `MULTIVERSE_CONFIG`/`MULTIVERSE_STATE_DIR`, that the values are
  absolute, and that a worker's own `multiverse` therefore uses the
  dispatcher's config and state.

### Changed

- CLI: `activity send` against more than one of the recipient's open
  asks now refuses (exit 3), naming each open ask and
  `activity reply <seq>`, instead of printing the candidates as
  informational output that read like a successful send.
- Dependencies: update `crc32fast` to 1.5.5 and `fancy-regex` to
  0.20.1.
- Conformance: `diff_fuzz.py` now normalizes eight classes of
  intentional Rust-only output difference (stalled-pane content reads
  and wording, `pane-watch.json`'s tree exclusion, dispatcher-resolved
  config/state env pairs, quote-insensitive launch-tail comparison,
  `start --reseed`'s extra pane list, a reclaim listing's "stale
  bookkeeping" line matching Python's "would close" line for the same
  task, and sweep's host disk-floor line folded to a placeholder when
  both sides report it), narrowly enough that a genuine near-miss
  still diverges.
- Internal: added missing `///` and short `//` doc comments across all
  seven workspace crates (mv-core, mv-config, mv-herdr, mv-state,
  mv-engine, mv-board, mv-cli); comment-only, no behavior change.
- Tests: hardened test temp-directory cleanup across the workspace so
  a mid-test panic no longer leaks into `TMPDIR` — `mv-cli`'s
  `sweep.rs` (around 50 call sites via a shared sandbox-root type),
  `mv-state`'s cargo-home/fake-bin/notify-episodes/build-override temp
  dirs, `mv-engine`'s council fake-binary cache, and several commands'
  own test fixtures now clean up via `Drop` instead of a trailing
  `remove_dir_all`.
- Sweep: the private `close_merged_backlog_links` duplicate is gone;
  sweep now calls `mv_state::tasks::close_merged_backlog_links`
  directly, the two bodies having been behaviorally identical (same
  filters, writer-role gate, supersede exclusions, merged evidence, and
  `backlog::done` error handling).
- Dependabot: ignore cargo major updates for `dirs` — `dirs` 5+ pulls
  in `option-ext` (MPL-2.0), which `deny.toml` does not allow, so the
  workspace pin stays at 4.0.
- `cargo build`/`test`/`run` now force a sentinel
  `MULTIVERSE_STATE_DIR`/`MULTIVERSE_CONFIG` so a test can no longer
  silently read or write the real fleet's config or state; plain
  `cargo run` now requires its own `--config`.
- Tests: renamed fixture account/pool/chain identifiers in `workers.rs`
  and `check.rs` off the operator's private-names deny list; the
  behaviour each test pins is unchanged.
- Conformance: updated the `workers` fixtures for the compact
  seven-column table (`run_all.py` 163/163).

### Fixed

- CLI: `worktrees <path> --prune --deep` now also sweeps
  `.multiverse/worktree-state/`'s own quarantine copies — the per-lane
  snapshot `remove_lane` retains forever against a descriptor that might
  still be writing to it during Git's own removal, which previously
  accumulated without end. A copy is dropped once every file it holds is
  byte-identical to what rescue already copied into the project's own
  `.multiverse/`, regardless of age, and otherwise once 14 days have
  passed since its own newest write. `--dry-run` previews what each copy
  would become without removing anything. Never part of a plain `--prune`.
- Tests: `mv-state`'s and `mv-engine`'s own `shared_build_root` fixture
  tests no longer fail when the process inherits a real
  `CARGO_BUILD_BUILD_DIR` (every lane and the Nexus export one, pointed at
  their own `$TMPDIR`, with no `{workspace-path-hash}` placeholder) —
  cargo's own higher-precedence override shadowed each test's fixture
  `.cargo/config.toml`, resolving `shared_build_root` to `None` instead of
  the fixture's template. Each affected test now clears the variable for
  its own duration through a `BuildDirEnvGuard::cleared()` guard that
  shares its lock with the existing override-setting guard, so a test
  pinning the variable to one value can never race a concurrent test
  pinning it to another. Production behaviour is unchanged.
- CLI: `down` now checks every live agent in a project's workspace, not
  only the Nexus, before closing it — a worker lane still `working` when
  the Nexus wrote `wrapped` previously got killed mid-task along with
  the pane; closing now waits for every agent to be idle or done, the
  same rule `stop` uses.
- CLI: `worktrees --rescue` no longer copies a rescued lane file's own
  permission bits onto its destination — a lane file left group/
  world-writable now still lands owner-only in the shared project tree.
- CLI: `tasks --supersede`/`--acknowledge`/`--state` reject a task/
  status/state value containing a tab, CR, LF, `=`, or a leading/
  trailing space before writing, instead of letting it smuggle a second
  `status=` field into the routing log's tab-separated line.
- Redaction: generic `*_KEY` credential stems (`PRIVATE_KEY`, `SSH_KEY`,
  `ACCESS_KEY`, `DEPLOY_KEY`, `SIGNING_KEY`, `ENCRYPTION_KEY`, and
  camelCase equivalents) are now redacted; `foreign_key`/`primary_key`/
  `sort_key`/`cache_key`/`partition_key`/`key_count` stay exempt.
- Dispatch: `--into`/collision-supersede no longer hold
  `routing.log.lock` across an `agent list` round trip to Herdr; the
  liveness probe now runs under the fleet lock alone, before any
  project lock exists, re-verifying every local condition (and failing
  closed on a change) instead of asking Herdr a second time under the
  lock.
- CLI: `activity reply SENDER#SEQ` (and the bare `reply SEQ` form) now
  always checks the caller's own log first for an ask addressed to
  them, instead of opening the named project's log and reporting
  "no ask found" when the true recipient qualifies with the ask's
  sender.
- Dispatch: a collision predecessor's pane, and a reclaimable task's
  recorded pane, are now only closed once the pane's own label names
  the owning task id and (when that task has a worktree) its live cwd
  canonicalizes to that lane — a Herdr restart reissuing the same
  deterministic agent name into a recycled pane id could previously
  defeat every other identity check.
- CLI: `activity send --ask` now attempts a best-effort notify alert the
  same way the project's prompts already point operators at; a missing
  or failing notify hook prints a one-line warning instead of silently
  dropping the alert, and the command still exits 0 since the message
  itself already landed.
- mv-herdr: a transient spawn failure (`EAGAIN`/`ENOMEM`/`EMFILE`/
  `ENFILE`/`EINTR`) is no longer reported as a missing binary; it shares
  the existing busy-retry backoff and, if still failing after that
  budget, reports as a spawn failure instead of sending an operator
  chasing an install/PATH problem that was never there.
- CLI: `check`'s idle-sleep probe now reports "unknown" for any probe
  failure, including a transient spawn error, not only a timeout — a
  probe that silently vanished under host load previously dropped the
  warning instead of reporting it.
- CLI: `seat show` no longer counts a busy Nexus pane on the same seat
  toward its reported open-agent count, matching `check`/`accounts`/
  `review_policy`.
- CLI: sweep/reconcile/close-stranded/`--reclaimable` now dedup
  per-lane `git status --porcelain` probes within one pass, the same
  way the board already does, instead of re-spawning one per task id
  sharing a lane; sweep's own dirty-done detail text now reuses that
  same pass-wide probe cache instead of building a fresh one.
- Nexus: a Nexus landing a finished lane now always goes through
  `worktrees <path> --merge <task>` — the secrets-scan choke point —
  instead of a plain `git merge`/`-m`, so this release's `[secrets_scan]`
  gate can no longer be bypassed by the Nexus's own prompt.
- CLI: sweep's per-project summary now prints composer-hold outcomes
  (submitted composer ids, and unsubmitted-composer warnings) alongside
  the existing finish/resume/cap lines.
- CLI: `down` now finds a project's Nexus pane through the same
  fallback `start --reseed` already uses, instead of relying only on
  the renamed-agent lookup, so a project whose first seed never reached
  agent rename (but whose root pane `start` already labelled) no longer
  reports "its Nexus pane could not be found."
- CLI: `down` no longer waits out the full `--timeout` on a project it
  already reports `UNREACHABLE`; that project is recorded as a problem
  immediately instead, so `down`'s exit status still reflects it, while
  every reachable project is still waited on exactly as before.
- CLI: `sweep`'s stranded/expired/superseded reconciliation and
  `tasks --close-stranded --yes` no longer treat a still-live agent as
  gone just because Herdr has not yet reported its name for that pane
  (no status file written yet); only a pane now confirmed to list a
  different, non-empty agent name still reads as gone.
- CLI: `sweep`'s and `tasks --close-stranded --yes`'s stranded-task
  reconciliation now closes nothing at all when Herdr's live agent
  listing fails, instead of reading the failure as an empty listing
  where every AWAITING task looks abandoned.
- CLI: `down` now refuses to write its `.multiverse/passdown.state`
  sidecar through a symlink planted at the sidecar path or its
  `.multiverse` parent, instead of truncating whatever it pointed at;
  `workers`' pane-content fetch now guards a dash-leading pane id the
  same way `pane get`/`agent get`/`agent wait` already do.
- CLI: `activity`'s and `mail`'s append-only log files are now created
  at mode `0600` directly, instead of at the process umask's mode and
  chmod'd afterward — closing the brief window where a freshly created
  log could land group/world-readable before the tightening chmod ran.
- CLI: `worktrees <path> --merge`'s TruffleHog secrets-scan evidence is
  now redacted of raw secret values the same way gitleaks's own output
  already is, instead of writing TruffleHog's raw findings to
  `.multiverse/evidence/<task>-secrets.txt`; the evidence file's own
  leaf path is also checked for a symlink immediately before writing,
  not only the directory components above it.
- Dispatch: a not-ready-timeout's
  `.multiverse/evidence/<task>-failed-to-start.txt` is now written
  atomically, at mode `0600`, with the captured pane scrollback
  redacted, and a symlink planted at the evidence directory or file
  path is refused rather than followed.
- Dispatch: a role config's `skills = ["!*"]` deny-all grant (Watcher's
  documented config) no longer fails with "playbook() grants unknown
  skill"; the grant algebra `skills::resolve()` already handled is now
  applied before `--dry-run` or a live dispatch renders the brief.
- Dispatch: a finished lane (status already done/blocked/failed) no
  longer holds a `max_concurrent` fleet slot until a Nexus reconciles
  it, and `dispatch --wait-for-seat` against a full fleet now polls for
  a freed slot instead of refusing immediately.
- Dispatch: a dispatched worker pane now inherits the dispatcher's own
  resolved `MULTIVERSE_CONFIG`/`MULTIVERSE_STATE_DIR`, so the worker's
  own `multiverse` no longer falls back to a stale
  `~/.config/multiverse/config.toml` when the dispatcher resolved a
  different config or state dir.
- CLI: `worktrees --rescue --dry-run` and `--prune --dry-run` change
  nothing and preview exactly what the same flags without `--dry-run`
  would do; `--prune` also treats `__pycache__`, `target`, and
  `node_modules` directories at any depth, and `*.pyc` files, as
  regenerable, and frees a kept
  finished lane's own `target/` once nothing in the lane is still live.
- CLI: `check` resolves the Nexus chain the same way `start` does
  instead of running it through the worker-dispatch capacity gate;
  the board drops a task corrected via `--supersede` to a non-standard
  status from the active columns instead of leaving it in IN PROGRESS;
  the Start action's description matches the board's one-shot tab.
- CLI: `workers` sizes each table column from its own sanitized cell
  contents instead of letting long metadata run columns together, and
  separates the live Herdr pane `STATUS` column from the task's own
  recorded `OUTCOME` column (an em dash when no task is joined),
  covering long metadata, unrecorded completions, and recorded
  outcomes.
- CLI: a backlog single-item subcommand (`done`, `reopen`, `annotate`,
  `reprioritize`, `show`, `mark-asked`, `answer`) no longer renders
  `<item>...` in its `--help`/usage text; a hidden trailing positional
  now absorbs surplus tokens so they still reach the same "takes only
  an item id" refusal (exit 1) as before, rather than clap's own usage
  error. `add`/`ask` are unaffected.
- Dispatch: `review_policy.budget_per_window` is now enforced against
  real dispatch, not only reported — a spent rolling 24h Critic budget
  now refuses the next critic dispatch, and `review-policy` reads the
  same counter so its `used`/`limit` can no longer diverge from what
  dispatch actually enforces.
- CLI: `start --reseed` now finds the project's labelled Nexus pane
  even when the first seed was blocked on a folder-trust dialog (which
  skips the agent rename `find_orchestrator_agent` relied on), by
  falling back to a pane in the project's workspace whose title already
  carries the Nexus agent name. A pane still parked on a trust dialog
  is still refused rather than sent to.
- Sweep: a task whose recorded pane id is now occupied by a different
  live agent — reusable after a Herdr restart — no longer reads as
  still running forever; `is_awaiting` and the `close_stranded`/
  `expire_awaiting`/`auto_supersede` liveness checks now require the
  live listing's agent name at that pane to match the task's own
  recorded agent, the same same-occupant check already applied to the
  pane-close sites.
- Board: `board --all --read-only` no longer re-spawns `git status
  --porcelain` once per task id naming a lane reused by more than one
  historical dispatch into the same branch; a lane is now probed at
  most once per project per board build, with output unchanged.
- Sweep: an idle `claude`-kind lane past its startup grace with no
  status file now receives the finish nudge the same way a
  `codex`-kind lane does (same startup-grace/dedupe/claim-then-act
  contract); `grok` and any other kind stay excluded.
- CLI: `worktrees`' merge-readiness check now compares against HEAD of
  the project's own main checkout instead of a hardcoded `main` ref, so
  the "main moved since this lane's branch point" warning now fires on
  a repo whose trunk is `master` too, alongside the existing `main`
  case.
- CLI: `council` now honors a global `--config` flag when seating a
  council instead of always resolving config from
  `MULTIVERSE_CONFIG`/the default path, matching `dispatch`.
- Tests: `scripts/test_plugin.py`'s required check now also discovers
  `scripts/tests/test_private_names.py`, which previously existed with
  no required runner exercising it.
- Internal: `normalize_lexically` no longer collapses a stacked
  leading `..` against the next one for a relative path; not reachable
  by today's callers, which always pass an already-absolute path, but
  corrected with a new unit test for future callers.
- Tests: de-flaked `mv-herdr`'s grandchild-timeout test under host
  load, gave `start.rs`'s remaining `launch_project` tests their own
  state-dir guard, fixed a guard field-drop ordering bug that could let
  a concurrent test observe another test's still-overridden
  environment, and restored (rather than cleared) a test's prior
  `MULTIVERSE_STATE_DIR` after an `import-python` run.
- `docs/architecture.md`'s Commands table and plugin-actions sentence
  now include the `import-python` subcommand and its
  `multiverse-import-python` plugin action, matching all 31 live
  subcommands and `herdr-plugin.toml`; `scripts/rehearsal/README.md`
  no longer describes a dispatched agent using a retired role name.
- `docs/parity.md`'s "Smaller surface notes" section wrongly claimed
  that `dispatch --column` and `notify --priority` accept free text on
  the Rust side; both are closed, case-sensitive value sets identical
  to Python's choices.
- `prompts/role-nexus.md` now documents the `activity inbox --as-nexus`
  task-id refusal (who sees it, why the cursor doesn't advance without
  it, and when to pass it instead of taking the peek) and corrects its
  own duty count from five to six, adding standing idle work;
  `docs/install.md` corrects `down`/`up`'s exit codes — a rejected
  `--timeout` value is exit `1`, not `2`, and exit `2` is a clap parse
  error, not a usage-error label.
- Tests: a test binary invoked directly (bypassing `cargo test`) no
  longer reaches the real fleet's config/state dir through
  `config_state_dir_from_env` — the remaining production `mv-cli`
  callers now route through `doctor::state_dir_from_config`, which
  itself panics under `#[cfg(test)]` when the resolved path isn't
  sandboxed, and every previously-unguarded test in `seat.rs`,
  `tasks.rs`, `start.rs`, and `sweep.rs` now holds its own state-dir
  sandbox guard.
- `conformance/README.md` now records that `dispatch-real-builder` and
  `dispatch-real-wait` already cover `dispatch --yes`, a real brief,
  and worktree creation; a stale comment describing `cwd_project`
  matching as exact-path equality is corrected to longest-prefix.

### Security

- `check-private-names.sh` now fails closed (exit 2) on a
  `git grep` error (e.g. an invalid deny-list pattern) instead of
  treating it as "no hits" through a swallowed `|| true`.
- The gitleaks version pin (`scripts/release/gitleaks-version.sh`)
  is now the one source `export-fresh.sh`, the pre-push hook, and
  `ci.yml`'s secrets job all read, checked as a minimum rather than an
  exact match locally (brew drifts ahead of a fixed pin), and verified
  against a literal sha256 in CI; the pre-push hook also names a
  missing pin file in its refusal instead of surfacing a raw shell
  error.
- Closed four defense-in-depth gaps not reachable from
  today's input — a dash-leading pane/agent name argv guard, a task-id
  path-traversal guard, and a tab/CR/LF/`=` field guard on activity and
  mail log encoding — each mirroring a guard already applied beside it.
- Added `.gitleaks.toml` (default ruleset plus a narrow
  allowlist for the repo's own known-fake credential fixtures), an
  opt-in pre-push hook that refuses to push when gitleaks finds a
  secret or is missing, a CI job that downloads and sha256-verifies a
  pinned gitleaks release and scans full history, and made
  `export-fresh.sh`'s gitleaks step fail the export outright (prefer a
  pinned local binary, fall back to Docker) instead of silently
  skipping when no scanner is available.
- The opt-in pre-push hook also runs
  `scripts/check-private-names.sh` ahead of its gitleaks scan, using
  `MV_PRIVATE_NAMES` from the environment or
  `$HOME/.config/multiverse/private-names.txt` when that file exists;
  a hit refuses the push with the checker's own output, and the hook
  prints one skip line and continues when neither is configured.

## [0.1.6] - 2026-11-10

### Added

- Tests: guard every user-visible CLI surface against retired role names.

### Fixed

- Dispatch: the one-time Enter retry now uses `herdr agent send-keys
  <agent> Enter` instead of an empty `agent prompt`, which Herdr refuses.
  A dropped first Enter (frequent with Claude Code 2.1.321) no longer leaves
  the brief unsubmitted, and a Herdr error on the retry is now a refusal.
- Dispatch: recognise a long brief still wrapped across rows of a Claude
  or Grok composer instead of treating it as submitted.
- CLI: `sweep` now prints `skipped (no Nexus)` instead of the retired role
  name, and `tasks`' ROLE column and `tasks --reclaimable` show current role
  names for history recorded under retired names.

## [0.1.5] - 2026-11-09

### Changed

- CLI: `multiverse start multiverse` now opens the hub's board in its own
  unfocused `board` tab in the `multiverse` workspace, created if absent on
  every `start` (so closing it gets it back), instead of a split pane beside
  the Nexus. The board itself runs once — `board --all --read-only`, no
  `--watch` — instead of a job that keeps refreshing.
- Nexus seeds: new projects now write `.multiverse/nexus.md` instead of
  `.multiverse/orchestrator.md`. A project still carrying the legacy file
  keeps reading and writing it until its next seed write, which migrates it
  onto `nexus.md` (backing up any hand edits first) and removes the legacy
  file. Read-only commands accept either name. `start`'s batch summary no
  longer interpolates the seed filename and now prints a separate project
  paragraph and home paragraph instead of one that assumed a single
  repository.
- Board: `board`'s STATUS card title is now `NEXUS LAST PASS` (was
  `ORCHESTRATOR LAST PASS` / `ORCH LAST PASS`), and a board card footer or
  backlog role hint for history recorded under a legacy role name (e.g.
  `fixer`, `librarian`, `orchestrator`) now shows that role's current key
  instead of the retired one; the on-disk history itself is unchanged.
- CLI: the `backlog done`/`backlog reopen` refusal errors for a dispatched
  caller now say "report ... to your Nexus" instead of "your orchestrator",
  and `dispatch`'s review-budget-exceeded message now says "Critic
  dispatches" instead of "reviewer dispatches".
- CLI: the `workers` summary footer now says "nexus sessions" instead of
  "orchestrators", and `activity`'s Herdr-unreachable nudge ("orchestrator
  panes") and its inbox ack-refusal message on a dispatched task id ("not
  ... orchestrator") now say "Nexus" instead.

### Added

- Docs: note that the first `start` of a model CLI into a folder it has
  never opened before — including the home folder — may pause on that
  CLI's own one-time "do you trust this folder?" prompt, which Multiverse
  detects and leaves for a human to accept rather than typing into.

### Fixed

- Board: rendering no longer spawns a `date` subprocess per card to get
  its local calendar time; `mv_core::time::local_datetime` now resolves
  the ambient `TZ` through the `tz-rs` crate once per process and does a
  pure offset lookup per card, taking a large fleet's `board --all
  --read-only` from ~166s to ~20s.

## [0.1.4] - 2026-11-08

### Changed

- Config: `[projects.multiverse]` is now the home hub project — its `path`
  defaults to `<state dir>/home` when omitted, it is implicitly paired with
  every other project for activity in both directions, and the default
  `[board].dashboard_tab` no longer names it (empty by default).
- CLI: `multiverse start multiverse` opens a single `multiverse` workspace
  holding the home Nexus plus a read-only `board --all --watch --read-only`
  pane split beside it, creating `<state dir>/home` (mode `0700`) when it
  does not exist yet. An already-open hub workspace is left as is, and the
  hub never opens a `--dashboard` tab.
- Plugin: the `Multiverse: Start` action now runs `start multiverse` instead
  of `start --all`; open an individual project with `multiverse start
  <project>` or by asking the home Nexus.
- Breaking: an existing `config.toml` must add a `[projects.multiverse]`
  section (a `short` is enough; `path` is optional) for `multiverse start`
  and the plugin's Start action to open anything.

### Fixed

- Herdr: spawn retries on `ETXTBSY` instead of surfacing `MissingBinary`,
  closing a Linux fork-race window where a forked child inherited a
  fake-binary script's still-open write fd and any exec of it failed.
- Engine: dispatch placement now splits a tab's tallest pane instead of its
  newest, and refuses to split a pane whose halves would drop below a
  12-row minimum, opening a new tab instead of squashing a worker's pane.
- State/CLI: reclaim and reconcile now verify a pane's live agent identity
  before offering or closing it, so a pane id reused after a Herdr restart
  can no longer be mistaken for a different project's live agent.
- CLI: dispatch's unit tests are isolated from the live fleet state dir
  instead of reaching a dev machine's ambient `$MULTIVERSE_STATE_DIR`.
- CLI: board panes launch via the plugin's `multiverse_invocation()` instead
  of a bare `multiverse` token, so they work for a plugin user with no
  `multiverse` on `PATH`.

## [0.1.3] - 2026-11-07

### Changed

- Docs: `herdr plugin action invoke` examples now put the action id before
  `--plugin`, and `install.md` explains actions run asynchronously with
  output in `herdr plugin log list --plugin multiverse`.

### Fixed

- Linux: `worktree prune` and `dispatch --into` no longer fail with
  "Permission denied" when a same-uid non-dumpable process (e.g. a CI
  runner helper) hides its `/proc` cwd.

## [0.1.2] - 2026-11-07

### Added

- Docs: replace the README demo placeholder with a real board capture in
  `docs/assets/board-demo.svg`, reproducible against fake Herdr with
  `scripts/docs/render-demo.sh`.

### Changed

- Dependencies: update `unicode-width` to 0.2.3.
- Docs: reconcile the README status with the current release, link
  `docs/parity.md` from the contribution guide, and document troubleshooting
  for a missing plugin wrapper, a halted fleet, and Herdr not being on PATH.
- CLI: point the `check` installation hint at `docs/install.md`.
- Plugin: describe the read-only reports, explicit Start action that opens
  live agent sessions, and Import Python action that copies config and state.

### Fixed

- Linux: skip `/proc` metadata checks denied with EACCES/EPERM while
  retaining fail-closed handling for unreadable current-user working
  directories.
- Tests: close fake-Herdr script write handles before executing them to
  avoid Linux ETXTBSY failures, and synchronize the council lock probe with
  admission instead of relying on a fixed sleep.
- CI: compile the presence idle-time parser and its tests only on macOS.
- Docs: preserve board demo column alignment across SVG renderers.

## [0.1.1] - 2026-11-06

### Added

- Release: `scripts/release/sync-public.sh` synchronizes public releases
  without rewriting history.

### Changed

- Dependencies: update `toml` to 1.1, `toml_edit` to 0.25, `thiserror` to 2,
  `ratatui` to 0.30, `crossterm` to 0.29, `rustix` to 1.1, `sha2` to 0.11,
  `fancy-regex` to 0.20, and `unicode-width` to 0.2.
- CI: use `macos-15` for arm64 release builds and initialize conformance
  and test fixture repositories with `git init -b main`.
- Dependabot: group Cargo minor and patch updates separately from major
  updates.
- Docs: the public install command is `herdr plugin install
  BamBam4275/herdr-multiverse --ref vX.Y.Z --yes` in README,
  `docs/install.md`, and `docs/migrating-from-python.md`; the
  required-check list (fmt, clippy, tests, conformance, rustdoc `-D
  warnings`, cargo deny) matches in `AGENTS.md` and `CONTRIBUTING.md`;
  `docs/parity.md` records that `activity inbox --replay-since` /
  `--replay-last` are on the Rust clap surface.
- Docs: README Status, `docs/parity.md`, and `docs/install.md` match
  this tree: 1995 passing crate tests (sum of `cargo test -j 4`
  `test result` passed lines), 161 conformance scenarios,
  `conformance/diff_fuzz.py` (read probes after each write; four
  accepted `dispatch --dry-run` rendering differences: role-rename
  agent short-codes and prompt-file names, prompt-file line counts,
  this binary's `WOULD RUN` pane commands, and prompt wrapping that
  can split a sandbox path), and one-machine timings (warm `board
  --all --read-only --no-reconcile --no-color` 4.56 s; warm `sweep
  --stale-only` 6.94 s → 2.50 s).

### Fixed

- Worktrees: skip other users' processes when checking `/proc` working
  directories on Linux, retaining fail-closed behavior for unreadable
  processes owned by the current user.
- Sweep: reclaim a task's pane in the same pass that reconciles the task.
- Workers: match Python's seat occupancy counts.
- Worktrees: report each rescued artifact during `--prune --yes` and
  include the rich per-lane summary labels.
- Board: correct padding for agent short codes.
- Dispatch: equalize the remaining panes' row sizes during teardown.
- Runner: guard the bare-Enter nudge against ghost echoes of short prompts.
- CLI: cwd-scoped backlog commands explain surplus project/title or
  project/item arguments in the handler with exit 1, matching Python.
- CLI: task listings retain prior outcome ordinals during stale-task
  convergence; newly written ordinals appear on the next invocation.

## [0.1.0] - 2026-11-02

A from-scratch Rust port of the Python `multiverse` reference
implementation: a single `multiverse` binary, built across seven crates,
packaged as a Herdr plugin, and checked for behavioral parity against
the frozen Python original. Most of the CLI surface is real and
conformance-tested, including the three highest-risk write paths — live
(`--yes`) dispatch, a live Nexus-pane `start`/`--reseed`, and live
(`--yes`) council — which now drive the real `mv-engine` engine against
Herdr rather than refusing, each with its own documented scope cuts short
of full Python parity. See the README's [Status](README.md#status)
section for the exact, current boundary between the two.

### Added

- Seven-crate workspace (`mv-core`, `mv-config`, `mv-herdr`, `mv-state`,
  `mv-engine`, `mv-board`, `mv-cli`) plus `config.example.toml`,
  `prompts/`, and `templates/`. All seven crates carry real
  implementations, not module-list stubs.
- Clap surface for 28 `multiverse` subcommands, global `--config`, exit
  codes 0/1/2/3, `--yes` / `--dry-run` authorization on `dispatch` and
  `council`, and rejection of retired `--role` names (exit 3).
- Real command handlers for `halt`, `projects`, `stop`, `add`, `new`,
  `check`, `doctor`, `tasks`, `scratch`, `worktrees`, `result`,
  `activity`, `backlog`, `workers`, `notify`, `inspect`, `directives`,
  `board`, `accounts`, `seat`, `health`, `review-policy`, `sweep`,
  `presence`, and `config migrate`, each backed by its own crate-level
  tests and, where applicable, a conformance scenario.
- `dispatch --dry-run`: real seat selection against a project's
  configured chain, including breaker state and degrade/fallback policy,
  rendered as a plan. `dispatch --yes` drives the real
  `mv-engine::runner::dispatch` against the real Herdr runner;
  `multiverse start` opens a live Nexus pane through
  `mv-engine::fleet_start`, and `--reseed` on an already-open project
  re-points that live session rather than only rewriting the seed file;
  `multiverse council --yes` convenes a real roster through
  `mv-engine::council::convene` against the same runner — each with its
  own scope cuts short of full Python parity rather than a blanket
  refusal. See the README's Status section for exactly what each still
  skips.
- Directory-trust handling before a seat launches: a Codex seat's
  `trust_level = "trusted"` is written into `CODEX_HOME/config.toml`
  automatically (`mv-engine::codex_trust`); a Claude seat's own
  "do you trust the files in this folder?" dialog is detected and left
  for a human to accept once per project rather than typed into
  (`mv-engine::runner::attention_reason`); a live `dispatch --yes` that
  lands on one refuses with a non-zero exit naming the pane instead of
  reporting a successful dispatch.
- `mv-config`: a config loader that honors `<<PLACEHOLDER: ...>>` values
  without ever guessing at one, `toml_edit`-based comment-preserving
  appends for `add`/`new`, and a one-shot role-key migrator
  (`multiverse config migrate --dry-run` / `--backup`) with a
  timestamped backup file.
- Herdr CLI client (`mv-herdr`): argv builders, JSON envelopes, subprocess
  runner, `HERDR_BIN_PATH`, capture-backed shapes, and a stateful
  `fake-herdr` binary.
- Conformance harness under `conformance/` (scenario runner, normalizer,
  72 scenarios against fake Herdr, including seven history-reader
  scenarios for retired role names). All 72 currently pass against Rust
  (`python3 conformance/run_all.py`).
- 1610 passing crate unit/integration tests across the workspace
  (`cargo test --workspace --all-features --locked`).
- Routing log and sidecar index (`mv-state`).
- Task directories, `done` / `blocked` / `failed` status tokens, and
  brief rendering (`mv-state`, `mv-engine`).
- Embedded prompts, skills, and templates (`mv-engine` `build.rs`), with
  `MULTIVERSE_PROMPTS_DIR` / `MULTIVERSE_TEMPLATES_DIR` overrides and the
  `*` / `!name` / `!*` skill-grant algebra.
- Standing directives, Nexus seed rendering (legacy filename
  `orchestrator.md`), and Docker reports.
- Herdr plugin packaging: `herdr-plugin.toml`, bootstrap/build/action
  scripts, CI, and release workflows that install a checksummed
  `multiverse` binary with a Cargo fallback.
- Project documentation, licensing, and community health files: README,
  contributing guide, code of conduct, security policy, support guide,
  issue/PR templates, `docs/architecture.md`, `docs/roles.md`,
  `docs/configuration.md`, `docs/install.md`, and
  `docs/migrating-from-python.md` for operators moving off the Python
  reference.

### Changed

- Dual license MIT OR Apache-2.0.
- Write-side role names are Nexus, Scout, Builder, Archivist, Critic,
  Seer, Council, Artisan, and Watcher. History already on disk — task
  directories, routing-log entries, briefs — still reads under the
  retired names (`orchestrator`, `explorer`, `fixer`, `librarian`,
  `reviewer`, `oracle`, `designer`, `observer`); new write/config
  surfaces accept only the current names. Role prompt files live under
  the new keys.

[Unreleased]: https://github.com/BamBam4275/herdr-multiverse/compare/main...HEAD
[0.1.34]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.34
[0.1.33]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.33
[0.1.32]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.32
[0.1.31]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.31
[0.1.30]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.30
[0.1.29]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.29
[0.1.28]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.28
[0.1.27]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.27
[0.1.26]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.26
[0.1.25]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.25
[0.1.24]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.24
[0.1.23]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.23
[0.1.22]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.22
[0.1.21]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.21
[0.1.20]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.20
[0.1.19]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.19
[0.1.18]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.18
[0.1.17]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.17
[0.1.16]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.16
[0.1.15]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.15
[0.1.14]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.14
[0.1.13]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.13
[0.1.12]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.12
[0.1.11]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.11
[0.1.10]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.10
[0.1.9]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.9
[0.1.8]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.8
[0.1.6]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.6
[0.1.5]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.5
[0.1.4]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.4
[0.1.3]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.3
[0.1.2]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.2
[0.1.1]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.1
[0.1.0]: https://github.com/BamBam4275/herdr-multiverse/releases/tag/v0.1.0
