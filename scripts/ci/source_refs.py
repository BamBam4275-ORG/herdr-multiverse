#!/usr/bin/env python3
"""Reject numbered source references in docs; prefer paths and symbol names.

The legacy inventory contains only references owned by concurrent doc lanes.
Removing one needs no baseline update; adding one always needs review.
"""

from collections import Counter
from pathlib import Path
import re
import sys


REPO = Path(__file__).resolve().parents[2]
REFERENCE = re.compile(
    r"[\w./{}-]+\.(?:rs|py|sh|toml|md)(?::|#L)\d+(?:[-,L]\d+)*"
    r"|`:\d+(?:[-,]\d+)*`"
)


def references(root):
    for path in sorted((root / "docs").rglob("*.md")):
        for line, text in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            for match in REFERENCE.finditer(text):
                yield path.relative_to(root).as_posix(), line, match.group()


def check(root, legacy):
    allowed = Counter(legacy)
    failures = []
    for path, line, reference in references(root):
        key = f"{path}\t{reference}"
        if allowed[key]:
            allowed[key] -= 1
        else:
            failures.append(f"{path}:{line}: replace {reference} with a path and symbol name")
    return failures


def main():
    legacy = (REPO / "scripts/ci/source_refs_legacy.txt").read_text().splitlines()
    failures = check(REPO, legacy)
    for failure in failures:
        print(failure, file=sys.stderr)
    if not failures:
        print("Source references: no new numbered references")
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
