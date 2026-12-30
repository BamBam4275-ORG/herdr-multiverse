"""history/collect.sh clears only its own folder inside the corpus.

Temporary directories only: no real project or fleet state is read.
"""

from pathlib import Path
import subprocess
import tempfile
import unittest


COLLECT = Path(__file__).resolve().parent / "history" / "collect.sh"


class CollectTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="mv-history-collect-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.project = self.root / "demo"
        (self.project / ".multiverse").mkdir(parents=True)
        (self.project / ".multiverse" / "routing.log").write_text("new\n")
        (self.project / "src").mkdir()
        self.out = self.root / "corpus"

    def collect(self, project):
        return subprocess.run(
            ["sh", str(COLLECT), "--out", str(self.out), str(project)],
            cwd=self.root, capture_output=True, text=True, timeout=30,
        )

    def test_a_second_run_replaces_the_projects_own_snapshot(self):
        state = self.out / "demo" / "multiverse-state"
        self.assertEqual(self.collect(self.project).returncode, 0)
        (state / "stale").write_text("from an earlier run\n")
        self.assertEqual(self.collect(self.project).returncode, 0)
        self.assertEqual((state / "routing.log").read_text(), "new\n")
        self.assertFalse((state / "stale").exists())

    def test_a_dot_dot_project_does_not_clear_a_folder_beside_the_corpus(self):
        beside = self.root / "multiverse-state"
        beside.mkdir()
        (beside / "keep").write_text("not ours\n")
        result = self.collect(str(self.project / "src") + "/..")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertIn("no folder name to collect under", result.stderr)
        self.assertTrue((beside / "keep").exists())


if __name__ == "__main__":
    unittest.main()
