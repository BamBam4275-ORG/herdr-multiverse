# remote-builds — skill playbook

Caps, a one-job lock, and kill-discipline for cargo and test suites on a
shared build host. The host is already carrying other projects' prod and
their lanes; an uncapped run is how one lane takes the machine down.

---

## Skill: remote-builds

Do not connect to the shared build host unless this brief names the exact command
to run there. Beyond what that exact command does itself, never delete or
overwrite anything there, including your own leftovers. List leftover paths in
result.md; the Nexus removes them.

For an exact remote command authorized by the brief, caps are the defaults.

### Registered suite broker

If the dispatch brief names an exact absolute `multiverse --config … heavy
suite` command, use that command unchanged for the registered remote suite.
It accepts no extra arguments and already holds the remote FIFO slot. The
operator-owned script applies remote isolation and resource caps. Do not wrap
it in `heavy run`, which would try to acquire a second slot.

If the brief says the rule is missing or stale after an upgrade, list the suite as owed in result.md.
Do not install a rule from a lane, invoke the main-checkout script directly,
request SSH/key access, or work around the sandbox. The operator installs the
rule outside dispatched lanes with `heavy suite-rule --install --yes`, including
after every plugin upgrade.

The broker binds the run to the nearest same-uid Codex ancestor's exact lane
root. Changing the command's cwd to a sibling lane, another project or a main
checkout refuses before queue state is touched.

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

Operator-owned scripts must treat a broken output pipe as lost contact and clean up the remote
job. A shell script can use `trap '' PIPE` and handle write failures rather than
let SIGPIPE terminate it before cleanup. If cleanup is uncertain, keep the
session and slot held for operator handling. Lanes must set their tool timeout
above the queue wait (`default_wait`) plus the suite runtime and cleanup time.
The broker cannot forward signals after it is killed.

### Caps

Export these, and wrap the heavy command:

- `CARGO_BUILD_JOBS` ≤ 4
- `RUST_TEST_THREADS` ≤ 4
- `systemd-run --user --scope -p MemoryMax=4G` around the cargo or test
  invocation when that tool exists

A project's own script that would go wider still runs under these caps.

### One heavy job, behind a lock

Serialize with `multiverse heavy run [--pool …] -- <command>`, still under
the caps above (`CARGO_BUILD_JOBS` ≤ 4, `RUST_TEST_THREADS` ≤ 4,
MemoryMax). `--pool auto` picks remote when `[heavy] build_host` is set,
otherwise local. `multiverse heavy status` shows who holds a slot. If the
slot is held, wait or report `blocked` — do not start a second cargo or
test suite beside it.

Fallback, only on a host where `multiverse` is not installed: `flock` on
`${XDG_RUNTIME_DIR:-/tmp}/multiverse-heavy.lock` for the whole run.

### Check free memory first

Read available memory before starting. If the host is already tight, do
not start — report it. A check only after OOM is not a check.

### Never

- `kill -u`, `pkill -u`, or `pkill -f` with a broad pattern
- `loginctl`, `wsl`, a `docker` restart, or `sudo`
- killing `sleep infinity`
- `nohup` or any other detach: if ssh drops, the run died with the
  session. Report that. Do not leave a job running unattended.

The kill rule: kill only your own tracked child or its own process
group, never by name, pattern or user.

### Stop at once on a stop order

A stop, cancel, or wrap is immediate. Do not finish the current test. Do
not retry under a detach.

### Clean up

Remove temporary files only inside your own local lane, each by its full name,
before you report done.
On the shared build host, beyond what the exact command named in the brief does
itself, never delete or overwrite anything, including your own leftovers. List
leftover paths in result.md; the Nexus removes them.

### Never name the host in the repo

The shared build host's name, address, or nickname does not belong in a
commit, a prompt, a changelog, or a result that will be merged. Call it
the shared build host.

### This project's own suite

Our test suite runs on a shared host ONLY inside a throwaway container:

```
docker run --rm --user "$(id -u):$(id -g)" --memory 4g --pids-limit 4096 …
```

Use a container-local `target/`, for example `CARGO_TARGET_DIR=/tmp/target`;
never bind-mount `target/` from the host. Follow the `docker` skill for naming,
labels, and local cleanup. Report shared-host leftovers for the Nexus. An uncapped
host-side `cargo test` is the failure this skill exists to prevent.
