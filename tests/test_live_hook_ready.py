# -*- coding: utf-8 -*-
"""DisplayHook 模块晚 ready 握手回归（fake frida，不连 AE）。"""
import sys
import threading
import types
import unittest
from unittest import mock

sys.path.insert(0, __import__("os").path.dirname(
    __import__("os").path.dirname(__import__("os").path.abspath(__file__))))

from core.live_hook import BuildMismatch, DisplayHook, TitleHostNotReady, _title_owner_for_host


class _Exports:
    def __init__(self):
        self.pause_requests = []
        self.registry_updates = []

    def setpaused(self, b):
        self.pause_requests.append(b)
        return 1

    def revert(self):
        return 0

    def stats(self):
        return {}

    def setreal(self, r, title_names=None):
        self.registry_updates.append((r, title_names))
        return bool(r)

    def invalidate(self):
        return 0


class _Script:
    def __init__(self, ready=True, delay=0.05, error_code=None):
        self.ready = ready
        self.delay = delay
        self.cb = None
        self.exports_sync = _Exports()
        self.unloaded = False
        self.error_code = error_code

    def on(self, event, cb):
        self.cb = cb

    def load(self):
        if not self.ready:
            payload = {"k": "err", "msg": "not ready"}
            if self.error_code:
                payload["code"] = self.error_code
            self.cb({"type": "send", "payload": payload}, None)
            return

        def fire():
            import time
            time.sleep(self.delay)
            self.cb({"type": "send", "payload": {"k": "ready"}}, None)

        threading.Thread(target=fire, daemon=True).start()

    def unload(self):
        self.unloaded = True


class _Session:
    def __init__(self, script):
        self.script = script
        self.detached = False

    def create_script(self, src):
        return self.script

    def detach(self):
        self.detached = True


class ReadyHandshakeTest(unittest.TestCase):
    def setUp(self):
        patcher = mock.patch("core.live_hook._title_owner_for_host",
                             return_value=({"table": 1}, {"A"}, {"effect-a": "A"}))
        self.resolve = patcher.start()
        self.addCleanup(patcher.stop)
        window = mock.patch("core.live_hook.main_window", return_value=0x101)
        window.start()
        self.addCleanup(window.stop)

    def _run(self, script, **kwargs):
        sess = _Session(script)
        mod = types.SimpleNamespace(attach=lambda pid: sess)
        hook = DisplayHook()
        hook.READY_TIMEOUT = 0.2
        with mock.patch.dict(sys.modules, {"frida": mod}):
            ok = hook.ensure(1234, {"A": "甲"}, {"A"}, **kwargs)
        return hook, ok, sess

    def test_delayed_ready_retries_and_succeeds(self):
        hook, ok, sess = self._run(_Script(ready=True, delay=0.08))
        try:
            self.assertTrue(ok)
            self.assertTrue(hook.running())
        finally:
            hook.stop()

    def test_missing_ready_fails_and_detaches(self):
        hook, ok, sess = self._run(_Script(ready=False))
        self.assertFalse(ok)
        self.assertFalse(hook.running())
        self.assertTrue(sess.detached)
        self.assertIn("not ready", hook.last_error)
        self.assertEqual(hook.last_error_code, "title-host-not-ready")

    def test_discovered_layout_mismatch_and_registry_wait_have_different_codes(self):
        for failure, code in (
            (BuildMismatch("changed title layout"), "title-layout-unsupported"),
            (TitleHostNotReady("initial registry empty"), "title-host-not-ready"),
        ):
            with self.subTest(code=code):
                self.resolve.side_effect = failure
                hook, ok, sess = self._run(_Script())
                self.assertFalse(ok)
                self.assertEqual(hook.last_error_code, code)
                self.assertEqual(hook.last_error, str(failure))
                self.assertIsNone(sess.script.cb)

    def test_live_layout_mismatch_unloads_and_keeps_typed_rejection(self):
        hook, ok, sess = self._run(_Script(ready=False, error_code="title-layout-unsupported"))
        self.assertFalse(ok)
        self.assertTrue(sess.script.unloaded)
        self.assertTrue(sess.detached)
        self.assertEqual(hook.last_error_code, "title-layout-unsupported")

    def test_start_paused_never_enables_writes_before_explicit_resume(self):
        hook, ok, sess = self._run(_Script(), start_paused=True)
        try:
            self.assertTrue(ok)
            self.assertTrue(hook.paused())
            self.assertEqual(sess.script.exports_sync.pause_requests, [])
            self.assertTrue(hook.resume())
            self.assertEqual(sess.script.exports_sync.pause_requests, [False])
        finally:
            hook.stop()

    def test_real_names_updates_both_registry_indexes_and_reports_rejection(self):
        hook, ok, sess = self._run(_Script())
        try:
            self.assertTrue(ok)
            self.assertTrue(hook.set_real_names({"New"}, {"effect-b": "New"}))
            self.assertFalse(hook.set_real_names(set(), {}))
            self.assertEqual(sess.script.exports_sync.registry_updates,
                             [({"New": 1}, {"effect-b": "New"}), ({}, {})])
        finally:
            hook.stop()

    def test_missing_ready_then_same_hook_retry_succeeds(self):
        """第一次模块未 ready 失败后，同一 DisplayHook 下一次 ensure 必须能挂上。"""
        hook, ok, sess = self._run(_Script(ready=False))
        self.assertFalse(ok)
        sess2 = _Session(_Script(ready=True, delay=0.02))
        mod = types.SimpleNamespace(attach=lambda pid: sess2)
        with mock.patch.dict(sys.modules, {"frida": mod}):
            ok2 = hook.ensure(1234, {"A": "甲"}, {"A"}, 0)
        try:
            self.assertTrue(ok2, hook.last_error)
            self.assertTrue(hook.running())
        finally:
            hook.stop()


class TitleHostPreparationTest(unittest.TestCase):
    def test_registry_startup_and_module_layout_are_resolved_independently(self):
        fake = mock.MagicMock()
        fake.__enter__.return_value = fake
        fake.modules.return_value = [{"name": "AfterFXLib.dll", "path": "ae-lib"}]
        with (mock.patch("core.live_hook.Process", return_value=fake),
              mock.patch("core.live_hook.Registry") as registry,
              mock.patch("core.live_hook.effect_title_owner_profile") as profile):
            with self.assertRaises(TitleHostNotReady):
                _title_owner_for_host(1234, (), None)
            registry.assert_not_called()

            fake.modules.return_value.append({"name": "TDB.dll", "path": "ae-tdb"})
            catalog = registry.return_value
            catalog.records.side_effect = RuntimeError("directory hasn't initialized")
            with self.assertRaisesRegex(TitleHostNotReady, "hasn't initialized"):
                _title_owner_for_host(1234, (), None)

            catalog.records.side_effect = None
            catalog.records.return_value = [
                {"matchName": "one", "displayName": " Original "},
                {"matchName": "collision", "displayName": "Shared"},
                {"matchName": "collision", "displayName": "Other"},
            ]
            profile.return_value = {"table": 42}
            self.assertEqual(_title_owner_for_host(1234, (), None),
                             ({"table": 42}, {"Original", "Shared", "Other"}, {"one": "Original"}))
            profile.assert_called_once_with("ae-lib", tdb_path="ae-tdb")


if __name__ == "__main__":
    unittest.main(verbosity=2)
