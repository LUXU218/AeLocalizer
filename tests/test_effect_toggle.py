# -*- coding: utf-8 -*-
"""效果名通道开关竞态回归（2026-11-09）。

覆盖父代理要求的确定性场景：
  · 旧的 OFF pause 阻塞时，新 ON 必须最终赢（最后意图）；
  · 10 个完整 OFF→ON 循环，每一轮都恢复/暂停；
  · 快速重复 OFF 只允许一个收尾线程（旧版每个 400ms 拍起一个）；
  · 阻塞 RPC 期间，UI 线程读 running()/paused()/pid() 必须 <50ms；
  · _effWant 从未点过（None）时仍按 channelState 自动判断。

全部只使用 fake hook / fake exports_sync，不启动 AE、不读写真实数据。
"""
import os
import sys
import tempfile
import threading
import time
import types
import unittest
from unittest import mock
from pathlib import Path

os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

try:
    from PySide6.QtCore import QCoreApplication, QEventLoop, QTimer
    from PySide6.QtGui import QGuiApplication

    _app = QGuiApplication.instance() or QGuiApplication([])
    HAS_QT = True
except Exception:  # pragma: no cover
    HAS_QT = False


HOST = {"pid": 4242, "ctime": 10, "image": "afterfx.exe"}
SESSION = (4242, 10, "afterfx.exe")


class FakeHook:
    """可阻塞的 DisplayHook 替身；不碰 frida，不碰 AE。"""

    def __init__(self):
        self._lock = threading.Lock()
        self._paused = False
        self._running = True
        self._pid = 4242
        self.pause_entered = threading.Event()
        self.pause_release = threading.Event()
        self.block_pause = False
        self.calls = []
        self.restored_host = HOST
        self.off_host = HOST
        self.last_error = ""
        self.last_error_code = ""

    # 与 DisplayHook 相同的非阻塞状态接口
    def running(self):
        return self._running

    def paused(self):
        with self._lock:
            return self._paused

    def pid(self):
        return self._pid

    def panes(self):
        return 0

    def pause(self):
        with self._lock:
            self.calls.append("pause:start")
        if self.block_pause:
            self.pause_entered.set()
            self.pause_release.wait(5.0)
        with self._lock:
            self._paused = True
            self.calls.append("pause:done")
        return True

    def restore_titles(self, gen=None, *, host=None):
        return self.pause()

    def resume(self, gen=None):
        with self._lock:
            self._paused = False
            self.calls.append("resume")
        return True

    def stats(self):
        with self._lock:
            self.calls.append("stats")
        return {}

    def set_real_names(self, names, title_names=None):
        with self._lock:
            self.calls.append(("setreal", frozenset(names), title_names))
        return True

    def ensure(self, pid, mapping, names, **kwargs):
        self.calls.append(("ensure", pid, mapping))
        self._running = True
        self._paused = True
        return True

    def stop(self):
        with self._lock:
            self._paused = False
            self.calls.append("stop")


class FakeExports:
    """模拟 frida exports_sync：setpaused(True) 阻塞在 Event 上。"""

    def __init__(self):
        self.entered = threading.Event()
        self.release = threading.Event()
        self.setpaused_calls = []

    def setpaused(self, value):
        self.setpaused_calls.append(bool(value))
        if value:
            self.entered.set()
            self.release.wait(5.0)
        return 2

    def setwant(self, value):
        return bool(value)

    def stats(self):
        return {"calls": 0}

    def unload(self):
        return None


