# -*- coding: utf-8 -*-
"""参数/下拉引擎启动恢复与 stale lock 的最小回归。"""
import json
import os
from pathlib import Path
import tempfile
import time
import types
import unittest
from unittest import mock

import app.backend as backend_mod
from core import engine as engine_mod


class GuardLockTest(unittest.TestCase):
    def test_stale_lock_pid_alive_only_with_stale_ok(self):
        with tempfile.TemporaryDirectory(prefix="aeloc_guard_lock_") as d:
            p = os.path.join(d, "guard.lock")
            with open(p, "w") as f:
                f.write("12345")
            old = time.time() - 3600
            os.utime(p, (old, old))
            with mock.patch.object(engine_mod, "guard_lock_path", return_value=p), \
                 mock.patch.object(engine_mod, "pid_alive", return_value=True), \
                 mock.patch.object(engine_mod, "pid_is_guard", return_value=True):
                self.assertEqual(engine_mod.read_guard_lock(), 0)
                self.assertEqual(engine_mod.read_guard_lock(stale_ok=True), 12345)

    def test_lock_pid_any_detects_elevated_guard_without_cim(self):
        with tempfile.TemporaryDirectory(prefix="aeloc_guard_lock2_") as d:
            p = os.path.join(d, "guard.lock")
            with open(p, "w") as f:
                f.write("98765")
            with mock.patch.object(engine_mod, "guard_lock_path", return_value=p), \
                 mock.patch.object(engine_mod, "pid_alive", return_value=True):
                self.assertEqual(engine_mod.read_guard_lock_pid_any(), 98765)
            with mock.patch.object(engine_mod, "guard_lock_path", return_value=p), \
                 mock.patch.object(engine_mod, "pid_alive", return_value=False):
                self.assertEqual(engine_mod.read_guard_lock_pid_any(), 0)

    def test_pid_identity_failure_is_not_guard(self):
        with mock.patch.object(engine_mod.subprocess, "run",
                               side_effect=RuntimeError("CIM denied")):
            self.assertFalse(engine_mod.pid_is_guard(12345))


