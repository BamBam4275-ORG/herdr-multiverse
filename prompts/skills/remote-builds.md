# remote-builds — skill playbook

Caps, a one-job lock, and kill-discipline for cargo and test suites on a
shared build host. The host is already carrying other projects' prod and
their lanes; an uncapped run is how one lane takes the machine down.

---

## Skill: remote-builds

Running cargo or a test suite on a shared build host is a permissioned
recipe, not a default you wait to be told. Caps are the defaults.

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

Remove temp files the run created before you report done. Leave none
behind.

### Never name the host in the repo

The shared build host's name, address, or nickname does not belong in a
commit, a prompt, a changelog, or a result that will be merged. Call it
the shared build host.

### This project's own suite

Our test suite runs on a shared host ONLY inside a throwaway container:

```
docker run --rm --memory 4g --pids-limit 4096 …
```

Follow the `docker` skill for naming, labels, and cleanup. An uncapped
host-side `cargo test` is the failure this skill exists to prevent.
