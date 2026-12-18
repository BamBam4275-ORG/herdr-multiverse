"""Whether this process can run the system `ps` for its own pid.

The answer is probed once and cached. Tests inject a result through
:func:`override`; there is no environment-variable override, so production
code cannot read one.
"""

from __future__ import annotations

import os
import subprocess
from collections.abc import Iterator
from contextlib import contextmanager

PROCESS_INSPECTION = "process-inspection"
SKIP_STATUS = "SKIP (process inspection unavailable)"

_cached: bool | None = None
_override: bool | None = None


def available() -> bool:
    """True when `ps -p <this pid>` succeeds. Cached for the process."""
    if _override is not None:
        return _override
    global _cached
    if _cached is None:
        _cached = _probe()
    return _cached


def _probe() -> bool:
    try:
        proc = subprocess.run(
            ["ps", "-p", str(os.getpid())],
            capture_output=True,
            timeout=5,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    return proc.returncode == 0


@contextmanager
def override(value: bool | None) -> Iterator[None]:
    """Test-only: force :func:`available` to `value` (`None` restores the probe)."""
    global _override
    previous = _override
    _override = value
    try:
        yield
    finally:
        _override = previous


def requires_process_inspection(scenario: dict) -> bool:
    requires = scenario.get("requires", [])
    return isinstance(requires, list) and PROCESS_INSPECTION in requires


def should_skip(scenario: dict) -> bool:
    return requires_process_inspection(scenario) and not available()
