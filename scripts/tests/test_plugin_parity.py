#!/usr/bin/env python3
"""The plugin scripts and `multiverse plugin` side by side, on the real CLI.

Each case runs the old script and the new command in two fresh, equal folders
on the same fake Herdr and compares exit code, stdout, stderr, the calls that
reached Herdr with their environment, and every file left behind. The folders
have the same path, one after the other, so no output needs path rewriting.

A comparison alone would also pass when both sides fail in the same way for an
unrelated reason, so each case states what the shared result has to be.

Run by scripts/test_plugin.py, or alone:
python3 -B scripts/tests/test_plugin_parity.py
"""

import json
import os
from pathlib import Path
import pty
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import termios
import time
import tomllib
import unittest
from unittest import mock
import zlib


REPO = Path(__file__).resolve().parents[2]
SCRIPTS = (
    "plugin-action.sh",
    "warn-version-drift.sh",
    "inspect-task.sh",
    "reclaim-preview.sh",
    "open-dashboard.sh",
    "open-pickers.sh",
    "dashboard-pane.sh",
    "pickers-pane.sh",
    "reconcile-event.sh",
)
MANIFEST = tomllib.loads((REPO / "herdr-plugin.toml").read_text())
TASK = "20261204-critic-aaaaaa"
MANAGED = (
    "MULTIVERSE_CONFIG",
    "MULTIVERSE_STATE_DIR",
    "MULTIVERSE_INVOCATION",
    "MULTIVERSE_READ_ONLY",
    "MULTIVERSE_PLUGIN_VERSION_CHECKED",
)

TIMESTAMP = re.compile(
    rb"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?(?:Z|[+-]\d\d:\d\d)"
)

# With a replies file (World.reply) the n-th call with the same words gets the
# n-th reply for them, and every later one the last. It answers nothing else.
FAKE_HERDR = """#!{python}
import json, os, sys
env = {{key: value for key, value in os.environ.items()
       if key.startswith(("MULTIVERSE_", "HERDR_"))}}
with open({log!r}, "a") as log:
    log.write(json.dumps({{"argv": sys.argv[1:], "cwd": os.getcwd(), "env": env}},
                         sort_keys=True) + "\\n")
if os.path.exists({replies!r}):
    with open({replies!r}) as file:
        given = json.load(file).get(" ".join(sys.argv[1:]))
    if given:
        with open({log!r}) as log:
            calls = sum(json.loads(line)["argv"] == sys.argv[1:] for line in log)
        reply = given[min(calls, len(given)) - 1]
        sys.stdout.write(reply.get("stdout", ""))
        sys.stderr.write(reply.get("stderr", ""))
        sys.exit(reply.get("code", 0))
if sys.argv[1:] == ["agent", "list"]:
    result = {{"agents": [{{"agent": "codex", "agent_status": "idle",
              "name": "mv-critic-target", "pane_id": "w1:p7", "cwd": {project!r}}}]}}
elif sys.argv[1:] == ["pane", "get", "w1:p7"]:
    result = {{"pane": {{"pane_id": "w1:p7", "label": {task!r}}}}}
else:
    sys.stderr.write("fake herdr: no answer for this call\\n")
    sys.exit(98)
print(json.dumps({{"result": result}}))
"""

# Stands in for the shell a pane leaves behind. It takes one more line from a
# terminal, which the pane's own prompt must not have read. A shell keeps `_`
# and SHLVL for itself, so they are left out.
PANE_SHELL = """#!{python}
import json, os, sys
env = {{key: value for key, value in os.environ.items() if key not in ("_", "SHLVL")}}
typed = sys.stdin.readline() if sys.stdin.isatty() else None
print(json.dumps({{"argv": sys.argv, "cwd": os.getcwd(), "env": env, "typed": typed}},
                 sort_keys=True))
sys.exit(5)
"""


def _shared():
    """scripts/test_plugin.py, for its search for the CLI. It loads this file
    in turn, but only from its load_tests, never while it is imported."""
    main = sys.modules.get("__main__")
    if Path(getattr(main, "__file__", None) or "").name == "test_plugin.py":
        return main
    sys.path.insert(0, str(REPO / "scripts"))
    try:
        import test_plugin
    finally:
        sys.path.remove(str(REPO / "scripts"))
    return test_plugin


