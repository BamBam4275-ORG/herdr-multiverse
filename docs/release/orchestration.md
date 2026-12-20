# Self-hosted orchestration

This runbook describes `scripts/ci/orchestrate.sh`: a POSIX coordinator
that maps each required check and release target to a capability role and
runs that role's work over ssh. GitHub remains a git remote. Hosted
runner labels, Actions caches, artifact upload/download, OIDC, and the
GitHub API are not part of this path.

The signed local gate (`scripts/ci/gate.sh` / `scripts/ci/verify-gate.sh`)
is the per-commit receipt. This coordinator fans the OS/target matrix out
to registered hosts and refuses to aggregate a partial or missing host
result.

## Capability roles

| Role | Assigned checks | Assigned targets |
| --- | --- | --- |
| `mac-runner` | `cargo-fmt`, `cargo-clippy`, `cargo-test`, `cargo-build`, `test-plugin`, `test-export` | `aarch64-apple-darwin`, `x86_64-apple-darwin` |
| `linux-build` | `cargo-fmt`, `cargo-clippy`, `cargo-test`, `cargo-build`, `cargo-doc`, `cargo-deny`, `conformance`, `private-names`, `msrv` | `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` |
| `windows-build` | none yet | none yet |

`windows-build` is a registered role so a future Windows target can be
added to the mapping without introducing a new host class. Roles with no
assigned work are optional: the coordinator does not require a host for
them, skips ssh, and records `"skipped": "no assigned work"` in
`aggregate.json`. Once a check or target is assigned to `windows-build`,
its host becomes required automatically.

Each target is assigned to exactly one role. Checks that are OS-sensitive
run on every role that can execute them.

## Operator configuration

Hosts, usernames, and checkout paths are never stored in this repository.
Set them in the environment, or in a file pointed at by `MV_ORCH_CONFIG`
(mode `0600`, outside the checkout). Environment variables override the
file.

```
# MV_ORCH_CONFIG — operator-only, never committed
mac-runner = <ssh-alias>
linux-build = <ssh-alias>
# windows-build = <ssh-alias>   # optional until windows-build has assigned work
remote-dir = <absolute-checkout-on-the-host>
```

Equivalent environment:

- `MV_ORCH_HOST_MAC_RUNNER`
- `MV_ORCH_HOST_LINUX_BUILD`
- `MV_ORCH_HOST_WINDOWS_BUILD` (optional until `windows-build` has assigned work)
- `MV_ORCH_REMOTE_DIR`
- `MV_ORCH_REMOTE_DIR_MAC_RUNNER` / `_LINUX_BUILD` / `_WINDOWS_BUILD` (optional per-role overrides)
- `MV_ORCH_RESULT_DIR` (local directory that receives per-role JSON and, on success, `aggregate.json`)
- `MV_ORCH_COMMIT` (optional; default `git rev-parse HEAD`; short SHAs and tags are normalized to a full SHA when they resolve in the local checkout)

SSH destinations may be `Host` aliases from the operator's ssh config so
this file need not contain a DNS name. Every role with assigned work must
be configured and must use a distinct destination so tool caches cannot
collide. Roles with no assigned work are skipped and do not participate
in the distinct-host check.

## Keys and ssh

The coordinator invokes `ssh -n -o BatchMode=yes -o ClearAllForwardings=yes`.
`-n` prevents a remote command from consuming the coordinator's stdin.
It never passes `-i`, never reads a key file, and refuses to start if
`SSH_PRIVATE_KEY` or `MV_ORCH_SSH_KEY` is set. Identity files belong in
the operator's ssh config or agent, on the machine that runs the
coordinator. GitHub Actions variables are unset before ssh so they cannot
reach a role host.

Each role host authenticates to the git remote with its own credentials.
Do not forward an agent through this script.

## Running

Print the mapping (no ssh, no hosts required):

```sh
sh scripts/ci/orchestrate.sh --plan
```

Run every role and aggregate only if every host result is complete:

```sh
export MV_ORCH_RESULT_DIR=<local-results-dir>
sh scripts/ci/orchestrate.sh
```

On a role host, `scripts/ci/orchestrate.sh --remote` with `MV_ORCH_ROLE`
set to `mac-runner`, `linux-build`, or `windows-build` verifies that the
remote checkout is clean (`git status --porcelain` is empty) and that
`git rev-parse HEAD` matches `MV_ORCH_COMMIT` when set (short SHAs and
tags are resolved to a full commit SHA before compare; an unresolvable
value is refused), runs that role's assigned checks and targets with all
tool output routed to stderr, and prints one JSON object to stdout. The
coordinator captures that object as `<result-dir>/<role>.json`.

A missing host for a role with assigned work, an ssh failure, empty
stdout, invalid JSON, a schema/role/commit mismatch, a dirty remote
checkout, JSON that omits an assigned check or target (even when
`complete` is `true`), a non-integer `exit_code`, or a nonzero
check/target exit code all refuse aggregation: `aggregate.json` is not
written and the process exits `1`.

`linux-build`'s `private-names` check requires `MV_PRIVATE_NAMES` on that
host (a deny-list file with at least one entry). `msrv` reads
`rust-version` from `Cargo.toml` on the remote checkout and fails the
check without invoking `cargo build` if `rust-version` cannot be read.

## Local caches

Caches stay on the hosts. Set `CARGO_HOME` and `CARGO_TARGET_DIR` in each
role account's environment (ssh `SetEnv`, login profile, or a wrapper the
operator owns). This script does not use a hosted cache service and does
not embed those paths.

## What this does not do

It does not replace `scripts/ci/gate.sh` (signed receipt), package or
sign release archives, or publish artifacts. CI, conformance, and release
run on GitHub-hosted runners, and Dependabot is enabled for dependency
updates. This local orchestrator does not call `gh`, the GitHub API, or an
artifact attestation service.
