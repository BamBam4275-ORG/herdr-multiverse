#!/bin/sh
# Coordinate required checks and release-target builds across capability
# roles over ssh. Hosts, usernames, and remote paths come only from the
# operator environment or MV_ORCH_CONFIG — never from this repository.
#
# Usage:
#   scripts/ci/orchestrate.sh --plan
#   scripts/ci/orchestrate.sh
#   scripts/ci/orchestrate.sh --remote
#
# --plan prints the role/check/target mapping as JSON and does not ssh.
# A full run sshes to each role with assigned work, collects per-role
# JSON on stdout, skips roles with no assigned work, and writes an
# aggregate only when every active role result is present and complete.
# --remote verifies the checkout commit and cleanliness, runs one role's
# assigned work with tool output routed to stderr, and emits one JSON
# object on stdout; MV_ORCH_ROLE selects the role.
#
# Required environment (full run):
#   MV_ORCH_HOST_MAC_RUNNER      ssh destination for mac-runner
#   MV_ORCH_HOST_LINUX_BUILD     ssh destination for linux-build
#   MV_ORCH_REMOTE_DIR           checkout path on the remote host
#   MV_ORCH_RESULT_DIR           local directory for per-role results
#
# Optional:
#   MV_ORCH_HOST_WINDOWS_BUILD   ssh destination for windows-build
#                                (required only when windows-build has work)
#   MV_ORCH_CONFIG               operator key=value file (hosts, paths)
#   MV_ORCH_REMOTE_DIR_<ROLE>    per-role remote checkout override
#   MV_ORCH_COMMIT               commit identity verified on remote and
#                                recorded in results (default: git rev-parse HEAD)
#
# Host values may be ssh config aliases. This script never passes an
# identity file, never reads key material, and unsets GitHub Actions
# variables before ssh. Keys stay in the operator's ssh agent or ssh
# config.
#
# POSIX sh only.
set -eu

SCRIPT_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd -P)
REPO_ROOT=$(CDPATH='' cd -- "$SCRIPT_DIR/../.." && pwd -P)

die() {
    printf '%s\n' "$1" >&2
    exit "${2:-2}"
}

usage() {
    printf '%s\n' "usage: $0 [--plan | --remote]" >&2
    exit 2
}

trim() {
    printf '%s' "$1" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//'
}

sh_quote() {
    printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

# Canonical capability roles. Roles with assigned work require a host.
ORCH_ROLES="linux-build mac-runner windows-build"

# role<TAB>kind<TAB>name — windows-build is a registered role with no
# assigned work until a Windows target exists.
print_mapping() {
    cat <<'EOF'
linux-build	check	cargo-fmt
linux-build	check	cargo-clippy
linux-build	check	cargo-test
linux-build	check	cargo-build
linux-build	check	cargo-doc
linux-build	check	cargo-deny
linux-build	check	conformance
linux-build	check	private-names
linux-build	check	msrv
linux-build	target	x86_64-unknown-linux-gnu
linux-build	target	aarch64-unknown-linux-gnu
mac-runner	check	cargo-fmt
mac-runner	check	cargo-clippy
mac-runner	check	cargo-test
mac-runner	check	cargo-build
mac-runner	check	test-plugin
mac-runner	check	test-export
mac-runner	target	aarch64-apple-darwin
mac-runner	target	x86_64-apple-darwin
EOF
}

role_items() {
    role=$1
    kind=$2
    print_mapping | awk -F '	' -v r="$role" -v k="$kind" '$1 == r && $2 == k { print $3 }'
}

role_has_work() {
    role=$1
    items=$(print_mapping | awk -F '	' -v r="$role" '$1 == r { print $3; exit }')
    [ -n "$items" ]
}

env_host_name() {
    case $1 in
        mac-runner) printf '%s' 'MV_ORCH_HOST_MAC_RUNNER' ;;
        linux-build) printf '%s' 'MV_ORCH_HOST_LINUX_BUILD' ;;
        windows-build) printf '%s' 'MV_ORCH_HOST_WINDOWS_BUILD' ;;
        *) die "orchestrate: unknown role: $1" ;;
    esac
}

