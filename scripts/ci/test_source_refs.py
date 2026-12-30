#!/usr/bin/env python3
"""Regressions for the documentation source-reference check."""

from pathlib import Path
import tempfile
import unittest

import source_refs


class SourceReferenceTests(unittest.TestCase):
    def test_paths_and_symbols_pass_but_numbered_links_and_shorthand_fail(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "docs").mkdir()
            doc = root / "docs/test.md"
            doc.write_text("`load` in `crates/load.rs` and [reader](../src/log.rs)\n")
            self.assertEqual(source_refs.check(root, []), [])
            doc.write_text("[reader](../src/log.rs#L852-L860) `load.rs:4-8` `:9-12`\n")
            self.assertEqual(len(source_refs.check(root, [])), 3)
            baseline = [f"{path}\t{ref}" for path, _, ref in source_refs.references(root)]
            self.assertEqual(source_refs.check(root, baseline), [])
            doc.write_text(doc.read_text() + "`new.rs:7`\n")
            self.assertEqual(len(source_refs.check(root, baseline)), 1)
            doc.write_text("")
            self.assertEqual(source_refs.check(root, baseline), [])


if __name__ == "__main__":
    unittest.main()