class World:
    """One folder with a plugin checkout, Herdr's directories, a project with
    one finished task, and a fake Herdr that logs its calls."""

    def __init__(self, path, cli):
        self.path = path
        self.root = path / "plugin checkout's files"
        self.config = path / "plugin config"
        self.state = path / "plugin state"
        self.project = path / "project"
        self.home = path / "home"
        self.log = path / "herdr-calls.jsonl"
        self.replies = path / "herdr-replies.json"
        self.binary = self.root / "bin/multiverse"
        for folder in (self.root / "scripts", self.root / "bin", self.config,
                       self.state, self.home, path / "claude-seat", path / "hub"):
            folder.mkdir(parents=True)
        for name in SCRIPTS:
            shutil.copy2(REPO / "scripts" / name, self.root / "scripts")
        shutil.copy2(REPO / "herdr-plugin.toml", self.root)
        bootstrap = self.root / "scripts/bootstrap-plugin.sh"
        bootstrap.write_text("#!/bin/sh\necho 'unexpected bootstrap' >&2\nexit 97\n")
        bootstrap.chmod(0o755)
        # A link to the same file is enough, and a debug build is large.
        try:
            os.link(os.path.realpath(cli), self.binary)
        except OSError:
            shutil.copy2(cli, self.binary)
        self.write_config()
        self._write_history()
        fake = path / "fake-herdr"
        fake.write_text(FAKE_HERDR.format(
            python=sys.executable, log=str(self.log), replies=str(self.replies),
            project=str(self.project), task=TASK))
        fake.chmod(0o755)
        self.env = {
            "PATH": str(Path(sys.executable).parent) + os.pathsep + os.defpath,
            "HOME": str(self.home),
            "HERDR_BIN_PATH": str(fake),
            "MV_TEST_FORBID_REAL_HERDR": "1",
            "HERDR_PLUGIN_CONFIG_DIR": str(self.config),
            "HERDR_PLUGIN_STATE_DIR": str(self.state),
            "HERDR_PLUGIN_CONTEXT_JSON": json.dumps({"focused_pane_id": "w1:p7"}),
            "MULTIVERSE_ALLOW_TEMP_PROJECTS": "1",
            # The world is inside this repository. Without it the status
            # snapshot asks this repository's own remote about each project.
            "GIT_CEILING_DIRECTORIES": str(path),
            # Stale values that a managed action has to replace.
            "MULTIVERSE_CONFIG": "/unrelated/config.toml",
            "MULTIVERSE_STATE_DIR": "/unrelated/state",
            "MULTIVERSE_INVOCATION": "unrelated-command",
            "MULTIVERSE_READ_ONLY": "1",
        }

    def write_config(self, extra=""):
        (self.config / "config.toml").write_text(
            "[accounts.claude-seat]\n"
            'kind = "claude"\n'
            'config_dir_var = "CLAUDE_CONFIG_DIR"\n'
            f"config_dir = {json.dumps(str(self.path / 'claude-seat'))}\n"
            'pool = "claude:parity"\n\n'
            "[projects.multiverse]\n"
            f"path = {json.dumps(str(self.path / 'hub'))}\n\n"
            f"{extra}"
            "[projects.sandbox]\n"
            f"path = {json.dumps(str(self.project))}\n"
        )

    def _write_history(self):
        history = self.project / ".multiverse"
        task_dir = history / "tasks" / TASK
        task_dir.mkdir(parents=True)
        (task_dir / "status").write_text("done")
        card = "20261204-b-aaaaaa"
        cards = [
            f'2026-12-04T00:00:00Z\tv=1\tseq=4\tevent=backlog\titem={card}'
            '\ttitle="Inspect me"\tpriority=P2\tstate=open',
            f"2026-12-04T00:03:00Z\tv=1\tseq=5\tevent=backlog\titem={card}\ttask={TASK}",
        ]
        lines = [
            f"2026-12-04T00:00:00Z\tevent=dispatch\ttask={TASK}\trole=critic\tagent=mv-critic-target",
            f"2026-12-04T00:01:00Z\tevent=started\ttask={TASK}\tpane=w1:p7",
            f"2026-12-04T00:02:00Z\tevent=result\ttask={TASK}\tstatus=done\tstate=done\tpane=w1:p7",
        ] + [f"{line}\tcrc32={zlib.crc32(line.encode()):08x}" for line in cards]
        self.routing_log = history / "routing.log"
        self.routing_log.write_text("\n".join(lines) + "\n")

    def forget_outcome(self):
        """Leaves the task with its status file, but nothing recorded."""
        lines = self.routing_log.read_text().splitlines(keepends=True)
        self.routing_log.write_text("".join(
            line for line in lines if "\tevent=result\t" not in line
        ))

    def event(self, name, payload, **env):
        """What Herdr sets for an event. The pane is in the payload only."""
        self.env.pop("HERDR_PLUGIN_CONTEXT_JSON")
        self.env.update({
            "HERDR_PLUGIN_EVENT": name,
            "HERDR_PLUGIN_EVENT_JSON": (
                payload if isinstance(payload, str) else json.dumps(payload)
            ),
            **env,
        })

    def stamp(self, text):
        self.stamps = self.state / "reconcile-event"
        self.stamps.mkdir()
        (self.stamps / f"task-{TASK}.stamp").write_text(text)

    def reply(self, replies):
        """What the fake Herdr answers: {words: [{stdout, stderr, code}]}."""
        self.replies.write_text(json.dumps(replies))

    def pane_shell(self):
        shell = self.path / "pane shell"
        shell.write_text(PANE_SHELL.format(python=sys.executable))
        shell.chmod(0o755)
        self.env["SHELL"] = str(shell)

    def set_manifest_version(self, version):
        path = self.root / "herdr-plugin.toml"
        text = path.read_text()
        old = f'version = "{MANIFEST["version"]}"\n'
        assert text.count("\n" + old) == 1
        path.write_text(text.replace("\n" + old, f'\nversion = "{version}"\n'))

    def files(self):
        """Every path but the program and the call log: mode, and content.
        A time or a lock holder's pid differs from run to run by itself."""
        found = {}
        for path in sorted(self.path.rglob("*")):
            if path in (self.binary, self.log):
                continue
            mode = oct(path.lstat().st_mode)
            if path.is_symlink():
                content = os.readlink(path)
            elif path.is_file() and os.access(path, os.R_OK):
                content = TIMESTAMP.sub(b"<time>", path.read_bytes())
                if path.suffix == ".lock":
                    content = re.sub(rb"\d+", b"<pid>", content)
                elif path.suffix == ".stamp":
                    content = re.sub(rb"^\d{10}\n", b"<time>\n", content)
                elif path.name == "routing.log.index.fp":
                    # Of the log file: its inode, and a hash over its times.
                    content = re.sub(rb'"(ino|hash)":("[^"]*"|\d+)', rb'"\1":0', content)
            else:
                content = None
            found[str(path.relative_to(self.path))] = (mode, content)
        return found


def event_files(files):
    """`files` without the two things that `plugin event` does otherwise than
    its script: a lock file of its own, and private stamps."""
    folder = "plugin state/reconcile-event"
    return {
        path: (None, content) if path.startswith(folder) else (mode, content)
        for path, (mode, content) in files.items()
        if path != f"{folder}/debounce.lock"
    }


def changes(one, other):
    """The paths whose mode or content differ, with both values."""
    return {
        path: (one.get(path), other.get(path))
        for path in sorted(one.keys() | other.keys())
        if one.get(path) != other.get(path)
    }


def run_command(command, cwd, env, typed, tty):
    """`typed` arrives through a pipe, or as if typed at a terminal."""
    options = {"cwd": cwd, "env": env, "text": True}
    if tty:
        return run_at_terminal(command, typed, options)
    if typed is None:
        options["stdin"] = subprocess.DEVNULL
    else:
        # For an interactive shell: without a session of its own it looks for
        # the terminal of whoever runs the tests.
        options.update(input=typed, start_new_session=True)
    return subprocess.run(command, capture_output=True, timeout=120, check=False, **options)


def run_at_terminal(command, typed, options):
    master, slave = pty.openpty()
    try:
        # Nobody reads the echo, and macOS keeps a process that ends waiting
        # until somebody does.
        settings = termios.tcgetattr(slave)
        settings[3] &= ~termios.ECHO
        termios.tcsetattr(slave, termios.TCSANOW, settings)
        os.write(master, typed.encode())
        proc = subprocess.Popen(
            command, stdin=slave, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **options
        )
    except BaseException:
        os.close(master)
        raise
    finally:
        os.close(slave)
    try:
        stdout, stderr = proc.communicate(timeout=60)
    finally:
        if proc.poll() is None:
            proc.kill()
        os.close(master)
        proc.wait(timeout=5)
    return subprocess.CompletedProcess(command, proc.returncode, stdout, stderr)


class Outcome:
    def __init__(self, result, calls, before, after):
        self.code = result.returncode
        self.stdout = result.stdout
        self.stderr = result.stderr
        self.calls = calls
        self.before = before
        self.after = after