env_remote_dir_name() {
    case $1 in
        mac-runner) printf '%s' 'MV_ORCH_REMOTE_DIR_MAC_RUNNER' ;;
        linux-build) printf '%s' 'MV_ORCH_REMOTE_DIR_LINUX_BUILD' ;;
        windows-build) printf '%s' 'MV_ORCH_REMOTE_DIR_WINDOWS_BUILD' ;;
        *) die "orchestrate: unknown role: $1" ;;
    esac
}

# Strip GitHub Actions variables so they cannot leak into ssh.
scrub_github_env() {
    unset GITHUB_ACTION GITHUB_ACTIONS GITHUB_ACTOR GITHUB_API_URL \
        GITHUB_ENV GITHUB_EVENT_NAME GITHUB_EVENT_PATH GITHUB_OUTPUT \
        GITHUB_PATH GITHUB_REF GITHUB_REF_NAME GITHUB_REPOSITORY \
        GITHUB_SHA GITHUB_STEP_SUMMARY GITHUB_TOKEN GITHUB_WORKFLOW \
        GITHUB_WORKSPACE GH_REPO GH_TOKEN || true
}

read_msrv() {
    if [ ! -f Cargo.toml ]; then
        die "orchestrate: Cargo.toml is missing -- cannot resolve msrv" 1
    fi
    ver=$(awk -F '"' '/^rust-version[[:space:]]*=/ { print $2; exit }' Cargo.toml)
    ver=$(trim "${ver:-}")
    if [ -z "$ver" ]; then
        die "orchestrate: rust-version missing from Cargo.toml" 1
    fi
    printf '%s' "$ver"
}

assign_kv() {
    key=$1
    val=$2
    case $key in
        mac-runner)
            CFG_HOST_MAC_RUNNER=$val
            ;;
        linux-build)
            CFG_HOST_LINUX_BUILD=$val
            ;;
        windows-build)
            CFG_HOST_WINDOWS_BUILD=$val
            ;;
        remote-dir)
            CFG_REMOTE_DIR=$val
            ;;
        mac-runner.remote-dir)
            CFG_REMOTE_DIR_MAC_RUNNER=$val
            ;;
        linux-build.remote-dir)
            CFG_REMOTE_DIR_LINUX_BUILD=$val
            ;;
        windows-build.remote-dir)
            CFG_REMOTE_DIR_WINDOWS_BUILD=$val
            ;;
        *)
            die "orchestrate: unknown config key: $key"
            ;;
    esac
}

load_config_file() {
    path=$1
    if [ ! -f "$path" ] || [ -L "$path" ]; then
        die "orchestrate: MV_ORCH_CONFIG is not a regular file"
    fi
    while IFS= read -r line || [ -n "$line" ]; do
        line=$(printf '%s' "$line" | tr -d '\r')
        trimmed=$(trim "$line")
        case $trimmed in
            ''|\#*)
                continue
                ;;
        esac
        case $trimmed in
            *=*)
                ;;
            *)
                die "orchestrate: invalid config line (expected key=value)"
                ;;
        esac
        key=$(trim "${trimmed%%=*}")
        val=$(trim "${trimmed#*=}")
        if [ -z "$key" ]; then
            die "orchestrate: invalid config line (empty key)"
        fi
        assign_kv "$key" "$val"
    done < "$path"
}

host_for_role() {
    case $1 in
        mac-runner) printf '%s' "${HOST_MAC_RUNNER:-}" ;;
        linux-build) printf '%s' "${HOST_LINUX_BUILD:-}" ;;
        windows-build) printf '%s' "${HOST_WINDOWS_BUILD:-}" ;;
        *) die "orchestrate: unknown role: $1" ;;
    esac
}

