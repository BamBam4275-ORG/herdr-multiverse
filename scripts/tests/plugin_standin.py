#!/usr/bin/env python3
"""Manifest wiring fixture, not an implementation of the Rust plugin commands.

Routes plugin entrypoints to the retained scripts, and ordinary CLI words to
fixture-cli. The real-binary parity suite separately checks those same paths
against Rust. This keeps the script behavior assertions useful until removal.
"""

import os
from pathlib import Path
import sys


root = Path(__file__).resolve().parent.parent
words = sys.argv[1:]
if words[:1] == ["plugin"]:
    routes = {
        ("inspect-task",): "inspect-task.sh",
        ("reclaim-preview",): "reclaim-preview.sh",
        ("event",): "reconcile-event.sh",
        ("open", "dashboard"): "open-dashboard.sh",
        ("open", "pickers"): "open-pickers.sh",
        ("pane", "dashboard"): "dashboard-pane.sh",
        ("pane", "pickers"): "pickers-pane.sh",
    }
    if words[1:2] == ["action"]:
        script, args = "plugin-action.sh", words[2:]
    else:
        script, args = routes.get(tuple(words[1:])), []
    if script is None:
        sys.exit("unknown fixture plugin command: " + repr(words))
    program = root / "scripts" / script
else:
    program, args = root / "bin/fixture-cli", words
os.execv(str(program), [str(program), *args])