@unittest.skipUnless(HAS_QT, "PySide6 不可用")
class TestEffectToggleRace(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        import app.backend as backend_mod

        cls._tmpdir = tempfile.mkdtemp(prefix="aeloc_test_effect_toggle_")
        cls._old_root = backend_mod.DATA_ROOT
        backend_mod.DATA_ROOT = cls._tmpdir
        cls.bm = backend_mod
        cls.b = backend_mod.AppBackend()

    @classmethod
    def tearDownClass(cls):
        try:
            cls.b._liveHook = None
        except Exception:
            pass
        cls.bm.DATA_ROOT = cls._old_root
        import shutil

        shutil.rmtree(cls._tmpdir, ignore_errors=True)

    def setUp(self):
        self.b = self.__class__.b
        self.enterContext(mock.patch.object(self.b, "_effect_scope", return_value=None))
        self.b._liveHook = None
        self.b._liveHookStopped = False
        self.b._liveHookStopBusy = False
        self.b._liveHookResumedGen = None
        self.b._liveHookSession = None
        self.b._liveRegistrySig = None
        self.b._liveRegistryCache = None
        self.b._liveSessionEpoch = 0
        self.b._liveFirstRefreshGen = None
        self.b._liveHookStopped = False
        self.b._liveHookAt = 0.0
        self.b._effWant = None
        self.b._effGen = 0
        self.b._engineSession.effect_receipt = None
        self.b._engineSession.effect_unsupported = None
        self.b._liveLegacyRestoredHost = None
        self.b._liveHookRevision = None
        self.b._liveHookScope = None
        self.b._effectWritesSuspended = False
        self.enterContext(mock.patch.object(self.b, "_live_host", return_value=HOST))
        self.enterContext(mock.patch.object(self.b, "_live_mapping", return_value={"Glow": "发光"}))
        self.enterContext(mock.patch.object(self.b, "_live_registry", return_value=(frozenset({"Glow"}), {"first": "Glow"})))
        self.enterContext(mock.patch.object(self.b, "_live_win32_redraw", return_value=1))
        self.enterContext(mock.patch.object(self.b, "_restore_stopped_effect_names", return_value=(True, "")))
        self.enterContext(mock.patch.object(self.bm.engine, "engine_running", return_value=True))
        self.enterContext(mock.patch.object(self.bm.engine, "control_status", return_value={"host": HOST}))

    def tearDown(self):
        self._wait(lambda: not getattr(self.b, "_liveHookStopBusy", False), 2.0)
        self.b._liveHook = None

    def _wait(self, predicate, timeout=3.0):
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            if predicate():
                return True
            time.sleep(0.005)
        return predicate()

    def _install_fake(self, fake):
        self.b._liveHook = fake
        if fake.running():
            self.b._liveHookSession = SESSION
            self.b._liveHookRevision = self.b._store.revision
        self.b._liveHookAt = 0.0
        self.b._liveHookStopped = False
        self.b._liveHookStopBusy = False
        self.b._liveHookResumedGen = None

    def test_run_from_python_background_delivers_on_main_thread(self):
        """真实 Qt 主循环：Python 背景线程 _run 的 done 必须在 owner 线程。"""
        from PySide6.QtCore import QEventLoop, QThread, QTimer

        seen = {}

        def bg():
            self.b._run(lambda: 8, lambda value: seen.update(
                value=value,
                main=(QThread.currentThread() == self.b.thread())))

        t = threading.Thread(target=bg, daemon=True)
        loop = QEventLoop()
        QTimer.singleShot(900, loop.quit)
        t.start()
        loop.exec()
        self.assertEqual(seen.get("value"), 8)
        self.assertTrue(seen.get("main"), "done 没有回到 AppBackend 的 Qt 线程")
        self.assertTrue(self._wait(lambda: not self.b._workers, 2.0),
                        "Worker 完成后 _workers 未清空")

    def test_default_on_gen0_can_be_cancelled_by_off(self):
        """默认选区 ON（_effWant=None, gen0）也能被随后 OFF 的 gen1 取消。"""
        from core.inventory import CH_EFFECT

        class _G:
            channels = {CH_EFFECT}

        class _Inv:
            groups = [_G()]

        old_inv = self.b._inv
        self.addCleanup(lambda: setattr(self.b, "_inv", old_inv))
        self.b._inv = _Inv()
        self.b._effWant = None
        self.b._effGen = 0
        self.assertTrue(self.b._live_intent_ok(0, True))
        self.b._live_intent_set(False)
        self.assertFalse(self.b._live_intent_ok(0, True))
        self.assertTrue(self.b._live_intent_ok(1, False))

    def test_unsupported_native_title_layout_is_reported_for_this_host(self):
        fake = FakeHook()
        fake._running = False
        fake.last_error = "unrecognized title layout"
        fake.last_error_code = "title-layout-unsupported"
        self._install_fake(fake)
        gen = self.b._live_intent_set(True)
        with mock.patch.object(fake, "ensure", return_value=False) as ensure:
            self.b._live_hook_tick(HOST["pid"])
            self.b._liveHookAt = 0.0
            self.b._live_hook_tick(HOST["pid"])
        ensure.assert_called_once()
        self.assertEqual(self.b._engineSession.effect_unsupported, (gen, SESSION))
        with mock.patch.object(self.bm.engine, "profile_runtime_confirmed", return_value=True):
            view = self.b.engineSessionView
        self.assertEqual(view["effectPhase"], "unsupported")
        self.assertIn("已保留原名", view["effectStatus"])
        self.assertNotIn("resume", fake.calls)

    def test_transient_catalogue_failure_retries_and_uses_only_native_hook(self):
        from core import liveparams

        fake = FakeHook()
        fake._running = False
        fake.last_error_code = "title-host-not-ready"
        self._install_fake(fake)
        gen = self.b._live_intent_set(True)
        with mock.patch.object(fake, "ensure", side_effect=[False, True]) as ensure, \
             mock.patch.object(self.b, "_live_first_refresh") as refresh, \
             mock.patch.object(liveparams, "EffectNameTable") as direct_writer:
            self.b._live_hook_tick(HOST["pid"])
            self.assertIsNone(self.b._engineSession.effect_unsupported)
            self.assertIsNone(self.b._engineSession.effect_receipt)
            self.b._liveHookAt = 0.0
            self.b._live_hook_tick(HOST["pid"])
        self.assertEqual(self.b._engineSession.effect_receipt, (gen, SESSION, True))
        self.assertEqual(ensure.call_count, 2)
        refresh.assert_called_once_with(HOST["pid"], gen)
        direct_writer.assert_not_called()

    def test_initial_state_is_explicit(self):
        """_liveHook 等状态必须在 __init__ 就存在（TestLiveWatch 回归）。"""
        self.assertTrue(hasattr(self.b, "_liveHook"))
        self.assertTrue(hasattr(self.b, "_effWant"))
        self.assertTrue(hasattr(self.b, "_effGen"))
        self.assertIsNone(self.b._liveHook)

    def test_eff_want_none_uses_channel_state(self):
        """从没点过开关时，仍按 channelState 判断（不能把自动逻辑弄死）。"""
        from core.inventory import CH_EFFECT

        class _G:
            channels = set()

        class _Inv:
            groups = [_G()]

        old_inv = self.b._inv
        try:
            self.b._inv = _Inv()
            self.b._effWant = None
            self.b._effGen = 0
            want, gen = self.b._live_intent()
            self.assertFalse(want)
            self.assertEqual(gen, 0)
            self.assertTrue(self.b._live_intent_ok(0, False))
            self.assertFalse(self.b._live_intent_ok(0, True))

            _Inv.groups[0].channels = {CH_EFFECT}
            want, _ = self.b._live_intent()
            self.assertTrue(want)
            self.assertEqual(self.b._live_intent_set(True), 1)
            self.assertTrue(self.b._live_intent_ok(1, True))
        finally:
            self.b._inv = old_inv

    def test_delayed_off_cannot_pause_after_new_on(self):
        """暂停阻塞期间重新开启，最终保持开启并取消已过期的停用收尾。"""
        fake = FakeHook()
        fake.block_pause = True
        self._install_fake(fake)
        gen_off = self.b._live_intent_set(False)
        self.b._live_hook_stop("test")
        self.assertTrue(fake.pause_entered.wait(2.0), "OFF pause 没有进入")

        gen_on = self.b._live_intent_set(True)
        t = threading.Thread(target=self.b._live_hook_tick, args=(4242,), daemon=True)
        t.start()
        time.sleep(0.08)          # 让 tick 到达 op 锁并等待旧 pause
        fake.pause_release.set()
        t.join(3.0)
        self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy, 2.0))

        self.assertFalse(fake.paused(), "新 ON 之后 hook 仍是暂停态")
        self.assertGreaterEqual(fake.calls.count("resume"), 1)
        self.assertEqual(self.b._liveHookResumedGen, gen_on)
        self.assertGreater(gen_on, gen_off)

    def test_ten_off_on_cycles_keep_last_intent(self):
        """10 个完整 OFF→ON 循环，最后一轮必须回到中文（未暂停）。"""
        fake = FakeHook()
        self._install_fake(fake)
        for i in range(10):
            self.b._live_intent_set(False)
            self.b._live_hook_stop("cycle-off-%d" % i)
            self.assertTrue(self._wait(lambda: self.b._liveHookStopped, 2.0),
                            "第 %d 轮 OFF 未完成" % (i + 1))
            self.assertTrue(fake.paused(), "第 %d 轮 OFF 后 hook 未暂停" % (i + 1))

            gen = self.b._live_intent_set(True)
            self.b._liveHookAt = 0.0
            self.b._live_hook_tick(4242)
            self.assertFalse(fake.paused(), "第 %d 轮 ON 后 hook 仍暂停" % (i + 1))
            self.assertEqual(self.b._liveHookResumedGen, gen)

    def test_off_receipt_uses_restored_host_after_lost_ensure_ack(self):
        old_host = (12, 34, "old-afterfx.exe")
        for previous in (None, old_host):
            with self.subTest(previous=previous):
                fake = FakeHook()
                fake.restore_titles = mock.Mock(side_effect=[False, True])
                self._install_fake(fake)
                self.b._liveHookSession = previous
                gen = self.b._live_intent_set(False)

                self.b._live_hook_stop("test")
                self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy, 2.0))
                self.assertFalse(self.b._liveHookStopped)
                self.assertIsNone(self.b._engineSession.effect_receipt)

                self.b._live_hook_stop("test")
                self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy, 2.0))
                self.assertTrue(self.b._liveHookStopped)
                self.assertEqual(self.b._engineSession.effect_receipt, (gen, SESSION, False))

    def test_off_requested_before_host_discovery_waits_for_owner_confirmation(self):
        fake = FakeHook()
        fake.restore_titles = mock.Mock(side_effect=[False, True])
        gen = self.b._live_intent_set(False)
        with mock.patch.object(self.bm.engine, "control_status", return_value={}) as status, \
             mock.patch("core.effect_proxy.DisplayHookProxy", return_value=fake) as proxy:
            self.b._live_hook_stop()
            self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy))
            self.assertIsNone(self.b._engineSession.effect_receipt)
            proxy.assert_not_called()

            status.return_value = {"host": HOST}
            self.b._live_hook_stop()
            self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy))
            self.assertIsNone(self.b._engineSession.effect_receipt)

            self.b._live_hook_stop()
            self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy))
            self.assertEqual(self.b._engineSession.effect_receipt, (gen, SESSION, False))
        proxy.assert_called_once()
        self.assertEqual(fake.restore_titles.call_args_list,
                         [mock.call(gen=gen, host=HOST)] * 2)

    def test_ae_replacement_while_off_requests_a_receipt_for_the_new_host(self):
        same_pid_new_ae = dict(HOST, ctime=HOST["ctime"] + 1)
        new_session = (SESSION[0], SESSION[1] + 1, SESSION[2])
        fake = FakeHook()
        fake.restore_titles = mock.Mock(side_effect=[True, False, True])
        self._install_fake(fake)
        gen = self.b._live_intent_set(False)
        with mock.patch.object(self.bm.engine, "control_status", return_value={"host": HOST}) as status:
            self.b._live_hook_stop()
            self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy))
            self.assertEqual(self.b._engineSession.effect_receipt, (gen, SESSION, False))

            status.return_value = {"host": same_pid_new_ae}
            self.b._live_hook_stop()
            self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy))
            self.assertEqual(self.b._engineSession.effect_receipt, (gen, SESSION, False))
            self.assertFalse(self.b._liveHookStopped)

            fake.off_host = same_pid_new_ae
            self.b._live_hook_stop()
            self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy))
            self.assertEqual(self.b._engineSession.effect_receipt, (gen, new_session, False))
            self.b._live_hook_stop()
            self.assertEqual(fake.restore_titles.call_count, 3)
        self.b._restore_stopped_effect_names.assert_called_with(
            {SESSION, new_session}, cancel=mock.ANY)

    def test_paused_hook_new_on_bypasses_throttle_and_repaints(self):
        fake = FakeHook()
        fake._paused = True
        self._install_fake(fake)
        self.b._liveHookAt = time.monotonic()
        gen = self.b._live_intent_set(True)
        with mock.patch.object(self.b, "_live_first_refresh") as refresh:
            self.b._live_hook_tick(HOST["pid"])
        self.assertFalse(fake.paused())
        self.assertEqual(self.b._liveHookResumedGen, gen)
        refresh.assert_called_once_with(HOST["pid"], gen)

    def test_cross_ae_same_gen_repaints_new_host(self):
        fake = FakeHook()
        self._install_fake(fake)
        gen = self.b._live_intent_set(True)
        self.b._liveHookSession = (88, 1, "old-afterfx.exe")
        self.b._liveHookResumedGen = gen
        self.b._liveFirstRefreshGen = gen
        with mock.patch.object(self.b, "_live_first_refresh") as refresh:
            self.b._live_hook_tick(HOST["pid"])
        self.assertEqual(self.b._liveHookSession, SESSION)
        self.assertEqual(self.b._engineSession.effect_receipt, (gen, SESSION, True))
        self.assertIn(("ensure", HOST["pid"], {"Glow": "发光"}), fake.calls)
        self.assertNotIn("stop", fake.calls)
        refresh.assert_called_once_with(HOST["pid"], gen)

    def test_dictionary_change_while_off_replaces_hook_before_resume(self):
        fake = FakeHook()
        fake._paused = True
        self._install_fake(fake)
        gen = self.b._live_intent_set(True)
        with mock.patch.object(self.b._store, "revision", self.b._store.revision + 1), \
             mock.patch.object(self.b, "_live_mapping", return_value={"Glow": "新译文"}), \
             mock.patch.object(self.b, "_live_first_refresh"):
            self.b._live_hook_tick(HOST["pid"])
        self.assertEqual(fake.calls[:2], [("ensure", HOST["pid"], {"Glow": "新译文"}), "resume"])
        self.assertEqual(self.b._engineSession.effect_receipt, (gen, SESSION, True))

    def test_late_registration_with_same_display_name_refreshes_match_pairs(self):
        fake = FakeHook()
        self._install_fake(fake)
        gen = self.b._live_intent_set(True)
        self.b._liveHookResumedGen = gen
        names = frozenset({"Glow"})
        self.b._liveRegistrySig = names, {"first": "Glow"}
        changed = names, {"first": "Glow", "later": "Glow"}
        with mock.patch.object(self.b, "_live_registry", return_value=changed), \
             mock.patch.object(self.b, "_live_first_refresh") as refresh:
            self.b._live_hook_tick(HOST["pid"])
            self.b._liveHookAt = 0.0
            self.b._live_hook_tick(HOST["pid"])
        self.assertEqual([call for call in fake.calls if isinstance(call, tuple)],
                         [("setreal", *changed)])
        refresh.assert_called_once_with(HOST["pid"], gen)

    def test_catalogue_sync_failure_retries_same_generation(self):
        fake = FakeHook()
        self._install_fake(fake)
        gen = self.b._live_intent_set(True)
        self.b._liveHookResumedGen = gen
        snapshot = (frozenset({"Glow"}), {"first": "Glow"})
        with mock.patch.object(self.b, "_live_registry", return_value=snapshot), \
             mock.patch.object(fake, "set_real_names", side_effect=[False, True]) as sync, \
             mock.patch.object(self.b, "_live_first_refresh") as refresh:
            self.b._live_hook_tick(HOST["pid"])
            self.assertIsNone(self.b._liveRegistrySig)
            self.b._liveHookAt = 0.0
            self.b._live_hook_tick(HOST["pid"])
        self.assertEqual(sync.call_count, 2)
        self.assertEqual(self.b._liveRegistrySig, snapshot)
        refresh.assert_called_once_with(HOST["pid"], gen)

    def test_failed_registry_read_keeps_previous_pairs_only_for_same_host(self):
        import core.proc as proc_mod

        snapshot = (frozenset({"Glow"}), {"first": "Glow"})
        self.b._liveRegistryCache = (SESSION, 0.0, snapshot)
        with mock.patch.object(self.b, "_live_registry", side_effect=type(self.b)._live_registry.__get__(self.b)), \
             mock.patch.object(proc_mod, "Process", side_effect=RuntimeError("not ready")):
            self.assertEqual(self.b._live_registry(SESSION), snapshot)
            self.assertIsNone(self.b._live_registry((SESSION[0], SESSION[1] + 1, SESSION[2])))

    def test_ambiguous_match_id_does_not_choose_an_arbitrary_display_name(self):
        from core import livenames, proc

        records = [{"matchName": "duplicate", "displayName": "One"},
                   {"matchName": "duplicate", "displayName": "Two"},
                   {"matchName": "correct", "displayName": "Glow"}]
        with mock.patch.object(self.b, "_live_registry", side_effect=type(self.b)._live_registry.__get__(self.b)), \
             mock.patch.object(proc, "Process"), mock.patch.object(livenames, "Registry") as registry:
            registry.return_value.records.return_value = records
            self.assertEqual(self.b._live_registry(SESSION),
                             (frozenset({"One", "Two", "Glow"}), {"correct": "Glow"}))

    def test_first_repaint_stops_when_ae_host_changes(self):
        fake = FakeHook()
        fake.invalidate = mock.Mock(return_value=0)
        self._install_fake(fake)
        gen = self.b._live_intent_set(True)

        def redraw(pid):
            self.b._liveSessionEpoch += 1

        with mock.patch.object(self.b, "_live_win32_redraw", side_effect=redraw) as repaint:
            self.b._live_first_refresh(HOST["pid"], gen)
            self.assertTrue(self._wait(lambda: repaint.called))
            time.sleep(0.3)
        repaint.assert_called_once_with(HOST["pid"])
        fake.invalidate.assert_not_called()

    def test_rapid_off_only_one_stop_worker(self):
        """连续 10 次 OFF 请求只能产生一次 pause（旧版每拍一个线程）。"""
        fake = FakeHook()
        fake.block_pause = True
        self._install_fake(fake)
        self.b._live_intent_set(False)
        for _ in range(10):
            self.b._live_hook_stop("rapid")
        self.assertTrue(fake.pause_entered.wait(2.0))
        self.assertEqual(fake.calls.count("pause:start"), 1,
                         "旧 OFF 收尾线程没有被合并: %r" % (fake.calls,))
        fake.pause_release.set()
        self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy, 2.0))

    def test_off_does_not_do_slow_walk_under_control_lock(self):
        """OFF 收尾不得在 _liveOpLock 内现场 walk（否则新 ON 等 15~45 秒）。"""
        from unittest import mock
        from core import liveparams

        fake = FakeHook()
        self._install_fake(fake)
        liveparams._WALK_CACHE.pop(4242, None)
        self.b._live_intent_set(False)
        t0 = time.monotonic()
        with mock.patch.object(liveparams.LiveParams, "walk",
                               side_effect=AssertionError("OFF 不应现场 walk")):
            self.b._live_hook_stop("no-slow-walk")
            self.assertTrue(self._wait(lambda: not self.b._liveHookStopBusy, 2.0))
        self.assertLess(time.monotonic() - t0, 0.5,
                        "OFF 收尾被慢 walk 拖住")
        self.assertTrue(fake.paused())

    def test_status_reads_do_not_block_on_rpc(self):
        """阻塞 setpaused 时，UI 线程读 running/paused/pid 必须 <50ms。

        使用真实 DisplayHook + fake exports_sync，和父代理的复现方式一致；
        QTimer 心跳验证主线程没有被状态查询拖住。
        """
        from core.live_hook import DisplayHook

        hook = DisplayHook()
        exports = FakeExports()
        script = types.SimpleNamespace(exports_sync=exports,
                                       is_destroyed=False,
                                       unload=lambda: None)
        hook._script = script
        hook._session = types.SimpleNamespace(is_detached=False, detach=lambda: None)
        hook._pid = 4242
        hook._paused = False

        worker = threading.Thread(target=hook.pause, daemon=True)
        worker.start()
        self.assertTrue(exports.entered.wait(2.0), "pause 没有进入阻塞 RPC")

        stats = {"ticks": 0, "max_ms": 0.0, "over_50ms": 0}

        def beat():
            t0 = time.monotonic()
            hook.running()
            hook.paused()
            hook.pid()
            hook.panes()
            elapsed = (time.monotonic() - t0) * 1000.0
            stats["ticks"] += 1
            stats["max_ms"] = max(stats["max_ms"], elapsed)
            if elapsed >= 50.0:
                stats["over_50ms"] += 1

        timer = QTimer()
        timer.setInterval(10)
        timer.timeout.connect(beat)
        timer.start()
        loop = QEventLoop()
        QTimer.singleShot(260, exports.release.set)
        QTimer.singleShot(520, loop.quit)
        loop.exec()
        timer.stop()
        worker.join(3.0)
        paused_after_rpc = hook.paused()
        try:
            hook.stop()
        except Exception:
            pass

        self.assertGreater(stats["ticks"], 20, "Qt 心跳没有正常跑起来")
        self.assertEqual(stats["over_50ms"], 0,
                         "状态查询被阻塞 RPC 拖住: max=%.1fms" % stats["max_ms"])
        self.assertLess(stats["max_ms"], 50.0,
                        "状态查询耗时 %.1fms" % stats["max_ms"])
        self.assertTrue(paused_after_rpc)


if __name__ == "__main__":
    unittest.main(verbosity=2)