remote_dir_for_role() {
    case $1 in
        mac-runner)
            if [ -n "${REMOTE_DIR_MAC_RUNNER:-}" ]; then
                printf '%s' "$REMOTE_DIR_MAC_RUNNER"
            else
                printf '%s' "${REMOTE_DIR:-}"
            fi
            ;;
        linux-build)
            if [ -n "${REMOTE_DIR_LINUX_BUILD:-}" ]; then
                printf '%s' "$REMOTE_DIR_LINUX_BUILD"
            else
                printf '%s' "${REMOTE_DIR:-}"
            fi
            ;;
        windows-build)
            if [ -n "${REMOTE_DIR_WINDOWS_BUILD:-}" ]; then
                printf '%s' "$REMOTE_DIR_WINDOWS_BUILD"
            else
                printf '%s' "${REMOTE_DIR:-}"
            fi
            ;;
        *)
            die "orchestrate: unknown role: $1"
            ;;
    esac
}

resolve_hosts() {
    CFG_HOST_MAC_RUNNER=""
    CFG_HOST_LINUX_BUILD=""
    CFG_HOST_WINDOWS_BUILD=""
    CFG_REMOTE_DIR=""
    CFG_REMOTE_DIR_MAC_RUNNER=""
    CFG_REMOTE_DIR_LINUX_BUILD=""
    CFG_REMOTE_DIR_WINDOWS_BUILD=""

    if [ -n "${MV_ORCH_CONFIG:-}" ]; then
        load_config_file "$MV_ORCH_CONFIG"
    fi

    HOST_MAC_RUNNER=$(trim "${MV_ORCH_HOST_MAC_RUNNER:-$CFG_HOST_MAC_RUNNER}")
    HOST_LINUX_BUILD=$(trim "${MV_ORCH_HOST_LINUX_BUILD:-$CFG_HOST_LINUX_BUILD}")
    HOST_WINDOWS_BUILD=$(trim "${MV_ORCH_HOST_WINDOWS_BUILD:-$CFG_HOST_WINDOWS_BUILD}")
    REMOTE_DIR=$(trim "${MV_ORCH_REMOTE_DIR:-$CFG_REMOTE_DIR}")
    REMOTE_DIR_MAC_RUNNER=$(trim "${MV_ORCH_REMOTE_DIR_MAC_RUNNER:-$CFG_REMOTE_DIR_MAC_RUNNER}")
    REMOTE_DIR_LINUX_BUILD=$(trim "${MV_ORCH_REMOTE_DIR_LINUX_BUILD:-$CFG_REMOTE_DIR_LINUX_BUILD}")
    REMOTE_DIR_WINDOWS_BUILD=$(trim "${MV_ORCH_REMOTE_DIR_WINDOWS_BUILD:-$CFG_REMOTE_DIR_WINDOWS_BUILD}")
}

require_role_hosts() {
    missing=""
    for role in $ORCH_ROLES; do
        if ! role_has_work "$role"; then
            continue
        fi
        host=$(host_for_role "$role")
        if [ -z "$host" ]; then
            var=$(env_host_name "$role")
            printf '%s\n' "orchestrate: missing role host: $role (set $var or MV_ORCH_CONFIG)" >&2
            missing=1
        fi
    done
    if [ -n "$missing" ]; then
        die "orchestrate: missing role refused" 1
    fi

    seen_hosts=""
    for role in $ORCH_ROLES; do
        if ! role_has_work "$role"; then
            continue
        fi
        host=$(host_for_role "$role")
        if [ -n "$seen_hosts" ] && printf '%s\n' "$seen_hosts" | grep -F -x -- "$host" >/dev/null 2>&1; then
            die "orchestrate: each role with assigned work must use a distinct host (cache isolation)" 1
        fi
        if [ -z "$seen_hosts" ]; then
            seen_hosts=$host
        else
            seen_hosts=$(printf '%s\n%s' "$seen_hosts" "$host")
        fi
    done
}

require_remote_dirs() {
    for role in $ORCH_ROLES; do
        if ! role_has_work "$role"; then
            continue
        fi
        dir=$(remote_dir_for_role "$role")
        if [ -z "$dir" ]; then
            var=$(env_remote_dir_name "$role")
            die "orchestrate: remote dir unset for $role (set MV_ORCH_REMOTE_DIR or $var)"
        fi
    done
}

