"""引擎管理层测试（不真的启动 AE / 不真的注入）。"""
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from core import engine  # noqa: E402


class TestNeedsFixer(unittest.TestCase):
    def test_2026_needs(self):
        self.assertTrue(engine.needs_fixer("2026"))

    def test_2025_does_not(self):
        self.assertFalse(engine.needs_fixer("2025"))

    def test_2021_does_not(self):
        self.assertFalse(engine.needs_fixer("2021"))

    def test_garbage_does_not(self):
        self.assertFalse(engine.needs_fixer(""))
        self.assertFalse(engine.needs_fixer("abc"))


class TestFindGuard(unittest.TestCase):
    def test_found_when_exists(self):
        with tempfile.TemporaryDirectory() as td:
            p = os.path.join(td, "guard_uni.py")
            with open(p, "w", encoding="utf-8") as f:
                f.write("# stub")
            with mock.patch.object(engine, "GUARD_SRC_CANDIDATES", [p]):
                path, reason = engine.find_guard()
                self.assertEqual(path, p)
                self.assertEqual(reason, "")

    def test_missing(self):
        with mock.patch.object(engine, "GUARD_SRC_CANDIDATES", ["Z:/nope.py"]):
            path, reason = engine.find_guard()
            self.assertEqual(path, "")
            self.assertIn("未找到", reason)


class TestFindFixer(unittest.TestCase):
    def test_present(self):
        with tempfile.TemporaryDirectory() as td:
            d = os.path.join(td, "Support Files", "Plug-ins")
            os.makedirs(d)
            p = os.path.join(d, engine.FIXER_NAME)
            with open(p, "wb") as f:
                f.write(b"x" * 100)
            path, size = engine.find_fixer(td)
            self.assertEqual(path, p)
            self.assertEqual(size, 100)

    def test_absent(self):
        with tempfile.TemporaryDirectory() as td:
            self.assertEqual(engine.find_fixer(td), ("", 0))


class TestEngineLog(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.out = self.root / "guard_runtime" / "out"
        self.out.mkdir(parents=True)
        self.run_log = self.out / "managed_guard.log"
        self.start_log = self.root / "engine.log"
        self.enterContext(mock.patch.object(engine, "DATA_ROOT", str(self.root)))
        self.enterContext(mock.patch.object(engine, "GUARD_SRC_CANDIDATES", []))

    def test_skips_empty_startup_log(self):
        self.run_log.write_text("managed control ready", encoding="utf-8")
        self.start_log.touch()
        self.assertEqual(engine.engine_log_path(), str(self.run_log))

    def test_shows_newer_startup_failure(self):
        self.run_log.write_text("previous run", encoding="utf-8")
        self.start_log.write_text("failed to import dependency", encoding="utf-8")
        os.utime(self.run_log, (1000, 1000))
        os.utime(self.start_log, (2000, 2000))
        self.assertEqual(engine.engine_log_path(), str(self.start_log))

    def test_legacy_log_and_no_available_log(self):
        self.start_log.touch()
        self.run_log.mkdir()
        self.assertEqual(engine.engine_log_path(), "")
        legacy = self.out / "guard_uni.log"
        legacy.write_text("legacy log", encoding="utf-8")
        self.assertEqual(engine.engine_log_path(), str(legacy))

    def test_startup_keeps_managed_log_history(self):
        self.run_log.write_text("previous run", encoding="utf-8")
        guard = self.out.parent / "guard_uni.py"
        guard.touch()
        dict_dir = self.root / "engine_dict"
        dict_dir.mkdir()
        with mock.patch.object(engine, "engine_running", return_value=False), \
             mock.patch.object(engine, "guard_locks_alive", return_value=False), \
             mock.patch.object(engine, "_STARTED_GUARD", None), \
             mock.patch.object(engine, "_STOPPED_AT", 0), \
             mock.patch.object(engine.subprocess, "Popen") as spawn:
            ok, path = engine.start_engine(str(guard), str(dict_dir))
            self.assertEqual(spawn.call_args.kwargs["stdout"].name, str(self.start_log))
        self.assertTrue(ok)
        self.assertEqual(path, str(self.start_log))
        self.assertEqual(self.run_log.read_text(encoding="utf-8"), "previous run")


class TestStartEngineGuards(unittest.TestCase):
    def test_missing_guard_rejected(self):
        ok, msg = engine.start_engine("Z:/nope.py", "Z:/nodict")
        self.assertFalse(ok)
        self.assertIn("引擎不存在", msg)

    def test_missing_dict_dir_rejected(self):
        with tempfile.TemporaryDirectory() as td:
            p = os.path.join(td, "g.py")
            with open(p, "w", encoding="utf-8") as f:
                f.write("")
            ok, msg = engine.start_engine(p, os.path.join(td, "nodict"))
            self.assertFalse(ok)
            self.assertIn("词典目录不存在", msg)


class TestBuildEngineCommand(unittest.TestCase):
    def test_shape(self):
        cmd = engine.build_engine_command("g.py", "d", hold_seconds=30)
        self.assertEqual(cmd[1], "g.py")
        self.assertEqual(cmd[2], "apply")
        self.assertEqual(cmd[3], "30")


class TestPrepareDict(unittest.TestCase):
    def test_publishes_dictionary_to_the_active_config(self):
        with tempfile.TemporaryDirectory() as td:
            with mock.patch.object(engine, "ENGINE_DICT_DIR", td):
                res = engine.prepare_dict(
                    {"Blur": "模糊", "Amount": "数量"},
                )
                self.assertEqual(res.entries, 2)
                self.assertEqual(res.dropped, 0)
                self.assertEqual(engine.check().engine_dict_entries, 2)


class TestCheck(unittest.TestCase):
    def test_check_does_not_raise_with_bad_root(self):
        st = engine.check("Z:/nope", "2026")
        self.assertFalse(st.fixer_installed)
        self.assertTrue(st.fixer_needed)