class GuardStopTest(unittest.TestCase):
    def setUp(self):
        self.root = self.enterContext(tempfile.TemporaryDirectory())
        self.enterContext(mock.patch.dict(os.environ, AELOC_DATA_ROOT=self.root))
        self.enterContext(mock.patch.object(engine_mod, "ENGINE_DICT_DIR", self.root))
        self.enterContext(mock.patch.object(engine_mod, "_STARTED_GUARD", None))
        self.enterContext(mock.patch.object(engine_mod, "read_guard_lock_pid_any", return_value=0))
        self.unrelated = self.enterContext(mock.patch.object(engine_mod, "guards_alive", return_value=True))
        self.stopped = self.enterContext(mock.patch.object(engine_mod, "mark_stopped"))
        self.receipt = {"protocol": "aeloc-managed-guard/1", "runtime_pid": 42,
                        "runtime_ctime": 70, "state": "control-acked"}
        self.enterContext(mock.patch.object(engine_mod, "control_status", return_value=self.receipt))
        self.enterContext(mock.patch.object(engine_mod, "_proc_creation_time", return_value=70))
        self.live = True
        self.enterContext(mock.patch.object(engine_mod, "pid_alive", side_effect=lambda pid: self.live))

    def test_stop_waits_for_owned_guard_process_even_after_its_lock_is_removed(self):
        def finish(_):
            self.assertTrue(os.path.isfile(os.path.join(self.root, engine_mod.STOP_FLAG)))
            self.receipt["state"] = "stopped"
            self.live = False

        with mock.patch.object(engine_mod.time, "sleep", side_effect=finish):
            self.assertTrue(engine_mod.stop_engine()[0])
        self.unrelated.assert_not_called()
        self.stopped.assert_called_once_with()

    def test_exit_is_unconfirmed_if_the_guard_dies_without_restoration_receipt(self):
        with mock.patch.object(engine_mod.time, "sleep", side_effect=lambda _: setattr(self, "live", False)):
            ok, message = engine_mod.stop_engine()
        self.assertFalse(ok)
        self.assertIn("原文", message)
        self.stopped.assert_not_called()

    def test_a_stopped_rust_receipt_still_requires_title_confirmation(self):
        self.live = False
        self.receipt.update(backend="rust", state="stopped", title_restore_unknown=True)
        self.assertFalse(engine_mod.stop_engine()[0])
        self.stopped.assert_not_called()

    def test_backend_swap_requires_rust_to_restore_its_live_ae_session(self):
        self.receipt.update(backend="rust", native_recovery_host={
            "pid": 30, "ctime": 70, "image": r"C:\Program Files\Adobe\AfterFX.exe"})
        with mock.patch.object(engine_mod, "_pid_liveness", return_value=True):
            self.assertTrue(engine_mod.rust_recovery_pending(self.receipt))
            self.receipt["state"] = "stopped"
            self.assertFalse(engine_mod.rust_recovery_pending(self.receipt))
            self.receipt["title_restore_unknown"] = True
            self.assertTrue(engine_mod.rust_recovery_pending(self.receipt))
        with mock.patch.object(engine_mod, "_pid_liveness", return_value=False):
            self.assertFalse(engine_mod.rust_recovery_pending(self.receipt))

    def test_retry_requires_restoration_even_after_the_guard_has_died(self):
        self.receipt.update(state="stopping", effect_restore_pending=True, popup_restore_unknown=True)
        with mock.patch.object(engine_mod.time, "sleep", side_effect=lambda _: setattr(self, "live", False)):
            failure = engine_mod.stop_engine()
        self.assertFalse(failure[0])
        self.assertEqual(engine_mod.stop_engine(), failure)

        self.receipt.update(state="stopped", popup_restore_unknown=False)
        self.assertEqual(engine_mod.stop_engine(), failure)
        self.stopped.assert_not_called()

        self.receipt["effect_restore_pending"] = False
        self.assertTrue(engine_mod.stop_engine()[0])
        self.stopped.assert_called_once_with()

    def test_receipt_first_seen_after_guard_exit_still_requires_restoration(self):
        self.live = False
        with mock.patch.object(engine_mod, "control_status", side_effect=[{}, self.receipt]):
            self.assertFalse(engine_mod.stop_engine()[0])
        self.stopped.assert_not_called()

    def test_incomplete_receipt_only_clears_after_verified_host_exit_or_pid_reuse(self):
        self.live = False
        self.receipt.update(state="stopping", effect_restore_pending=True,
                            host={"pid": 815, "ctime": 950, "image": r"C:\AE\AfterFX.exe"})
        for created, alive, success in ((950, True, False), (0, None, False),
                                        (0, False, True), (1510, True, True)):
            with self.subTest(created=created, alive=alive):
                with mock.patch.object(engine_mod, "_proc_creation_time", return_value=created), \
                        mock.patch.object(engine_mod, "_pid_liveness", return_value=alive):
                    self.assertEqual(engine_mod.stop_engine()[0], success)
        self.assertEqual(self.stopped.call_count, 2)

    def test_legacy_receipt_without_host_identity_remains_unconfirmed(self):
        self.live = False
        self.receipt.update(state="stopping", host={"pid": 815, "image": r"C:\AE\AfterFX.exe"})
        with mock.patch.object(engine_mod, "_pid_liveness", return_value=False) as host_probe:
            self.assertFalse(engine_mod.stop_engine()[0])
        host_probe.assert_not_called()

    def test_idle_stop_without_a_receipt_succeeds(self):
        self.live = False
        self.receipt.clear()
        self.assertTrue(engine_mod.stop_engine()[0])
        self.stopped.assert_called_once_with()