resolve_commit() {
    if [ -n "${MV_ORCH_COMMIT:-}" ]; then
        COMMIT=$(trim "$MV_ORCH_COMMIT")
        if [ -z "$COMMIT" ]; then
            die "orchestrate: commit identity is empty"
        fi
        # Normalize to a full SHA when this checkout has the object. If
        # rev-parse fails, keep the trimmed value: the commit may exist
        # only on a role host.
        resolved=$(git -C "$REPO_ROOT" rev-parse --verify --quiet "$COMMIT^{commit}" 2>/dev/null) || resolved=
        if [ -n "$resolved" ]; then
            COMMIT=$resolved
        fi
    else
        COMMIT=$(git -C "$REPO_ROOT" rev-parse HEAD) || die "orchestrate: could not resolve HEAD"
    fi
    if [ -z "$COMMIT" ]; then
        die "orchestrate: commit identity is empty"
    fi
}

verify_remote_checkout() {
    actual_commit=$(git -C "$REPO_ROOT" rev-parse HEAD 2>/dev/null) || die "orchestrate: could not resolve remote HEAD" 1
    actual_commit=$(trim "$actual_commit")
    if [ -z "$actual_commit" ]; then
        die "orchestrate: remote HEAD is empty" 1
    fi
    dirty=$(git -C "$REPO_ROOT" status --porcelain 2>/dev/null) || die "orchestrate: could not check remote git status" 1
    if [ -n "$dirty" ]; then
        die "orchestrate: remote checkout is dirty" 1
    fi
    if [ -n "${MV_ORCH_COMMIT:-}" ]; then
        expected_commit=$(trim "$MV_ORCH_COMMIT")
        if [ -z "$expected_commit" ]; then
            die "orchestrate: MV_ORCH_COMMIT is blank" 1
        fi
        resolved_expected=$(git -C "$REPO_ROOT" rev-parse --verify --quiet "$expected_commit^{commit}" 2>/dev/null) || die "orchestrate: MV_ORCH_COMMIT ($expected_commit) does not resolve to a commit" 1
        resolved_expected=$(trim "$resolved_expected")
        if [ -z "$resolved_expected" ]; then
            die "orchestrate: MV_ORCH_COMMIT ($expected_commit) does not resolve to a commit" 1
        fi
        if [ "$actual_commit" != "$resolved_expected" ]; then
            die "orchestrate: remote HEAD ($actual_commit) does not match requested commit ($resolved_expected)" 1
        fi
    fi
    COMMIT=$actual_commit
}

emit_plan_json() {
    mapping=$(print_mapping)
    export ORCH_MAPPING="$mapping"
    python3 - <<'PY'
import json
import os

roles = ["linux-build", "mac-runner", "windows-build"]
commands = {
    "cargo-build": "cargo build --workspace --locked",
    "cargo-fmt": "cargo fmt --all -- --check",
    "cargo-clippy": "cargo clippy --workspace --all-targets --all-features --locked -- -D warnings",
    "cargo-test": "cargo test --workspace --all-features --locked --no-fail-fast",
    "cargo-doc": "RUSTDOCFLAGS=-D warnings cargo doc --workspace --all-features --no-deps --locked",
    "cargo-deny": "cargo deny check",
    "conformance": "python3 conformance/run_all.py",
    "test-plugin": "MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py",
    "test-export": "python3 scripts/release/test_export.py",
    "private-names": "sh scripts/check-private-names.sh",
    "msrv": "RUSTUP_TOOLCHAIN=<rust-version> cargo build --workspace --locked",
}

by_role = {role: {"role": role, "checks": [], "targets": []} for role in roles}
seen_targets = {}
for line in os.environ["ORCH_MAPPING"].splitlines():
    if not line.strip():
        continue
    role, kind, name = line.split("\t", 2)
    if role not in by_role:
        raise SystemExit(f"orchestrate: mapping names unknown role: {role}")
    if kind == "check":
        if name not in commands:
            raise SystemExit(f"orchestrate: mapping names unknown check: {name}")
        by_role[role]["checks"].append({"name": name, "command": commands[name]})
    elif kind == "target":
        if name in seen_targets:
            raise SystemExit(f"orchestrate: duplicate target {name}")
        seen_targets[name] = role
        by_role[role]["targets"].append(
            {"triple": name, "command": f"sh scripts/build.sh {name}"}
        )
    else:
        raise SystemExit(f"orchestrate: mapping has unknown kind: {kind}")

plan = {
    "schema_version": 1,
    "roles": [by_role[role] for role in roles],
}
print(json.dumps(plan, indent=2))
PY
}

