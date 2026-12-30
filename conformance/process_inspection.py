"""Whether this process can run the system `ps` for its own pid.

The answer is probed once and cached. Tests inject a result through
:func:`override`; there is no environment-variable override, so production
code cannot read one.

``MV_REQUIRE_CAPABILITIES`` can only make a missing capability stricter,
never available: when it names ``process-inspection`` (or ``all``), a
scenario that would SKIP FAILs instead. Authority runs (CI, the Nexus verify
run) set it so a host that lost `ps` fails rather than passing silently. The
Rust test helpers in ``tests/support/`` read the same variable; see
``docs/configuration.md``, "Requiring test capabilities".
"""

from __future__ import annotations

import os
import subprocess
from collections.abc import Iterator
from contextlib import contextmanager

PROCESS_INSPECTION = "process-inspection"
SKIP_STATUS = "SKIP (process inspection unavailable)"
REQUIRE_ENV = "MV_REQUIRE_CAPABILITIES"
# Every name REQUIRE_ENV accepts besides `all`; kept in step with
# tests/support/process_inspection.rs and non_utf8_names.rs.
KNOWN_CAPABILITIES = ("process-inspection", "non-utf8-names")
FAIL_REASON = (
    f"process inspection unavailable: {REQUIRE_ENV} requires "
    f"`{PROCESS_INSPECTION}` on this host"
)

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
            timeout=5, stdin=subprocess.DEVNULL,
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


def requires(value: str | None) -> bool:
    """Whether a REQUIRE_ENV value requires process inspection. Raises
    ValueError on an unknown name, so a typo cannot quietly turn it off."""
    required = False
    for name in (value or "").split(","):
        name = name.strip()
        if name in ("all", PROCESS_INSPECTION):
            required = True
        elif name and name not in KNOWN_CAPABILITIES:
            raise ValueError(
                f"{REQUIRE_ENV}: unknown capability `{name}` (expected `all` or a "
                f"comma list of {', '.join(KNOWN_CAPABILITIES)})"
            )
    return required


def required() -> bool:
    """:func:`requires` for this process's REQUIRE_ENV."""
    return requires(os.environ.get(REQUIRE_ENV))


def should_skip(scenario: dict) -> bool:
    return requires_process_inspection(scenario) and not available() and not required()


def required_but_unavailable(scenario: dict) -> str | None:
    """The FAIL reason when REQUIRE_ENV forbids this scenario's skip."""
    if requires_process_inspection(scenario) and not available() and required():
        return FAIL_REASON
    return None
