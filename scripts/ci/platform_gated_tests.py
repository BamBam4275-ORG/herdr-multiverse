#!/usr/bin/env python3
"""Inventory literal Rust #[test] items under platform cfg attributes.

No compiler or third-party packages are needed. Handles nested inline modules,
file modules, and all/any/not cfg expressions. Macro expansion and cfg_attr
are outside this source inventory. Unknown cfg predicates are treated as
unknown: only a definitely false expression is reported as gated out.
"""

import argparse
from collections import defaultdict
import difflib
from pathlib import Path
import re
import sys
from typing import NamedTuple


REPO = Path(__file__).resolve().parents[2]
TOKEN = re.compile(
    r'\s+|//[^\n]*|/\*|(?:br|cr|r)(?P<hashes>\#*)"[\s\S]*?"(?P=hashes)'
    r'|(?:b|c)?"(?:\\[\s\S]|[^"\\])*"'
    r"|b?'(?:\\(?:u\{[0-9a-fA-F_]+\}|x[0-9a-fA-F]{2}|.)|[^'\\\n])'"
    r'|(?:r\#)?[A-Za-z_][A-Za-z_0-9]*|[^\s]'
)


class Test(NamedTuple):
    path: str
    line: int
    name: str
    gates: tuple


class Module(NamedTuple):
    path: Path
    gates: tuple


def tokenize(source):
    """Keep line numbers, ignoring comments and keeping literals indivisible."""
    tokens = []
    offset = 0
    line = 1
    while offset < len(source):
        match = TOKEN.match(source, offset)
        value = match.group()
        end = match.end()
        if value == "/*":
            depth = 1
            while depth:
                comment = re.search(r'/\*|\*/', source[end:])
                if comment is None:
                    raise ValueError("unterminated block comment")
                depth += 1 if comment.group() == "/*" else -1
                end += comment.end()
        elif not value.isspace() and not value.startswith("//"):
            tokens.append((value, line))
        line += source.count("\n", offset, end)
        offset = end
    return tokens


def parse_source(source, path):
    """Return tests and file module references, inheriting enclosing cfgs."""
    tokens = tokenize(source)
    values = [token[0] for token in tokens]
    pairs = {}
    stack = []
    for i, value in enumerate(values):
        if value in ("{", "[", "("):
            stack.append(i)
        elif value in ("}", "]", ")"):
            if not stack or values[stack[-1]] != {"}": "{", "]": "[", ")": "("}[value]:
                raise ValueError(f"{path}:{tokens[i][1]}: unbalanced delimiters")
            pairs[stack.pop()] = i
    if stack:
        raise ValueError(f"{path}: unclosed delimiter")

    tests = []
    modules = []
    path = Path(path)
    base = path.parent if path.stem in ("lib", "main", "mod") else path.with_suffix("")

    def scope(start, stop, inherited, names, module_dir):
        attrs = []
        i = start
        while i < stop:
            value = values[i]
            if value == "#" and i + 1 < stop:
                inner = values[i + 1] == "!"
                opening = i + 2 if inner else i + 1
                if values[opening] == "[":
                    end = pairs[opening]
                    attr = tuple(values[opening + 1:end])
                    if inner and attr[:2] == ("cfg", "("):
                        inherited += (attr[2:-1],)
                    else:
                        attrs.append(attr)
                    i = end + 1
                    continue
            gates = inherited + tuple(a[2:-1] for a in attrs if a[:2] == ("cfg", "("))
            if value == "mod" and i + 2 < stop:
                name = values[i + 1]
                body = i + 2
                if values[body] == "{":
                    scope(body + 1, pairs[body], gates, names + (name,), module_dir / name)
                    i = pairs[body] + 1
                else:
                    override = next((a[2] for a in attrs if a[:2] == ("path", "=")), None)
                    candidates = [module_dir / f"{name}.rs", module_dir / name / "mod.rs"]
                    if override:
                        candidates = [path.parent / override.strip('"')]
                    target = next((p for p in candidates if p.is_file()), None)
                    if target:
                        modules.append(Module(target.resolve(), gates))
                    i = body + 1
                attrs = []
                continue
            if value == "fn" and i + 1 < stop:
                if ("test",) in attrs:
                    tests.append(Test(path.as_posix(), tokens[i][1], "::".join(names + (values[i + 1],)), gates))
                attrs = []
            if value in ("{", "[", "("):
                i = pairs[i] + 1
                if value == "{":
                    attrs = []
                continue
            if value == ";":
                attrs = []
            i += 1

    scope(0, len(tokens), (), (), base)
    return tests, modules


def has_platform_gate(gates):
    return any(any(name in gate for name in ("target_os", "unix", "windows")) for gate in gates)