run_named_check() {
    name=$1
    case $name in
        cargo-build)
            cargo build --workspace --locked
            ;;
        cargo-fmt)
            cargo fmt --all -- --check
            ;;
        cargo-clippy)
            cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
            ;;
        cargo-test)
            cargo test --workspace --all-features --locked --no-fail-fast
            ;;
        cargo-doc)
            RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps --locked
            ;;
        cargo-deny)
            cargo deny check
            ;;
        conformance)
            python3 conformance/run_all.py
            ;;
        test-plugin)
            MV_TEST_PLUGIN_REQUIRE_CLI=1 python3 scripts/test_plugin.py
            ;;
        test-export)
            python3 scripts/release/test_export.py
            ;;
        private-names)
            if [ -z "${MV_PRIVATE_NAMES:-}" ] || [ ! -f "$MV_PRIVATE_NAMES" ]; then
                printf '%s\n' "orchestrate: MV_PRIVATE_NAMES is required for private-names" >&2
                return 1
            fi
            if [ -z "$(grep -vE '^[[:space:]]*(#|$)' "$MV_PRIVATE_NAMES" || true)" ]; then
                printf '%s\n' "orchestrate: MV_PRIVATE_NAMES file has no entries" >&2
                return 1
            fi
            sh scripts/check-private-names.sh
            ;;
        msrv)
            msrv=$(read_msrv) || return 1
            RUSTUP_TOOLCHAIN=$msrv cargo build --workspace --locked
            ;;
        *)
            printf '%s\n' "orchestrate: unknown check: $name" >&2
            return 1
            ;;
    esac
}

run_remote() {
    role=$(trim "${MV_ORCH_ROLE:-}")
    case $role in
        linux-build|mac-runner|windows-build)
            ;;
        *)
            die "orchestrate: MV_ORCH_ROLE must be linux-build, mac-runner, or windows-build" 2
            ;;
    esac
    verify_remote_checkout
    CDPATH='' cd -- "$REPO_ROOT"

    cmd_log=$(mktemp "${TMPDIR:-/tmp}/mv-orch-remote.XXXXXX")
    trap 'rm -f "$cmd_log"' 0
    trap 'exit 1' HUP INT TERM

    record() {
        printf '%s\t%s\t%s\n' "$1" "$2" "$3" >> "$cmd_log"
    }

    printf '%s\n' "orchestrate: remote role $role" >&2

    for name in $(role_items "$role" check); do
        printf '%s\n' "== $name ==" >&2
        set +e
        run_named_check "$name" >&2
        code=$?
        set -e
        record check "$name" "$code"
    done

    for triple in $(role_items "$role" target); do
        printf '%s\n' "== target $triple ==" >&2
        set +e
        sh scripts/build.sh "$triple" >&2
        code=$?
        set -e
        record target "$triple" "$code"
    done

    export ORCH_ROLE="$role"
    export ORCH_COMMIT="$COMMIT"
    export ORCH_CMD_LOG="$cmd_log"
    python3 - <<'PY'
import json
import os
from pathlib import Path

checks = []
targets = []
status = "ok"
log = Path(os.environ["ORCH_CMD_LOG"])
if log.exists() and log.stat().st_size:
    for line in log.read_text().splitlines():
        kind, name, code = line.split("\t", 2)
        exit_code = int(code)
        if exit_code != 0:
            status = "failed"
        if kind == "check":
            checks.append({"name": name, "exit_code": exit_code})
        elif kind == "target":
            targets.append({"triple": name, "exit_code": exit_code})
        else:
            raise SystemExit(f"orchestrate: unknown result kind: {kind}")

