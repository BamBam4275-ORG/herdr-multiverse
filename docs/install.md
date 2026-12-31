# Installing Multiverse

Multiverse is a pre-1.0 Rust rewrite distributed as a Herdr plugin. Every
crate and command handler is implemented — none is a module-list stub —
but several commands still carry documented scope cuts short of full
Python parity (see the README's [Status](../README.md#status) section).
Packaging checks do not mean every fleet command is ready for production.
Install tagged releases once their release notes confirm the commands you
need.

## Supported platforms

| OS | Architecture | Target triple |
|---|---|---|
| macOS | Apple Silicon (arm64) | `aarch64-apple-darwin` |
| macOS | Intel (x86_64) | `x86_64-apple-darwin` |
| Linux | x86_64 | `x86_64-unknown-linux-gnu` |
| Linux | aarch64 | `aarch64-unknown-linux-gnu` |

On Windows itself only a part of Multiverse works, and there is no download
yet: see [Windows (preview)](#windows-preview). To run a fleet on a Windows PC,
use [Multiverse on Windows through WSL](windows-wsl.md).

The Linux release binaries need glibc 2.31 or newer (Ubuntu 20.04,
Debian 11, RHEL 9, or later). The release workflow builds them in an Ubuntu
20.04 image pinned by digest. Check a host with `ldd --version`. On an older
glibc, or on musl, the prebuilt binary does not run and the build hook falls
back to a locked Cargo source build.

CI runs `cargo deny check` with all features against these four release
targets, as configured in `deny.toml`'s `[graph]` section. Dependencies used
only on other platforms are outside this policy check. Keep that target list
in sync with the release matrix and `herdr-plugin.toml`'s supported platforms.

## Windows (preview)

`multiverse.exe` runs on 64-bit Windows, but it cannot start agents there yet, so
it cannot run a fleet. It is tested in CI and has not been tried on a real PC.

| | |
|---|---|
| **Works** | Reading: `status`, `tasks`, `workers`, `board`, `web`, `check`, `doctor`, `inspect`, `heavy status`. Setup and records: config, projects, seats, backlog, review policy, grants, `onboard`. Also `worktrees --merge` and `--prune --yes`, and `timer`. |
| **Refused** | `start`, `up`, `onboard --start`, and a real `dispatch` or `council` (their `--dry-run` works). Every Codex or Grok lane. Closing tasks with `tasks --reclaimable --yes` or `--close-stranded --yes`. Every `heavy` command that runs a process, and `heavy suite-rule`. `projects rename --path`, `accounts statusline --install`, and the plugin's actions and panes. |

A refused command stops before it changes anything and says so. The Herdr plugin
does not list Windows as a platform, so `herdr plugin install` does not work there.

### Build it on Windows

There is no published download. Each release run builds a preview zip, but keeps it
only for 14 days as an artifact of that run, for people who test it. It is not a
release asset and has no attestation.

To build it yourself, install Git, [Rust](https://rustup.rs) and the
[C++ build tools](https://rust-lang.github.io/rustup/installation/windows-msvc.html)
that Rust asks for. Then, in a checkout of this repository:

```powershell
cargo build --release --locked -p mv-cli --features quiet-timer
```

This makes two programs in `target\release`. Keep them in one folder:

- `multiverse.exe` is the program.
- `multiverse-quiet.exe` lets the [host timer](configuration.md#host-timer-on-windows)
  run without opening a window. Without `--features quiet-timer` it is not built,
  and a window opens during every run.

A PC other than the one that built them may also need Microsoft's
[Visual C++ Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist).
The programs in the preview zip do not: they contain the C runtime.

### Windows warns about the programs

The programs are not signed: the project has no certificate for signing code. For a
file that came from the internet, Microsoft Defender SmartScreen may therefore say
that it does not recognise the app. It goes by the
[reputation](https://learn.microsoft.com/en-us/windows/apps/package-and-deploy/smartscreen-reputation)
of a file, and each new version of an unsigned file starts with none. Smart App
Control on Windows 11 can block unsigned programs altogether, even ones that you
built yourself. The warning says nothing about what is in the file: compare a zip
with its `.sha256` file, and do not run one from anywhere else.

### Paths of more than 260 characters

Both programs accept them if the PC does. That is a
[setting of Windows](https://learn.microsoft.com/en-us/windows/win32/fileio/maximum-file-path-limitation)
which is off by default.

## Install via Herdr

Replace `vX.Y.Z` with a published tag:

```sh
herdr plugin install BamBam4275-ORG/herdr-multiverse --ref vX.Y.Z --yes
```

The build hook, `scripts/bootstrap-plugin.sh`, derives the checkout from
its own script path. It reuses a matching `bin/multiverse`, otherwise
fetches `multiverse-<target-triple>.tar.gz` and `SHA256SUMS` from that tag's
[GitHub Release](https://github.com/BamBam4275-ORG/herdr-multiverse/releases).
It verifies SHA-256 before extracting. When `gh` is on PATH and the
download is the default GitHub Release (no `MULTIVERSE_RELEASE_BASE_URL`),
the hook then runs `gh attestation verify`. Checksums already passed, so
an old, unauthenticated, or offline `gh`, or a release with no
attestation, prints a warning and keeps the prebuilt; the hook refuses
that archive only when `gh` reports the artifact does not match its
attestation. Before installing a verified binary, the hook runs it with
`--version`; one that cannot run on this host (for example, because the
host's glibc is too old) is not installed. If download, a
matching-attestation check, or that run fails, it tries
a locked Cargo source build; without Cargo it exits with an error.
The hook needs POSIX shell utilities, `tar`, curl or wget for downloads,
and `sha256sum` or `shasum` for verification. Rust is unnecessary for a
successful prebuilt install. Downloads use HTTPS; checksums protect against
corruption, but are not independent signatures of the release publisher.

### Put `multiverse` on your `PATH`

The build hook puts the binary at `bin/multiverse` inside the plugin's
install directory. Neither it nor `herdr plugin install` adds a `multiverse`
command to your shell. Plugin actions work without one, but the
`multiverse ...` commands in these docs need it. Set it up once, after the
first install:

1. Find the install directory. It is the `plugin_root` value in the output
   of:

   ```sh
   herdr plugin list --plugin multiverse --json
   ```

2. Link the binary into `~/.local/bin`, with that value in place of
   `/path/to/plugin_root`:

   ```sh
   mkdir -p ~/.local/bin
   ln -s "/path/to/plugin_root/bin/multiverse" ~/.local/bin/multiverse
   ```

   If `ln` says the file exists, there is already a `multiverse` there.
   Check what it is, and re-point it as described in
   [Upgrade to the latest release](#upgrade-to-the-latest-release).

3. Check it:

   ```sh
   command -v multiverse
   multiverse --version
   ```

   The first command should print a path ending in
   `.local/bin/multiverse`. The second should print `multiverse X.Y.Z`,
   matching the tag you installed without its leading `v`. If your shell
   does not find `multiverse`, add
   `export PATH="$HOME/.local/bin:$PATH"` to your shell profile (for
   example `~/.bashrc` or `~/.zshrc`) and open a new terminal.

An upgrade can install into a different directory, and this link then keeps
running the old version. Check `multiverse --version` after each upgrade. If
it is still old, re-point the link as described in
[Upgrade to the latest release](#upgrade-to-the-latest-release).

`herdr plugin link` does not build the binary. For a linked checkout, build
`bin/multiverse` first (see [Local development](#local-development)).

### Signed releases

When a release public key is available, the hook verifies minisign
signatures before it extracts anything, and that verification is
mandatory. The key is `MULTIVERSE_RELEASE_PUBLIC_KEY` (a file path) when
set, otherwise the checkout's `docs/release/keys/release-signing.pub` when
present. The hook then also downloads `RELEASE.json`, `RELEASE.json.minisig`
and `SHA256SUMS.minisig`; checks both signatures with that key; checks the
archive against `SHA256SUMS`; and checks that `RELEASE.json` names this
version, tag `v<version>`, target triple, archive and hash. A missing file,
a missing `minisign`, an unreadable configured key, or any failed check
refuses the archive: the hook falls back to the locked Cargo source build,
or, without Cargo, exits with a message naming the refusal. The signed path
never runs `gh` and needs no GitHub API or token; it needs `minisign` on
`PATH`.

A configured `MULTIVERSE_RELEASE_ENDPOINT` requires a release public key.
Without one, the hook prints "a release endpoint is configured but no release
public key is available; refusing unsigned archives" and takes the locked
Cargo source-build fallback. Without Cargo it fails with the recovery message.
It does not download or extract the endpoint's archive.

An explicit `MULTIVERSE_RELEASE_BASE_URL` mirror override keeps checksum-only
verification when no key is available, even if an endpoint is also configured.
The default GitHub Release also keeps checksum-only verification without a key,
including the optional `gh` attestation. These paths print one line saying
signed verification is not configured.

The asset directory is chosen in this order: `MULTIVERSE_RELEASE_BASE_URL`
(the versioned directory itself), then `MULTIVERSE_RELEASE_ENDPOINT` (the
operator endpoint root; the hook uses `<endpoint>/v<version>/`), then the
tag's GitHub Release. `MULTIVERSE_RELEASE_ENDPOINT` is unset by default
until the operator endpoint exists. For example:

```sh
MULTIVERSE_RELEASE_PUBLIC_KEY=/path/to/release-signing.pub \
MULTIVERSE_RELEASE_ENDPOINT=https://releases.example.invalid/multiverse \
herdr plugin install BamBam4275-ORG/herdr-multiverse --ref vX.Y.Z --yes
```

## Configure before invoking an action

Locate the editable configuration directory:

```sh
herdr plugin config-dir multiverse
```

Create `config.toml` there using the repository's
[`config.example.toml`](../config.example.toml), fill its placeholders,
and configure accounts, roles, and projects. Keep secrets private (directory
mode `0700`, file mode `0600`). See [configuration](configuration.md).
The managed report/start commands require a readable config file and absolute
plugin config/state paths; otherwise they exit 3 before running the action.
They never silently select an existing standalone global fleet config. `import-python`
is the one exception to the readable-config-file requirement: creating that
file there is its job (see [Migrating from Python](migrating-from-python.md)).

| Location | Multiverse use |
|---|---|
| `$HERDR_PLUGIN_CONFIG_DIR/config.toml` | Fleet configuration — accounts, roles, and projects |
| `$HERDR_PLUGIN_STATE_DIR` | Fleet runtime locks, caches, breakers, seat state, gauges, grants (`grant-state.json`), status snapshot (`status/status.json`, mode `0600`), GitHub freshness (`github-freshness/<project>.json`, mode `0600`), notifications, directives, lifecycle manifest, and halt state |
| Each project's `.multiverse/` | Task briefs/results/status, routing history, backlog, worktrees, Nexus seeds, and an optional `roster.toml` chain override |
| Plugin checkout `bin/` and `target/` | Installed executable and optional build artifacts; no user config or fleet state |

There is no `herdr plugin state-dir`-equivalent lookup command for
`$HERDR_PLUGIN_STATE_DIR` the way `herdr plugin config-dir multiverse`
resolves the config directory. `multiverse doctor` and `multiverse check`
both print the resolved state directory alongside the config path, so
running either once through its plugin action
(`herdr plugin action invoke multiverse-doctor --plugin multiverse`) is how
to learn the real path: export it as `MULTIVERSE_STATE_DIR` for a CLI-only
command with no managed action of its own (`config migrate`, `halt`,
`sweep`) run bare, alongside the same `--config` those commands already
need.

Optional `[projects.<name>.github]` tells the fleet how to measure how far
GitHub lags that project's local `main`. The probe is read-only (never a
push), cached under `$HERDR_PLUGIN_STATE_DIR/github-freshness/<project>.json`
(mode `0600`, default TTL 15 minutes), and shown on `status`, `workers`,
and the board. `status --json` reads the cache only; `status --write`
refreshes stale entries.

| Key | Default | Meaning |
|---|---|---|
| `remote` | `origin` | Remote name in the project repo, or a URL/path |
| `branch` | `main` | Remote branch |
| `source_tag` | unset | Opt-in compatibility mode for a separate source history; glob such as `v*-source` counts source commits after the highest matching local tag |
| `enabled` | `true` | `false` reports no GitHub target without probing |

Use `source_tag` when a project intentionally keeps a separate source
checkout/history and its GitHub remote does not share local `main`'s history.
The matching local tag marks the source commit represented by the export;
`status` and `workers` then show `GitHub export ... source commits`.
This repository pushes `main` and version tags directly to GitHub and does
not use this compatibility mode for releases.

Without a table, a project with an `origin` remote is mirrored against
`origin/main`; without `origin`, there is no GitHub target.

Every managed action and dashboard invocation sets `MULTIVERSE_CONFIG` and
`MULTIVERSE_STATE_DIR` from the two Herdr directories, replacing inherited
standalone overrides. To test alternate paths, invoke `bin/multiverse`
directly with explicit overrides. The plugin command preserves `HERDR_BIN_PATH`
and Herdr's session/socket environment. It generates a shell-quoted absolute
`MULTIVERSE_INVOCATION` for seeds used later from project directories.

The [Herdr 0.9.5 plugin contract](https://github.com/herdrdev/herdr/blob/master/docs/versions/0.9.5/website/src/content/docs/plugins.mdx#commands-and-environment)
specifies plugin-directory cwd and config/state variables. Although that
version also documents `HERDR_PLUGIN_ROOT`, Multiverse uses relative manifest
commands and derives the checkout from its invocation and executable, retaining
linked path spellings for the stored invocation. Build hooks receive no runtime
plugin context. The manifest's `0.9.0` minimum remains a compatibility floor;
this lane verifies the documented 0.9.5 contract, not every earlier release.

## Actions and their effects

```sh
herdr plugin list --plugin multiverse --json
herdr plugin action list --plugin multiverse
herdr plugin action invoke multiverse-doctor --plugin multiverse
herdr plugin action invoke multiverse-dashboard --plugin multiverse
herdr plugin action invoke multiverse-pickers --plugin multiverse
herdr plugin action invoke multiverse-reclaim-preview --plugin multiverse
herdr plugin pane open --plugin multiverse --entrypoint dashboard
herdr plugin pane open --plugin multiverse --entrypoint pickers
```

`multiverse-dashboard` ("Multiverse: Open board") focuses a board pane already
open in the current workspace, or elsewhere in this session, and opens the
`dashboard` pane if none is open. A new pane prints
`board --all --read-only` once and then leaves an interactive shell prompt,
even if the report fails. Run the command again when you want a fresh board.
The managed-action environment stays in the report process. The prompt uses
`$SHELL` when executable, otherwise `/bin/sh`. Focusing an existing pane
preserves its current shell. It never closes or kills a pane. Bind it in your
own Herdr config (`~/.config/herdr/config.toml`
or wherever you keep it) — do not put this in a project repo:

```toml
[[keys.command]]
key = "prefix+d"
type = "plugin_action"
command = "multiverse.multiverse-dashboard"
description = "open Multiverse board"
```

The `type = "plugin_action"` / `command = "<plugin-id>.<action-id>"` shape is
the one in [Herdr's plugin keybindings docs](https://herdr.dev/docs/plugins/).
Reload with `herdr server reload-config` after pasting.

`multiverse-pickers` ("Multiverse: Open pickers") focuses a pickers pane
already open in the current workspace, or elsewhere in this session, and
opens the `pickers` pane if none is open. A new pane prints `pickers` once,
adds `pickers --decisions` and a prompt on a tty, and then leaves an
interactive shell, even if a report fails. At the prompt, `1`-`9` focuses
that picker. The decisions are only listed: answer them in the hub pane, or the
ordinary ones with `multiverse web`. `--focus N` or
`--focus PANE` (from that prompt, or from `multiverse pickers --focus`)
runs `herdr agent focus` on the chosen agent pane and never types into it.
It never closes or kills a pane. Bind it the same way as the dashboard
action:

```toml
[[keys.command]]
key = "prefix+p"
type = "plugin_action"
command = "multiverse.multiverse-pickers"
description = "open Multiverse pickers"
```

`multiverse-inspect-task` ("Multiverse: Inspect pane task") is a pane-context
action. It reads `HERDR_PLUGIN_CONTEXT_JSON` for the focused pane ID (or
agent name), then uses `tasks --for-pane` to show its task ID, role, status,
linked card, worktree, and reclaim verdict. No match or an ambiguous match
exits 3. Bind `multiverse.multiverse-inspect-task` to a key the same way as
the dashboard action above, with the task pane focused.

`multiverse-reclaim-preview` ("Multiverse: Preview reclaimable panes") is a
global action. It enumerates configured projects and runs
`tasks --read-only --reclaimable` for each. Both actions only preview:
they never close panes, reconcile outcomes, or apply changes. A failed
Herdr listing reports an unknown reclaim verdict. Results reflect the
snapshot at invocation time. Read stdout/stderr for either action with
`herdr plugin log list --plugin multiverse`; action invocation is asynchronous.

The report actions (`doctor`, `check`, `accounts`, `tasks`, `board`,
`workers`, `inspect-task`, `reclaim-preview`, `pickers`) and dashboard
set `MULTIVERSE_READ_ONLY=1`. Reports should not persist fleet/project changes.
Herdr also records command logs. Every runtime manifest entrypoint now calls
`bin/multiverse plugin ...`; a missing binary cannot bootstrap itself.
`start` deliberately clears the read-only marker: it opens project
workspaces, starts interactive Nexus sessions, and writes project seeds.
Subsequent dispatches can spend vendor quota and write assigned worktrees.
The `Multiverse: Start` action itself runs `start multiverse`: it opens only
the home `multiverse` workspace — a Nexus pane seeded as your cross-project
chat, plus an unfocused `board` tab and pane that runs
`board --all --read-only` once (no `--watch` by default; pass `--dashboard`
to `multiverse start`, set `[board].dashboard_tab = ["multiverse"]` or
`true` in `config.toml` when you want auto-refresh). Add a
`[projects.multiverse]` section to `config.toml` to use it; only a `short` (e.g. `short = "mv"`) is required,
and `path` is optional — it defaults to `<state dir>/home`, created on first
`start` if it does not exist. Open (or focus) an individual project's own
Nexus with `multiverse start` from inside its directory, `multiverse start
<project>` from anywhere, or ask the home Nexus to open it for you.
The first `start` of a model CLI in a folder it has never opened before —
including the home folder (`<state dir>/home`), the first time
`start multiverse` creates it — may wait on that CLI's own one-time "do you
trust this folder?" prompt. Multiverse detects the dialog and leaves it for
a human rather than typing into it; accept it once in the opened pane
before that session is usable.
`import-python` also clears it: it copies a standalone Python install's
config and fleet state into the directories this plugin reads (see
[Migrating from Python](migrating-from-python.md)) — real writes, though it
refuses to overwrite anything already at the destination unless run with
`--force`.

### Event hooks

`herdr-plugin.toml` registers two `[[events]]` hooks —
`pane.agent_status_changed` and `pane.exited` — both running
`bin/multiverse plugin event`. Herdr 0.9.5 has no interval event, so these
hooks only wake `multiverse tasks --reconcile` sooner for the pane's project
and refresh the fleet status snapshot; they never infer completion from
Herdr's agent status label.

When either event fires, the hook:

- requires absolute plugin config/state directories (exit 3 otherwise), then
  exits quietly (0) if `config.toml` is absent, or on
  `pane.agent_status_changed` transitions to `working`. If `bin/multiverse`
  itself is absent, Herdr cannot launch the hook; no background build runs;
- reads the pane ID (or agent name) from `HERDR_PLUGIN_EVENT_JSON` (falling
  back to `HERDR_PANE_ID`, then `HERDR_PLUGIN_CONTEXT_JSON`) and runs
  `tasks --read-only --for-pane` to map the pane to its configured project
  and check its status file;
- wakes `multiverse tasks --reconcile -- <project>` (with
  `MULTIVERSE_READ_ONLY` unset) only when the task has a terminal status file
  that is still unrecorded — non-task panes, already-recorded tasks, and
  panes with no terminal status file exit 0 without writing;
- debounces rapid repeat wakes per task in `$HERDR_PLUGIN_STATE_DIR/reconcile-event/`
  (default 5 seconds, overridable with `MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS`);
- after reconcile (under that same debounce, still with `MULTIVERSE_READ_ONLY`
  unset), runs `multiverse status --write --trigger event` to atomically
  refresh `$HERDR_PLUGIN_STATE_DIR/status/status.json` (mode `0600`). The
  snapshot refresh runs even if reconcile fails, while preserving reconcile's
  exit status.

The manifest omits automatic `[[startup]]` and `[[link_handlers]]` hooks and
quota-consuming `dispatch`/`council` shortcuts. Other CLI reports remain
CLI-only to keep the action menu small. Opening the dashboard or pickers
list is an explicit operation (the `multiverse-dashboard` /
`multiverse-pickers` action, or `plugin pane open` on the `dashboard` /
`pickers` entrypoint).

## Local development

```sh
scripts/build.sh
mkdir -p bin
cp target/release/multiverse bin/.multiverse.new
chmod +x bin/.multiverse.new
mv -f bin/.multiverse.new bin/multiverse
herdr plugin link /absolute/path/to/herdr-multiverse
```

Linking skips build hooks. Build and copy the executable before linking;
a linked checkout no longer builds itself on its first action, event, or pane.
The same commands above repair a missing `bin/multiverse`. The rename keeps a
running `bin/multiverse` intact; never `cp` over it. Repeat those build/copy
commands after source changes; plain `cargo build --release` updates `target/release/`, not `bin/`.

Each plugin action compares its compiled version with the version in
`herdr-plugin.toml`. If they differ, as after a pull without a rebuild, it
prints one warning on stderr, which `herdr plugin log list --plugin
multiverse` shows, and then runs as usual. The check needs no extra process
and never changes the action's exit status. Event hooks and the dashboard
and pickers panes do not check.

For a missing executable, expect a launch failure before any Multiverse
configuration check or version warning. [Herdr's plugin documentation](https://herdr.dev/tui/docs/plugins/#build-commands)
says local links skip builds. Its [CLI reference](https://herdr.dev/tui/docs/cli-reference/#plugins)
describes asynchronous action records and `herdr plugin log list --plugin
multiverse`. Inspect those logs first for actions/events. The docs do not
specify the exact missing-file message, whether a failed spawn always makes a
log record, or whether a failed pane stays visible. Those UI details are
unverified; a missing binary cannot leave the usual shell prompt.

### Updating and rolling back

v0.1.89 introduced the plugin commands. This manifest switches to them and
keeps the nine old runtime scripts for one more release. They are removed in
the following release; `bootstrap-plugin.sh` and `build.sh` stay.

Herdr [keeps the previous managed installation for running commands and panes](https://herdr.dev/tui/docs/plugins/#install-and-link).
An old pane/event keeps its old files; new calls use the new manifest and
binary. A pane that already left a shell keeps that shell's original
environment. Config and state are shared. Old and new event handlers use the
same stamp path but different locks, so a simultaneous wake may reconcile
twice; the project log lock still records an outcome only once.

For a linked checkout, rebuild and copy `bin/multiverse`, then relink after
pulling this change. An older binary without `plugin` exits 2 before the
version warning. An older loaded manifest can still call the retained scripts.
Before pulling the later release that removes them, relink to this manifest.
For rollback, reinstall a previous tag with `herdr plugin install
BamBam4275-ORG/herdr-multiverse --ref v0.1.89 --yes` (or `v0.1.88`), so the
manifest, scripts, and binary return together. For a linked checkout, check out
the old tag, rebuild/copy the executable, and relink. No state migration runs.

After manifest changes, relink, then compare `plugin list --json` and
`plugin action list` with the checkout manifest. `plugin update` does not
update linked source; update your checkout yourself and rebuild/relink.
Unlink before switching a local registration to a GitHub install.

For a standalone source build:

```sh
cargo build --release --locked -p mv-cli
./target/release/multiverse --version
```

The pinned toolchain is in `rust-toolchain.toml`. Run `cargo` through the
rustup proxy from inside the checkout so every build uses that pin. The
proxy picks the toolchain from its working directory and exports
`RUSTUP_TOOLCHAIN` to everything it starts. A toolchain cargo started some
other way, such as a test binary's nested `env!("CARGO")` build when the
test binary is run directly, has no `RUSTUP_TOOLCHAIN`. Its `rustc` proxy
then compiles each registry crate from that crate's own source directory,
where no `rust-toolchain.toml` applies, so those crates get the rustup
default (usually a newer `stable`). Cargo fingerprints those rlibs as the
pinned version, so every later build in that build-dir fails with E0514
("compiled by an incompatible version of rustc"). The mv-cli test support
and the mv-engine runner and Council test helpers pin `RUSTC` for their
nested `fake-herdr` builds to the compiler beside `env!("CARGO")`, preserving
an explicitly set `RUSTC`. The mv-engine helpers share
`runner::nested_build_rustc`. To work around a poisoned build-dir, point
`CARGO_BUILD_BUILD_DIR` at a private directory, or remove only that lane's
own build-dir. Never remove a shared one.

## Updates, removal, and named sessions

Herdr 0.9.5 shares registration/enabled state across sessions. Session
selectors target running workspaces/panes; do not repeat installation per
session. Older session-only registrations need relinking/reinstallation.
The following lifecycle behavior comes from the
[0.9.5 install/link contract](https://github.com/herdrdev/herdr/blob/master/docs/versions/0.9.5/website/src/content/docs/plugins.mdx#install-and-link)
and [CLI reference](https://herdr.dev/tui/docs/cli-reference/#plugins).

For a GitHub install, update the recorded ref:

```sh
herdr plugin update multiverse --yes
```

A pinned tag stays pinned. To select a different tag, rerun `plugin install`
with the new `--ref`. New invocations use the replacement; existing commands
retain old files and are not restarted. Stop active work and reseed project
Nexus sessions with the new invocation before retiring old installations.
Both `stop` and `start --reseed` are implemented; for a project whose
Nexus workspace is already open, `--reseed` now re-points that live
session (not only the seed file) through the same blocked/dialog
detection and retry-with-probe landing confirmation `start` always uses
(see the README's [Status](../README.md#status) section for the scope
cuts that remain). A vendor CLI upgrade can leave a seat's pane parked
on a one-time notice of its own — Claude Code's post-upgrade welcome
screen is the common case — before its old session is reseeded; that
pane is caught by the same generic blocked/dialog detection
(`attention_reason`'s `press enter to continue`/`select an option`
patterns) as a trust dialog, so expect to dismiss it by hand once per
seat the same way. The re-point stays owed until then: `multiverse check`
names the project, and `multiverse start <project> --reseed` sends it once
the pane is clear ([Owed re-points](configuration.md#owed-re-points)).

### Upgrade to the latest release

`multiverse check` ends with a warning when a newer release exists
(`warning: multiverse vX.Y.Z is available; this is X.Y.Z. ...`), pointing
here. The warning never changes `check`'s exit code. It looks the tag up
with a 3-second `git ls-remote` and prints nothing when offline or
without `git`. The answer is cached in the fleet state directory's
`release-check` file for 24 hours (1 hour after a failed lookup). The
`check` plugin action never shows it, because the lookup is skipped under
`MULTIVERSE_READ_ONLY=1`; see
[Environment variables](configuration.md#environment-variables).

Because `plugin update` re-fetches the tag you installed, it never moves
you to a newer release. To upgrade, look up the latest tag and reinstall
with it. With the GitHub CLI:

```sh
TAG=$(gh release view -R BamBam4275-ORG/herdr-multiverse --json tagName -q .tagName)
echo "$TAG"
```

Without `gh`, read the newest tag from the
[releases page](https://github.com/BamBam4275-ORG/herdr-multiverse/releases),
or list the repository's release tags and keep the highest one:

```sh
TAG=$(git ls-remote --tags --refs https://github.com/BamBam4275-ORG/herdr-multiverse.git 'v*' |
  sed -n 's|.*refs/tags/\(v[0-9]*\.[0-9]*\.[0-9]*\)$|\1|p' |
  sort -t . -k 1.2,1n -k 2,2n -k 3,3n | tail -n 1)
echo "$TAG"
```

The `git ls-remote` form skips pre-release tags, but it can also see a tag
whose release is still being built. If the install below cannot download
the release archive, wait for that tag to appear on the releases page
before retrying.

After the GitHub Release for that tag is published, one command does the
post-release local install: it waits for any `multiverse sweep --tick` to
finish, installs the tag, verifies `--version`, atomically re-points
`--link`, refreshes host timers, and keeps the new checkout plus one
previous for rollback. `--link` (or `MULTIVERSE_LINK`) is required and
must be an absolute symlink path; there is no default machine path.
`--dry-run` prints the actions and writes nothing. Re-running the same
version is a no-op after the version check. See
[Post-release local install](../scripts/release/README.md#post-release-local-install).

```sh
sh scripts/release/install-local.sh --link "$(command -v multiverse)" "$TAG"
```

On a cold start with no `multiverse` on `PATH` yet, pass an explicit
absolute symlink path instead of `command -v`. The command prints
`installed X.Y.Z -> <link>` on success.

The same steps by hand, if you cannot run the script:

```sh
herdr plugin install BamBam4275-ORG/herdr-multiverse --ref "$TAG" --yes
multiverse --version
```

`multiverse --version` prints `multiverse X.Y.Z`; it should match the tag
without its leading `v`. Plugin actions always run the binary inside the
new install. A bare `multiverse` on your shell's `PATH` can be a symlink
or copy you made earlier, and it keeps pointing at the old install. Each
reinstall can resolve to a different install directory. If the version
is still old, find out what your shell runs:

```sh
command -v multiverse
ls -l "$(command -v multiverse)"
```

If that entry is a symlink into an older install's `bin/multiverse`,
re-point it at the new install's `bin/multiverse` with an atomic rename
in the same directory (`ln -s` to a temp name, then `mv -f` over the
link). `ln -sf` unlinks then creates, and `cp` over a running signed
Mach-O can get the process killed with `OS_REASON_CODESIGNING`. Set
`NEW_ROOT` to the new install's checkout directory, as reported for the
plugin by `herdr plugin list --plugin multiverse --json`:

```sh
NEW_ROOT=/path/to/new/install
LINK="$(command -v multiverse)"
ln -s "$NEW_ROOT/bin/multiverse" "$(dirname "$LINK")/.multiverse.new"
mv -f "$(dirname "$LINK")/.multiverse.new" "$LINK"
multiverse --version
multiverse timer refresh
```

`timer refresh` re-bootstraps every installed host timer (launchd bootout
plus bootstrap, then `kickstart` without `-k`; on Linux,
`systemctl --user daemon-reload` and `start` of each timer). After a
relink, launchd can keep a launch-constraint (LWCR) pinned to the old
binary's signature; a kickstart alone does not refresh it. If a
`multiverse sweep --tick` is running, refresh refuses (exit 1) and tells
you to retry — bootout would kill that tick. `timer status` on macOS
prints a `needs refresh` line when `launchctl print` shows
`needs LWCR update` or `OS_REASON_CODESIGNING`.

If the entry is a copy you made, write the new file to a temp name in the
same directory and `mv -f` over the old one; never `cp` onto a running
binary. Then run `multiverse timer refresh`. If it is an older install's
own `bin/multiverse`, reached through a `PATH` entry, change that `PATH`
entry in your shell profile to `$NEW_ROOT/bin` rather than overwriting a
file inside the old install, then run `multiverse timer refresh`. Then
stop active work and reseed project Nexus sessions as described above, so
they pick up the new invocation.

### Fleet down / up

`multiverse down [projects...]` and `multiverse up [projects...]` pause and
resume the whole fleet (or named projects; both default to every configured
project, including the hub) in one command, rather than stopping each
project by hand and reseeding it later:

- `down` sets the fleet halt with reason `fleet down: <reason>` (refusing
  new dispatch the same way `halt on` always does), asks each open
  project's live Nexus to wrap by delivering a fixed prompt into its pane,
  waits for `.multiverse/passdown.state` to read `wrapped` behind a
  non-empty `.multiverse/PASSDOWN.md`, then closes that project's
  workspace — only once every live agent in it, not only the Nexus, is
  idle or done. A project with no open Nexus is skipped with a warning,
  never started just to wrap it.
- `up` starts every targeted project the same way `start` does (so a
  pending PASSDOWN resumes through the ordinary seed/`--reseed` path),
  waits on whichever of those projects were pending or wrapped before the
  call until each sidecar reads `up`, then clears the fleet halt — only
  when its reason still carries the exact `fleet down: ` prefix `down`
  wrote, never a `maintenance` halt or any other operator-set reason.

Both take `--timeout SECONDS` (default `1800`; `0` means wait forever)
bounding how long they wait on a project's Nexus, and `--dry-run` to
preview the plan without halting, prompting, or closing anything. Exit
code `0` means every selected project reached its terminal state; `1`
means a timeout, an unreachable Nexus, a kept (still-busy) workspace, or a
rejected `--timeout` value (not a finite, non-negative number of seconds);
`2` is a command-line parse error (clap's own argument parsing, not this
command's own validation); `3` is a configuration problem (missing config,
or an unknown project name).

`.multiverse/passdown.state` is a one-line per-project sidecar. Its trimmed
values are `pending` (`down` asked the Nexus to wrap), `wrapped` (the Nexus
wrote `.multiverse/PASSDOWN.md` and completed its wrap), `up` (BRING-UP
completed), and the quota states `quota-pending` and `quota-wrapped`.
Only a missing sidecar means no recorded wrap. Dispatch refuses empty,
unknown, non-UTF-8, or unreadable values and rejects symlinks and directories
before reading their contents. Its refusal is
`dispatch refused: could not verify quota park (passdown.state unreadable at <path>: <reason>; inspect it, then remove it or restore a known value)`.
Inspect the named sidecar and restore the appropriate known value, or remove
it to discard that sidecar's wrap indication. Sources:
[checked reader (`read_passdown_state`)](../crates/mv-engine/src/nexus_seed.rs) and
[dispatch refusal (`read_quota_park`)](../crates/mv-engine/src/dispatch.rs).

Lifecycle readers also refuse non-regular or unreadable sidecars; upgrade
prep records `FAILED (sidecar)` for a read error and keeps the project.
Unknown prep/resume states keep the project untouched; lifecycle snapshots
also accept `none` as no wrap. Quota ticks print
`quota held: passdown.state unreadable at <path>: <reason>; inspect it, then remove it or restore a known value`
on a read error. Lifecycle read refusals use the same text without the
`quota held: ` prefix. A quota sidecar read hold finishes other projects and
the tick snapshot, then exits 1 (also 1 in dry-run). Status shows `unreadable`
for a symlinked sidecar, even if its target holds a known value. Sources:
[lifecycle read (`sidecar_value`)](../crates/mv-cli/src/commands/lifecycle.rs),
[prep snapshot (`snapshot_passdown_state`)](../crates/mv-cli/src/commands/lifecycle.rs),
[resume checks (`refuse_unknown_states`)](../crates/mv-cli/src/commands/lifecycle.rs),
[quota hold (`quota_pass`)](../crates/mv-cli/src/commands/sweep.rs), and
[sweep result (`run_with`)](../crates/mv-cli/src/commands/sweep.rs).

`.multiverse/PASSDOWN.md` itself holds six prompt-enforced sections:
`## STATE`, `## IN FLIGHT`, `## DECISIONS`, `## NEXT UP`, `## BRING-UP`, and
`## GOTCHAS`, written and read by the Nexus. The CLI checks it is non-empty
before accepting `wrapped`. Seed readers treat an unreadable or unknown
sidecar as pending when a PASSDOWN file exists. Sources:
[wrap prompt (`WRAP_PROMPT`)](../crates/mv-engine/src/nexus_seed.rs),
[wrap confirmation (`wrap_confirmed`)](../crates/mv-cli/src/commands/lifecycle.rs) and
[seed resolution (`resolve_passdown`)](../crates/mv-engine/src/nexus_seed.rs).

The CLI never touches docker/compose, never commits or merges, and never
force-closes a pane; the Nexus does the project-specific work — writing
`PASSDOWN.md`, leaving production running by default, and running `BRING-UP`'s
checks on the way back up. A production stop requires explicit project opt-in
and a recorded verified backup before `compose down` (never `-v` or any
volume-removal option); only a stack recorded as stopped may be restarted.

#### Upgrade prep (`multiverse upgrade-prep` / `multiverse down --for-upgrade`)

`multiverse upgrade-prep [--project NAME...] [projects...] [--timeout SECONDS] [--reason TEXT] [--dry-run]`
(and its alias `multiverse down --for-upgrade [projects...]`) prepares the
fleet for a host or binary upgrade using the durable lifecycle manifest at
`<fleet state dir>/lifecycle/upgrade-resume.json` (guarded by
`upgrade-resume.lock`, written atomically at mode `0600`):

1. Validates config, project selection, and any existing manifest before
   writing anything (`--dry-run` is strictly write-free and prints the
   deterministic plan without touching the halt, sidecars, lock, or
   manifest).
2. Sets the fleet halt (`fleet upgrade-prep: <reason>`) **before** writing
   sidecars or sending any wrap prompt, recording halt ownership in the
   manifest (`halt_owned_by_prep: true`). An existing unrelated operator
   halt (such as `maintenance`) is preserved rather than overwritten
   (`halt_owned_by_prep: false`) and called out for the operator.
3. Selects projects deterministically with the hub (`multiverse`) last,
   writes the manifest in `preparing` state, wraps non-hub open projects
   first and the hub last using an upgrade-specific direct wake while the
   halt remains set. Only idle/done, readable Nexus panes receive it;
   blocked, working, unknown, and dialog/menu panes receive no input, and
   neither does a pane whose input line already holds text or is not recognised.
   Ordinary `activity nudge` remains refused while halted. The prompt asks
   for one `Restart after upgrade:` annotation per unfinished card with a
   concrete next step, reusing identical notes, and a PASSDOWN with exact
   BRING-UP checks. Production stacks remain running unless explicitly opted
   in as described below. Prep polls with a
   live per-project progress view.
4. Before closing each wrapped project, runs the existing `worktrees --rescue`
   sweep across every discovered lane to copy lane-only `.multiverse/`
   artifacts into the project checkout (identical artifacts are idempotent;
   regenerable task caches such as `venv`, `__pycache__`, and `*.egg-info`
   stay skipped), persists per-lane rescue reports (`rescue_reports`) and
   conflicts (`rescue_conflicts`) into the manifest, and then runs the
   existing unrescued-output and idle/done agent checks before closing the
   workspace hub-last. Any conflicting bytes keep both the lane and its
   workspace open without overwriting existing files; any busy agent also
   keeps the workspace open.
5. Only when every selected project completes without error does it write
   the manifest in `ready` state and print `Safe to shut down / upgrade now`
   plus any non-blocking operator notes. Any timeout, missing Nexus,
   unreachable/blocked Nexus, sidecar error, rescue conflict, or busy-agent
   close refusal leaves the halt in force, persists the manifest in a
   retryable `failed` state with per-project failures and rescue reports,
   continues processing all other projects, never prints `Safe to shut down`,
   and exits `1`.

Production stop is a per-project operator opt-in, not a config-wide default.
Before prep, write `.multiverse/upgrade-prod-stop.json` in each selected
project that should stop its own stack:

```json
{"requested": true}
```

Missing or `{"requested": false}` means leave production running. Invalid
JSON, extra fields, or symlinks are refused before prep writes. The CLI does
not execute backup or Compose commands. It supplies an opted-in Nexus with
an attempt identifier and requires the Nexus to:

1. Run and verify the project's backup.
2. Atomically write `.multiverse/upgrade-prod-result.json` with the supplied
   `attempt`, `backup_verified: true`, and `stopped: false` **before** stopping.
3. Run only the project's `compose down`, never `-v` or a volume-removal
   option. Refuse a destructive command rather than executing it.
4. After successful down, atomically set `stopped: true`, record exact
   startup/check commands in BRING-UP, then write `wrapped`.

A failed backup or refused/failed compose command must leave `stopped: false`
and must not confirm wrap. Even if a Nexus writes `wrapped`, a missing,
stale, or unsuccessful receipt prevents workspace close and readiness,
leaving the halt and failed manifest for retry. Each prompted retry retires
old receipts. A confirmed stop is retained in the manifest across prep
retries and is not repeated. Remove the request to opt out of future cycles;
a recorded stop in an active cycle is retained for recovery.

The manifest's `prod_stop` fields record `requested`, `backup_verified`, and
`stopped`. Before resume seeds are rendered, the local recovery snapshot is
refreshed from the manifest. Both home and project seeds restart production
only when all three fields are true, overriding arbitrary PASSDOWN startup
prose otherwise. Successful startup/checks precede `up`. Execution and the
truth of the backup/stop receipt remain the Nexus's responsibility; the CLI
validates the receipt's attempt and success flags, not the external stack.

Exit codes stay in the standard `0`/`1`/`2`/`3` set (`0` ready or dry-run,
`1` operational/prep failure or invalid `--timeout`, `2` CLI parse error,
`3` missing/invalid config or unknown project name).

Prep snapshots open asks by `(holder project, asker project, seq)` and the
unread mail cursor/high-water range before waking the Nexus, then captures
restart annotations and PASSDOWN NEXT UP lines before closing it. The
manifest retains those references across retries, alongside a private
(mode `0600`) project-local `.multiverse/upgrade-recovery.json` copy for
seed rendering. Message bodies remain in the original routing log.

On a pending PASSDOWN, both project and home Nexus seeds replay the
recorded messages by original `Project#SEQ`, once each per recovery block
(an ask that is also unread mail appears once). Rendering never sends new
messages, creates asks or annotations, or advances the inbox cursor or
peek/ack markers. Repeated pending reseeds show the same original references;
after verified BRING-UP sets `passdown.state` to `up`, subsequent seeds omit
recovery. Mail arriving after the snapshot stays in the normal inbox.
A missing local recovery copy falls back to PASSDOWN; unreadable or invalid
recovery produces a seed warning to retain the halt and resolve the issue.
A successful ordinary down or quota wrap retires the local upgrade copy
before its next recovery cycle.

After the upgrade, bare `multiverse up` automatically detects an active
upgrade manifest. It validates the recorded project names and paths against
the current config, then reopens only projects recorded as previously open
and still configured with `autostart = true`. Projects omitted from prep,
previously closed projects, and projects with `autostart = false` stay closed.
The hub starts first and must confirm `passdown.state = up` before other
projects start, even when config names sort ahead of the hub. Each resumed
project must explicitly confirm `up`; missing PASSDOWN files or sidecars do
not count as confirmation.

Resume holds the lifecycle lock and persists `resuming` before opening any
workspace. A launch failure or confirmation timeout records per-project
failures in a retryable `failed` manifest and leaves the halt untouched.
Resolve the failure and rerun bare `up`; already open workspaces are reused.
An interrupted `resuming` manifest is also retryable. Incomplete prep must be
retried with `upgrade-prep` before resume. `up --dry-run` previews the recorded
plan without creating or modifying the lock, manifest, halt, or projects.

Only after every resumed project confirms `up` is the manifest marked
`consumed`. Resume clears the halt only if prep owned it and its exact
reason and timestamp still match the prep snapshot. An operator halt, or a
replacement halt (even with the same reason and a different timestamp), is
preserved and reported. The consumed manifest remains as a terminal record;
later bare `up` uses ordinary fleet startup. Explicit `up PROJECT...` keeps
its ordinary behavior and does not consume the upgrade manifest. Production
recovery still follows the recorded opt-in/verified-stop policy in its seed.

Within the supported manifest schema version, readers accept additive
fields. Unknown manifest or per-project passdown state strings load for
rollback diagnostics, but authorize neither prep nor resume; both commands
keep projects untouched. Unsupported schema versions are refused. Sources:
[manifest format (`LifecycleManifest`)](../crates/mv-state/src/lifecycle.rs),
[version check (`parse_bytes`)](../crates/mv-state/src/lifecycle.rs), and
[decision refusal (`refuse_unknown_states`)](../crates/mv-cli/src/commands/lifecycle.rs).

If the manifest is corrupt, truncated, unreadable, a directory or symlink,
or has an unsupported schema version or unknown state, bare `up` and
`upgrade-prep` refuse with exit `1`, name the full manifest path, and leave
it untouched. A higher schema version specifically reports
`written by a newer multiverse; upgrade, or move it aside`.
Sources: [manifest load (`load`)](../crates/mv-state/src/lifecycle.rs) and
[CLI refusal (`manifest_load_failure`)](../crates/mv-cli/src/commands/lifecycle.rs).

The refusal gives this manual recovery, where `<path>` is the full
`<fleet state dir>/lifecycle/upgrade-resume.json` path:

> ``inspect <path>; to abandon the pending resume and start fresh, move it aside (projects already wrapped stay wrapped; re-run `multiverse up <project>` to bring each back). This abandons the recorded fleet resume selection, order, progress, and halt ownership. Bare `multiverse up` then uses ordinary autostart selection and does not clear an upgrade-prep halt. Project PASSDOWN and local upgrade recovery files remain``

Source: [recovery message (`manifest_recovery`)](../crates/mv-cli/src/commands/lifecycle.rs).

Keep the moved manifest for inspection. Moving it aside does not reopen
projects or change their sidecars. Without that manifest, bare `up` starts
all configured autostart projects, including any omitted from prep or
previously closed; it waits on their pending PASSDOWNs using ordinary startup
behavior. Explicit `multiverse up <project>` lets you bring back each chosen
project, including one with `autostart = false`. The project-local
`.multiverse/upgrade-recovery.json` still supplies recorded production-stop
and message recovery to the seed. The fleet's upgrade-prep halt remains for
the operator to review because its ownership can no longer be verified from
the manifest. A subsequent `upgrade-prep` creates a fresh snapshot of the
current fleet, rather than continuing the abandoned attempt.

### Quota park

A spent weekly quota parks the projects whose Nexus runs on that pool,
Home included — one project at a time, not a fleet down. The trigger is
`quota_wrap_percent_used` (top-level, default `90`): only a fresh
`weekly limit` window at or above that percent used parks anything. A
`session limit` window at the same threshold sends one ordinary notify
(`quota-session:<pool>`) and parks nothing.

`multiverse sweep --tick` (not halted, not `MULTIVERSE_READ_ONLY=1`)
does the quota-park work. A non-dry-run, non-read-only `sweep --tick` also
expires due operator lane grants, sends up to five queued alerts (without an
ntfy topic it only lets those older than 24 hours expire), and atomically
refreshes
`$HERDR_PLUGIN_STATE_DIR/status/status.json` (`trigger: "tick"`), including
during a fleet halt. For each live Nexus whose `.multiverse/passdown.state` is
not already a fleet `pending`/`wrapped` or a quota park, the tick writes
`quota-pending` and delivers the quota wrap prompt. Later ticks close a
`quota-wrapped` project once every agent in it is idle or done. After 30
minutes still `quota-pending`, the tick writes a stub `PASSDOWN.md` (all
six sections, `resets_at`, `BRING-UP: nothing to restart`) unless the
Nexus already wrote a newer one, then writes `quota-wrapped` and tries
the close. Each of these sidecar writes rechecks `passdown.state` under its
lock. If a fleet `down` changed it after the tick read it, the tick keeps the
newer value, does no further park or close work for that project, and prints
`<project>: quota park skipped: passdown.state changed before writing quota-pending; keeping current state`
(or `<project>: quota pending <N>m: skipped: passdown.state changed before writing quota-wrapped; keeping current state`).

`.multiverse/passdown.state` values `quota-pending` and `quota-wrapped`
are the quota park; they are not the fleet sidecar. Fleet `pending`,
`wrapped`, and `up` keep their current `down`/`up` behaviour.

A missing `.multiverse/quota-park.state` is an absent record; when the sidecar
is `quota-wrapped`, the tick synthesizes a legacy park. A damaged, empty,
non-UTF-8, unreadable, symlinked, or directory record holds the project,
leaving the record and sidecar unchanged. The tick finishes other projects
and its status snapshot, then exits 1. Its recovery text is
`inspect <path>; to release the hold, fix it or move it aside (a missing record uses a legacy park if passdown.state is quota-wrapped, otherwise no recorded park)`.
Valid `key=value` records preserve unknown keys on rewrite. Sources:
[record reader/writer (`QuotaPark`)](../crates/mv-cli/src/commands/sweep.rs),
[hold and legacy fallback (`quota_pass`)](../crates/mv-cli/src/commands/sweep.rs), and
[final exit (`run_with`)](../crates/mv-cli/src/commands/sweep.rs).
See [quota recovery](configuration.md#configtoml) for legacy resume rules.

Resume is driven only by `sweep --tick`. A `quota-wrapped` project whose
workspace is closed starts through `start`'s launch path: immediately on
the first healthy seat in `quota_backup_accounts` (default: the other
accounts of the interactive seat's `kind`; `[]` disables backups), else
on the same seat once `resets_at` has passed.

`multiverse dispatch` refuses a project whose sidecar is `quota-pending`
or `quota-wrapped` (exit 1), naming that the project is quota-parked, the
reset clock when the park record or `PASSDOWN.md` has one, and how to
resume. `--dry-run` reports the same refusal. `--force` overrides and
prints the overridden reason. A fleet `wrapped`, `pending`, or `up`
sidecar does not refuse.

A fully parked fleet has no Nexus left to run the tick. `multiverse
timer install|status|refresh|uninstall` is the opt-in host clock that runs
`sweep --tick` outside any Nexus; nothing installs it automatically.
`timer status` ends with a `backup tick: needed|not needed` verdict —
the home Nexus seed runs its backup `sweep --tick` only on `needed`, so
a healthy timer is never doubled. See [Host timer for the quota park](#host-timer-for-the-quota-park)
for install paths, `--dry-run`, and the job's environment.

### Host timer for the quota park

The [quota park](configuration.md#configtoml) (`quota_wrap_percent_used`)
parks and resumes project Nexus sessions from `multiverse sweep --tick`. Something has to run that tick:
the home Nexus runs it once per cycle (it is the last line of the home
seed's checking list), but a fully parked fleet has no Nexus left to do
so. `multiverse timer` installs an opt-in host timer that runs
`sweep --tick` outside any Nexus, so the fleet still wakes at a reset.
Optionally pass `--status-interval-seconds N` (10–3600) to install a second
unit alongside it that runs
`multiverse status --write --trigger timer --interval-seconds N` every
`N` seconds to keep `$HERDR_PLUGIN_STATE_DIR/status/status.json` fresh
between pane events and ticks. Nothing installs either job automatically.

```sh
CONFIG="$(herdr plugin config-dir multiverse)/config.toml"
export MULTIVERSE_STATE_DIR=/absolute/plugin/state/dir   # printed by `doctor`
multiverse timer install --config "$CONFIG" --dry-run    # print, write nothing
multiverse timer install --config "$CONFIG"              # sweep --tick every 60 minutes
multiverse timer install --config "$CONFIG" --interval-minutes 30
multiverse timer install --config "$CONFIG" --status-interval-seconds 60
multiverse timer status --config "$CONFIG"
multiverse timer refresh --config "$CONFIG" --dry-run    # print, run nothing
multiverse timer refresh --config "$CONFIG"              # after an upgrade or relink
multiverse timer uninstall --config "$CONFIG"
```

- **macOS:** writes the user LaunchAgent
  `~/Library/LaunchAgents/multiverse.sweep-tick.plist` and loads it with
  `launchctl bootstrap gui/<uid>`. With `--status-interval-seconds N`, also
  writes and loads `~/Library/LaunchAgents/multiverse.status-write.plist`.
  `StartInterval` is the interval; `RunAtLoad` is off, so the first run is
  one interval after install or login.
- **Linux:** writes `multiverse-sweep-tick.service` (oneshot) and
  `multiverse-sweep-tick.timer` (`OnActiveSec`/`OnUnitActiveSec`) under
  `$XDG_CONFIG_HOME/systemd/user` (default `~/.config/systemd/user`), then
  runs `systemctl --user daemon-reload`, `enable` and `restart` on the
  timer. With `--status-interval-seconds N`, also writes and enables
  `multiverse-status-write.service` (oneshot, with
  `UnsetEnvironment=MULTIVERSE_READ_ONLY`) and
  `multiverse-status-write.timer` (`OnActiveSec=<N>s`,
  `OnUnitActiveSec=<N>s`, `AccuracySec=1s`). If `systemctl --user` does not
  answer, it writes nothing and prints crontab line(s) to add with
  `crontab -e` instead. Cron can only express a minute interval that divides
  an hour, or whole hours that divide a day; for `--status-interval-seconds`,
  that requires a multiple of 60 whose minute value cron can express.
- **Windows:** registers one task of the current user for each job in Task
  Scheduler, under `\Multiverse`. `--status-interval-seconds` must be at least
  60. A console window is open while a job runs, unless `multiverse-quiet.exe`
  is beside the program. See
  [Host timer on Windows](configuration.md#host-timer-on-windows).

Without `--status-interval-seconds`, `install` writes and loads only the
sweep-tick unit and leaves any existing status job untouched.

The job runs `MULTIVERSE_INVOCATION` when set, otherwise the absolute path of
the invoking `multiverse` binary without canonicalizing it (so on macOS,
installing through a `PATH` symlink follows that symlink when you relink to a
new release; on Linux the kernel resolves `current_exe`, so install through
`MULTIVERSE_INVOCATION` or rerun `install` after upgrading). Both units carry
the fleet environment the plugin command sets for managed actions: absolute
`MULTIVERSE_CONFIG` and `MULTIVERSE_STATE_DIR`, resolved the same way every
command resolves them. Export the plugin's state directory first, as above.
Otherwise the state directory falls back to the config file's directory, and
the jobs read and write the wrong halt, gauges, park records, and status
snapshot. Both units also get `HERDR_BIN_PATH` (when set) and a minimal
`PATH` (the program's directory, `herdr`'s directory, then standard system
directories), because launchd and systemd do not give a job your login
`PATH` and the jobs must find `herdr`. `MULTIVERSE_READ_ONLY` is never set
(and systemd's status service explicitly unsets it), because otherwise
`status --write` refuses with exit 1 before refreshing providers or
writing. Output appends to
`<state dir>/sweep-tick.log` and, for the status job,
`<state dir>/status-write.log`.

`--dry-run` prints every file and command and writes nothing. `install`
and `uninstall` refuse under `MULTIVERSE_READ_ONLY=1`, so the plugin's
report actions can never install a timer. The manifest has no timer action.
Reinstalling replaces the files and reloads the job, which is how to change
the interval. `uninstall` unloads and removes both the sweep-tick and
status-write units (checking every present file before touching any). Each
file carries a "Written by `multiverse timer install`" marker; a same-named
file without it is refused and never deleted. `uninstall` keeps the logs and
any directory it created. `status` reports whether each unit is installed
and loaded, the sweep tick's last run (the log's modification time, or
`never`), the status snapshot's last write (`<state dir>/status/status.json`
mtime, or `never written`), and ends with the `backup tick: needed|not needed`
verdict. On macOS it also flags a stale launchd LWCR (see the upgrade
relink steps above). After a plugin reinstall moves `bin/multiverse`
(without a stable symlink or `MULTIVERSE_INVOCATION`), run `install` again
from the new install. After relinking a `PATH` symlink, run `timer refresh`.

Disable new plugin invocations before removal:

```sh
herdr plugin disable multiverse
herdr session list --json
```

Inspect each active session explicitly, for example:

```sh
herdr --session work workspace list
herdr --session work plugin log list --plugin multiverse
```

Stop Multiverse work with the release's `multiverse stop` command, close
its dashboard panes, and close its project workspaces in every session.
Verify workers have exited before removing a checkout or shutting down a
server. Disable/unregister is not a Multiverse shutdown hook.

```sh
# Choose the command matching how the plugin was registered:
herdr plugin unlink multiverse     # local checkout
herdr plugin uninstall multiverse  # GitHub installation
```

Config/state survive removal. Managed installations are retained for running
servers and cleaned later; detached processes surviving server exit are not
protected. Local checkout files remain. Back up config/state and project
history; delete them manually only when intentionally retiring the fleet.
Re-enable a retained registration with `herdr plugin enable multiverse`.

## Verification and troubleshooting

Run the isolated packaging regressions (Python 3.11+ for tests only):

```sh
python3 scripts/test_plugin.py
```

These execute manifest commands against a fake binary without contacting
Herdr. They do not validate live fleet behavior — see the README's
[Status](../README.md#status) section for what still carries scope cuts
short of full Python parity.

CI's **real macOS releases** job in `.github/workflows/ci.yml` separately
builds, packages, and installs real release binaries on `macos-latest`.
It requires both Apple Rust targets with toolchain 1.99.1. Linux targets
are included when their cross compilers are available. The job summary
lists built targets, omitted targets with reasons, and test results.
Build errors, failed tests, and skipped tests fail the job.

Before a release, the Nexus may also run this check locally on a Mac with
Rust installed in its normal rustup home:

```sh
CARGO_BUILD_JOBS=4 multiverse heavy run --pool local -- python3 -B scripts/tests/test_release.py
```

The underlying command is `python3 -B scripts/tests/test_release.py`.
The runner installs missing Rust targets, uses isolated install fixtures,
and cleans temporary archives and source checkouts when it finishes.
The fast plugin suite skips its two build-dependent cases because this
separate job runs them against real artifacts.

Workspace verification (separate from the packaging script) is the crate
suite and the conformance harness:

```sh
cargo test --workspace --all-features --locked
python3 conformance/run_all.py
```

Both commands above must pass in full: every crate unit/integration test,
and every committed conformance scenario under `conformance/scenarios/`.
On an authority run, export `MV_REQUIRE_CAPABILITIES=all` (or
`process-inspection` on macOS) so a missing `ps` fails instead of skipping;
see [Requiring test capabilities](configuration.md#requiring-test-capabilities).
`conformance/diff_fuzz.py` is a seeded
Python-versus-Rust fuzzer that runs read probes after each write; four
`dispatch --dry-run` rendering differences are accepted (role-rename
agent short-codes and prompt-file names, prompt-file line counts, this
binary's `WOULD RUN` pane commands, and prompt wrapping that can split
a sandbox path). On one machine, warm `board --all --read-only
--no-reconcile --no-color` is 4.56 s and warm `sweep --stale-only` went
from 6.94 s to 2.50 s. Those timings are a single-host measurement, not
an install requirement, and none of these checks validate live fleet
behavior.

- **Action output isn't on the screen that ran it:** `plugin action invoke`
  runs the action asynchronously and returns before it finishes. Read its
  stdout/stderr with `herdr plugin log list --plugin multiverse`, which
  reports one JSON log entry per invocation.
- **Configuration error (exit 3):** use `plugin config-dir multiverse`,
  create a readable `config.toml`, and retry through Herdr so both plugin
  directory variables are present. Global config is intentionally ignored.
- **Missing command wrapper:** if `multiverse check` reports a Claude seat
  "without the required command wrapper", set `accounts.<name>.command`
  in the config located by `herdr plugin config-dir multiverse`. Every
  Claude seat needs its actual launch command, for example
  `command = "claude-interactive"` if that wrapper is defined in the seat's
  interactive shell; installing the vendor CLI alone does not define it.
  See the launch-command comments in
  [`config.example.toml`](../config.example.toml) and
  [account configuration](configuration.md#configtoml), then rerun
  `herdr plugin action invoke multiverse-check --plugin multiverse`.
- **Fleet halted:** `fleet halted since ...` or `skipped (fleet halted)`
  means the halt marker is set. With `HERDR_PLUGIN_CONFIG_DIR` and
  `HERDR_PLUGIN_STATE_DIR` set to the same plugin directories reported by
  Doctor or Check (see [configuration setup](#configure-before-invoking-an-action)),
  inspect the reason and clear the halt when ready to resume:

  ```sh
  export MULTIVERSE_STATE_DIR="$HERDR_PLUGIN_STATE_DIR"
  multiverse --config "$HERDR_PLUGIN_CONFIG_DIR/config.toml" halt status
  multiverse --config "$HERDR_PLUGIN_CONFIG_DIR/config.toml" halt off
  ```
- **Herdr not on PATH:** if `multiverse doctor` reports `herdr reachable`
  as failed, install Herdr and put `herdr` on `PATH`, or set
  `HERDR_BIN_PATH` to its absolute executable path. Retry
  `herdr plugin action invoke multiverse-doctor --plugin multiverse` with
  that environment; the plugin command preserves `HERDR_BIN_PATH`.
- **Multiverse plugin config-dir:** if this Doctor check fails, register
  the plugin with `herdr plugin install` or `herdr plugin link`, then
  re-run Doctor. A successful version check means Herdr itself is reachable.
- **No release binary and no Cargo:** install Rust from
  [rustup](https://rustup.rs) or choose a published tag for your platform.
  rustup alone is not sufficient: the source fallback also needs the pinned
  toolchain's target standard library (installed automatically from
  `rust-toolchain.toml`), a system C linker (`cc`, e.g. from Xcode Command
  Line Tools or `build-essential`), and network access to fetch the locked
  registry dependencies. The hook only checks that `cargo` is on `PATH`; a
  `cargo build` failure on a minimal host is usually a missing linker.
- **Checksum mismatch:** the downloaded archive is rejected; source build
  may still succeed. Check the release assets and retry before reporting the
  exact tag/platform.
- **Attestation warning:** `gh attestation verify` was skipped (old CLI,
  no login, offline, or no attestation on the tag). The checksum-valid
  prebuilt was still installed. Update `gh` or run `gh auth login` to
  enable provenance checks on the next install.
- **Attestation mismatch:** `gh` reported the archive does not match its
  provenance attestation; the prebuilt was refused. Source build may still
  succeed. Check the release assets and retry before reporting the exact
  tag/platform.
- **Signed release verification failed:** the named check (signature,
  checksum, manifest version/target, missing `minisign`, missing key, or
  an unreachable endpoint) refused the prebuilt; nothing from that archive
  was extracted. Install `minisign`, check `MULTIVERSE_RELEASE_PUBLIC_KEY`
  and `MULTIVERSE_RELEASE_ENDPOINT`, or let the Cargo source build run.
  Report the exact tag/platform and message for a signature or checksum
  failure; do not bypass it.
- **A linked action runs old code:** copy the rebuilt executable to `bin/`;
  relink after manifest changes and inspect the registered actions.
