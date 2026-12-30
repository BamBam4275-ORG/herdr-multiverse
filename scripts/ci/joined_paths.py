#!/usr/bin/env python3
"""Find joins like `.join("a/b")` in the production code of the crates.

On Windows such a join gives a path with both separators, which is another text
than the same path joined name by name. `mv_core::path::join` takes the same
text and puts the system's own separator between the names.

This is a text search, not a parser. It sees a literal, or a `format!` with one,
as the first thing inside `.join(`. A constant that holds a "/" is not seen.
Test modules, other items under `#[cfg(test)]` and test files are left out.
"""

import argparse
from pathlib import Path
import re
import sys


REPO = Path(__file__).resolve().parents[2]
JOIN = re.compile(r'\.join\(\s*&?\s*(?:format!\(\s*)?r?#*"([^"]*[^"\s]/[^"\s][^"]*)"')
TEST_ITEM = re.compile(r"(\s*)(?:#\[cfg\((?:test|all\(test,.*\))\)\]|mod tests \{)")

# Joins whose text is not a path of this system, like a git ref:
# (file below the repository, the text in the quotes): why it stays.
ALLOWED = {}


def is_test_file(path):
    return "bin" in path.parts or any(
        "test" in part for part in path.parts[path.parts.index("src") + 1 :]
    )


def production(source):
    """The source with test items and comment lines emptied, line for line."""
    kept = []
    end = None
    for line in source.split("\n"):
        if end is None and (item := TEST_ITEM.match(line)):
            # The item ends at its own indentation, as rustfmt writes it: with
            # the brace that closes its body, or before that without a body.
            indent = item.group(1)
            end = re.compile(rf"{indent}(?:\}}|[^\s#/].*[;,}}]$)")
            body = re.compile(rf"{indent}[^\s#/].*\{{$")
            closing = re.compile(rf"{indent}\}}[;,]?$")
            if line.endswith("{"):
                end = closing
            kept.append("")
        elif end is not None:
            kept.append("")
            if end.match(line):
                end = None
            elif end is not closing and body.match(line):
                end = closing
        else:
            kept.append("" if line.lstrip().startswith("//") else line)
    return "\n".join(kept)


def joins(source):
    """(line, text in the quotes) of every join that would mix separators."""
    text = production(source)
    return [(text.count("\n", 0, m.start()) + 1, m.group(1)) for m in JOIN.finditer(text)]


def check(root, allowed):
    """What is wrong, one text per place."""
    problems = []
    unused = set(allowed)
    files = sorted((root / "crates").glob("*/src/**/*.rs"))
    if not files:
        return [f"no Rust source under {root / 'crates'}"]
    for path in files:
        relative = path.relative_to(root)
        if is_test_file(relative):
            continue
        for line, text in joins(path.read_text(encoding="utf-8")):
            entry = (relative.as_posix(), text)
            unused.discard(entry)
            if entry not in allowed:
                problems.append(
                    f'{entry[0]}:{line}: .join("{text}") mixes separators on Windows; '
                    "use mv_core::path::join"
                )
    problems += [f'{file}: allowed "{text}" is no longer there' for file, text in sorted(unused)]
    return problems


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--root", type=Path, default=REPO)
    problems = check(parser.parse_args().root, ALLOWED)
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