result = {
    "schema_version": 1,
    "role": os.environ["ORCH_ROLE"],
    "commit": os.environ["ORCH_COMMIT"],
    "complete": True,
    "status": status,
    "checks": checks,
    "targets": targets,
}
print(json.dumps(result, indent=2))
PY
}

ssh_role() {
    role=$1
    host=$(host_for_role "$role")
    remote_dir=$(remote_dir_for_role "$role")
    out=$2
    err=$3

    remote_cmd="cd $(sh_quote "$remote_dir") && MV_ORCH_ROLE=$(sh_quote "$role") MV_ORCH_COMMIT=$(sh_quote "$COMMIT") sh scripts/ci/orchestrate.sh --remote"

    printf '%s\n' "orchestrate: starting role $role" >&2
    # Leave errexit off until the caller records $code: a nonzero
    # `return` with errexit on would abort the coordinator before it
    # can refuse aggregation.
    set +e
    ssh -n -o BatchMode=yes -o ClearAllForwardings=yes -- "$host" "$remote_cmd" >"$out" 2>"$err"
    code=$?
    if [ -s "$err" ]; then
        while IFS= read -r line || [ -n "$line" ]; do
            printf 'orchestrate[%s]: %s\n' "$role" "$line" >&2
        done < "$err"
    fi
    return "$code"
}