def collect(root):
    """Follow file modules so an enclosing module gate reaches its tests."""
    root = root.resolve()
    parsed = {}
    referenced = set()
    for path in sorted((root / "crates").rglob("*.rs")):
        tests, modules = parse_source(path.read_text(encoding="utf-8"), path)
        parsed[path] = tests, modules
        referenced.update(module.path for module in modules)
    found = set()

    def visit(path, inherited, ancestors):
        if path in ancestors:
            raise ValueError(f"cyclic file module: {path}")
        tests, modules = parsed[path]
        for test in tests:
            gates = inherited + test.gates
            if has_platform_gate(gates):
                found.add(Test(Path(test.path).relative_to(root).as_posix(), test.line, test.name, gates))
        for module in modules:
            if module.path in parsed:
                visit(module.path, inherited + module.gates, ancestors + (path,))

    for path in sorted(parsed.keys() - referenced):
        visit(path, (), ())
    # Line numbers stay out of the key so unrelated edits above a gated test
    # neither reorder nor change the pinned inventory.
    return sorted(found, key=lambda test: (test.gates, test.path, test.name, test.line))


def expression_text(tokens):
    return " ".join(tokens).replace("( ", "(").replace(" )", ")").replace(" ,", ",")


def gate_text(test):
    return " && ".join(expression_text(gate) for gate in test.gates)


def evaluate(tokens, platform):
    """Three-valued cfg evaluation, with test enabled and other cfgs unknown."""
    position = 0

    def expr():
        nonlocal position
        name = tokens[position]
        position += 1
        if position < len(tokens) and tokens[position] == "=":
            value = tokens[position + 1]
            position += 2
            return value == f'"{platform}"' if name == "target_os" else None
        if position < len(tokens) and tokens[position] == "(":
            position += 1
            args = []
            while tokens[position] != ")":
                args.append(expr())
                if tokens[position] == ",":
                    position += 1
            position += 1
            if name == "not" and len(args) == 1:
                return None if args[0] is None else not args[0]
            if name == "all":
                return False if False in args else None if None in args else True
            if name == "any":
                return True if True in args else None if None in args else False
            raise ValueError(f"unsupported cfg operator: {name}")
        if name == "test":
            return True
        # Only these three CI platforms have a known target family here.
        # A different target_os remains unknown rather than guessed Unix.
        if name in ("unix", "windows") and platform in ("linux", "macos", "windows"):
            return (platform == "windows") == (name == "windows")
        return None

    result = expr()
    if position != len(tokens):
        raise ValueError(f"unsupported cfg expression: {expression_text(tokens)}")
    return result


def inventory(tests):
    """Key each test on cfg expression, file, and test path; never its line."""
    lines = ["# cfg expression(s)\tfile\ttest (includes enclosing module cfgs)"]
    lines.extend(f"{gate_text(test)}\t{test.path}\t{test.name}" for test in tests)
    return "\n".join(lines) + "\n"


def report(tests, platform=None):
    selected = [test for test in tests if platform is None or any(evaluate(gate, platform) is False for gate in test.gates)]
    title = f"Tests gated out on {platform}" if platform else "Platform-gated tests"
    lines = [f"## {title} ({len(selected)} of {len(tests)})", ""]
    grouped = defaultdict(list)
    for test in selected:
        grouped[gate_text(test)].append(test)
    for gate, group in sorted(grouped.items()):
        lines.extend([f"### `{gate}` ({len(group)})", ""])
        lines.extend(f"- `{test.name}` at `{test.path}:{test.line}`" for test in group)
        lines.append("")
    if not selected:
        lines.append("No tests are gated out by platform cfg on this platform.\n")
    return "\n".join(lines) + "\n"


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=REPO, help="repository to scan")
    parser.add_argument("--platform", help="Rust target_os value, e.g. linux, macos or windows")
    parser.add_argument("--summary", type=Path, help="append Markdown to this GitHub step summary")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="fail if tests/platform-gated.txt differs")
    mode.add_argument("--update", action="store_true", help="rewrite tests/platform-gated.txt deliberately")
    args = parser.parse_args(argv)
    root = args.root.resolve()
    try:
        tests = collect(root)
        actual = inventory(tests)
        expected_path = root / "tests/platform-gated.txt"
        output = report(tests, args.platform)
        print(output, end="")
        if args.summary:
            with args.summary.open("a", encoding="utf-8") as stream:
                stream.write(output)
        if args.update:
            expected_path.write_text(actual, encoding="utf-8")
        if args.check:
            expected = expected_path.read_text(encoding="utf-8")
            if expected != actual:
                print("Platform-gated test inventory drift; review and run --update.", file=sys.stderr)
                sys.stderr.writelines(difflib.unified_diff(expected.splitlines(True), actual.splitlines(True), fromfile="tests/platform-gated.txt", tofile="source inventory"))
                return 1
    except (OSError, ValueError, IndexError) as error:
        print(f"platform-gated-tests: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
