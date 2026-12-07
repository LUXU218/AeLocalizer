# -*- coding: utf-8 -*-
"""Shared DATA_ROOT lock identity between Python and the Rust guard."""
import unittest

from core import engine
from runtime import managed_guard


FIXTURES = [
    r"E:\AE\guard",
    "E:\\AE\\guard\\",
    "E:/AE/guard/",
    r"E:\AE\.\guard",
    r"E:\AE\sub\..\guard",
    r"e:\ae\GUARD",
]


class GuardLockIdentityTest(unittest.TestCase):
    def test_equivalent_forms_share_identity(self):
        for path in FIXTURES:
            with self.subTest(path=path):
                self.assertEqual(managed_guard.guard_lock_path(path), r"e:\ae\guard")
                self.assertEqual(engine._guard_lock_path(path), r"e:\ae\guard")
        self.assertEqual(
            managed_guard.guard_lock_path(r"E:\Ä"),
            managed_guard.guard_lock_path(r"e:\ä"),
        )

    def test_roots_keep_their_separator(self):
        self.assertEqual(managed_guard.guard_lock_path("E:\\"), "e:\\")
        self.assertEqual(managed_guard.guard_lock_path("E:/"), "e:\\")
        self.assertEqual(
            managed_guard.guard_lock_path(r"\\server\share"), "\\\\server\\share\\")
        self.assertEqual(
            managed_guard.guard_lock_path("\\\\server\\share\\\\"),
            "\\\\server\\share\\",
        )
        self.assertEqual(
            managed_guard.guard_lock_path(r"\\SERVER\Share\sub\.."),
            "\\\\server\\share\\",
        )
        self.assertNotEqual(
            managed_guard.guard_lock_path(r"\\server\share"),
            managed_guard.guard_lock_path(r"\\server\share\sub"),
        )

    def test_distinct_paths_stay_distinct(self):
        self.assertNotEqual(
            managed_guard.guard_lock_path(r"E:\AE\guard"),
            managed_guard.guard_lock_path(r"E:\AE\other"),
        )
        self.assertNotEqual(
            managed_guard.guard_lock_path(r"E:\AE\guard"),
            managed_guard.guard_lock_path(r"E:\AE\guard2"),
        )

    def test_engine_uses_the_same_identity(self):
        for path in FIXTURES + ["E:\\", r"\\server\share", r"\\server\share\sub"]:
            with self.subTest(path=path):
                self.assertEqual(
                    engine._guard_lock_path(path),
                    managed_guard.guard_lock_path(path),
                )
                self.assertEqual(
                    engine._guard_mutex_name(path),
                    managed_guard.guard_mutex_name(path),
                )
                self.assertEqual(
                    engine._guard_mutex_names(path),
                    managed_guard.guard_mutex_names(path),
                )

    def test_known_suffixes_match_rust_fixtures(self):
        self.assertEqual(
            managed_guard.guard_mutex_name(r"E:\AE\guard"),
            "Global\\AeLocalizerManagedGuard-44242d4ad703c62770bb0c45",
        )
        self.assertEqual(
            managed_guard.guard_mutex_name(r"\\server\share"),
            "Global\\AeLocalizerManagedGuard-af69ebc65f06522ece8ff99f",
        )

    def test_legacy_names_cover_old_python_and_rust(self):
        names = managed_guard.guard_mutex_names(r"E:\AE\guard")
        self.assertEqual(names[0], managed_guard.guard_mutex_name(r"E:\AE\guard"))
        self.assertIn(
            "Global\\AeLocalizerManagedGuard-4ed169ac12ba19946c64c975",
            names,
        )
        self.assertIn(
            "Global\\AeLocalizerManagedGuard-d7c31694e5ce8b77c6dabd64",
            names,
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
