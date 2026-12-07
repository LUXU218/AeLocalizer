# -*- coding: utf-8 -*-
"""EffectOwner generation/host binding and negative-ack state tests."""
import threading
import time
import unittest
from unittest import mock

from runtime.effect_owner import EffectOwner
from core.effect_proxy import DisplayHookProxy

HOST_A = {"pid": 100, "ctime": 2, "image": "A.exe"}
HOST_B = {"pid": 200, "ctime": 3, "image": "B.exe"}


class FakeHook:
    made = []
    block_ensure = False
    enter = threading.Event()
    release = threading.Event()
    block_stop = False
    stop_enter = threading.Event()
    stop_release = threading.Event()

    def __init__(self):
        self.running_flag = True
        self.paused_flag = False
        self.last_error = ""
        self.pause_calls = 0
        self.stop_calls = 0
        FakeHook.made.append(self)

    def ensure(self, pid, table, real, ui, *, effect_scope, title_names, start_paused):
        self.paused_flag = start_paused
        self.title_names = title_names
        if FakeHook.block_ensure:
            FakeHook.enter.set()
            FakeHook.release.wait(5)
        return True

    def running(self):
        return self.running_flag

    def paused(self):
        return self.paused_flag

    def pause(self, gen=None):
        self.pause_calls += 1
        self.paused_flag = True
        return True

    def resume(self, gen=None):
        self.paused_flag = False
        return True

    def stop(self):
        self.stop_calls += 1
        if FakeHook.block_stop:
            FakeHook.stop_enter.set()
            FakeHook.stop_release.wait(5)
        self.running_flag = False
        return True

    def stats(self):
        return {"edbCalls": 1, "miss": ["x"], "caps": ["y"]}

    def panes(self):
        return 0

    def set_real_names(self, names, title_names=None):
        self.title_names = title_names
        return True

    def restore_titles(self, *, detaching=True):
        self.paused_flag = True
        return {"pending": 0}

    def invalidate(self):
        return 1


def owner():
    FakeHook.made.clear()
    FakeHook.block_ensure = False
    FakeHook.enter.clear()
    FakeHook.release.clear()
    FakeHook.block_stop = False
    FakeHook.stop_enter.clear()
    FakeHook.stop_release.clear()
    return EffectOwner("tmp", "", check_host=lambda h: h)


