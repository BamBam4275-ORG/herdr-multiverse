#!/usr/bin/env python3
"""Run with: python3 -B scripts/ci/test_joined_paths.py."""

from pathlib import Path
import tempfile
import unittest

import joined_paths


class JoinTests(unittest.TestCase):
    def found(self, source):
        return joined_paths.joins(source)

    def test_literals_and_formats_with_a_separator_are_found(self):
        for source in (
            'root.join("a/b")',
            'root.join(&format!("a/{id}"))',
            'root.join(format!("{folder}/{id}.md", id = 1))',
            'root.join(r"a/b")',
            'root\n    .join(\n        "a/b",\n    )',
        ):
            self.assertEqual(len(self.found(source)), 1, source)
        self.assertEqual(self.found('fn a() {}\n\nlet b = c\n    .join("a/b");'), [(4, "a/b")])

    def test_single_names_and_joined_lists_pass(self):
        for source in (
            'root.join("a").join("b.md")',
            'parts.join("/")',
            'words.join(" / ")',
            'mv_core::path::join(root, "a/b")',
            "root.join(PASSDOWN_FILE)",
            '// root.join("a/b")',
        ):
            self.assertEqual(self.found(source), [], source)

    def test_only_test_items_are_left_out(self):
        source = """#[cfg(test)]
use helpers::{
    one,
};
#[cfg(all(test, unix))]
fn helper(
    root: &Path,
) -> PathBuf {
    if root.is_dir() {
        root.join("in/helper")
    }
}
#[cfg(test)]
mod testing;
#[cfg(any(windows, test))]
fn shipped() {
    root.join("in/shipped")
}
mod inner {
    #[cfg(test)]
    mod tests {
        fn a() { root.join("in/inner") }
    }
    fn b() { root.join("after/inner") }
}
mod tests {
    fn c() {
        root.join("in/tests")
    }
}
fn last() { root.join("after/tests") }
"""
        texts = [text for _, text in self.found(source)]
        self.assertEqual(texts, ["in/shipped", "after/inner", "after/tests"])


class CheckTests(unittest.TestCase):
    def check(self, files, allowed=()):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name, text in files.items():
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(text, encoding="utf-8")
            return joined_paths.check(root, dict.fromkeys(allowed, "a reason"))

    def test_a_place_is_named_and_test_files_are_left_out(self):
        join = 'root.join("a/b")\n'
        problems = self.check(
            {
                "crates/one/src/lib.rs": "\n" + join,
                "crates/one/src/deep/windows_tests.rs": join,
                "crates/one/src/bin/fake.rs": join,
                "crates/one/tests/run.rs": join,
            }
        )
        self.assertEqual(len(problems), 1, problems)
        self.assertTrue(problems[0].startswith('crates/one/src/lib.rs:2: .join("a/b")'))

    def test_the_allow_list_names_one_text_in_one_file(self):
        files = {"crates/one/src/lib.rs": 'refs.join("heads/main"); root.join("a/b")'}
        ref = ("crates/one/src/lib.rs", "heads/main")
        self.assertEqual(len(self.check(files, [ref])), 1)
        gone = ("crates/one/src/lib.rs", "heads/other")
        self.assertIn("no longer there", self.check(files, [ref, gone])[-1])

    def test_a_folder_without_source_does_not_pass(self):
        self.assertEqual(len(self.check({})), 1)

    def test_the_check_is_wired(self):
        from test_workflows import collect_jobs

        workflow = (joined_paths.REPO / ".github/workflows/ci.yml").read_text(encoding="utf-8")
        jobs = {name: body for name, _, body in collect_jobs(workflow)}
        for script in ("joined_paths.py", "test_joined_paths.py"):
            self.assertIn(f"python3 -B scripts/ci/{script}\n", jobs["test"])


if __name__ == "__main__":
    unittest.main()