class PluginParityTests(unittest.TestCase):
    maxDiff = None

    def setUp(self):
        shared = _shared()
        self.cli, searched = shared.resolve_multiverse_bin()
        if self.cli is None:
            message = "multiverse CLI not found to compare with the plugin scripts; checked: " + (
                ", ".join(str(path) for path in searched)
            )
            if shared._cli_required():
                self.fail(
                    f"{message} (required because CI or MV_TEST_PLUGIN_REQUIRE_CLI=1 is set)"
                )
            self.skipTest(message)
        # Beside the build output where possible, so that the program is
        # linked and not copied for every case.
        temp = tempfile.TemporaryDirectory(prefix="plugin-parity-", dir=REPO / "scripts")
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name).resolve()
        self.runs = 0

    def run_side(self, argv, prepare, start, typed=None, tty=False):
        """One command in a new world at the usual path. `prepare` changes the
        world first; `start` may choose another way to call the program."""
        world = World(self.base / "world", self.cli)
        if prepare is not None:
            prepare(world)
        program, cwd = world.root / argv[0], world.root
        command = [argv[0]] if start is None else None
        if start is not None:
            command, cwd = start(world, program)
        before = world.files()
        result = run_command([*command, *argv[1:]], cwd, world.env, typed, tty)
        calls = []
        if world.log.exists():
            calls = [json.loads(line) for line in world.log.read_text().splitlines()]
        outcome = Outcome(result, calls, before, world.files())
        # Kept, not deleted: the temporary folder removes it with the rest.
        self.runs += 1
        world.path.rename(self.base / f"finished-{self.runs}")
        return outcome

    def compare(self, script, words, prepare=None, start=None, files=dict, **stdin):
        """Run both sides, require equal results, return the shared one.
        `files` leaves out what may differ in the files of either side."""
        old = self.run_side(script, prepare, start, **stdin)
        new = self.run_side(["bin/multiverse", "plugin", *words], prepare, start, **stdin)
        self.assertEqual(
            (new.code, new.stdout, new.stderr), (old.code, old.stdout, old.stderr)
        )
        self.assertEqual(new.calls, old.calls)
        self.assertEqual(changes(files(old.after), files(new.after)), {})
        self.assertNotIn("unexpected bootstrap", old.stderr)
        return old

    def action(self, *words, prepare=None, start=None):
        return self.compare(
            ["scripts/plugin-action.sh", *words], ["action", *words], prepare, start
        )

    def inspect(self, prepare=None):
        return self.compare(["scripts/inspect-task.sh"], ["inspect-task"], prepare)

    def reclaim(self, prepare=None):
        return self.compare(["scripts/reclaim-preview.sh"], ["reclaim-preview"], prepare)

    def event(self, prepare):
        return self.compare(
            ["scripts/reconcile-event.sh"], ["event"], prepare, files=event_files
        )

    def open_pane(self, pane, prepare=None):
        return self.compare([f"scripts/open-{pane}.sh"], ["open", pane], prepare)

    def show_pane(self, pane, prepare, **stdin):
        return self.compare(
            [f"scripts/{pane}-pane.sh"], ["pane", pane], prepare, **stdin
        )

    def assert_nothing_written(self, outcome):
        self.assertEqual(changes(outcome.before, outcome.after), {})

    def assert_managed(self, call, read_only="1", binary=None):
        """The environment one Herdr call saw: only managed values."""
        world = self.base / "world"
        if binary is None:
            binary = world / "plugin checkout's files/bin/multiverse"
        expected = {
            "MULTIVERSE_CONFIG": str(world / "plugin config/config.toml"),
            "MULTIVERSE_STATE_DIR": str(world / "plugin state"),
            "MULTIVERSE_INVOCATION": "'" + str(binary).replace("'", "'\\''") + "'",
            "MULTIVERSE_READ_ONLY": read_only,
            "MULTIVERSE_PLUGIN_VERSION_CHECKED": call["env"].get(
                "MULTIVERSE_PLUGIN_VERSION_CHECKED"
            ),
        }
        self.assertEqual({name: call["env"].get(name) for name in MANAGED}, expected)

    # Each test below says what makes it fail, beside any difference between
    # the two sides.

    def test_manifest_commands_are_installed_and_known_to_the_program(self):
        """A missing installed path raises OSError; an unknown plugin verb,
        pane, action word or flag exits 2. Run the literal argv, with no help
        flag that could bypass validation of the other words."""
        def prepare(world):
            world.env["SHELL"] = "/bin/true"
            world.reply({
                "pane list": [{"stdout": '{"result":{"panes":[]}}\n'}],
                "plugin pane open --plugin multiverse --entrypoint dashboard": [{}],
                "plugin pane open --plugin multiverse --entrypoint pickers": [{}],
            })

        for kind in ("actions", "panes", "events"):
            for entry in MANIFEST[kind]:
                with self.subTest(kind=kind, command=entry["command"]):
                    self.assertEqual(entry["command"][:2], ["bin/multiverse", "plugin"])
                    outcome = self.run_side(entry["command"], prepare, None)
                    self.assertIn(outcome.code, (0, 1, 3), outcome.stderr)

    def test_every_action_of_the_manifest(self):
        """Fails if a manifest action has no equal, if one writes more than
        the pane times `workers` keeps, or if one reaches Herdr with an
        inherited value."""
        expected = {
            "multiverse-doctor": None,
            "multiverse-check": None,
            "multiverse-accounts": 0,
            "multiverse-tasks": 0,
            "multiverse-board": 0,
            "multiverse-start": 1,
            "multiverse-workers": 0,
        }
        actions = {
            entry["id"]: entry["command"][3:]
            for entry in MANIFEST["actions"]
            if entry["command"][:3] == ["bin/multiverse", "plugin", "action"]
        }
        # import-python writes; it has its own test.
        self.assertEqual(set(actions), set(expected) | {"multiverse-import-python"})
        reached = set()
        for name, code in expected.items():
            with self.subTest(action=name):
                outcome = self.action(*actions[name])
                if code is not None:
                    self.assertEqual(outcome.code, code, outcome.stderr)
                self.assertNotEqual(outcome.stdout + outcome.stderr, "")
                written = set(changes(outcome.before, outcome.after))
                if name == "multiverse-workers":
                    written -= {
                        "plugin state",
                        "plugin state/pane-watch.json",
                        "plugin state/pane-watch.json.lock",
                    }
                self.assertEqual(written, set())
                for call in outcome.calls:
                    reached.add(name)
                    self.assert_managed(
                        call, read_only=None if name == "multiverse-start" else "1"
                    )
        # Without a call the environment above would not have been looked at.
        self.assertLessEqual(
            {"multiverse-start", "multiverse-workers", "multiverse-board"}, reached
        )

    def test_import_python_copies_the_same_files(self):
        """Fails if the action needs a config.toml, is read-only, or copies
        something else; and if it overwrites one that is there."""
        def source(world):
            old = world.home / ".config/multiverse"
            old.mkdir(parents=True)
            shutil.copy2(world.config / "config.toml", old)
            (old / "ntfy-topic").write_text("parity-topic\n")

        def without_config(world):
            source(world)
            (world.config / "config.toml").unlink()

        outcome = self.action("import-python", prepare=without_config)
        self.assertEqual(outcome.code, 0, outcome.stderr)
        self.assertNotIn("plugin config/config.toml", outcome.before)
        self.assertIn("plugin config/config.toml", outcome.after)

        outcome = self.action("import-python", prepare=source)
        self.assertNotEqual(outcome.code, 0, outcome.stdout)
        self.assertEqual(
            outcome.after["plugin config/config.toml"],
            outcome.before["plugin config/config.toml"],
        )

    def test_a_config_that_cannot_be_read_is_refused(self):
        """Fails if a missing config selects another one, or if a folder or an
        unreadable file counts as a config."""
        def missing(world):
            (world.config / "config.toml").unlink()

        def folder(world):
            missing(world)
            (world.config / "config.toml").mkdir()

        def unreadable(world):
            (world.config / "config.toml").chmod(0)

        runs = [
            ("missing", lambda: self.action("doctor", prepare=missing)),
            ("folder", lambda: self.action("doctor", prepare=folder)),
            ("missing, start", lambda: self.action("start", "multiverse", prepare=missing)),
            ("missing, no words", lambda: self.action(prepare=missing)),
            ("missing, inspect", lambda: self.inspect(missing)),
            ("missing, reclaim", lambda: self.reclaim(missing)),
        ]
        if os.geteuid() != 0:
            runs.append(("unreadable", lambda: self.action("doctor", prepare=unreadable)))
        for name, run in runs:
            with self.subTest(name):
                outcome = run()
                self.assertEqual(outcome.code, 3)
                self.assertEqual(outcome.stdout, "")
                self.assertIn("plugin config/config.toml first", outcome.stderr)
                self.assertEqual(outcome.calls, [])
                self.assert_nothing_written(outcome)

    def test_missing_or_relative_plugin_folders_are_refused(self):
        """Fails if either folder falls back to an inherited MULTIVERSE_*
        value or to a path below the current directory."""
        def doctor(prepare):
            return self.action("doctor", prepare=prepare)

        def import_python(prepare):
            return self.action("import-python", prepare=prepare)

        config, state = "HERDR_PLUGIN_CONFIG_DIR", "HERDR_PLUGIN_STATE_DIR"
        for run, key, value in (
            (doctor, config, None),
            (doctor, config, ""),
            (doctor, config, "relative/path"),
            (doctor, state, None),
            (doctor, state, ""),
            (doctor, state, "relative/path"),
            (import_python, config, None),
            (self.inspect, config, None),
            (self.reclaim, state, None),
        ):
            def prepare(world):
                world.env.pop(key)
                if value is not None:
                    world.env[key] = value

            with self.subTest(command=run.__name__, key=key, value=value):
                outcome = run(prepare)
                self.assertEqual(outcome.code, 3)
                self.assertEqual(outcome.stdout, "")
                self.assertEqual(
                    outcome.stderr,
                    f"plugin-action: {key} must be an absolute directory\n",
                )
                self.assert_nothing_written(outcome)

    def test_the_config_folder_keeps_its_spelling(self):
        """Fails if the path is normalized on the way: it is printed, and
        handed on to other programs."""
        def slash(world):
            world.env["HERDR_PLUGIN_CONFIG_DIR"] += "/"

        outcome = self.action("workers", prepare=slash)
        self.assertEqual(outcome.code, 0, outcome.stderr)
        self.assertTrue(outcome.calls)
        for call in outcome.calls:
            self.assertTrue(
                call["env"]["MULTIVERSE_CONFIG"].endswith("plugin config//config.toml")
            )

    def test_the_invocation_has_the_same_bytes_however_it_is_started(self):
        """Fails if the program spells its folder otherwise than the script
        does; every seed would then count as out of date."""
        real = self.base / "world/plugin checkout's files/bin/multiverse"
        linked = self.base / "world/linked checkout/bin/multiverse"

        def link(world):
            (world.path / "linked checkout").symlink_to(world.root)

        def relative(world, program):
            return ["./" + str(program.relative_to(world.root))], world.root

        def absolute(world, program):
            return [str(program)], world.path

        def in_link(world, program):
            return (
                [str(program.relative_to(world.root))], world.path / "linked checkout"
            )

        def in_link_with_pwd(world, program):
            world.env["PWD"] = str(world.path / "linked checkout")
            return in_link(world, program)

        def in_link_with_plugin_root(world, program):
            world.env["HERDR_PLUGIN_ROOT"] = str(world.path / "linked checkout")
            return in_link(world, program)

        def in_link_with_stale_pwd(world, program):
            world.env["PWD"] = str(world.path)
            return in_link(world, program)

        def absolute_through_link(world, program):
            inside = program.relative_to(world.root)
            return [str(world.path / "linked checkout" / inside)], world.path

        for start, binary in (
            (None, real),
            (relative, real),
            (absolute, real),
            (in_link, real),
            (in_link_with_pwd, linked),
            (in_link_with_plugin_root, real),
            (in_link_with_stale_pwd, real),
            (absolute_through_link, linked),
        ):
            with self.subTest(start=getattr(start, "__name__", "as Herdr does")):
                outcome = self.action("workers", prepare=link, start=start)
                self.assertEqual(outcome.code, 0, outcome.stderr)
                self.assertTrue(outcome.calls)
                for call in outcome.calls:
                    self.assert_managed(call, binary=binary)
                    self.assertEqual(
                        shlex.split(call["env"]["MULTIVERSE_INVOCATION"]), [str(binary)]
                    )

    def test_the_invocation_a_command_writes_is_the_same(self):
        """Fails if the value set inside the program does not reach the code
        that stores it: here the status line, shown and not installed."""
        outcome = self.action(
            "accounts", "statusline", "--install", "claude-seat", "--dry-run"
        )
        self.assertEqual(outcome.code, 0, outcome.stderr)
        self.assertIn("plugin checkout", outcome.stdout)
        self.assertNotIn("unrelated-command", outcome.stdout)
        self.assert_nothing_written(outcome)

    def test_the_read_only_marker_replaces_an_inherited_value(self):
        """Fails if `0` or nothing survives, or if the marker is missing for a
        command that writes: the status snapshot would be written."""
        for inherited in (None, "", "0", "1"):
            def prepare(world):
                world.env.pop("MULTIVERSE_READ_ONLY")
                if inherited is not None:
                    world.env["MULTIVERSE_READ_ONLY"] = inherited

            with self.subTest(inherited=inherited):
                outcome = self.action("status", "--write", prepare=prepare)
                self.assertEqual(outcome.code, 1)
                self.assertIn("refused under MULTIVERSE_READ_ONLY=1", outcome.stderr)
                self.assert_nothing_written(outcome)

    def test_exit_codes_and_usage_errors_of_the_inner_command(self):
        """Fails if the words are parsed or refused otherwise than on a
        command line of their own."""
        for words, code, stream, text in (
            ((), 2, "stderr", "Usage: multiverse"),
            (("no-such-command",), 2, "stderr", "no-such-command"),
            (("tasks", "--no-such-flag"), 2, "stderr", "--no-such-flag"),
            (("tasks", "--help"), 0, "stdout", "Usage: multiverse tasks"),
            (("--version",), 0, "stdout", f"multiverse {MANIFEST['version']}"),
            (("dispatch", "sandbox"), 1, "stderr", "--yes"),
            (("dispatch", "sandbox", "task"), 1, "stderr", "--yes"),
            (("tasks", "--read-only", "no-such-project"), 3, "stderr", "no-such-project"),
            (("--config", "/no/such/config.toml", "projects"), 3, "stderr",
             "/no/such/config.toml"),
            (("projects", "--config", "/no/such/config.toml"), 3, "stderr",
             "/no/such/config.toml"),
        ):
            with self.subTest(words=words):
                outcome = self.action(*words)
                self.assertEqual(outcome.code, code, outcome.stdout + outcome.stderr)
                self.assertIn(text, getattr(outcome, stream))
                self.assert_nothing_written(outcome)

    def test_a_retired_nexus_session_is_refused(self):
        """Fails if the Nexus guard does not see the inner command."""
        def claimed(world):
            world.env["MULTIVERSE_NEXUS_TOKEN"] = "old-token"
            (world.project / ".multiverse/nexus.claim").write_text(json.dumps({
                "project_root": str(world.project),
                "workspace_id": "w1",
                "pane_id": "w1:p1",
                "agent_name": "sandbox-nexus",
                "token": "current-token",
                "started_at": "2026-12-01T00:00:00Z",
            }))

        outcome = self.action("start", "sandbox", prepare=claimed)
        self.assertEqual(outcome.code, 2)
        self.assertIn("no longer the Nexus for sandbox", outcome.stderr)
        self.assertEqual(outcome.calls, [])
        self.assert_nothing_written(outcome)

    def test_the_version_warning(self):
        """Fails if a stale program is not reported, or is reported more than
        once per action, on stdout, or with another exit code."""
        def stale(world):
            world.set_manifest_version("99.0.0")

        for name, run, code in (
            ("doctor", lambda p: self.action("workers", prepare=p), 0),
            ("usage error", lambda p: self.action("no-such-command", prepare=p), 2),
            ("inspect", self.inspect, 0),
            ("reclaim", self.reclaim, 0),
        ):
            with self.subTest(command=name):
                outcome = run(stale)
                self.assertEqual(outcome.code, code, outcome.stderr)
                self.assertEqual(outcome.stderr.count("warning: bin/multiverse"), 1)
                self.assertIn("herdr-plugin.toml is version 99.0.0;", outcome.stderr)
                self.assertNotIn("99.0.0", outcome.stdout)

    def test_the_version_warning_stays_silent(self):
        """Fails if an equal version, an earlier check in the same action, or
        a checkout without a manifest warns."""
        def equal(_world):
            pass

        def checked(world):
            world.set_manifest_version("99.0.0")
            world.env["MULTIVERSE_PLUGIN_VERSION_CHECKED"] = "1"

        def no_manifest(world):
            # Herdr's word is then the only one for the folder.
            (world.root / "herdr-plugin.toml").unlink()
            world.env["HERDR_PLUGIN_ROOT"] = str(world.root)

        for prepare in (equal, checked, no_manifest):
            with self.subTest(prepare.__name__):
                outcome = self.action("workers", prepare=prepare)
                self.assertEqual(outcome.code, 0, outcome.stderr)
                self.assertNotIn("warning: bin/multiverse", outcome.stderr)
                self.assertTrue(outcome.calls)

    def test_inspect_task_chooses_the_pane_as_the_script_does(self):
        """Fails if the keys, their order, the accepted characters, or the
        handling of broken JSON differ."""
        found = f"task: {TASK}"
        for context, code, stream, text in (
            ({"focused_pane_id": "w1:p7", "agent_name": "mv-other"}, 0, "stdout", found),
            ({"pane_id": "w1:p7"}, 0, "stdout", found),
            ({"agent_name": "mv-critic-target"}, 0, "stdout", found),
            # The first match in the text wins, at any depth.
            ('{"x": {"pane_id": "w1:p7"}, "pane_id": "w9:p9"}', 0, "stdout", found),
            # No string there, so the later one is the first match.
            ('{"focused_pane_id": null, "x": {"focused_pane_id": "w1:p7"}}', 0, "stdout",
             found),
            # A refused value makes way for the next key.
            ({"focused_pane_id": "$(x)", "pane_id": "w1:p7"}, 0, "stdout", found),
            ('broken "pane_id":"w1:p7" text', 0, "stdout", found),
            ('{"pane_id"\n:\n"w1:\np7"', 0, "stdout", found),
            ({"focused_pane_id": "w9:p99"}, 3, "stderr", "w9:p99"),
            ("", 3, "stderr", "no focused pane ID"),
            ("{}", 3, "stderr", "no focused pane ID"),
            ("not json", 3, "stderr", "no focused pane ID"),
            ({"focused_pane_id": "$(touch surprise)"}, 3, "stderr", "no focused pane ID"),
            ('{"focused_pane_id": "w1\\u003ap7"}', 3, "stderr", "no focused pane ID"),
            (None, 3, "stderr", "no focused pane ID"),
        ):
            def prepare(world):
                # The invoking shell's own pane is never the answer.
                world.env["HERDR_PANE_ID"] = "w1:p7"
                world.env.pop("HERDR_PLUGIN_CONTEXT_JSON")
                if isinstance(context, dict):
                    world.env["HERDR_PLUGIN_CONTEXT_JSON"] = json.dumps(context, indent=2)
                elif context is not None:
                    world.env["HERDR_PLUGIN_CONTEXT_JSON"] = context

            with self.subTest(context=context):
                outcome = self.inspect(prepare)
                self.assertEqual(outcome.code, code, outcome.stdout + outcome.stderr)
                self.assertIn(text, getattr(outcome, stream))
                self.assert_nothing_written(outcome)
                for call in outcome.calls:
                    self.assert_managed(call)

    def test_reclaim_preview_covers_every_project(self):
        """Fails if a project is left out, a pane is closed, or the headings
        do not stand before their own project's report."""
        outcome = self.reclaim()
        self.assertEqual(outcome.code, 0, outcome.stderr)
        hub = outcome.stdout.index("\nReclaim preview: multiverse\n")
        sandbox = outcome.stdout.index("\nReclaim preview: sandbox\n")
        self.assertLess(hub, sandbox)
        self.assertGreater(outcome.stdout.index(f"would close {TASK}"), sandbox)
        self.assert_nothing_written(outcome)
        self.assertTrue(outcome.calls)
        reads = (["agent", "list"], ["pane", "get"], ["pane", "read"])
        for call in outcome.calls:
            self.assertIn(call["argv"][:2], reads)
            self.assert_managed(call)

    def test_reclaim_preview_goes_on_after_a_failing_project(self):
        """Fails if the project in the middle ends the list or its exit code
        is lost."""
        def broken(world):
            # A folder where the history file belongs cannot be read.
            path = world.path / "broken"
            (path / ".multiverse/routing.log").mkdir(parents=True)
            world.write_config(f"[projects.broken]\npath = {json.dumps(str(path))}\n\n")

        outcome = self.reclaim(broken)
        self.assertEqual(outcome.code, 1)
        self.assertIn("reclaim-preview: broken failed (exit 1)\n", outcome.stderr)
        self.assertIn(f"would close {TASK}", outcome.stdout)

    def test_reclaim_preview_without_a_list(self):
        """Fails if an empty list is an error, or if a list that cannot be
        read looks like an empty one."""
        def empty(world):
            (world.config / "config.toml").write_text("# no projects\n")

        def invalid(world):
            (world.config / "config.toml").write_text("[broken\n")

        outcome = self.reclaim(empty)
        self.assertEqual(outcome.code, 0, outcome.stderr)
        self.assertEqual(outcome.stdout, "reclaim-preview: no projects configured\n")
        outcome = self.reclaim(invalid)
        self.assertEqual(outcome.code, 3, outcome.stderr)
        self.assertEqual(outcome.stdout, "")
        self.assertNotEqual(outcome.stderr, "")

    STAMP = f"plugin state/reconcile-event/task-{TASK}.stamp"
    LOG = "project/.multiverse/routing.log"
    SNAPSHOT = "plugin state/status/status.json"

    def test_an_event_records_the_outcome_and_writes_the_snapshot(self):
        """Fails if a finished task is not recorded, if a step sees an
        inherited value, if only the lookup or not even that is read-only, or
        if a stamp that says nothing stops the event."""
        def changed(world):
            world.event("pane.agent_status_changed",
                        {"data": {"pane_id": "w1:p7", "agent_status": "idle"}})

        def exited(world):
            # The pane comes from the process, and only the last status counts.
            world.event("pane.exited", {"agent_status": "working"},
                        HERDR_PANE_ID="w1:p7", MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS="junk")
            world.stamp("junk\n")
            old = world.stamps / "task-20261201-scout-ffffff.stamp"
            old.write_text("1\n")
            os.utime(old, (time.time() - 3 * 86400,) * 2)

        def debounce_off(world):
            world.event("", {"pane_id": "$(x)", "agent_name": "mv-critic-target"},
                        MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS="0")
            world.stamp(f"{int(time.time())}\nkept\n")

        for event, stamp in (
            (changed, b"<time>\n"), (exited, b"<time>\n"), (debounce_off, b"<time>\nkept\n"),
        ):
            def prepare(world):
                world.forget_outcome()
                event(world)

            with self.subTest(event=event.__name__):
                outcome = self.event(prepare)
                self.assertEqual((outcome.code, outcome.stderr), (0, ""))
                self.assertIn("\nsandbox\n", outcome.stdout)
                self.assertNotIn("\nmultiverse\n", outcome.stdout)
                self.assertIn("recorded 1 outcome(s)", outcome.stdout)
                log = outcome.after[self.LOG][1].decode()
                self.assertEqual(log.count("\tevent=result\t"), 1)
                self.assertIn(f"\tevent=result\ttask={TASK}\tstatus=done\tstate=done-", log)
                snapshot = json.loads(outcome.after[self.SNAPSHOT][1])
                self.assertEqual(snapshot["producer"]["trigger"], "event")
                self.assertEqual(outcome.after[self.STAMP][1], stamp)
                self.assertEqual(
                    [path for path in outcome.after if path.endswith("ffffff.stamp")], []
                )
                markers = [call["env"].get("MULTIVERSE_READ_ONLY") for call in outcome.calls]
                self.assertEqual(markers[0], "1")
                writing = markers.index(None)
                self.assertEqual(set(markers[:writing]), {"1"})
                self.assertEqual(set(markers[writing:]), {None})
                for call, marker in zip(outcome.calls, markers):
                    self.assert_managed(call, read_only=marker)

    def test_an_event_that_wakes_nothing_is_silent(self):
        """Fails if anything but an unrecorded status file in a project of
        this fleet starts a reconcile, or if one of these is an error."""
        idle = {"data": {"pane_id": "w1:p7", "agent_status": "idle"}}

        def named(name, payload, **env):
            return lambda world: world.event(name, payload, **env)

        def no_config(world):
            named("pane.exited", idle)(world)
            (world.config / "config.toml").unlink()

        def no_status_file(world):
            named("pane.exited", idle)(world)
            (world.project / ".multiverse/tasks" / TASK / "status").unlink()

        def debounced(world):
            named("pane.exited", idle,
                  MULTIVERSE_RECONCILE_DEBOUNCE_SECONDS="600")(world)
            world.stamp(f"{int(time.time())}\nkept\n")

        changed = "pane.agent_status_changed"
        for name, event, recorded, looks in (
            ("working", named(changed, {"pane_id": "w1:p7", "status": "working"}), False, False),
            ("no pane", named("pane.exited", {}), False, False),
            ("no JSON", named("pane.exited", "not json"), False, False),
            ("unsafe pane", named("pane.exited", {"pane_id": "$(touch surprise)"}), False, False),
            ("another event", named("pane.created", idle), False, False),
            ("no project", named("pane.exited", {"pane_id": "w9:p9"}), False, False),
            ("no config", no_config, False, False),
            ("recorded", named(changed, idle), True, True),
            ("no status file", no_status_file, False, True),
            ("debounced", debounced, False, True),
        ):
            def prepare(world):
                if not recorded:
                    world.forget_outcome()
                event(world)

            with self.subTest(name):
                outcome = self.event(prepare)
                self.assertEqual((outcome.code, outcome.stdout, outcome.stderr), (0, "", ""))
                self.assertEqual(bool(outcome.calls), looks)
                for call in outcome.calls:
                    self.assert_managed(call)
                self.assert_nothing_written(outcome)

    def test_an_event_reports_wrong_folders_and_a_failed_snapshot(self):
        """Fails if a wrong start by Herdr is passed over, or if the exit code
        of the last step is lost."""
        def folder(key, value):
            def prepare(world):
                # Reported before the event itself is looked at.
                world.event("pane.created", {}, **{key: value})
            return prepare

        for key, value in (
            ("HERDR_PLUGIN_CONFIG_DIR", ""), ("HERDR_PLUGIN_STATE_DIR", "relative/path"),
        ):
            with self.subTest(key=key, value=value):
                outcome = self.event(folder(key, value))
                self.assertEqual((outcome.code, outcome.stdout), (3, ""))
                self.assertEqual(
                    outcome.stderr, f"reconcile-event: {key} must be an absolute directory\n"
                )
                self.assert_nothing_written(outcome)

        def no_snapshot(world):
            world.forget_outcome()
            world.event("pane.exited", {"pane_id": "w1:p7"})
            (world.state / "status").write_text("a file\n")

        outcome = self.event(no_snapshot)
        self.assertEqual(outcome.code, 1, outcome.stderr)
        self.assertNotEqual(outcome.stderr, "")
        self.assertIn("recorded 1 outcome(s)", outcome.stdout)

    def test_open_focuses_or_opens_the_pane(self):
        """Fails if another pane is chosen, a bad record hides the good ones,
        an unreadable list stops the action, or a flag is added."""
        def pane(pane_id, workspace, label="Multiverse Board", **more):
            return {"pane_id": pane_id, "workspace_id": workspace, "label": label, **more}

        def listed(*panes, **layout):
            return json.dumps({"id": "x", "result": {"panes": panes}}, **layout)

        here, there = pane("w2:p2", "w2"), pane("w1:p9", "w1")
        pickers = pane("w1:p5", "w1", "Multiverse Pickers")
        capture = json.loads((REPO / "fixtures/herdr/pane-list-0.9.5.json").read_text())
        capture["result"]["panes"] += [there, here]
        for name, entrypoint, listing, focused in (
            ("none", "dashboard", listed(pane("w1:p1", "w1", "other"), pickers), None),
            ("none", "pickers", listed(there), None),
            ("this workspace first", "dashboard", listed(there, here), "w2:p2"),
            ("another workspace", "pickers", listed(there, pickers), "w1:p5"),
            ("pretty", "dashboard", listed(there, indent=2), "w1:p9"),
            ("real reply", "dashboard", json.dumps(capture), "w2:p2"),
            ("bad records", "dashboard", listed(
                7, pane(None, "w2"), pane("", "w2"), pane("w2:p7", None), there), "w1:p9"),
            ("only bad records", "dashboard", listed(
                {"pane_id": "w2:p7", "label": "Multiverse Board"}), None),
            ("no JSON", "dashboard", "not json", None),
            ("cut off", "pickers", '{"result":{"panes":[{"pane_id":"w2:p2",', None),
            ("empty", "dashboard", "", None),
        ):
            last = f"plugin pane focus {focused}" if focused else (
                f"plugin pane open --plugin multiverse --entrypoint {entrypoint}"
            )

            def prepare(world):
                world.env["HERDR_WORKSPACE_ID"] = "w2"
                world.reply({
                    "pane list": [{"stdout": listing}],
                    last: [{"stdout": "from Herdr\n"}],
                })

            with self.subTest(name, entrypoint=entrypoint):
                outcome = self.open_pane(entrypoint, prepare)
                self.assertEqual((outcome.code, outcome.stderr), (0, ""))
                note = f"focusing {focused}" if focused else f"opening multiverse {entrypoint}"
                self.assertEqual(
                    outcome.stdout, f"open-{entrypoint}: {note}\nfrom Herdr\n"
                )
                self.assertEqual(
                    [" ".join(call["argv"]) for call in outcome.calls], ["pane list", last]
                )
                self.assert_nothing_written(outcome)

    def test_open_passes_on_herdrs_environment_answer_and_exit_code(self):
        """Fails if a variable is lost or changed on the way to either call,
        if Herdr's answer is changed, or if a configuration is needed."""
        seen = []

        def prepare(world):
            shutil.rmtree(world.config)
            world.env.pop("HERDR_PLUGIN_CONFIG_DIR")
            world.set_manifest_version("99.0.0")
            world.env.update({
                "HERDR_ENV": "1",
                "HERDR_PANE_ID": "w1:p1",
                "HERDR_PLUGIN_ROOT": str(world.root),
                "HERDR_SESSION": "parity",
                "HERDR_SOCKET_PATH": str(world.path / "no-such.sock"),
                "HERDR_TAB_ID": "w1:t1",
                "HERDR_WORKSPACE_ID": "w1",
            })
            seen.append((str(world.root), {
                key: value for key, value in world.env.items()
                if key.startswith(("HERDR_", "MULTIVERSE_"))
            }))
            world.reply({
                "pane list": [{"stdout": '{"result":{"panes":[]}}', "stderr": "list note\n"}],
                "plugin pane open --plugin multiverse --entrypoint pickers": [
                    {"stdout": "refused\n", "stderr": "open note\n", "code": 5}
                ],
            })

        outcome = self.open_pane("pickers", prepare)
        self.assertEqual(outcome.code, 5)
        self.assertEqual(outcome.stdout, "open-pickers: opening multiverse pickers\nrefused\n")
        warning, *notes = outcome.stderr.splitlines()
        self.assertIn("herdr-plugin.toml is version 99.0.0;", warning)
        self.assertEqual(notes, ["list note", "open note"])
        self.assertEqual(
            [(call["cwd"], call["env"]) for call in outcome.calls], seen[:1] * 2
        )

    def test_open_stops_when_the_list_fails(self):
        """Fails if a pane is opened although Herdr did not answer."""
        def prepare(world):
            world.reply({"pane list": [
                {"stdout": '{"result":{"panes":[]}}', "stderr": "socket down\n", "code": 7}
            ]})

        outcome = self.open_pane("dashboard", prepare)
        self.assertEqual((outcome.code, outcome.stdout), (1, ""))
        self.assertEqual(
            outcome.stderr, "socket down\nopen-dashboard: herdr pane list failed\n"
        )
        self.assertEqual([call["argv"] for call in outcome.calls], [["pane", "list"]])

    def test_open_uses_herdr_on_the_path_unless_a_test_forbids_it(self):
        """Fails if the guard lets a bare `herdr` run, if anything is printed
        before the refusal, or if an install without HERDR_BIN_PATH breaks."""
        for guard, allowed in (("0", True), (None, True), (" yes ", False)):
            def prepare(world):
                folder = world.path / "path"
                folder.mkdir()
                shutil.copy2(world.env.pop("HERDR_BIN_PATH"), folder / "herdr")
                # Only the fake and the system's own tools: no real Herdr may
                # be on this PATH while the guard is off.
                world.env["PATH"] = f"{folder}{os.pathsep}/usr/bin{os.pathsep}/bin"
                world.env.pop("MV_TEST_FORBID_REAL_HERDR")
                if guard is not None:
                    world.env["MV_TEST_FORBID_REAL_HERDR"] = guard
                if not allowed:
                    world.set_manifest_version("99.0.0")
                world.reply({
                    "pane list": [{"stdout": '{"result":{"panes":[]}}'}],
                    "plugin pane open --plugin multiverse --entrypoint dashboard": [{}],
                })

            with self.subTest(guard=guard):
                outcome = self.open_pane("dashboard", prepare)
                if allowed:
                    self.assertEqual((outcome.code, outcome.stderr), (0, ""))
                    self.assertEqual(len(outcome.calls), 2)
                else:
                    self.assertEqual((outcome.code, outcome.stdout), (3, ""))
                    self.assertTrue(
                        outcome.stderr.startswith("open-dashboard: refusing the bare `herdr`"),
                        outcome.stderr,
                    )
                    self.assertEqual(outcome.calls, [])

    def assert_clean_shell(self, line, env, typed):
        """`line` is what PANE_SHELL printed: `env` unchanged, nothing added."""
        shell = json.loads(line)
        world = self.base / "world"
        self.assertEqual(shell["argv"], [str(world / "pane shell"), "-i"])
        self.assertEqual(shell["cwd"], str(world / "plugin checkout's files"))
        self.assertEqual(shell["env"]["PWD"], shell["cwd"])
        self.assertEqual({key: shell["env"].get(key) for key in env}, env)
        self.assertNotIn("MULTIVERSE_PLUGIN_VERSION_CHECKED", shell["env"])
        self.assertEqual(shell["typed"], typed)

    def test_the_dashboard_pane_prints_the_board_and_leaves_a_clean_shell(self):
        """Fails if a managed value reaches the shell or is missing in the
        report, if the order changes, or if the shell's exit code is lost."""
        envs = []

        def prepare(world):
            world.pane_shell()
            # Only the action that opened the pane warns.
            world.set_manifest_version("99.0.0")
            envs.append(dict(world.env))

        outcome = self.show_pane("dashboard", prepare)
        self.assertEqual(outcome.code, 5, outcome.stderr)
        self.assertNotIn("99.0.0", outcome.stderr)
        *board, shell = outcome.stdout.splitlines()
        self.assertNotEqual(board, [])
        self.assert_clean_shell(shell, envs[0], None)
        self.assertTrue(outcome.calls)
        for call in outcome.calls:
            self.assert_managed(call)
            self.assertEqual(call["env"]["MULTIVERSE_PLUGIN_VERSION_CHECKED"], "1")

    def test_the_pickers_pane_focuses_the_row_it_printed(self):
        """Fails if the choice is looked up in a new scan, if it is asked for
        without a terminal, if the prompt is on stdout, or if the pane reads
        more than one line of what was typed."""
        envs = []

        def prepare(world):
            def agents(*panes):
                return {"stdout": json.dumps({"result": {"agents": [
                    {"agent": "codex", "agent_status": "blocked", "name": "mv-critic-target",
                     "pane_id": pane, "cwd": str(world.project)} for pane in panes
                ]}})}

            world.pane_shell()
            envs.append(dict(world.env))
            world.reply({
                # The rows change places while the prompt waits.
                "agent list": [agents("w1:p7", "w1:p8"), agents("w1:p8", "w1:p7")],
                "agent focus w1:p7": [{}],
                "agent focus w1:p8": [{}],
            })

        prompt = "Select 1-9 to focus a picker, or q to quit: "
        for choice, focused in (
            ("1", "w1:p7"), (" 02", "w1:p8"), ("q", None), (None, None),
        ):
            with self.subTest(choice=choice):
                stdin = {} if choice is None else {
                    "typed": f"{choice}\nfor the shell\n", "tty": True
                }
                outcome = self.show_pane("pickers", prepare, **stdin)
                self.assertEqual(outcome.code, 5, outcome.stderr)
                first, second, *more, shell = outcome.stdout.splitlines()
                self.assertRegex(first, r"^1 +\S+ +w1:p7 ")
                self.assertRegex(second, r"^2 +\S+ +w1:p8 ")
                expected = [] if choice is None else ["no open decisions"]
                if focused:
                    expected.append(f"focusing {focused}")
                self.assertEqual(more, expected)
                self.assertEqual(outcome.stderr, "" if choice is None else prompt)
                self.assert_clean_shell(
                    shell, envs[0], None if choice is None else "for the shell\n"
                )
                self.assertEqual(
                    [call["argv"] for call in outcome.calls if call["argv"][1] == "focus"],
                    [["agent", "focus", focused]] if focused else [],
                )
                for call in outcome.calls:
                    self.assert_managed(call)

    def test_a_pane_leaves_a_shell_whatever_happens_before(self):
        """Fails if a missing configuration or a SHELL that cannot run closes
        the pane, or if the shell ignores SIGPIPE: 141 is death by it."""
        commands = (
            "echo shell-ready\n"
            # In a subshell: an interactive one would print a pid with it.
            "echo signal=$(sh -c 'kill -PIPE $$'; echo $?)\n"
            "exit 4\n"
        )
        for pane, name in (
            # Empty, not unset: some sh fill an unset SHELL in by themselves.
            ("dashboard", ""),
            ("dashboard", "plugin config"),
            ("pickers", "no such shell"),
            ("pickers", "herdr-replies.json"),
        ):
            def prepare(world):
                (world.config / "config.toml").unlink()
                world.reply({})
                world.env["SHELL"] = str(world.path / name) if name else ""

            with self.subTest(pane=pane, shell=name):
                outcome = self.show_pane(pane, prepare, typed=commands)
                self.assertEqual(outcome.code, 4, outcome.stderr)
                self.assertEqual(outcome.stdout, "shell-ready\nsignal=141\n")
                self.assertEqual(outcome.stderr.count("plugin config/config.toml first"), 1)
                self.assertEqual(outcome.calls, [])


class RequiredBinaryTests(unittest.TestCase):
    def test_a_missing_binary_fails_where_it_is_required_and_skips_elsewhere(self):
        """Fails if CI could pass without having compared anything."""
        name = "test_reclaim_preview_without_a_list"
        for required, env in (
            (True, {"MV_TEST_PLUGIN_REQUIRE_CLI": "1"}),
            (True, {"CI": "true"}),
            (False, {}),
        ):
            with self.subTest(env=env), tempfile.TemporaryDirectory(
                prefix="plugin-parity-require-"
            ) as empty:
                missing = str(Path(empty) / "no-such-multiverse")
                env = {"PATH": os.defpath, "MULTIVERSE_TEST_BIN": missing, **env}
                result = unittest.TestResult()
                with mock.patch.dict(os.environ, env, clear=True):
                    PluginParityTests(name).run(result)
                self.assertEqual(result.errors, [])
                reports = result.failures if required else result.skipped
                self.assertEqual(len(reports), 1)
                self.assertIn(missing, reports[0][1])
                self.assertEqual(len(result.failures) + len(result.skipped), 1)


if __name__ == "__main__":
    sys.dont_write_bytecode = True
    unittest.main()
