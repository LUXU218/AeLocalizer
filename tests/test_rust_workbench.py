import concurrent.futures
import json
import os
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

from app.engine_session import LanguageCommand, background_ready, host_identity
from core import _rust_core, settings


class RustWorkbenchTests(unittest.TestCase):
    def test_jsx_reader_waits_for_complete_utf8_and_honors_cancellation(self):
        from core.paramnative import _wait_jsx_reply

        for backend in ("python", "rust"):
            with self.subTest(backend=backend), tempfile.TemporaryDirectory() as directory, patch.dict(
                    os.environ, AELOC_ENGINE_BACKEND=backend):
                path = Path(directory, "result.json")
                path.write_bytes(b'{"unfinished":')
                self.assertIsNone(_wait_jsx_reply(path, 0.02, 0.005))
                with self.assertRaisesRegex(RuntimeError, "读取已取消"):
                    _wait_jsx_reply(path, 2, 0.005, lambda: True)
                reply = {"requestId": "job-1", "label": "柔和度", "large": 2**100}
                writer = threading.Timer(0.03, path.write_text, (json.dumps(reply),), {"encoding":"utf-8-sig"})
                writer.start()
                try:
                    self.assertEqual(_wait_jsx_reply(path, 2, 0.005), reply)
                finally:
                    writer.join()

    def test_receipt_and_background_require_the_same_host_channels_and_generation(self):
        host = {"pid": 11, "ctime": 31, "image": "C:/QA/AfterFX.exe"}
        command = LanguageCommand(host_identity(host), "off", 12, True)
        applied = dict(mode="on", ack_gen=12, gen=12, applied_gen=12, language_ready=True,
                       host=host, channels={"title": True, "language": False})
        samples = [
            (applied, "applied"),
            (dict(applied, applied_gen=11), "acknowledged"),
            (dict(applied, language_ready=False), "acknowledged"),
            (dict(applied, host=dict(host, ctime=32)), "waiting-receipt"),
            (dict(applied, channels={"title": False, "language": True}), "waiting-receipt"),
            (dict(applied, ack_gen=11), "waiting-receipt"),
        ]
        for backend in ("python", "rust"):
            with patch.dict(os.environ, AELOC_ENGINE_BACKEND=backend):
                for receipt, expected in samples:
                    with self.subTest(backend=backend, receipt=receipt):
                        self.assertEqual(command.phase(receipt), expected)
                        self.assertEqual(
                            background_ready(receipt, confirmed=True, engine_enabled=True,
                                             effects_controller=False, language_requested=True,
                                             language_configured=True, language_command=command),
                            expected == "applied",
                        )

    def test_native_settings_preserve_legacy_values_and_replace_exact_snapshot(self):
        with tempfile.TemporaryDirectory() as folder, patch.dict(os.environ, AELOC_ENGINE_BACKEND="rust"):
            file = Path(settings.settings_path(folder))
            original = {"previous": 2**120, "壁纸": {"目录": ["一", "二"]}}
            file.write_text(json.dumps(original, ensure_ascii=False), encoding="utf-8")
            snapshot = _rust_core.settings_snapshot(folder)
            self.assertEqual(settings.load(folder), original)
            self.assertTrue(settings.put(folder, "selected", False))
            self.assertFalse(_rust_core.settings_replace(folder, b"{}", True, snapshot))
            self.assertEqual(settings.load(folder), {**original, "selected": False})
            self.assertTrue(settings.save(folder, {"version": "2025"}))
            self.assertEqual(settings.load(folder), {"version": "2025"})
            self.assertFalse(settings.save(folder, {"broken": object()}))
            self.assertEqual(settings.load(folder), {"version": "2025"})
            file.write_bytes(b"{broken")
            self.assertEqual(settings.load(folder), {})
            self.assertTrue(settings.put(folder, "language", True))
            self.assertEqual(settings.load(folder), {"language": True})

    def test_native_concurrent_setting_updates_keep_each_key(self):
        with tempfile.TemporaryDirectory() as folder, patch.dict(os.environ, AELOC_ENGINE_BACKEND="rust"):
            with concurrent.futures.ThreadPoolExecutor(max_workers=8) as workers:
                self.assertTrue(all(workers.map(lambda i: settings.put(folder, str(i), i), range(20))))
            self.assertEqual(settings.load(folder), {str(i): i for i in range(20)})
