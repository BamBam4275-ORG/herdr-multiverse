#!/usr/bin/env python3
"""Reject numbered source references in docs; prefer paths and symbol names."""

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


def check(root):
    return [
        f"{path}:{line}: replace {reference} with a path and symbol name"
        for path, line, reference in references(root)
    ]


def main():
    failures = check(REPO)
    for failure in failures:
        print(failure, file=sys.stderr)
    if not failures:
        print("Source references: no numbered references")
    return bool(failures)


if __name__ == "__main__":
    sys.exit(main())