class AutoEngineRestoreTest(unittest.TestCase):
    def setUp(self):
        from PySide6.QtGui import QGuiApplication

        self.app = QGuiApplication.instance() or QGuiApplication([])
        self.tmp = tempfile.mkdtemp(prefix="aeloc_engine_restore_")
        self.old_root = backend_mod.DATA_ROOT
        self.old_default = backend_mod._DEFAULT_DATA_ROOT
        backend_mod.DATA_ROOT = self.tmp
        self.old_eng_root = engine_mod.DATA_ROOT
        self.old_eng_dict = engine_mod.ENGINE_DICT_DIR
        engine_mod.DATA_ROOT = self.tmp
        engine_mod.ENGINE_DICT_DIR = os.path.join(self.tmp, "engine_dict")
        self.old_env = os.environ.get("AELOC_DATA_ROOT")
        # ★ 构造 AppBackend 前必须保留沙盒 env：backend 的旧自动适配 timer
        #   只看 AELOC_DATA_ROOT，不看 _DEFAULT；构造完成后再移除 env，
        #   以便本类直接测试 _auto_restore_engine_async。
        os.environ["AELOC_DATA_ROOT"] = self.tmp
        # 隔离外部 guard/engine 探测；只 mock 边界，不 mock auto_restore/startEngine。
        self._check_patch = mock.patch.object(
            engine_mod, "check", return_value=engine_mod.EngineStatus())
        self._check_patch.start()
        self.addCleanup(self._check_patch.stop)
        self.b = backend_mod.AppBackend()
        os.environ.pop("AELOC_DATA_ROOT", None)
        # 构造时用旧 default 防止常驻 timer 启动；构造后再放开 auto_restore 闸。
        backend_mod._DEFAULT_DATA_ROOT = self.tmp
        # 这是放开既有 _live_auto_allowed 测试权限，不是 fork 测试算法。
        self.b._live_auto_allowed = lambda: True

    def tearDown(self):
        backend_mod.DATA_ROOT = self.old_root
        backend_mod._DEFAULT_DATA_ROOT = self.old_default
        engine_mod.DATA_ROOT = self.old_eng_root
        engine_mod.ENGINE_DICT_DIR = self.old_eng_dict
        if self.old_env is None:
            os.environ.pop("AELOC_DATA_ROOT", None)
        else:
            os.environ["AELOC_DATA_ROOT"] = self.old_env
        import shutil
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _inv(self):
        from core.inventory import CH_PARAM, Inventory, PluginGroup
        from core.pipl import PluginInfo

        effect = PluginInfo("test.aex", "test.aex", match_name="Test Effect")
        self.b._inv = Inventory(groups=[PluginGroup("test", "Test", files=[effect],
                                                   selected=True, channels=(CH_PARAM,))])

    def test_auto_restore_starts_when_param_intent_and_dead_guard(self):
        self._inv()
        self.b._engineAutoTried = False
        self.b._engineBusy = False
        started = []
        with mock.patch.object(engine_mod, "engine_running", return_value=False), \
             mock.patch.object(engine_mod, "read_guard_lock", return_value=0), \
             mock.patch.object(engine_mod, "find_guard", return_value=("g", "")), \
             mock.patch.object(self.b, "startEngine",
                               side_effect=lambda: (started.append(1),
                                                    setattr(self.b, "_engineBusy", True))):
            self.b._auto_restore_engine_async()
        self.assertEqual(started, [1])
        self.assertTrue(self.b._engineAutoTried)

    def test_auto_restore_gated_off_does_not_touch_guard_or_start(self):
        self._inv()
        self.b._live_auto_allowed = lambda: False
        with mock.patch.object(engine_mod, "engine_running") as er, \
             mock.patch.object(engine_mod, "read_guard_lock") as rl, \
             mock.patch.object(self.b, "startEngine") as st:
            self.b._auto_restore_engine_async()
        self.assertFalse(er.called)
        self.assertFalse(rl.called)
        self.assertFalse(st.called)

    def test_auto_restore_respects_explicit_stop(self):
        self._inv()
        self.b._engine_intent_set(False)
        with mock.patch.object(self.b, "startEngine") as st:
            self.b._auto_restore_engine_async()
        self.assertFalse(st.called)

    def test_new_adaptation_restarts_only_outdated_managed_engine(self):
        self._inv()
        with mock.patch.object(engine_mod, "engine_running", return_value=True), \
                mock.patch.object(engine_mod, "find_guard", return_value=("g", "")), \
                mock.patch("core.guardruntime.managed_code_outdated", side_effect=[False, True, True]), \
                mock.patch.object(self.b, "_send_language_control") as control, \
                mock.patch.object(self.b, "_stop_engine") as stop, \
                mock.patch.object(self.b, "startEngine") as start:
            self.b._auto_restore_engine_async(refresh_runtime=True)
            self.assertEqual(control.call_count, 1)
            start.assert_not_called()
            stop.assert_not_called()
            self.b._auto_restore_engine_async(refresh_runtime=True)
            self.assertEqual(control.call_count, 1)
            stop.assert_called_once()
            start.assert_not_called()
            stop.call_args.kwargs["on_finished"](False)
            start.assert_not_called()
            self.b._auto_restore_engine_async(refresh_runtime=True)
            stop.call_args.kwargs["on_finished"](True)
            start.assert_called_once()

    def test_engine_running_requires_confirmed_guard(self):
        old = engine_mod._STOPPED_AT
        engine_mod._STOPPED_AT = 0.0
        try:
            with mock.patch.object(engine_mod, "guard_confirmed", return_value=False):
                self.assertFalse(engine_mod.engine_running())
            with mock.patch.object(engine_mod, "guard_confirmed", return_value=True):
                self.assertTrue(engine_mod.engine_running())
        finally:
            engine_mod._STOPPED_AT = old

    def test_start_engine_failure_clears_busy_and_allows_retry(self):
        self._inv()
        self.b._store.resolve = lambda: {"X": types.SimpleNamespace(zh="甲")}
        captured = {}

        def fake_run(fn, on_done, *a, **k):
            captured["fail"] = k.get("_on_fail")
            captured["done"] = on_done

        self.b._run = fake_run
        self.b._engineBusy = False
        with mock.patch.object(engine_mod, "find_guard", return_value=("g", "")):
            self.b.startEngine()
        self.assertTrue(self.b._engineBusy)
        captured["fail"]("prepare_dict boom")
        self.assertFalse(self.b._engineBusy)
        self.assertFalse(self.b._engineAutoTried)

    def test_enabling_auto_translation_after_clear_starts_with_zero_translations(self):
        self._inv()
        self.b._store.include_packaged_effect_names = False
        self.b._store.scoped_popup_overrides = {}
        self.b._engine_intent_set(False)
        self.b._run = lambda work, done, **_options: done(work())
        with mock.patch.object(engine_mod, "find_guard", return_value=("guard", "")), \
                mock.patch.object(engine_mod, "engine_running", return_value=False), \
                mock.patch.object(engine_mod, "read_guard_lock", return_value=0), \
                mock.patch.object(engine_mod, "read_legacy_guard_lock_pid_any", return_value=0), \
                mock.patch.object(engine_mod, "start_engine", return_value=(True, "")) as start, \
                mock.patch.object(self.b, "_send_language_control"):
            self.b.setAutoTranslateNewEffects(True)
        start.assert_called_once()
        self.assertIs(start.call_args.kwargs["fallback_terms"], False)
        self.assertTrue(self.b.autoTranslateNewEffects)
        self.assertTrue(self.b._engine_intent_allowed())
        self.assertFalse(self.b._engineBusy)
        self.assertEqual(self.b.engineDictEntries, 0)
        payload = Path(engine_mod.ENGINE_DICT_DIR) / "extra_overrides.json"
        self.assertEqual(json.loads(payload.read_bytes()), {"\x1fscoped_popup_in_payload": True})
        self.assertFalse(Path(engine_mod.ENGINE_DICT_DIR, "term_fix.dat").exists())

    def test_enabling_auto_translation_waits_until_plugins_are_checked(self):
        from core.inventory import CH_ENUM, CH_PARAM, Inventory, PluginGroup
        from core.pipl import PluginInfo

        selected = PluginInfo("fx.aex", "fx.aex", match_name="Test Effect")
        group = PluginGroup("fx", "FX", files=[selected], channels=())
        self.b._inv = inv = Inventory(groups=[group])
        self.b._store.upsert_user("Example", "示例")
        self.b._restore_plugin_selection(inv)
        self.b._langWant = True
        self.b._apply_lang_intent()
        self.assertEqual(group.channels, (CH_PARAM, CH_ENUM))

        with mock.patch.object(self.b, "_auto_restore_engine_async") as restore:
            self.b.setAutoTranslateNewEffects(True)
            self.b._poll_auto_translation([])
        self.assertTrue(self.b.autoTranslateNewEffects)
        self.assertIn("勾选", self.b.autoTranslationStatus)
        self.assertEqual(inv.selected(), [])
        restore.assert_not_called()

        group.selected = True
        self.b._saveSelectionNow()
        group.selected = False
        self.b._restore_plugin_selection(inv)
        self.assertEqual(inv.selected(), [group])
        self.assertIsNone(self.b._effect_scope(CH_PARAM))
        self.assertEqual(self.b._effect_scope(CH_PARAM, selected_only=True), {"Test Effect"})
        self.assertFalse(self.b._effect_in_scope("Unlisted Effect", CH_PARAM, selected_only=True))

    def test_refresh_engine_updates_workbench_status(self):
        with mock.patch.object(engine_mod, "control_status", return_value={}), \
             mock.patch.object(engine_mod, "profile_runtime_confirmed", return_value=False):
            for running, summary in ((False, "引擎未运行"),
                                     (True, "已检测引擎，当前配置未确认"),
                                     (False, "引擎未运行")):
                with mock.patch.object(engine_mod, "check",
                                       return_value=engine_mod.EngineStatus(running=running)):
                    self.b.refreshEngine()
                view = self.b.engineSessionView
                self.assertEqual(view["running"], running)
                self.assertEqual(view["summary"], summary)

    def test_auto_restore_skips_effect_only(self):
        from core.inventory import CH_EFFECT

        class _G:
            selected = True
            channels = {CH_EFFECT}

        class _Inv:
            groups = [_G()]

            def selected(self):
                return self.groups

        self.b._inv = _Inv()
        with mock.patch.object(self.b, "startEngine") as st:
            self.b._auto_restore_engine_async()
        self.assertFalse(st.called)


if __name__ == "__main__":
    unittest.main(verbosity=2)