run_coordinator() {
    if [ -n "${MV_ORCH_SSH_KEY:-}${SSH_PRIVATE_KEY:-}" ]; then
        die "orchestrate: refusing to run with a key in the environment; use ssh-agent or ssh config" 2
    fi
    if [ -z "${MV_ORCH_RESULT_DIR:-}" ]; then
        die "orchestrate: MV_ORCH_RESULT_DIR is unset"
    fi
    result_dir=$(trim "$MV_ORCH_RESULT_DIR")
    if [ -z "$result_dir" ]; then
        die "orchestrate: MV_ORCH_RESULT_DIR is blank"
    fi
    if [ -e "$result_dir" ] && [ ! -d "$result_dir" ]; then
        die "orchestrate: MV_ORCH_RESULT_DIR is not a directory"
    fi

    resolve_hosts
    require_role_hosts
    require_remote_dirs
    resolve_commit
    scrub_github_env

    umask 077
    mkdir -p "$result_dir"
    rm -f "$result_dir/aggregate.json"
    for role in $ORCH_ROLES; do
        rm -f "$result_dir/$role.json"
    done

    emit_plan_json > "$result_dir/plan.json"

    work=$(mktemp -d "${TMPDIR:-/tmp}/mv-orch.XXXXXX")
    trap 'rm -rf "$work"' 0
    trap 'exit 1' HUP INT TERM

    failed=""
    for role in $ORCH_ROLES; do
        if ! role_has_work "$role"; then
            printf '%s\n' "orchestrate: skipping role $role (no assigned work)" >&2
            continue
        fi
        out="$work/$role.out"
        err="$work/$role.err"
        set +e
        ssh_role "$role" "$out" "$err"
        code=$?
        set -e
        if [ "$code" -ne 0 ]; then
            printf '%s\n' "orchestrate: ssh failed for role $role" >&2
            failed=1
            continue
        fi
        if [ ! -s "$out" ]; then
            printf '%s\n' "orchestrate: empty host result: $role" >&2
            failed=1
            continue
        fi
        cp "$out" "$result_dir/$role.json"
    done

    export ORCH_RESULT_DIR="$result_dir"
    export ORCH_COMMIT="$COMMIT"
    export ORCH_MAPPING
    ORCH_MAPPING=$(print_mapping)
    set +e
    python3 - <<'PY'
import json
import os
import sys
from pathlib import Path

def fail(message):
    sys.stderr.write(f"orchestrate: {message}\n")
    sys.exit(1)

roles = ["linux-build", "mac-runner", "windows-build"]
expected = {role: {"checks": [], "targets": []} for role in roles}
for line in os.environ.get("ORCH_MAPPING", "").splitlines():
    if not line.strip():
        continue
    role, kind, name = line.split("\t", 2)
    if role not in expected:
        fail(f"mapping names unknown role: {role}")
    if kind == "check":
        expected[role]["checks"].append(name)
    elif kind == "target":
        expected[role]["targets"].append(name)
    else:
        fail(f"mapping has unknown kind: {kind}")

result_dir = Path(os.environ["ORCH_RESULT_DIR"])
want_commit = os.environ["ORCH_COMMIT"]
loaded = {}
for role in roles:
    if not expected[role]["checks"] and not expected[role]["targets"]:
        loaded[role] = {
            "schema_version": 1,
            "role": role,
            "commit": want_commit,
            "complete": True,
            "status": "skipped",
            "skipped": "no assigned work",
            "checks": [],
            "targets": [],
        }
        continue
    path = result_dir / f"{role}.json"
    if not path.is_file():
        fail(f"missing host result: {role}")
    try:
        data = json.loads(path.read_text())
    except (OSError, ValueError) as error:
        fail(f"host result is not valid JSON: {role}: {error}")
    if not isinstance(data, dict):
        fail(f"host result is not a JSON object: {role}")
    if data.get("schema_version") != 1:
        fail(f"unknown schema_version in host result: {role}")
    if data.get("role") != role:
        fail(f"host result role mismatch: {role}")
    if data.get("commit") != want_commit:
        fail(f"host result commit mismatch: {role}")
    if data.get("complete") is not True:
        fail(f"partial host result: {role}")
    checks = data.get("checks")
    targets = data.get("targets")
    if not isinstance(checks, list) or not isinstance(targets, list):
        fail(f"host result checks/targets must be lists: {role}")
    seen_checks = []
    for item in checks:
        if not isinstance(item, dict):
            fail(f"check entry is not an object: {role}")
        name = item.get("name")
        code = item.get("exit_code")
        if not isinstance(name, str) or not name:
            fail(f"check entry missing name: {role}")
        if isinstance(code, bool) or not isinstance(code, int):
            fail(f"check exit_code must be an integer: {role}/{name}")
        seen_checks.append(name)
        if code != 0:
            fail(f"check failed: {role}/{name} (exit {code})")
    seen_targets = []
    for item in targets:
        if not isinstance(item, dict):
            fail(f"target entry is not an object: {role}")
        triple = item.get("triple")
        code = item.get("exit_code")
        if not isinstance(triple, str) or not triple:
            fail(f"target entry missing triple: {role}")
        if isinstance(code, bool) or not isinstance(code, int):
            fail(f"target exit_code must be an integer: {role}/{triple}")
        seen_targets.append(triple)
        if code != 0:
            fail(f"target failed: {role}/{triple} (exit {code})")
    if seen_checks != expected[role]["checks"]:
        fail(f"partial host result: {role} (checks incomplete)")
    if seen_targets != expected[role]["targets"]:
        fail(f"partial host result: {role} (targets incomplete)")
    if data.get("status") != "ok":
        fail(f"host result status is not ok: {role}")
    loaded[role] = data

aggregate = {
    "schema_version": 1,
    "commit": want_commit,
    "status": "ok",
    "roles": roles,
    "results": loaded,
}
(result_dir / "aggregate.json").write_text(json.dumps(aggregate, indent=2) + "\n")
PY
    agg_code=$?
    set -e
    if [ -n "$failed" ] || [ "$agg_code" -ne 0 ]; then
        rm -f "$result_dir/aggregate.json"
        die "orchestrate: refusing to aggregate" 1
    fi
    printf '%s\n' "orchestrate: aggregate written for $COMMIT" >&2
}

MODE=run
if [ "$#" -gt 1 ]; then
    usage
fi
if [ "$#" -eq 1 ]; then
    case $1 in
        --plan)
            MODE=plan
            ;;
        --remote)
            MODE=remote
            ;;
        -h|--help)
            usage
            ;;
        *)
            usage
            ;;
    esac
fi

if ! command -v python3 >/dev/null 2>&1; then
    die "orchestrate: python3 is not installed"
fi

case $MODE in
    plan)
        emit_plan_json
        ;;
    remote)
        run_remote
        ;;
    run)
        if ! command -v ssh >/dev/null 2>&1; then
            die "orchestrate: ssh is not installed"
        fi
        run_coordinator
        ;;
esac
