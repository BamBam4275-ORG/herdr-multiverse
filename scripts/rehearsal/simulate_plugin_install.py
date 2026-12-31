#!/usr/bin/env python3
"""Implementation of simulate-plugin-install.sh; never registers a plugin."""

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib


def run(command, root, env, timeout=60):
    result = subprocess.run(command, cwd=root, env=env, stdin=subprocess.DEVNULL,
                            text=True, capture_output=True, timeout=timeout, check=False)
    print(result.stdout[:2000], end="")
    print(result.stderr[:2000], end="", file=sys.stderr)
    return result


def snapshot(root):
    return {str(p.relative_to(root)): hashlib.sha256(p.read_bytes()).hexdigest()
            for p in root.rglob("*") if p.is_file()}


def main():
    repo, fake = map(Path, sys.argv[1:])
    previous = os.environ.get("MV_REHEARSAL_PREVIOUS_REF", "v0.1.89")
    expected = {
        "multiverse-doctor": 1, "multiverse-check": 0, "multiverse-accounts": 0,
        "multiverse-tasks": 0, "multiverse-board": 0, "multiverse-start": 1,
        "multiverse-workers": 0, "multiverse-import-python": 1,
        "multiverse-dashboard": 0, "multiverse-pickers": 0,
        "multiverse-inspect-task": 3, "multiverse-reclaim-preview": 0,
    }
    with tempfile.TemporaryDirectory(prefix="mv-plugin-rehearsal-") as temp:
        work = Path(temp)
        home, config, state, project = (work / name for name in ("home", "config", "state", "project"))
        for folder in (home, config, state, project / ".multiverse"):
            folder.mkdir(parents=True)
        build_env = {"PATH": os.environ["PATH"], "HOME": str(home)}
        # Permit a local release mirror as in the bootstrap tests. Never pass
        # inherited plugin/socket/fleet variables to a build hook.
        for name in ("MULTIVERSE_RELEASE_BASE_URL", "MULTIVERSE_RELEASE_ENDPOINT",
                     "MULTIVERSE_RELEASE_PUBLIC_KEY"):
            if name in os.environ:
                build_env[name] = os.environ[name]
        subprocess.run(["git", "init", "-q", str(project)], env=build_env, check=True)
        subprocess.run(["git", "-C", str(project), "-c", "user.name=rehearsal",
                        "-c", "user.email=rehearsal@example.invalid", "-c", "commit.gpgsign=false",
                        "commit", "--allow-empty", "-qm", "seed"], env=build_env, check=True)
        (config / "config.toml").write_text(
            '[accounts.rehearsal-seat]\nkind = "codex"\nconfig_dir_var = "CODEX_HOME"\n'
            f'config_dir = {json.dumps(str(home / "codex-home"))}\npool = "codex:rehearsal"\n'
            f'[projects.rehearsal]\npath = {json.dumps(str(project))}\n'
            '[projects.rehearsal.chains]\nscout = ["rehearsal-seat"]\n'
            '[roles.scout]\nwrite_scope = "none"\neffort = "low"\n'
            'on_exhausted = "queue"\nskills = []\n[roles.scout.models]\ncodex = "gpt-test"\n'
        )
        old_root = old_env = old_manifest = old_files = None
        for phase, revision in (("install", previous), ("update", "HEAD")):
            root = work / phase
            root.mkdir()
            archive = work / f"{phase}.tar"
            subprocess.run(["git", "-C", str(repo), "archive", "-o", str(archive), revision], check=True)
            subprocess.run(["tar", "-xf", str(archive), "-C", str(root)], check=True)
            manifest = tomllib.loads((root / "herdr-plugin.toml").read_text())
            print(f"== {phase}: {revision} ({manifest['version']}) ==", flush=True)
            for entry in manifest["build"]:
                result = run(entry["command"], root, build_env, timeout=900)
                if result.returncode:
                    raise RuntimeError(f"{phase} build failed: {result.returncode}")
            program = root / "bin/multiverse"
            if not program.is_file() or not os.access(program, os.X_OK):
                raise RuntimeError(f"{phase}: build did not install bin/multiverse")
            version = run([str(program), "--version"], root, build_env)
            if version.returncode or version.stdout.strip() != f"multiverse {manifest['version']}":
                raise RuntimeError(f"{phase}: installed binary has the wrong version")
            env = dict(build_env, HERDR_BIN_PATH=str(fake), MV_TEST_FORBID_REAL_HERDR="1",
                       HERDR_ENV="1", HERDR_SOCKET_PATH=str(work / "herdr.sock"),
                       HERDR_PLUGIN_ID="multiverse", HERDR_PLUGIN_ROOT=str(root),
                       HERDR_PLUGIN_CONFIG_DIR=str(config), HERDR_PLUGIN_STATE_DIR=str(state),
                       HERDR_PLUGIN_CONTEXT_JSON='{}', SHELL="/bin/true",
                       GIT_CEILING_DIRECTORIES=str(work), MULTIVERSE_ALLOW_TEMP_PROJECTS="1")
            for kind in ("actions", "panes", "events"):
                for entry in manifest.get(kind, []):
                    name = entry.get("id", entry.get("on"))
                    extra = {"actions": {"HERDR_PLUGIN_ACTION_ID": name},
                             "panes": {"HERDR_PLUGIN_ENTRYPOINT_ID": name},
                             "events": {"HERDR_PLUGIN_EVENT": name, "HERDR_PLUGIN_EVENT_JSON": "{}"}}[kind]
                    print(f"{phase} {kind} {name}: {entry['command']}", flush=True)
                    result = run(entry["command"], root, dict(env, **extra))
                    wanted = expected[name] if kind == "actions" else 0
                    if result.returncode != wanted:
                        raise RuntimeError(f"{name}: exit {result.returncode}, expected {wanted}")
            if phase == "install":
                old_root, old_env, old_manifest, old_files = root, env, manifest, snapshot(root)
            else:
                if snapshot(old_root) != old_files:
                    raise RuntimeError("update changed the previous installation")
                for entry in old_manifest.get("events", []):
                    result = run(entry["command"], old_root,
                                 dict(old_env, HERDR_PLUGIN_EVENT=entry["on"], HERDR_PLUGIN_EVENT_JSON="{}"))
                    if result.returncode:
                        raise RuntimeError("previous event failed after update")
                print("PASS: install and update; previous files retained and previous events still run")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"FAIL: {error}")
