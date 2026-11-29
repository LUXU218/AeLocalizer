"""效果目录只读快照的离线测试。"""
import os
import shutil
import sys
import tempfile
import unittest

os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from core.livenames import read_live  # noqa: E402

from fake_ae import FakeAE  # noqa: E402


class LiveNamesTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp(prefix="aeloc_live_test_")
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.fake = FakeAE(self.tmp)
        self.tmp = self.fake.tmp_path
        patcher = self.fake.patches()
        patcher.start()
        self.addCleanup(patcher.stop)

    def test_read_live_snapshot(self):
        snapshot = read_live(self.tmp)
        self.assertEqual(snapshot["version"], self.fake.version)
        self.assertEqual(len(snapshot["effects"]), len(self.fake.effects))
        self.assertEqual(
            {(row["displayName"], row["matchName"], row["category"])
             for row in snapshot["effects"]},
            set(self.fake.effects),
        )
        for row in snapshot["effects"]:
            self.assertNotIn("address", row)
            self.assertNotIn("guard", row)


if __name__ == "__main__":
    unittest.main()