class EffectOwnerTest(unittest.TestCase):
    def test_cross_host_cannot_operate_owner(self):
        o = owner()
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            o.handle({"op": "ensure", "gen": 1, "host": HOST_A,
                      "payload": {"table": {"A": "中"}, "sig": "s"}})
            with self.assertRaises(RuntimeError):
                o.handle({"op": "pause", "gen": 2, "host": HOST_B})
            with self.assertRaisesRegex(RuntimeError, "host-owner-mismatch"):
                o.handle({"op": "restore", "gen": 2, "host": HOST_B})
        self.assertEqual(FakeHook.made[0].pause_calls, 0)
        self.assertEqual(o.gen, 1)

    def test_invalid_op_does_not_mutate_generation_or_desire(self):
        o = owner()
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            o.handle({"op": "ensure", "gen": 1, "host": HOST_A,
                      "payload": {"table": {"A": "中"}, "sig": "s"}})
            before = (o.gen, o.desired)
            with self.assertRaises(RuntimeError):
                o.handle({"op": "bogus", "gen": 99, "host": HOST_A})
            self.assertEqual((o.gen, o.desired), before)

    def test_stale_gen_rejected(self):
        o = owner()
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            o.handle({"op": "ensure", "gen": 5, "host": HOST_A,
                      "payload": {"table": {"A": "中"}, "sig": "s"}})
            with self.assertRaises(RuntimeError):
                o.handle({"op": "pause", "gen": 4, "host": HOST_A})

    def test_shutdown_drains_written_titles_before_detaching(self):
        o = owner()
        o.redraw = mock.Mock()
        o.log = mock.Mock()
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            o.handle({"op": "ensure", "gen": 1, "host": HOST_A,
                      "payload": {"table": {"S_GlowRainbow": "S_彩虹辉光"}}})
        hook = o.hook
        hook.restore_titles = mock.Mock(side_effect=[
            {"restored": 1, "pending": 1},
            {"restored": 1, "restored_panes": 1, "pending": 0},
        ])
        self.assertFalse(o.prepare_stop())
        self.assertIs(o.hook, hook)
        self.assertEqual(hook.stop_calls, 0)
        o.redraw.assert_called_once_with(HOST_A["pid"])
        with self.assertRaisesRegex(RuntimeError, "effect-stopping"):
            o.handle({"op": "resume", "gen": 2, "host": HOST_A})
        self.assertTrue(o.prepare_stop())
        o.stop()
        self.assertEqual(hook.stop_calls, 1)
        o.log.assert_called_once_with("effect titles restored: streams=1 panes=1")

    def test_teardown_error_preserves_the_owner_after_verified_restore(self):
        o = owner()
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            o.handle({"op": "ensure", "gen": 1, "host": HOST_A})
        hook = o.hook
        self.assertFalse(o.prepare_stop())
        self.assertTrue(o.prepare_stop())
        with mock.patch.object(hook, "stop", side_effect=RuntimeError("close pending")):
            with self.assertRaisesRegex(RuntimeError, "close pending"):
                o.stop()
        self.assertIs(o.hook, hook)
        self.assertEqual(o.host, HOST_A)
        self.assertTrue(o.prepare_stop())
        o.stop()
        self.assertIsNone(o.hook)

    def test_off_restores_titles_and_redraws_before_acknowledging(self):
        o = owner()
        o.redraw = mock.Mock()
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            o.handle({"op": "ensure", "gen": 1, "host": HOST_A})
        hook = o.hook
        hook.restore_titles = mock.Mock(side_effect=[
            {"restored": 1, "pending": 1},
            {"restored": 1, "pending": 0},
        ])
        req = {"op": "restore", "gen": 2, "host": HOST_A}

        self.assertEqual(o.handle(req), {"ok": False, "pending": "titles"})
        o.redraw.assert_called_once_with(HOST_A["pid"])
        self.assertEqual(o.handle(req), {"ok": True, "host": HOST_A})
        self.assertEqual(hook.restore_titles.call_args_list, [mock.call(detaching=False)] * 2)
        self.assertEqual(hook.stop_calls, 0)
        self.assertEqual(o.handle({"op": "resume", "gen": 3, "host": HOST_A}), {"ok": True})
        with self.assertRaisesRegex(RuntimeError, "stale-effect-gen"):
            o.handle(req)
        self.assertEqual(hook.restore_titles.call_count, 2)

    def test_explicit_stop_requires_native_restoration_before_unload(self):
        o = owner()
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            o.handle({"op": "ensure", "gen": 1, "host": HOST_A})
        hook = o.hook
        req = {"op": "stop", "gen": 2, "host": HOST_A}
        self.assertFalse(o.handle(req)["stopped"])
        self.assertEqual(hook.stop_calls, 0)
        self.assertTrue(o.handle(req)["stopped"])
        self.assertEqual(hook.stop_calls, 1)

    def test_dictionary_replacement_drains_old_pane_records(self):
        o = owner()
        first = {"op": "ensure", "gen": 1, "host": HOST_A,
                 "payload": {"sig": "old", "table": {"Glow": "发光"}}}
        latest = dict(first, gen=2, payload={"sig": "new", "table": {"Glow": "新译文"}})
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            o.handle(first)
            hook = o.hook
            hook.restore_titles = mock.Mock(side_effect=[{"pending": 1}, {"pending": 0}])
            with self.assertRaisesRegex(RuntimeError, "effect-restore-pending"):
                o.handle(latest)
            self.assertIs(o.hook, hook)
            self.assertEqual(hook.stop_calls, 0)
            self.assertTrue(o.handle(latest)["running"])
        self.assertIsNot(o.hook, hook)
        self.assertEqual(hook.stop_calls, 1)
        self.assertTrue(o.hook.paused())

    def test_off_during_attach_keeps_the_script_until_titles_restore(self):
        o = owner()
        FakeHook.block_ensure = True
        req = {"op": "restore", "gen": 2, "host": HOST_A}
        errors = []

        def ensure():
            try:
                o.handle({"op": "ensure", "gen": 1, "host": HOST_A})
            except RuntimeError as exc:
                errors.append(str(exc))

        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            worker = threading.Thread(target=ensure)
            worker.start()
            try:
                self.assertTrue(FakeHook.enter.wait(2))
                self.assertEqual(o.handle(req), {"ok": False, "pending": "attaching"})
            finally:
                FakeHook.release.set()
                worker.join(3)
        self.assertEqual(errors, ["stale-effect-gen"])
        self.assertIs(o.hook, FakeHook.made[0])
        self.assertEqual(o.hook.stop_calls, 0)
        o.hook.restore_titles = mock.Mock(return_value={"pending": 0})
        self.assertEqual(o.handle(req), {"ok": False, "pending": "titles"})
        self.assertEqual(o.handle(req), {"ok": True, "host": HOST_A})

    def test_blocked_ensure_then_off_is_stale(self):
        o = owner()
        FakeHook.block_ensure = True
        FakeHook.enter.clear()
        FakeHook.release.clear()
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            result = {}
            def run():
                try:
                    result["value"] = o.handle({
                        "op": "ensure", "gen": 1, "host": HOST_A,
                        "payload": {"table": {"A": "中"}, "sig": "s"}})
                except Exception as exc:
                    result["error"] = exc
            t = threading.Thread(target=run)
            t.start()
            self.assertTrue(FakeHook.enter.wait(2))
            off = o.handle({"op": "pause", "gen": 2, "host": HOST_A})
            self.assertFalse(off["ok"])
            FakeHook.release.set()
            t.join(3)
            self.assertIn("error", result)
            # After stale ensure is discarded, OFF is acknowledged only when
            # there is no owned hook left.
            done = o.handle({"op": "pause", "gen": 2, "host": HOST_A})
            self.assertTrue(done.get("ok"))
            self.assertTrue(done.get("no-owner"))


    def test_stale_cleanup_blocks_new_ensure_until_stop_done(self):
        o = owner()
        FakeHook.block_ensure = True
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            def run():
                try:
                    o.handle({"op": "ensure", "gen": 1, "host": HOST_A,
                              "payload": {"table": {"A": "中"}, "sig": "s"}})
                except Exception:
                    pass
            t = threading.Thread(target=run)
            t.start()
            self.assertTrue(FakeHook.enter.wait(2))
            o.handle({"op": "pause", "gen": 2, "host": HOST_A})
            FakeHook.block_stop = True
            FakeHook.stop_enter.clear()
            FakeHook.stop_release.clear()
            FakeHook.release.set()
            self.assertTrue(FakeHook.stop_enter.wait(2))
            with self.assertRaises(RuntimeError):
                o.handle({"op": "ensure", "gen": 3, "host": HOST_A,
                          "payload": {"table": {"A": "中"}, "sig": "s"}})
            FakeHook.stop_release.set()
            t.join(3)
            self.assertFalse(o.attaching)
            self.assertIsNone(o.pending_hook)


class ProxyWireGenTest(unittest.TestCase):
    def test_reopen_maps_local_gen_to_monotonic_wire(self):
        class C:
            def __init__(self):
                self.gens = []
            def call(self, op, payload=None, host=None, gen=0):
                self.gens.append((op, int(gen)))
                return {"running": True, "paused": False}
        c1 = C()
        p1 = DisplayHookProxy("tmp")
        p1._client = c1
        self.assertTrue(p1.ensure(1, {"A": "中"}, host=HOST_A,
                                  sig="a", gen=0))
        g1 = c1.gens[-1][1]
        c2 = C()
        p2 = DisplayHookProxy("tmp")
        p2._client = c2
        self.assertTrue(p2.ensure(1, {"A": "中"}, host=HOST_A,
                                  sig="a", gen=0))
        g2 = c2.gens[-1][1]
        self.assertGreater(g2, g1)
        # An old local intent must be rejected, not silently upgraded to the
        # current wire generation and turned into a fresh pause/ON.
        before = list(c1.gens)
        self.assertFalse(p1.pause(gen=-1))
        self.assertEqual(c1.gens, before)


class ProxyNegativeAckTest(unittest.TestCase):
    def test_timed_out_ensure_restores_verified_owner_on_old_or_first_attachment(self):
        for previous in (None, HOST_A):
            with self.subTest(previous=previous):
                runtime = owner()
                runtime.host_status = lambda host: "dead" if host == HOST_A else "alive"

                def call(op, payload=None, host=None, gen=0):
                    result = runtime.handle(dict(op=op, payload=payload, host=host, gen=gen))
                    if op == "ensure" and host == HOST_B:
                        raise TimeoutError("simulated lost acknowledgement")
                    return result

                proxy = DisplayHookProxy("tmp")
                proxy._client = mock.Mock(call=mock.Mock(side_effect=call))
                with mock.patch("core.live_hook.DisplayHook", FakeHook):
                    if previous:
                        self.assertTrue(proxy.ensure(100, {"A": "甲"}, host=HOST_A, gen=1))
                    self.assertFalse(proxy.ensure(200, {"B": "乙"}, host=HOST_B, gen=1))
                self.assertEqual(runtime.host, HOST_B)
                self.assertTrue(runtime.hook.paused(), "a lost ensure must not enable writes")
                self.assertFalse(proxy.restore_titles(gen=2, host=previous))
                self.assertIsNone(proxy.restored_host)
                self.assertIsNone(proxy.off_host)
                self.assertTrue(proxy.restore_titles(gen=2))
                self.assertEqual(proxy.restored_host, HOST_B)

    def test_new_host_off_receipt_waits_for_old_owner_to_drain(self):
        runtime = owner()
        runtime.host_status = lambda host: "alive"

        def call(op, payload=None, host=None, gen=0):
            return runtime.handle(dict(op=op, payload=payload, host=host, gen=gen))

        proxy = DisplayHookProxy("tmp")
        proxy._client = mock.Mock(call=mock.Mock(side_effect=call))
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            self.assertTrue(proxy.ensure(100, {"A": "甲"}, host=HOST_A, gen=1))
            self.assertFalse(proxy.ensure(200, {"B": "乙"}, host=HOST_B, gen=1))
        hook = runtime.hook
        hook.restore_titles = mock.Mock(side_effect=[{"pending": 1}, {"pending": 0}])
        self.assertFalse(proxy.restore_titles(gen=2, host=HOST_B))
        self.assertIsNone(proxy.off_host)
        self.assertTrue(proxy.restore_titles(gen=2, host=HOST_B))
        self.assertEqual(proxy.restored_host, HOST_A)
        self.assertEqual(proxy.off_host, HOST_B)
        self.assertEqual(hook.restore_titles.call_count, 2)

    def test_new_host_off_receipt_after_dead_owner_leaves_no_native_writes(self):
        runtime = owner()
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            runtime.handle({"op": "ensure", "gen": 1, "host": HOST_A})
        hook = runtime.hook
        hook.restore_titles = mock.Mock()
        runtime.check_host = lambda host: host if host == HOST_B else None
        runtime.host_status = lambda host: "dead" if host == HOST_A else "alive"

        req = {"op": "restore", "gen": 2, "host": HOST_B}
        self.assertEqual(runtime.handle(req),
                         {"ok": True, "host": HOST_B, "restored_host": HOST_A})
        hook.restore_titles.assert_not_called()

    def test_off_receipt_cannot_be_rebound_to_unverified_host(self):
        runtime = owner()
        runtime.check_host = lambda host: host if host == HOST_A else None
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            runtime.handle({"op": "ensure", "gen": 1, "host": HOST_A})
        req = {"op": "restore", "gen": 2, "host": HOST_B,
               "payload": {"previous_host": HOST_A}}
        self.assertFalse(runtime.handle(req)["ok"])
        self.assertEqual(runtime.handle(req), {"ok": True, "host": HOST_A})

    def test_registry_update_forwards_match_pairs_to_existing_hook(self):
        runtime = owner()

        def call(op, payload=None, host=None, gen=0):
            return runtime.handle(dict(op=op, payload=payload, host=host, gen=gen))

        proxy = DisplayHookProxy("tmp")
        proxy._client = mock.Mock(call=mock.Mock(side_effect=call))
        with mock.patch("core.live_hook.DisplayHook", FakeHook):
            self.assertTrue(proxy.ensure(100, {"A": "甲"}, host=HOST_A, gen=1,
                                         title_names={"first": "A"}))
            hook = runtime.hook
            self.assertEqual(hook.title_names, {"first": "A"})
            self.assertTrue(proxy.set_real_names({"A"}, {"later": "A"}))
            self.assertIs(runtime.hook, hook)
            self.assertEqual(hook.title_names, {"later": "A"})

    def test_native_layout_codes_are_bound_to_the_ensure_host(self):
        runtime = owner()

        def call(op, payload=None, host=None, gen=0):
            return runtime.handle(dict(op=op, payload=payload, host=host, gen=gen))

        proxy = DisplayHookProxy("tmp")
        proxy._client = mock.Mock(call=mock.Mock(side_effect=call))
        for code in ("title-host-not-ready", "title-layout-unsupported"):
            hook = mock.Mock(last_error="registration diagnostic", last_error_code=code)
            hook.ensure.return_value = False
            with mock.patch("core.live_hook.DisplayHook", return_value=hook):
                self.assertFalse(proxy.ensure(100, {"A": "甲"}, host=HOST_A, gen=1))
            self.assertEqual(proxy.last_error_code, code)
            self.assertEqual(proxy.last_error, "registration diagnostic")
            self.assertIsNone(runtime.hook)

    def test_negative_pause_resume_do_not_publish_state(self):
        class C:
            def __init__(self, *a, **k):
                pass
            def call(self, op, **k):
                return {"ok": False}
        with mock.patch("core.effect_proxy.BrokerClient", C):
            p = DisplayHookProxy("tmp")
            p._host = HOST_A
            p._running = True
            p._paused = False
            self.assertFalse(p.pause())
            self.assertFalse(p._paused)
            p._paused = True
            self.assertFalse(p.resume())
            self.assertTrue(p._paused)
            self.assertTrue(p._running)


if __name__ == "__main__":
    unittest.main(verbosity=2)
